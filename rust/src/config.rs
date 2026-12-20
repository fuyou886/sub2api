use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    net::SocketAddr,
};
use url::Url;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub listen: SocketAddr,
    pub database: String,
    pub stripe: Option<crate::stripe::Settings>,
    pub redis_namespace: Option<String>,
    #[serde(default = "pool_size")]
    pub database_pool_size: u32,
    #[serde(default = "body_limit")]
    pub max_body_bytes: usize,
    #[serde(default = "timeout")]
    pub timeout_seconds: u64,
    pub groups: Vec<Group>,
    pub accounts: Vec<Account>,
    #[serde(default)]
    pub prices: BTreeMap<String, Price>,
}
fn body_limit() -> usize {
    16 * 1024 * 1024
}
fn timeout() -> u64 {
    300
}
fn one() -> f64 {
    1.0
}
fn pool_size() -> u32 {
    12
}
fn slots() -> usize {
    8
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Group {
    pub id: i64,
    pub name: String,
    #[serde(default = "one")]
    pub rate_multiplier: f64,
    #[serde(default)]
    pub allow_media: bool,
}

#[derive(Deserialize, Serialize, PartialEq, Eq, Copy, Clone, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Openai,
    Anthropic,
    Gemini,
    Grok,
    Seedance,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Account {
    pub name: String,
    pub platform: Platform,
    pub base_url: String,
    #[serde(default)]
    pub secret_env: String,
    pub export_name: Option<String>,
    #[serde(default)]
    pub bearer: bool,
    pub refresh: Option<crate::oauth::Refresh>,
    pub groups: Vec<i64>,
    pub models: BTreeMap<String, String>,
    #[serde(default = "slots")]
    pub concurrency: usize,
    #[serde(default)]
    pub priority: u16,
}

#[derive(Deserialize, Serialize, Default, Copy, Clone)]
#[serde(default, deny_unknown_fields)]
pub struct Price {
    pub input_cost_per_token: f64,
    pub output_cost_per_token: f64,
    pub cache_read_input_token_cost: Option<f64>,
    pub cache_creation_input_token_cost: Option<f64>,
    pub per_request: f64,
    pub per_second: f64,
}

pub fn segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.bytes().all(|b| b == b'.')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
}

impl Config {
    pub fn parse(text: &str) -> Result<Self> {
        let mut cfg: Config = toml::from_str(text)
            .map_err(|e| anyhow::anyhow!("invalid config at {:?}: {}", e.span(), e.message()))?;
        ensure!(
            !cfg.database.is_empty() && !cfg.groups.is_empty() && !cfg.accounts.is_empty(),
            "database, groups and accounts required"
        );
        ensure!(
            (1..=86400).contains(&cfg.timeout_seconds)
                && (1..=536870912).contains(&cfg.max_body_bytes),
            "invalid timeout or body limit"
        );
        ensure!(
            (1..=128).contains(&cfg.database_pool_size),
            "database_pool_size must be between 1 and 128"
        );
        ensure!(
            !cfg.database.contains("://"),
            "use database = 'postgres' with SUB2API_DATABASE_URL, or a local SQLite path"
        );
        if let Some(namespace) = &cfg.redis_namespace {
            ensure!(segment(namespace), "invalid Redis namespace");
        }
        let mut ids = HashSet::new();
        for g in &cfg.groups {
            ensure!(
                g.id > 0
                    && ids.insert(g.id)
                    && !g.name.is_empty()
                    && (0.0..=10000.0).contains(&g.rate_multiplier),
                "invalid or duplicate group"
            );
        }
        let explicit: HashSet<_> = cfg.prices.keys().cloned().collect();
        let mut defaults = BTreeMap::new();
        let mut names = HashSet::new();
        let mut files = HashSet::new();
        // Use the same checked-in fallback table as the Go service. Provider-specific
        // tiered prices are deliberately not inferred from a different model.
        let table: BTreeMap<String, serde_json::Value> = serde_json::from_str(include_str!(
            "../../backend/resources/model-pricing/model_prices_and_context_window.json"
        ))?;
        for a in &mut cfg.accounts {
            ensure!(
                segment(&a.name)
                    && names.insert(&a.name)
                    && !a.models.is_empty()
                    && !a.groups.is_empty()
                    && a.groups.iter().all(|i| ids.contains(i)),
                "invalid account or unknown group"
            );
            ensure!(
                (1..=100000).contains(&a.concurrency)
                    && match &a.export_name {
                        Some(name) =>
                            !name.trim().is_empty()
                                && a.secret_env.is_empty()
                                && a.refresh.is_none(),
                        None => !a.secret_env.is_empty(),
                    }
                    && provider_variable(&a.secret_env),
                "invalid account concurrency or credential"
            );
            let url = endpoint(&a.base_url)?;
            if let Some(cfg) = &a.refresh {
                endpoint(&cfg.token_url)?;
                ensure!(!cfg.client_id.is_empty(), "missing client_id");
                if let Some(file) = &cfg.rotation_file {
                    ensure!(
                        file.starts_with("data/")
                            && file.ends_with(".token")
                            && segment(&file[5..])
                            && files.insert(file.clone()),
                        "rotation_file must be unique and match data/<name>.token"
                    );
                }
                a.bearer = true;
            }
            a.base_url = url.as_str().trim_end_matches('/').to_owned();
            for (alias, upstream) in &a.models {
                ensure!(
                    segment(alias)
                        && !upstream.is_empty()
                        && upstream.len() <= 256
                        && !upstream.chars().any(char::is_control)
                        && (a.platform != Platform::Gemini || segment(upstream)),
                    "invalid model or alias"
                );
                if !explicit.contains(alias) {
                    let previous = defaults.entry(alias).or_insert(upstream);
                    ensure!(
                        *previous == upstream,
                        "set an explicit price for multi-target alias {alias}"
                    );
                }
                if let Some(row) = table.get(upstream)
                    && (row["input_cost_per_token"].is_number()
                        || row["output_cost_per_token"].is_number())
                {
                    cfg.prices.entry(alias.clone()).or_insert_with(|| Price {
                        input_cost_per_token: row["input_cost_per_token"]
                            .as_f64()
                            .unwrap_or_default(),
                        output_cost_per_token: row["output_cost_per_token"]
                            .as_f64()
                            .unwrap_or_default(),
                        cache_read_input_token_cost: row["cache_read_input_token_cost"].as_f64(),
                        cache_creation_input_token_cost: row["cache_creation_input_token_cost"]
                            .as_f64(),
                        ..Price::default()
                    });
                }
                ensure!(
                    cfg.prices.contains_key(alias),
                    "no price for {alias}, set [prices.{alias}] explicitly, including free models"
                );
            }
        }
        for price in cfg.prices.values() {
            ensure!(
                [
                    price.input_cost_per_token,
                    price.output_cost_per_token,
                    price.cache_read_input_token_cost.unwrap_or(0.0),
                    price.cache_creation_input_token_cost.unwrap_or(0.0),
                    price.per_request,
                    price.per_second
                ]
                .into_iter()
                .all(|n| (0.0..=1e6).contains(&n)),
                "invalid price"
            );
        }
        Ok(cfg)
    }
    pub fn group(&self, id: i64) -> Option<&Group> {
        self.groups.iter().find(|g| g.id == id)
    }
}

fn endpoint(s: &str) -> Result<Url> {
    let url = Url::parse(s).context("invalid base URL")?;
    ensure!(
        url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && (url.scheme() == "https"
                || (url.scheme() == "http"
                    && matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost")))),
        "use HTTPS or loopback HTTP without URL credentials, query or fragment"
    );
    Ok(url)
}

pub fn provider_variable(name: &str) -> bool {
    !name.starts_with("SUB2API_STRIPE_")
        && !matches!(
            name,
            "SUB2API_ADMIN_TOKEN" | "SUB2API_DATABASE_URL" | "SUB2API_REDIS_URL"
        )
}
