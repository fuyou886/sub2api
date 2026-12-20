//! Cross-process scheduling. Redis is not the authoritative billing ledger.
use crate::{
    Service,
    config::Config,
    db::now,
    error::{Error, Result},
};
use anyhow::Context;
use axum::http::StatusCode;
use redis::{
    Script,
    aio::{ConnectionManager, ConnectionManagerConfig},
};
use std::{sync::atomic::Ordering, time::Duration};
use tokio::sync::OwnedSemaphorePermit;
use uuid::Uuid;

pub struct Cluster {
    pub conn: ConnectionManager,
    pub prefix: String,
}
pub const UNAVAILABLE: Error = Error(
    StatusCode::SERVICE_UNAVAILABLE,
    "Scheduling service unavailable",
);

// Use the Redis clock across replicas. A member is unique per admission so a
// delayed release can never release a later use of the same account slot.
const ACQUIRE: &str = r#"
local t=redis.call('TIME')
local now=t[1]*1000+math.floor(t[2]/1000)
redis.call('ZREMRANGEBYSCORE',KEYS[1],'-inf',now)
if redis.call('EXISTS',KEYS[2])==1 or redis.call('ZCARD',KEYS[1])>=tonumber(ARGV[1]) then return 0 end
redis.call('ZADD',KEYS[1],now+tonumber(ARGV[2]),ARGV[3])
if redis.call('PTTL',KEYS[1])<tonumber(ARGV[2]) then redis.call('PEXPIRE',KEYS[1],ARGV[2]) end
return 1
"#;
const COOLDOWN: &str = r#"
if redis.call('TTL',KEYS[1])<tonumber(ARGV[1]) then
  redis.call('SET',KEYS[1],'1','EX',ARGV[1])
end
return 1
"#;
const SNAPSHOT: &str = r#"
local t=redis.call('TIME')
redis.call('ZREMRANGEBYSCORE',KEYS[1],'-inf',t[1]*1000+math.floor(t[2]/1000))
return {redis.call('ZCARD',KEYS[1]),redis.call('TTL',KEYS[2])}
"#;
impl Cluster {
    pub async fn connect(
        config: &Config,
        secret: &impl Fn(&str) -> Option<String>,
    ) -> anyhow::Result<Option<Self>> {
        let Some(prefix) = &config.redis_namespace else {
            return Ok(None);
        };
        let url = secret("SUB2API_REDIS_URL")
            .context("SUB2API_REDIS_URL is required when redis_namespace is set")?;
        anyhow::ensure!(
            url.starts_with("redis://") || url.starts_with("rediss://"),
            "invalid Redis DSN"
        );
        let client = redis::Client::open(url).map_err(|_| anyhow::anyhow!("invalid Redis URL"))?;
        let settings = ConnectionManagerConfig::new()
            .set_connection_timeout(Duration::from_secs(2))
            .set_response_timeout(Duration::from_secs(2))
            .set_number_of_retries(2);
        let conn = ConnectionManager::new_with_config(client, settings)
            .await
            .map_err(|_| anyhow::anyhow!("cannot connect to Redis"))?;
        let instance = Self {
            conn,
            prefix: format!("sub2api:{{{prefix}}}"),
        };
        instance
            .ping()
            .await
            .map_err(|_| anyhow::anyhow!("Redis ping failed"))?;
        Ok(Some(instance))
    }
    pub async fn ping(&self) -> Result<()> {
        redis::cmd("PING")
            .query_async::<String>(&mut self.conn.clone())
            .await
            .map(|_| ())
            .map_err(|_| UNAVAILABLE)
    }
    fn keys(&self, name: &str) -> (String, String) {
        (
            format!("{}:account:{name}:leases", self.prefix),
            format!("{}:account:{name}:cooldown", self.prefix),
        )
    }
}

struct Lease {
    conn: ConnectionManager,
    key: String,
    member: String,
}
pub struct Permit {
    _local: OwnedSemaphorePermit,
    lease: Option<Lease>,
}
impl Drop for Permit {
    fn drop(&mut self) {
        if let Some(mut lease) = self.lease.take() {
            tokio::spawn(async move {
                if redis::cmd("ZREM")
                    .arg(lease.key)
                    .arg(lease.member)
                    .query_async::<i64>(&mut lease.conn)
                    .await
                    .is_err()
                {
                    eprintln!("could not release Redis lease, waiting for expiry");
                }
            });
        }
    }
}
impl Service {
    pub async fn next_account(&self) -> Result<usize> {
        let seq = if let Some(cluster) = &self.cluster {
            redis::cmd("INCR")
                .arg(format!("{}:scheduler", cluster.prefix))
                .query_async::<u64>(&mut cluster.conn.clone())
                .await
                .map_err(|_| UNAVAILABLE)?
                - 1
        } else {
            self.next.fetch_add(1, Ordering::Relaxed)
        };
        Ok(seq as usize % self.pool.len())
    }
    pub async fn acquire(&self, index: usize) -> Result<Option<Permit>> {
        let r = &self.pool[index];
        if r.expires.is_some_and(|t| t <= now()) || r.retry_at.load(Ordering::Relaxed) > now() {
            return Ok(None);
        }
        let Ok(local) = r.slots.clone().try_acquire_owned() else {
            return Ok(None);
        };
        let mut permit = Permit {
            _local: local,
            lease: None,
        };
        if let Some(cluster) = &self.cluster {
            let a = &self.config.accounts[index];
            let (key, cooldown) = cluster.keys(&a.name);
            let member = Uuid::new_v4().to_string();
            // The upstream request has a hard timeout; allow extra time for OAuth and dispatch.
            let ttl = (self.config.timeout_seconds + 30) * 1000;
            let ok = Script::new(ACQUIRE)
                .key(&key)
                .key(cooldown)
                .arg(a.concurrency)
                .arg(ttl)
                .arg(&member)
                .invoke_async::<i64>(&mut cluster.conn.clone())
                .await
                .map_err(|_| UNAVAILABLE)?;
            if ok != 1 {
                return Ok(None);
            }
            permit.lease = Some(Lease {
                conn: cluster.conn.clone(),
                key,
                member,
            });
        }
        Ok(Some(permit))
    }
    pub async fn cooldown(&self, index: usize, seconds: i64) -> Result<()> {
        self.pool[index]
            .retry_at
            .fetch_max(now() + seconds, Ordering::Relaxed);
        if let Some(cluster) = &self.cluster {
            let (_, key) = cluster.keys(&self.config.accounts[index].name);
            Script::new(COOLDOWN)
                .key(key)
                .arg(seconds)
                .invoke_async::<i64>(&mut cluster.conn.clone())
                .await
                .map_err(|_| UNAVAILABLE)?;
        }
        Ok(())
    }
    pub async fn account_status(&self, index: usize) -> Result<(usize, i64)> {
        let account = &self.config.accounts[index];
        let runtime = &self.pool[index];
        let mut until = runtime.retry_at.load(Ordering::Relaxed);
        let mut active = account.concurrency - runtime.slots.available_permits();
        if let Some(cluster) = &self.cluster {
            let (key, cooldown) = cluster.keys(&account.name);
            let (count, ttl) = Script::new(SNAPSHOT)
                .key(key)
                .key(cooldown)
                .invoke_async::<(usize, i64)>(&mut cluster.conn.clone())
                .await
                .map_err(|_| UNAVAILABLE)?;
            active = count;
            if ttl > 0 {
                until = until.max(now() + ttl)
            }
        }
        Ok((active, until))
    }
}
