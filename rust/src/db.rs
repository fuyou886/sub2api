use crate::{
    config::Price,
    error::*,
    usage::{Usage, dollars, micros},
};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use ipnet::IpNet;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    net::IpAddr,
    sync::{Arc, Mutex},
    time::Instant,
};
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
pub struct Db(Arc<Mutex<Connection>>, Arc<File>);
impl Db {
    pub fn open(path: &str) -> anyhow::Result<Self> {
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(format!("{path}.lock"))?;
        lock.try_lock()
            .map_err(|_| anyhow::anyhow!("database in use"))?;
        let conn = Connection::open(path)?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        anyhow::ensure!(version <= 1, "unsupported database version");
        conn.execute_batch(include_str!("schema.sql"))?;
        // Exclusive process lock makes interrupted requests distinguishable on restart.
        conn.execute("UPDATE requests SET status=499,cost=0 WHERE status=0", [])?;
        Ok(Self(Arc::new(Mutex::new(conn)), Arc::new(lock)))
    }
    pub async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let Self(conn, lock) = self.clone();
        tokio::task::spawn_blocking(move || {
            let _lock = lock;
            let mut db = conn.lock().map_err(|_| INTERNAL)?;
            f(&mut db)
        })
        .await
        .map_err(|_| INTERNAL)?
    }
    pub async fn authenticate(&self, secret: &str, ip: IpAddr) -> Result<Key> {
        let digest = hash(secret);
        self.run(move |c| {
            let key = c
                .query_row(
                    "SELECT k.id,k.user_id,k.policy,k.used FROM api_keys k JOIN users u ON
            u.id=k.user_id WHERE digest=? AND deleted=0 AND u.active=1 AND (u.group_id
            IS NULL OR u.group_id=json_extract(k.policy,'$.group_id'))",
                    [digest],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, String>(2)?, r.get(3)?)),
                )
                .optional()?
                .ok_or(AUTH)?;
            let policy: Policy = serde_json::from_str(&key.2).map_err(|_| INTERNAL)?;
            if policy.status != "active" {
                return Err(AUTH);
            }
            if policy.ip_blacklist.iter().any(|net| net.contains(&ip))
                || (!policy.ip_whitelist.is_empty()
                    && !policy.ip_whitelist.iter().any(|net| net.contains(&ip)))
            {
                return Err(FORBIDDEN);
            }
            Ok(Key {
                id: key.0,
                owner: key.1,
                policy,
                used: key.3,
            })
        })
        .await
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
        let db = self.clone();
        self.run(move |conn| {
            let tx = conn.transaction()?;
            let hold = Usage::default().cost(price, seconds, rate);
            let subscription = key.admit(&tx, hold, lookup)?;
            tx.execute(
                "INSERT INTO requests(key_id,user_id,group_id,model,subscription,cost)
                 VALUES(?,?,?,?,?,?)",
                params![
                    key.id,
                    key.owner,
                    key.policy.group_id,
                    model,
                    subscription,
                    hold
                ],
            )?;
            let id = tx.last_insert_rowid();
            tx.commit()?;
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
            Ok(Ticket {
                db,
                record: Some(record),
            })
        })
        .await
    }

    pub async fn summary(&self, key: Key, days: i64) -> Result<Value> {
        self.run(move |db| key.summary(db, days)).await
    }
}

impl Key {
    // Recheck the live policy after parsing a potentially slow client upload.
    // Admission and creation of the pending record share a transaction.
    fn admit(&self, db: &Connection, hold: i64, lookup: bool) -> Result<bool> {
        let p = &self.policy;
        db.execute(
            "UPDATE requests SET status=408,cost=0
             WHERE status=102 AND started<unixepoch()-86400",
            [],
        )?;
        let (used, balance, slots, policy): (i64, i64, i64, String) = db
            .query_row(
                "SELECT k.used,u.balance,u.concurrency,k.policy FROM api_keys k
             JOIN users u ON u.id=k.user_id
             WHERE k.id=? AND u.active=1 AND k.deleted=0
               AND (u.group_id IS NULL OR u.group_id=?)",
                params![self.id, p.group_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?
            .ok_or(AUTH)?;
        if policy != serde_json::to_string(p).map_err(|_| INTERNAL)? {
            return Err(FORBIDDEN);
        }
        let pending: i64 = db.query_row(
            "SELECT count(*) FROM requests WHERE user_id=? AND status=0",
            [self.owner],
            |r| r.get(0),
        )?;
        let (active, rpm, held): (i64, i64, i64) = db.query_row(
            "SELECT count(*) FILTER(WHERE status=0),
                    count(*) FILTER(WHERE started>unixepoch()-60),
                    COALESCE(sum(cost) FILTER(WHERE status IN (0,102)),0)
             FROM requests WHERE key_id=?
               AND (status IN (0,102) OR started>unixepoch()-60)",
            [self.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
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
        if p.quota > 0.0 && exhausted(used.saturating_add(held), micros(p.quota)) {
            return Err(Error(
                StatusCode::TOO_MANY_REQUESTS,
                "API key quota exhausted",
            ));
        }
        for (_, limit, window) in p.windows() {
            if limit > 0.0 && exhausted(self.spent(db, window)?, micros(limit)) {
                return Err(BUSY);
            }
        }
        let sub: Option<(i64, i64)> = db
            .query_row(
                "SELECT expires,daily_limit FROM subscriptions WHERE user_id=? AND group_id=?",
                params![self.owner, p.group_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((expires, limit)) = sub {
            if expires <= now() {
                return Err(Error(StatusCode::FORBIDDEN, "Subscription expired"));
            }
            let spent = db.query_row(
                "SELECT COALESCE(sum(cost),0) FROM requests WHERE user_id=? AND group_id=?
                   AND subscription=1 AND started>=unixepoch('now','start of day')",
                params![self.owner, p.group_id],
                |r| r.get(0),
            )?;
            if limit > 0 && exhausted(spent, limit) {
                return Err(BUSY);
            }
            return Ok(true);
        }
        if self.owner != 1 {
            let reserved = db.query_row(
                "SELECT COALESCE(sum(cost),0) FROM requests WHERE user_id=?
                   AND status IN (0,102) AND subscription=0",
                [self.owner],
                |r| r.get(0),
            )?;
            if exhausted(reserved, balance) {
                return Err(Error(StatusCode::FORBIDDEN, "Insufficient balance"));
            }
        }
        Ok(false)
    }

    fn spent(&self, db: &Connection, window: i64) -> Result<i64> {
        Ok(db.query_row(
            "SELECT COALESCE(sum(cost),0) FROM requests WHERE key_id=? AND started>unixepoch()-?",
            params![self.id, window],
            |r| r.get(0),
        )?)
    }
    fn aggregate(&self, db: &Connection, since: i64) -> Result<Value> {
        Ok(db.query_row(
            "SELECT count(*),total(input),total(output),total(cache_read),total(cache_write),total(cost)
             FROM requests WHERE key_id=? AND started>=? AND (status BETWEEN 200 AND 299
                 OR (status IN (499,502) AND cost>0))",
            params![self.id,since],|r|{
                let get=|i|r.get::<_,f64>(i).map(|x|x as i64);
                let cost=dollars(get(5)?);
                Ok(json!({
                    "requests":r.get::<_,i64>(0)?,"input_tokens":get(1)?,
                    "output_tokens":get(2)?,"cache_read_tokens":get(3)?,
                    "cache_creation_tokens":get(4)?,
                    "total_tokens":get(1)?+get(2)?+get(3)?+get(4)?,
                    "cost":cost,"actual_cost":cost
                }))
            }
        )?)
    }
    fn summary(&self, db: &Connection, days: i64) -> Result<Value> {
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
                let spent = dollars(self.spent(db, seconds)?);
                limits.push(json!({"window":name,"limit":limit,"used":spent,"remaining":(limit-spent).max(0.)}));
            }
        }
        let today = now() / 86400 * 86400;
        let mut data = json!({
            "mode":if quota>0.||!limits.is_empty(){"quota_limited"}else{"unrestricted"},
            "status":status,"isValid":true,"expires_at":self.policy.expires_at,"rate_limits":limits,
            "usage":{"total":self.aggregate(db,0)?,"today":self.aggregate(db,today)?}
        });
        if quota > 0. {
            data["quota"] = json!({"limit":quota,"used":used,"remaining":remaining,"unit":"USD"});
            data["remaining"] = json!(remaining);
            data["unit"] = json!("USD");
        }
        let mut stmt=db.prepare(
            "SELECT date(started,'unixepoch'),count(*),sum(input+output+cache_read+cache_write),sum(cost)
             FROM requests WHERE key_id=? AND started>=? AND (status BETWEEN 200 AND 299
                OR (status IN (499,502) AND cost>0)) GROUP BY 1 ORDER BY 1"
        )?;
        let rows = stmt
            .query_map(params![self.id, today - (days - 1) * 86400], |r| {
                Ok(json!({
                    "date":r.get::<_,String>(0)?,"requests":r.get::<_,i64>(1)?,
                    "total_tokens":r.get::<_,i64>(2)?,"cost":dollars(r.get(3)?)
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        data["daily_usage"] = json!(rows);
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
    fn settle(self, conn: &mut Connection, status: u16) -> Result<()> {
        let tx = conn.transaction()?;
        let u = self.usage;
        let cost = if self.successful {
            u.cost(self.price, self.seconds, self.rate)
        } else {
            0
        };
        let n = tx.execute(
            "UPDATE requests SET
            status=?,account=?,duration_ms=?,input=?,output=?,cache_read=?,cache_write=?,cost=?
            WHERE id=? AND (status=0 OR (status=102 AND ?<>499))",
            params![
                status,
                self.account,
                self.start.elapsed().as_millis() as i64,
                u.input,
                u.output,
                u.read,
                u.write,
                cost,
                self.id,
                status
            ],
        )?;
        if n == 1 && cost > 0 {
            tx.execute(
                "UPDATE api_keys SET used=used+? WHERE id=(SELECT key_id FROM requests WHERE id=?)",
                params![cost, self.id],
            )?;
            tx.execute(
                "UPDATE users SET balance=balance-? WHERE id<>1 AND id=(SELECT user_id FROM
            requests WHERE id=? AND subscription=0)",
                params![cost, self.id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}
// A ticket follows the response body. Cancellation before the first poll must
// also release the admission slot and settle any usage already observed.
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
        self.db.run(move |conn| record.settle(conn, status)).await
    }
}
impl Drop for Ticket {
    fn drop(&mut self) {
        if let Some(record) = self.record.take() {
            let db = self.db.clone();
            tokio::spawn(async move {
                if db.run(move |conn| record.settle(conn, 499)).await.is_err() {
                    eprintln!("interrupted request settlement failed")
                }
            });
        }
    }
}

// 102 represents accepted asynchronous work. Keep the creation-time price and
// reservation, but release the HTTP concurrency slot until the client polls.
impl Ticket {
    pub async fn defer(
        mut self,
        key: i64,
        kind: &'static str,
        remote: String,
        model: String,
    ) -> Result<()> {
        let record = self.record.as_ref().ok_or(INTERNAL)?;
        let id = record.id;
        let price = serde_json::to_string(&record.price).map_err(|_| INTERNAL)?;
        let (seconds, rate, account) = (record.seconds, record.rate, record.account.clone());
        self.db.run(move |c| {
            let tx=c.transaction()?;
            if tx.execute("INSERT OR IGNORE INTO tasks(key_id,kind,remote_id,request_id,account,model,price,seconds,multiplier)
                VALUES(?,?,?,?,?,?,?,?,?)",params![key,kind,remote,id,account,model,price,seconds,rate])?!=1{
                return Err(UPSTREAM)
            }
            tx.execute("UPDATE requests SET status=102,account=? WHERE id=? AND status=0",params![account,id])?;
            tx.commit()?;
            Ok(())
        }).await?;
        self.record.take();
        Ok(())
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
        self.run(move |c| {
            let row = c
                .query_row(
                    "SELECT request_id,t.account,price,seconds,multiplier
                FROM tasks t JOIN requests r ON t.request_id=r.id
                WHERE t.key_id=? AND kind=? AND remote_id=? AND r.status=102",
                    params![key, kind, remote],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get::<_, String>(2)?,
                            r.get(3)?,
                            r.get(4)?,
                        ))
                    },
                )
                .optional()?;
            if let Some((id, account, price, seconds, rate)) = row {
                let record = Record {
                    id,
                    account,
                    usage,
                    price: serde_json::from_str(&price).map_err(|_| INTERNAL)?,
                    seconds,
                    rate,
                    start: Instant::now(),
                    successful: success,
                };
                record.settle(c, if success { 200 } else { 422 })?;
            }
            Ok(())
        })
        .await
    }
}
