use crate::{
    config::Price,
    error::*,
    usage::{Usage, dollars, micros},
};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use ipnet::IpNet;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{AnyConnection, AnyPool, any::AnyPoolOptions, query, query_as, query_scalar};
use std::{fs::File, net::IpAddr, sync::Arc, time::Instant};
use uuid::Uuid;

pub fn hash(secret: &str) -> [u8; 32] {
    Sha256::digest(secret.as_bytes()).into()
}
pub fn token(prefix: &str) -> String {
    format!(
        "{}{}{}",
        prefix,
        Uuid::new_v4().simple(),
        Uuid::new_v4().simple()
    )
}
pub fn now() -> i64 {
    Utc::now().timestamp()
}
pub fn iso(t: i64) -> String {
    DateTime::from_timestamp(t, 0)
        .unwrap_or_default()
        .to_rfc3339()
}

#[derive(Clone)]
pub struct Db {
    pub pool: AnyPool,
    pub pg: bool,
    _lock: Option<Arc<File>>,
    worker: Arc<String>,
}
impl Db {
    pub async fn open(
        config: &crate::Config,
        secret: &impl Fn(&str) -> Option<String>,
    ) -> anyhow::Result<Self> {
        use anyhow::{Context, ensure};
        sqlx::any::install_default_drivers();
        let pg = config.database == "postgres";
        let mut guard = None;
        let url = if pg {
            let url = secret("SUB2API_DATABASE_URL")
                .context("SUB2API_DATABASE_URL is required for postgres")?;
            ensure!(
                url.starts_with("postgres://") || url.starts_with("postgresql://"),
                "invalid PostgreSQL DSN"
            );
            url
        } else {
            let path = &config.database;
            let file = File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(format!("{path}.lock"))?;
            file.try_lock()
                .map_err(|_| anyhow::anyhow!("database in use"))?;
            guard = Some(Arc::new(file));
            let abs = std::path::absolute(path)?;
            let mut url = url::Url::parse("sqlite:///")?;
            url.set_path(abs.to_str().context("invalid database path")?);
            url.set_query(Some("mode=rwc"));
            url.to_string()
        };
        let pool = AnyPoolOptions::new()
            .max_connections(if pg { config.database_pool_size } else { 1 })
            .acquire_timeout(std::time::Duration::from_secs(8))
            .after_connect(move |conn, _| {
                Box::pin(async move {
                    if pg {
                        query("SET search_path TO sub2api_rust")
                            .execute(&mut *conn)
                            .await?;
                        query("SET lock_timeout='5s'").execute(&mut *conn).await?;
                        query("SET statement_timeout='30s'")
                            .execute(&mut *conn)
                            .await?;
                    } else {
                        query("PRAGMA foreign_keys=ON").execute(conn).await?;
                    }
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .map_err(|_| anyhow::anyhow!("database connection failed"))?;
        let db = Self {
            pool,
            pg,
            _lock: guard,
            worker: Arc::new(Uuid::new_v4().to_string()),
        };
        if pg {
            let mut tx = db.pool.begin().await?;
            query("SELECT pg_advisory_xact_lock(723046125)")
                .execute(&mut *tx)
                .await?;
            query("CREATE SCHEMA IF NOT EXISTS sub2api_rust")
                .execute(&mut *tx)
                .await?;
            sqlx::raw_sql(include_str!("postgres.sql"))
                .execute(&mut *tx)
                .await?;
            sqlx::raw_sql(include_str!("operations.sql"))
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            db.heartbeat()
                .await
                .map_err(|_| anyhow::anyhow!("worker registration failed"))?;
            let worker = Arc::downgrade(&db.worker);
            let pool = db.pool.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                    let Some(worker) = worker.upgrade() else {
                        break;
                    };
                    let node = Db {
                        pool: pool.clone(),
                        worker,
                        pg: true,
                        _lock: None,
                    };
                    if node.heartbeat().await.is_err() {
                        eprintln!("worker heartbeat failed");
                    }
                }
            });
        } else {
            let version: i64 = query_scalar("PRAGMA user_version")
                .fetch_one(&db.pool)
                .await?;
            ensure!(version <= 1, "unsupported database version");
            sqlx::raw_sql(include_str!("schema.sql"))
                .execute(&db.pool)
                .await?;
            sqlx::raw_sql(include_str!("operations.sql"))
                .execute(&db.pool)
                .await?;
            query("UPDATE requests SET status=499,cost=0 WHERE status=0")
                .execute(&db.pool)
                .await?;
        }
        if let Some(settings) = &config.stripe {
            let live = i64::from(settings.live);
            query("INSERT INTO payment_mode(singleton,live) VALUES(1,$1) ON CONFLICT(singleton) DO NOTHING")
                .bind(live).execute(&db.pool).await?;
            let mode: i64 = query_scalar("SELECT live FROM payment_mode WHERE singleton=1")
                .fetch_one(&db.pool)
                .await?;
            ensure!(
                mode == live,
                "use separate databases for test and live payments"
            );
        }
        Ok(db)
    }

    // A new replica must never invalidate another node's requests. Recover only
    // reservations whose worker stopped sending heartbeats for two minutes.
    async fn heartbeat(&self) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        query("INSERT INTO nodes(worker,heartbeat) VALUES($1,floor(extract(epoch FROM now()))::bigint)
            ON CONFLICT(worker) DO UPDATE SET heartbeat=excluded.heartbeat")
            .bind(self.worker.as_str()).execute(&mut *tx).await?;
        query("WITH stale AS (DELETE FROM nodes WHERE heartbeat < extract(epoch FROM now())-120 RETURNING worker)
            UPDATE requests SET status=499,cost=0 WHERE status=0 AND worker IN (SELECT worker FROM stale)")
            .execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    // All balance and admission transactions take the user lock first. SQLite
    // has a single connection and the external exclusive process lock.
    pub async fn lock_user(&self, tx: &mut AnyConnection, id: i64) -> Result<()> {
        if self.pg {
            query_scalar::<_, i64>("SELECT id FROM users WHERE id=$1 FOR UPDATE")
                .bind(id)
                .fetch_one(tx)
                .await?;
        }
        Ok(())
    }

    pub async fn authenticate(&self, secret: &str, ip: IpAddr) -> Result<Key> {
        let (id, owner, raw, used, group): (i64, i64, String, i64, Option<i64>) = query_as(
            "SELECT k.id,k.user_id,k.policy,k.used,u.group_id FROM api_keys k
             JOIN users u ON u.id=k.user_id WHERE digest=$1 AND deleted=0 AND u.active=1",
        )
        .bind(hash(secret).to_vec())
        .fetch_optional(&self.pool)
        .await?
        .ok_or(AUTH)?;
        let policy: Policy = serde_json::from_str(&raw).map_err(|_| INTERNAL)?;
        if policy.status != "active" || group.is_some_and(|g| g != policy.group_id) {
            return Err(AUTH);
        }
        if policy.ip_blacklist.iter().any(|net| net.contains(&ip))
            || (!policy.ip_whitelist.is_empty()
                && !policy.ip_whitelist.iter().any(|net| net.contains(&ip)))
        {
            return Err(FORBIDDEN);
        }
        Ok(Key {
            id,
            owner,
            policy,
            used,
        })
    }

    pub async fn reserve(
        &self,
        key: Key,
        model: String,
        price: Price,
        seconds: u32,
        rate: f64,
        lookup: bool,
    ) -> Result<Ticket> {
        let mut tx = self.pool.begin().await?;
        self.lock_user(&mut tx, key.owner).await?;
        let hold = Usage::default().cost(price, seconds, rate);
        let sub = key.admit(&mut tx, hold, lookup, self.pg).await?;
        let insert = if self.pg {
            "INSERT INTO requests(key_id,user_id,group_id,model,subscription,cost,worker)
             VALUES($1,$2,$3,$4,$5,$6,$7) RETURNING id"
        } else {
            "INSERT INTO requests(key_id,user_id,group_id,model,subscription,cost)
             VALUES($1,$2,$3,$4,$5,$6) RETURNING id"
        };
        let mut q = query_scalar(insert)
            .bind(key.id)
            .bind(key.owner)
            .bind(key.policy.group_id)
            .bind(model)
            .bind(i64::from(sub))
            .bind(hold);
        if self.pg {
            q = q.bind(self.worker.as_str())
        }
        let id = q.fetch_one(&mut *tx).await?;
        let record = Record {
            id,
            account: String::new(),
            usage: Usage::default(),
            price,
            seconds,
            rate,
            start: Instant::now(),
            successful: false,
        };
        let ticket = Ticket {
            db: self.clone(),
            record: Some(record),
        };
        tx.commit().await?;
        Ok(ticket)
    }

    pub async fn summary(&self, key: Key, days: i64) -> Result<Value> {
        let mut conn = self.pool.acquire().await?;
        key.summary(&mut conn, days).await
    }
}

impl Key {
    async fn admit(
        &self,
        db: &mut AnyConnection,
        hold: i64,
        lookup: bool,
        pg: bool,
    ) -> Result<bool> {
        let p = &self.policy;
        let time = now();
        query(
            "UPDATE requests SET status=408,cost=0 WHERE status=102 AND started<$1 AND user_id=$2",
        )
        .bind(time - 86400)
        .bind(self.owner)
        .execute(&mut *db)
        .await?;
        let sql = if pg {
            "SELECT used,policy FROM api_keys WHERE id=$1 AND deleted=0 FOR UPDATE"
        } else {
            "SELECT used,policy FROM api_keys WHERE id=$1 AND deleted=0"
        };
        let (used, policy): (i64, String) = query_as(sql)
            .bind(self.id)
            .fetch_optional(&mut *db)
            .await?
            .ok_or(AUTH)?;
        if policy != serde_json::to_string(p).map_err(|_| INTERNAL)? {
            return Err(FORBIDDEN);
        }
        let (balance,slots):(i64,i64)=query_as(
            "SELECT balance,concurrency FROM users WHERE id=$1 AND active=1 AND (group_id IS NULL OR group_id=$2)")
            .bind(self.owner).bind(p.group_id).fetch_optional(&mut *db).await?.ok_or(AUTH)?;
        let pending: i64 =
            query_scalar("SELECT count(*) FROM requests WHERE user_id=$1 AND status=0")
                .bind(self.owner)
                .fetch_one(&mut *db)
                .await?;
        let (active, rpm, held): (i64, i64, i64) = query_as(
            "SELECT count(*) FILTER(WHERE status=0),count(*) FILTER(WHERE started>$2),
                CAST(COALESCE(sum(cost) FILTER(WHERE status IN (0,102)),0) AS BIGINT)
             FROM requests WHERE key_id=$1 AND (status IN (0,102) OR started>$2)",
        )
        .bind(self.id)
        .bind(time - 60)
        .fetch_one(&mut *db)
        .await?;
        if pending >= slots
            || (p.concurrency > 0 && active >= p.concurrency)
            || (p.rpm > 0 && rpm >= p.rpm)
        {
            return Err(BUSY);
        }
        if lookup {
            return Ok(false);
        }
        if p.expires_at.is_some_and(|e| e <= Utc::now()) {
            return Err(Error(StatusCode::FORBIDDEN, "API key expired"));
        }
        let exhausted =
            |spent: i64, limit: i64| spent >= limit || spent.saturating_add(hold) > limit;
        if p.quota > 0. && exhausted(used.saturating_add(held), micros(p.quota)) {
            return Err(Error(
                StatusCode::TOO_MANY_REQUESTS,
                "API key quota exhausted",
            ));
        }
        for (_, limit, window) in p.windows() {
            if limit > 0. && exhausted(self.spent(db, window).await?, micros(limit)) {
                return Err(BUSY);
            }
        }
        let sub: Option<(i64, i64)> = query_as(
            "SELECT expires,daily_limit FROM subscriptions WHERE user_id=$1 AND group_id=$2",
        )
        .bind(self.owner)
        .bind(p.group_id)
        .fetch_optional(&mut *db)
        .await?;
        if let Some((expires, limit)) = sub {
            if expires <= time {
                return Err(Error(StatusCode::FORBIDDEN, "Subscription expired"));
            }
            let spent = query_scalar(
                "SELECT CAST(COALESCE(sum(cost),0) AS BIGINT) FROM requests
                WHERE user_id=$1 AND group_id=$2 AND subscription=1 AND started>=$3",
            )
            .bind(self.owner)
            .bind(p.group_id)
            .bind(time / 86400 * 86400)
            .fetch_one(db)
            .await?;
            if limit > 0 && exhausted(spent, limit) {
                return Err(BUSY);
            }
            return Ok(true);
        }
        if self.owner != 1 {
            let reserved = query_scalar(
                "SELECT CAST(COALESCE(sum(cost),0) AS BIGINT) FROM requests
                WHERE user_id=$1 AND status IN (0,102) AND subscription=0",
            )
            .bind(self.owner)
            .fetch_one(db)
            .await?;
            if exhausted(reserved, balance) {
                return Err(Error(StatusCode::FORBIDDEN, "Insufficient balance"));
            }
        }
        Ok(false)
    }

    async fn spent(&self, db: &mut AnyConnection, window: i64) -> Result<i64> {
        Ok(query_scalar("SELECT CAST(COALESCE(sum(cost),0) AS BIGINT) FROM requests WHERE key_id=$1 AND started>$2")
            .bind(self.id).bind(now()-window).fetch_one(db).await?)
    }
    async fn aggregate(&self, db: &mut AnyConnection, since: i64) -> Result<Value> {
        let (count, input, output, read, write, cost): (i64, i64, i64, i64, i64, i64) = query_as(
            "SELECT count(*),CAST(COALESCE(sum(input),0) AS BIGINT),
              CAST(COALESCE(sum(output),0) AS BIGINT),CAST(COALESCE(sum(cache_read),0) AS BIGINT),
              CAST(COALESCE(sum(cache_write),0) AS BIGINT),CAST(COALESCE(sum(cost),0) AS BIGINT)
             FROM requests WHERE key_id=$1 AND started>=$2 AND (status BETWEEN 200 AND 299
                 OR (status IN (499,502) AND cost>0))",
        )
        .bind(self.id)
        .bind(since)
        .fetch_one(db)
        .await?;
        Ok(
            json!({"requests":count,"input_tokens":input,"output_tokens":output,
            "cache_read_tokens":read,"cache_creation_tokens":write,"total_tokens":input+output+read+write,
            "cost":dollars(cost),"actual_cost":dollars(cost)}),
        )
    }
    async fn summary(&self, db: &mut AnyConnection, days: i64) -> Result<Value> {
        let used = dollars(self.used);
        let quota = self.policy.quota;
        let remaining = (quota - used).max(0.);
        let status = if self.policy.expires_at.is_some_and(|e| e <= Utc::now()) {
            "expired"
        } else if quota > 0. && remaining == 0. {
            "quota_exhausted"
        } else {
            "active"
        };
        let mut limits = vec![];
        for (name, limit, seconds) in self.policy.windows() {
            if limit > 0. {
                let spent = dollars(self.spent(db, seconds).await?);
                limits.push(json!({"window":name,"limit":limit,"used":spent,"remaining":(limit-spent).max(0.)}));
            }
        }
        let today = now() / 86400 * 86400;
        let mut data = json!({
            "mode":if quota>0.||!limits.is_empty(){"quota_limited"}else{"unrestricted"},
            "status":status,"isValid":true,"expires_at":self.policy.expires_at,"rate_limits":limits,
            "usage":{"total":self.aggregate(db,0).await?,"today":self.aggregate(db,today).await?}
        });
        if quota > 0. {
            data["quota"] = json!({"limit":quota,"used":used,"remaining":remaining,"unit":"USD"});
            data["remaining"] = json!(remaining);
            data["unit"] = json!("USD");
        }
        let rows:Vec<(i64,i64,i64,i64)>=query_as(
            "SELECT started/86400,count(*),CAST(sum(input+output+cache_read+cache_write) AS BIGINT),
             CAST(sum(cost) AS BIGINT) FROM requests WHERE key_id=$1 AND started>=$2
              AND (status BETWEEN 200 AND 299 OR (status IN (499,502) AND cost>0)) GROUP BY 1 ORDER BY 1")
            .bind(self.id).bind(today-(days-1)*86400).fetch_all(db).await?;
        data["daily_usage"] = Value::Array(
            rows.into_iter()
                .map(|(day, n, t, c)| {
                    json!({
                        "date":&iso(day*86400)[..10],"requests":n,"total_tokens":t,"cost":dollars(c)
                    })
                })
                .collect(),
        );
        Ok(data)
    }
}
impl Policy {
    fn windows(&self) -> [(&'static str, f64, i64); 3] {
        [
            ("5h", self.rate_limit_5h, 18000),
            ("1d", self.rate_limit_1d, 86400),
            ("7d", self.rate_limit_7d, 604800),
        ]
    }
}

pub struct Key {
    pub id: i64,
    pub owner: i64,
    pub policy: Policy,
    pub used: i64,
}
#[derive(Deserialize, Serialize, Clone)]
pub struct Policy {
    pub group_id: i64,
    pub name: String,
    pub status: String,
    pub quota: f64,
    pub expires_at: Option<DateTime<Utc>>,
    pub concurrency: i64,
    pub rpm: i64,
    pub ip_whitelist: Vec<IpNet>,
    pub ip_blacklist: Vec<IpNet>,
    pub rate_limit_5h: f64,
    pub rate_limit_1d: f64,
    pub rate_limit_7d: f64,
}

struct Record {
    id: i64,
    account: String,
    usage: Usage,
    price: Price,
    seconds: u32,
    rate: f64,
    start: Instant,
    successful: bool,
}
impl Record {
    async fn settle(self, db: &Db, status: u16) -> Result<()> {
        let mut tx = db.pool.begin().await?;
        let owner: i64 = query_scalar("SELECT user_id FROM requests WHERE id=$1")
            .bind(self.id)
            .fetch_one(&mut *tx)
            .await?;
        db.lock_user(&mut tx, owner).await?;
        let u = self.usage;
        let cost = if self.successful {
            u.cost(self.price, self.seconds, self.rate)
        } else {
            0
        };
        let updated=query("UPDATE requests SET status=$1,account=$2,duration_ms=$3,input=$4,output=$5,
             cache_read=$6,cache_write=$7,cost=$8 WHERE id=$9 AND (status=0 OR (status=102 AND $1<>499))")
            .bind(i64::from(status)).bind(self.account).bind(self.start.elapsed().as_millis() as i64)
            .bind(u.input).bind(u.output).bind(u.read).bind(u.write).bind(cost).bind(self.id)
            .execute(&mut *tx).await?.rows_affected();
        if updated == 1 && cost > 0 {
            query("UPDATE api_keys SET used=used+$1 WHERE id=(SELECT key_id FROM requests WHERE id=$2)")
                .bind(cost).bind(self.id).execute(&mut *tx).await?;
            query("UPDATE users SET balance=balance-$1 WHERE id<>1 AND id=(SELECT user_id FROM requests WHERE id=$2 AND subscription=0)")
                .bind(cost).bind(self.id).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

// A ticket lives through the response body. Run settlement independently of
// client cancellation, including when the request future is dropped mid-commit.
pub struct Ticket {
    db: Db,
    record: Option<Record>,
}
impl Ticket {
    pub fn account(&mut self, name: &str) {
        self.record.as_mut().unwrap().account = name.to_owned();
    }
    pub fn observed(&mut self, usage: Usage) {
        let r = self.record.as_mut().unwrap();
        r.successful = true;
        r.usage = usage;
    }
    pub async fn finish(mut self, status: u16) -> Result<()> {
        let record = self.record.take().unwrap();
        let db = self.db.clone();
        tokio::spawn(async move { record.settle(&db, status).await })
            .await
            .map_err(|_| INTERNAL)?
    }

    // Status 102 releases HTTP concurrency while keeping a fixed-price hold.
    pub async fn defer(
        mut self,
        key: i64,
        kind: &'static str,
        remote: String,
        model: String,
    ) -> Result<()> {
        let record = self.record.as_ref().ok_or(INTERNAL)?;
        let mut tx = self.db.pool.begin().await?;
        let inserted=query("INSERT INTO tasks(key_id,kind,remote_id,request_id,account,model,price,seconds,multiplier)
            VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9) ON CONFLICT DO NOTHING")
            .bind(key).bind(kind).bind(remote).bind(record.id).bind(&record.account).bind(model)
            .bind(serde_json::to_string(&record.price).map_err(|_|INTERNAL)?)
            .bind(i64::from(record.seconds)).bind(record.rate).execute(&mut *tx).await?;
        if inserted.rows_affected() != 1 {
            return Err(UPSTREAM);
        }
        if query("UPDATE requests SET status=102,account=$1 WHERE id=$2 AND status=0")
            .bind(&record.account)
            .bind(record.id)
            .execute(&mut *tx)
            .await?
            .rows_affected()
            != 1
        {
            return Err(INTERNAL);
        }
        tx.commit().await?;
        self.record.take();
        Ok(())
    }
}
impl Drop for Ticket {
    fn drop(&mut self) {
        if let Some(record) = self.record.take() {
            let db = self.db.clone();
            tokio::spawn(async move {
                if record.settle(&db, 499).await.is_err() {
                    eprintln!("interrupted request settlement failed")
                }
            });
        }
    }
}
impl Db {
    pub async fn complete_task(
        &self,
        key: i64,
        kind: &'static str,
        remote: String,
        success: bool,
        usage: Usage,
    ) -> Result<()> {
        let row:Option<(i64,String,String,i64,f64)>=query_as(
            "SELECT request_id,t.account,price,seconds,multiplier FROM tasks t JOIN requests r ON t.request_id=r.id
             WHERE t.key_id=$1 AND kind=$2 AND remote_id=$3 AND r.status=102")
            .bind(key).bind(kind).bind(remote).fetch_optional(&self.pool).await?;
        if let Some((id, account, price, seconds, rate)) = row {
            let record = Record {
                id,
                account,
                usage,
                price: serde_json::from_str(&price).map_err(|_| INTERNAL)?,
                seconds: seconds.try_into().map_err(|_| INTERNAL)?,
                rate,
                start: Instant::now(),
                successful: success,
            };
            record.settle(self, if success { 200 } else { 422 }).await?;
        }
        Ok(())
    }
}
