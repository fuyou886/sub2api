mod chat;
mod cluster;
mod config;
mod db;
mod error;
mod export;
mod gateway;
mod limits;
mod oauth;
mod panel;
mod protocol;
mod realtime;
mod stripe;
mod usage;

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    http::{HeaderValue, StatusCode, header},
    middleware,
    routing::{get, post},
};
pub use config::Config;
use db::{Db, hash};
use serde_json::json;
use std::{
    sync::{
        Arc,
        atomic::{AtomicI64, AtomicU64},
    },
    time::Duration,
};
use tokio::sync::Semaphore;

pub(crate) type App = Arc<Service>;
struct Service {
    config: Config,
    db: Db,
    cluster: Option<cluster::Cluster>,
    stripe: Option<stripe::Stripe>,
    admin: [u8; 32],
    client: reqwest::Client,
    pool: Vec<Runtime>,
    next: AtomicU64,
    limits: limits::Limits,
    hashing: Arc<Semaphore>,
}
struct Runtime {
    credentials: oauth::Credentials,
    slots: Arc<Semaphore>,
    retry_at: AtomicI64,
    expires: Option<i64>,
}

pub async fn application(
    config: Config,
    secret: impl Fn(&str) -> Option<String>,
) -> Result<Router> {
    let admin = secret("SUB2API_ADMIN_TOKEN").context("missing SUB2API_ADMIN_TOKEN")?;
    ensure!(
        admin.len() >= 32 && admin.len() <= 512 && admin.bytes().all(|b| b.is_ascii_graphic()),
        "use a random 32–512 character admin token"
    );
    let mut pool = Vec::new();
    let backup = if config.accounts.iter().any(|a| a.export_name.is_some()) {
        let path =
            secret("SUB2API_ACCOUNT_EXPORT").context("missing SUB2API_ACCOUNT_EXPORT path")?;
        Some(export::Export::load(&path)?)
    } else {
        None
    };
    for a in &config.accounts {
        let (key, expires) = if let Some(name) = &a.export_name {
            backup
                .as_ref()
                .context("missing export")?
                .resolve(a, name)?
        } else {
            (
                secret(&a.secret_env).with_context(|| format!("missing {}", a.secret_env))?,
                None,
            )
        };
        ensure!(
            !key.is_empty() && key != admin && key.bytes().all(|b| b.is_ascii_graphic()),
            "bad account credential"
        );
        let credentials = oauth::Credentials::new(a, key, &secret)?;
        pool.push(Runtime {
            credentials,
            expires,
            slots: Arc::new(Semaphore::new(a.concurrency)),
            retry_at: AtomicI64::new(0),
        });
    }
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(config.timeout_seconds))
        .connect_timeout(Duration::from_secs(10))
        .pool_idle_timeout(Duration::from_secs(60))
        .build()?;
    let stripe = config
        .stripe
        .as_ref()
        .map(|cfg| stripe::Stripe::new(cfg, &secret))
        .transpose()?;
    let db = Db::open(&config, &secret).await?;
    let cluster = cluster::Cluster::connect(&config, &secret).await?;
    let state = Arc::new(Service {
        cluster,
        stripe,
        config,
        db,
        admin: hash(&admin),
        client,
        pool,
        next: AtomicU64::new(0),
        limits: limits::Limits::default(),
        hashing: Arc::new(Semaphore::new(3)),
    });
    const CSP: &str =
        "default-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";
    Ok(Router::new()
        .route(
            "/",
            get(|| async {
                (
                    [(header::CONTENT_SECURITY_POLICY, CSP)],
                    axum::response::Html(include_str!("../web/index.html")),
                )
            }),
        )
        .route(
            "/logo.svg",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "image/svg+xml")],
                    include_str!("../../assets/logo.svg"),
                )
            }),
        )
        .route(
            "/console.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../web/console.js"),
                )
            }),
        )
        .route(
            "/console.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../web/console.css"),
                )
            }),
        )
        .route("/ready", get(ready))
        .route("/health", get(|| async { Json(json!({"status":"ok"})) }))
        .route(
            "/setup/status",
            get(|| async {
                Json(json!({"code":0,"data":{"needs_setup":false,"step":"completed"}}))
            }),
        )
        .route(
            "/api/event_logging/batch",
            post(|| async { StatusCode::OK }),
        )
        .nest("/api/v1", panel::routes(state.clone()))
        .route(
            "/v1/responses",
            get(realtime::upgrade).post(gateway::handle),
        )
        .route("/responses", get(realtime::upgrade).post(gateway::handle))
        .route(
            "/backend-api/codex/responses",
            get(realtime::upgrade).post(gateway::handle),
        )
        .fallback(gateway::handle)
        .layer(middleware::map_response(
            |mut response: axum::response::Response| async move {
                response
                    .headers_mut()
                    .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                response.headers_mut().insert(
                    header::X_CONTENT_TYPE_OPTIONS,
                    HeaderValue::from_static("nosniff"),
                );
                response
            },
        ))
        .with_state(state))
}

async fn ready(
    axum::extract::State(app): axum::extract::State<App>,
) -> error::Result<Json<serde_json::Value>> {
    let check = async {
        sqlx::query("SELECT 1")
            .execute(&app.db.pool)
            .await
            .map_err(|_| cluster::UNAVAILABLE)?;
        if let Some(c) = &app.cluster {
            c.ping().await?
        }
        Ok(Json(json!({"status":"ok"})))
    };
    tokio::time::timeout(Duration::from_secs(3), check)
        .await
        .map_err(|_| cluster::UNAVAILABLE)?
}
