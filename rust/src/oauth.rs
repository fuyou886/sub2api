//! Refresh only pre-authorized grants. Never redirect or expose token responses.
use crate::{
    config::Account,
    db::now,
    error::{Result, UPSTREAM},
};
use anyhow::{Context, ensure};
use axum::http::HeaderValue;
use serde::Deserialize;
use std::{path::Path, time::Duration};
use tokio::sync::Mutex;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Refresh {
    pub token_url: String,
    pub client_id: String,
    pub client_secret_env: Option<String>,
    pub scope: Option<String>,
    pub rotation_file: Option<String>,
}
#[derive(Deserialize)]
struct Grant {
    access_token: String,
    expires_in: u64,
    refresh_token: Option<String>,
    token_type: Option<String>,
}
struct Cache {
    refresh_token: String,
    access: Option<(HeaderValue, i64)>,
    retry_at: i64,
}
pub struct Credentials {
    initial: HeaderValue,
    client_secret: Option<String>,
    cache: Mutex<Cache>,
}
impl Credentials {
    pub fn new(
        account: &Account,
        key: String,
        secret: &impl Fn(&str) -> Option<String>,
    ) -> anyhow::Result<Self> {
        let mut initial = HeaderValue::from_str(&key)?;
        initial.set_sensitive(true);
        let mut refresh_token = key;
        let mut client_secret = None;
        if let Some(refresh) = &account.refresh {
            if let Some(name) = &refresh.client_secret_env {
                ensure!(
                    crate::config::provider_variable(name),
                    "invalid client_secret_env"
                );
                client_secret = Some(secret(name).context("missing OAuth client secret")?);
            }
            if let Some(path) = &refresh.rotation_file
                && Path::new(path).try_exists()?
            {
                let stored = std::fs::read_to_string(path)?;
                refresh_token = stored.trim().to_owned();
                ensure!(
                    !refresh_token.is_empty()
                        && refresh_token.bytes().all(|b| b.is_ascii_graphic()),
                    "bad rotation file"
                );
            }
        }
        Ok(Self {
            initial,
            client_secret,
            cache: Mutex::new(Cache {
                refresh_token,
                access: None,
                retry_at: 0,
            }),
        })
    }
    pub async fn get(&self, account: &Account, client: &reqwest::Client) -> Result<HeaderValue> {
        let Some(cfg) = &account.refresh else {
            return Ok(self.initial.clone());
        };
        let mut cache = self.cache.lock().await;
        if let Some((value, expires)) = &cache.access
            && *expires > now()
        {
            return Ok(value.clone());
        }
        if cache.retry_at > now() {
            return Err(UPSTREAM);
        }
        cache.retry_at = now() + 10;
        let mut form = vec![
            ("grant_type", "refresh_token"),
            ("client_id", cfg.client_id.as_str()),
            ("refresh_token", cache.refresh_token.as_str()),
        ];
        if let Some(s) = &self.client_secret {
            form.push(("client_secret", s));
        }
        if let Some(scope) = &cfg.scope {
            form.push(("scope", scope));
        }
        let mut response = client
            .post(&cfg.token_url)
            .form(&form)
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|_| UPSTREAM)?;
        if !response.status().is_success() {
            return Err(UPSTREAM);
        }
        let mut data = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| UPSTREAM)? {
            if data.len() + chunk.len() > 65536 {
                return Err(UPSTREAM);
            }
            data.extend_from_slice(&chunk);
        }
        let grant: Grant = serde_json::from_slice(&data).map_err(|_| UPSTREAM)?;
        if grant
            .token_type
            .is_some_and(|t| !t.eq_ignore_ascii_case("bearer"))
            || grant.access_token.is_empty()
            || !grant.access_token.bytes().all(|b| b.is_ascii_graphic())
            || grant.expires_in == 0
        {
            return Err(UPSTREAM);
        }
        let mut access = HeaderValue::from_str(&grant.access_token).map_err(|_| UPSTREAM)?;
        access.set_sensitive(true);
        if let Some(next) = grant
            .refresh_token
            .filter(|s| !s.is_empty() && s != &cache.refresh_token)
        {
            if !next.bytes().all(|b| b.is_ascii_graphic()) {
                return Err(UPSTREAM);
            }
            cache.refresh_token = next;
            if let Some(path) = &cfg.rotation_file {
                let file = path.clone();
                let value = cache.refresh_token.clone();
                if !matches!(
                    tokio::task::spawn_blocking(move || persist(&file, &value)).await,
                    Ok(Ok(()))
                ) {
                    eprintln!("could not persist rotated credential for {}", account.name);
                    return Err(UPSTREAM);
                }
            }
        }
        let ttl = grant.expires_in.min(86400) as i64;
        cache.access = Some((access.clone(), now() + ttl - 60.min(ttl / 5)));
        cache.retry_at = 0;
        Ok(access)
    }
    pub async fn invalidate(&self, value: &HeaderValue) {
        let mut cache = self.cache.lock().await;
        if cache.access.as_ref().is_some_and(|(old, _)| old == value) {
            cache.access = None;
        }
    }
}
fn persist(file: &str, value: &str) -> std::io::Result<()> {
    use std::{fs, io::Write};
    let tmp = format!("{file}.{}.tmp", uuid::Uuid::new_v4());
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut out = options.open(&tmp)?;
    let result = out
        .write_all(value.as_bytes())
        .and_then(|_| out.sync_all())
        .and_then(|_| fs::rename(&tmp, file));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}
