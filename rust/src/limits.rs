//! Bound authentication and payment work before calling costly services.
use crate::{
    Service,
    cluster::UNAVAILABLE,
    db::hash,
    error::{BUSY, INTERNAL, Result},
};
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};
type Windows = HashMap<[u8; 32], (Instant, u32)>;
#[derive(Default)]
pub struct Limits(Mutex<Windows>);

const INCREMENT: &str = r#"
local count = redis.call('INCR', KEYS[1])
if count == 1 then redis.call('EXPIRE', KEYS[1], 60) end
return count
"#;
impl Service {
    pub async fn throttle(&self, bucket: &str, limit: u32) -> Result<()> {
        let digest = hash(bucket);
        let count = if let Some(cluster) = &self.cluster {
            redis::Script::new(INCREMENT)
                .key(format!(
                    "{}:throttle:{}",
                    cluster.prefix,
                    hex::encode(digest)
                ))
                .invoke_async::<u64>(&mut cluster.conn.clone())
                .await
                .map_err(|_| UNAVAILABLE)?
        } else {
            let mut windows = self.limits.0.lock().map_err(|_| INTERNAL)?;
            let now = Instant::now();
            if windows.len() >= 16384 && !windows.contains_key(&digest) {
                windows.retain(|_, (until, _)| *until > now);
                if windows.len() >= 16384 {
                    return Err(BUSY);
                }
            }
            let slot = windows.entry(digest).or_insert((now, 0));
            if slot.0 <= now {
                *slot = (now + Duration::from_secs(60), 0)
            }
            slot.1 = slot.1.saturating_add(1);
            u64::from(slot.1)
        };
        if count > u64::from(limit) {
            Err(BUSY)
        } else {
            Ok(())
        }
    }
}
