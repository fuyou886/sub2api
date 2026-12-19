use crate::{
    App,
    config::{Platform, Price, segment},
    db::{Key, Ticket, now},
    error::*,
    protocol::{Family, Payload, Route, credential, query},
    usage::{Sse, Usage},
};
use axum::{
    Json,
    body::{Body, to_bytes},
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;
use rusqlite::params;
use serde_json::{Value, json};
use std::{collections::BTreeMap, net::SocketAddr, sync::atomic::Ordering};
use tokio::sync::OwnedSemaphorePermit;

pub async fn handle(
    State(app): State<App>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    req: Request,
) -> Response {
    let google = req.uri().path().starts_with("/v1beta/");
    relay(app, addr, req)
        .await
        .unwrap_or_else(|e| e.render(google))
}

fn catalog(app: &App, key: &Key, uri: &Uri, headers: &HeaderMap) -> Result<Response> {
    let google = uri.path().starts_with("/v1beta/");
    let codex = uri.path().starts_with("/backend-api/codex/")
        || query(uri).any(|(k, v)| {
            (k == "format" && v == "codex") || (k == "client_version" && !v.is_empty())
        });
    let group = app.config.group(key.policy.group_id).ok_or(FORBIDDEN)?;
    let mut models = BTreeMap::new();
    for (account, slot) in app.config.accounts.iter().zip(&app.pool) {
        if slot.expires.is_some_and(|t| t <= now())
            || !account.groups.contains(&group.id)
            || (google && account.platform != Platform::Gemini)
            || (!group.allow_media && account.platform == Platform::Seedance)
        {
            continue;
        }
        for name in account.models.keys() {
            let desc = if google {
                json!({"name":format!("models/{name}"),"displayName":name,"supportedGenerationMethods":["generateContent","streamGenerateContent","countTokens"]})
            } else {
                json!({"id":name,"object":"model","created":0,"owned_by":account.platform,"display_name":name,"type":"model"})
            };
            models.entry(name.as_str()).or_insert(desc);
        }
    }
    let path = uri.path();
    let body = if let Some((_, id)) = path.split_once("/models/") {
        models.remove(id).ok_or(MISSING)?
    } else if google {
        json!({"models":models.into_values().collect::<Vec<_>>()})
    } else if codex {
        json!({"models":models.keys().map(|id|json!({"slug":id,"display_name":id,"visibility":"list","supported_in_api":true})).collect::<Vec<_>>()})
    } else {
        json!({"object":"list","data":models.into_values().collect::<Vec<_>>(),"has_more":false})
    };
    let etag = HeaderValue::from_str(&format!("\"{:x}\"", sha2::Sha256::digest(body.to_string())))
        .map_err(|_| INTERNAL)?;
    let mut response = if headers.get(header::IF_NONE_MATCH) == Some(&etag) {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        Json(body).into_response()
    };
    response.headers_mut().insert(header::ETAG, etag);
    Ok(response)
}
use sha2::Digest;
async fn relay(app: App, addr: SocketAddr, req: Request) -> Result<Response> {
    let (parts, body) = req.into_parts();
    let uri = &parts.uri;
    let path = uri.path();
    let headers = &parts.headers;
    let auth = credential(headers, uri)?;
    let key = app.db.authenticate(&auth, addr.ip().to_canonical()).await?;
    let group = app.config.group(key.policy.group_id).ok_or(FORBIDDEN)?;
    if parts.method == Method::GET {
        if path == "/v1/usage" {
            let days = query(uri)
                .find(|(k, _)| k == "days")
                .map(|(_, v)| v.parse().unwrap_or(0))
                .unwrap_or(7);
            if !(1..=90).contains(&days) {
                return Err(bad("Expected days from 1 to 90"));
            }
            return Ok(Json(app.db.summary(key, days).await?).into_response());
        }
        if path == "/v1/sub2api/billing" {
            let rate = group.rate_multiplier;
            let mut info = json!({"object":"sub2api.key_billing","schema_version":1,"billing_scope":"token","group_rate_multiplier":rate,"resolved_rate_multiplier":rate,"effective_rate_multiplier":rate,"peak_rate_enabled":false,"observed_at":chrono::Utc::now()});
            if query(uri).any(|(k, v)| k == "include" && v.split(',').any(|s| s.trim() == "group"))
            {
                info["group_name"] = json!(group.name);
                info["group_id"] = json!(group.id);
            }
            return Ok(Json(info).into_response());
        }
        if [
            "/models",
            "/v1/models",
            "/v1beta/models",
            "/backend-api/codex/models",
        ]
        .iter()
        .any(|p| {
            path.strip_prefix(p)
                .is_some_and(|s| s.is_empty() || s.starts_with('/'))
        }) {
            if key
                .policy
                .expires_at
                .is_some_and(|v| v <= chrono::Utc::now())
                || (key.policy.quota > 0. && key.used >= crate::usage::micros(key.policy.quota))
            {
                return Err(FORBIDDEN);
            }
            return catalog(&app, &key, uri, headers);
        }
    }
    let route = Route::parse(&parts.method, path)?;
    if route.media() && !group.allow_media {
        return Err(FORBIDDEN);
    }
    let bytes = to_bytes(body, app.config.max_body_bytes)
        .await
        .map_err(|_| {
            Error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Cannot read request within limit",
            )
        })?;
    let mut payload = Payload::parse(&route, headers, bytes).await?;
    let owner = key.id;
    let (model, bound) = if let Some(id) = route.task {
        let remote = id.to_owned();
        let kind = route.task_kind().ok_or(MISSING)?;
        app.db
            .run(move |db| {
                Ok(db.query_row(
                    "SELECT model,account FROM tasks WHERE key_id=? AND kind=? AND remote_id=?
            AND created>=unixepoch()-86400",
                    params![owner, kind, remote],
                    |r| Ok((r.get::<_, String>(0)?, Some(r.get::<_, String>(1)?))),
                )?)
            })
            .await?
    } else {
        (payload.model(&route)?, None)
    };
    let n = app.pool.len();
    let start = app.next.fetch_add(1, Ordering::Relaxed) as usize % n;
    let mut candidates: Vec<_> = (0..n)
        .map(|i| (i + start) % n)
        .filter(|i| {
            let a = &app.config.accounts[*i];
            a.groups.contains(&group.id)
                && (route.accepts(a.platform)
                    || (route.path == "chat/completions"
                        && matches!(a.platform, Platform::Gemini | Platform::Anthropic)))
                && a.models.contains_key(&model)
                && bound.as_ref().is_none_or(|name| name == &a.name)
        })
        .collect();
    if candidates.is_empty() {
        return Err(Error(
            StatusCode::FORBIDDEN,
            "Model unavailable for this group or endpoint",
        ));
    }
    candidates.sort_by_key(|&i| app.config.accounts[i].priority);
    let lookup = route.task.is_some();
    let price = if lookup {
        Price::default()
    } else {
        *app.config.prices.get(&model).ok_or(INTERNAL)?
    };
    let seconds = if route.family == Family::Video && !lookup {
        payload.duration()?
    } else {
        0
    };
    let mut ticket = app
        .db
        .reserve(
            key,
            model.clone(),
            price,
            seconds,
            group.rate_multiplier,
            lookup,
        )
        .await?;
    let mut error = Error(StatusCode::SERVICE_UNAVAILABLE, "No account available");
    for i in candidates {
        let runtime = &app.pool[i];
        if runtime.expires.is_some_and(|t| t <= now())
            || runtime.retry_at.load(Ordering::Relaxed) > now()
        {
            continue;
        }
        let Ok(permit) = runtime.slots.clone().try_acquire_owned() else {
            continue;
        };
        let a = &app.config.accounts[i];
        let target = &a.models[&model];
        ticket.account(&a.name);
        let bridge = if !route.accepts(a.platform) {
            Some(crate::chat::Chat::new(
                &payload, a.platform, &model, target,
            )?)
        } else {
            None
        };
        let upstream_path = bridge
            .as_ref()
            .map_or_else(|| route.target(target), |b| b.path.clone());
        let mut builder = app.client.request(
            parts.method.clone(),
            format!("{}/{}", a.base_url, upstream_path),
        );
        if a.platform == Platform::Anthropic {
            builder = builder.header(
                "anthropic-version",
                headers
                    .get("anthropic-version")
                    .cloned()
                    .unwrap_or_else(|| HeaderValue::from_static("2023-06-01")),
            );
            if let Some(v) = headers.get("anthropic-beta") {
                builder = builder.header("anthropic-beta", v);
            }
        }
        let credential = match runtime.credentials.get(a, &app.client).await {
            Ok(v) => v,
            Err(e) => {
                runtime.retry_at.store(now() + 10, Ordering::Relaxed);
                error = e;
                continue;
            }
        };
        builder = match a.platform {
            Platform::Anthropic if !a.bearer => builder.header("x-api-key", credential.clone()),
            Platform::Gemini if !a.bearer => builder.header("x-goog-api-key", credential.clone()),
            _ => builder.bearer_auth(credential.to_str().map_err(|_| INTERNAL)?),
        };
        if route
            .action
            .is_some_and(|(_, action)| action == "streamGenerateContent")
        {
            builder = builder.query(&[("alt", "sse")]);
        }
        if let Some(v) = headers.get(header::ACCEPT) {
            builder = builder.header(header::ACCEPT, v);
        }
        let request = if let Some(chat) = &bridge {
            if chat.google && chat.stream {
                builder = builder.query(&[("alt", "sse")]);
            }
            builder.json(&chat.body)
        } else {
            payload.attach(&route, builder, target)?
        };
        let upstream = match request.send().await {
            Ok(r) => r,
            Err(e) => {
                error = if e.is_timeout() {
                    Error(StatusCode::GATEWAY_TIMEOUT, "Upstream timeout")
                } else {
                    UPSTREAM
                };
                runtime.retry_at.store(now() + 5, Ordering::Relaxed);
                // A timeout after sending a POST can mean that the operation already ran.
                if e.is_connect() {
                    continue;
                }
                break;
            }
        };
        let status = upstream.status();
        if status == StatusCode::TOO_MANY_REQUESTS {
            let delay = upstream
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok()?.parse::<i64>().ok())
                .unwrap_or(30)
                .clamp(1, 300);
            runtime.retry_at.store(now() + delay, Ordering::Relaxed);
            error = Error(status, "Upstream rate limit");
            continue;
        }
        if status == StatusCode::UNAUTHORIZED && a.refresh.is_some() {
            runtime.credentials.invalidate(&credential).await;
        }
        if status.is_server_error() {
            runtime.retry_at.store(now() + 5, Ordering::Relaxed);
        }
        if !status.is_success() {
            let code = if status.is_redirection()
                || status == StatusCode::UNAUTHORIZED
                || status == StatusCode::FORBIDDEN
            {
                StatusCode::BAD_GATEWAY
            } else {
                status
            };
            error = Error(code, "Upstream rejected request");
            break;
        }
        let ty = upstream
            .headers()
            .get(header::CONTENT_TYPE)
            .cloned()
            .unwrap_or_else(|| HeaderValue::from_static("application/json"));
        let mime = ty
            .to_str()
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let sse = mime == "text/event-stream";
        let binary = mime.starts_with("audio/")
            || mime.starts_with("video/")
            || mime == "application/octet-stream"
            || matches!(mime, "image/png" | "image/jpeg" | "image/webp");
        let mut response = Response::builder().status(status);
        for name in [
            "request-id",
            "x-request-id",
            "retry-after",
            "content-range",
            "accept-ranges",
        ] {
            if let Some(v) = upstream.headers().get(name) {
                response = response.header(name, v);
            }
        }
        if let Some(chat) = bridge {
            if binary || chat.stream != sse {
                return Err(UPSTREAM);
            }
            if sse {
                return response
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .header("x-accel-buffering", "no")
                    .body(chat.stream_body(upstream, permit, ticket))
                    .map_err(|_| INTERNAL);
            }
            let bytes = collect(upstream).await?;
            let value: Value = serde_json::from_slice(&bytes).map_err(|_| UPSTREAM)?;
            let mut usage = Usage::default();
            usage.observe(&value);
            let json = chat.complete(&value, usage)?;
            ticket.observed(usage);
            ticket.finish(status.as_u16()).await?;
            return response
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json))
                .map_err(|_| INTERNAL);
        }
        if (sse || binary) && route.task_kind().is_some() {
            if !binary || !route.path.ends_with("/content") {
                return Err(UPSTREAM);
            }
            app.db
                .complete_task(
                    owner,
                    "grok",
                    route.task.ok_or(MISSING)?.to_owned(),
                    true,
                    Usage::default(),
                )
                .await?;
        }
        if sse || binary {
            ticket.observed(Usage::default());
            let stream = stream_body(upstream, permit, ticket, sse);
            return response
                .header(header::CONTENT_TYPE, ty)
                .header("x-accel-buffering", "no")
                .body(stream)
                .map_err(|_| INTERNAL);
        }
        let bytes = collect(upstream).await?;
        let mut usage = Usage::default();
        let value: Value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).map_err(|_| UPSTREAM)?
        };
        if let Some(kind) = route.task_kind() {
            if let Some(id) = route.task {
                let state = value["status"].as_str().unwrap_or("");
                let succeeded = match kind {
                    "seedance" => state == "succeeded",
                    _ => {
                        state == "done"
                            && value
                                .pointer("/video/url")
                                .and_then(Value::as_str)
                                .is_some_and(|v| !v.trim().is_empty())
                    }
                };
                if succeeded
                    || parts.method == Method::DELETE
                    || matches!(state, "failed" | "canceled" | "cancelled" | "expired")
                {
                    let mut measured = Usage::default();
                    if succeeded && kind == "seedance" {
                        measured.observe(&value);
                    }
                    app.db
                        .complete_task(owner, kind, id.to_owned(), succeeded, measured)
                        .await?;
                }
            } else {
                let id = [
                    "/request_id",
                    "/id",
                    "/data/request_id",
                    "/data/id",
                    "/task_id",
                ]
                .into_iter()
                .find_map(|p| value.pointer(p)?.as_str())
                .filter(|s| segment(s))
                .ok_or(UPSTREAM)?;
                ticket.defer(owner, kind, id.to_owned(), model).await?;
                return response
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(bytes))
                    .map_err(|_| INTERNAL);
            }
        } else {
            usage.observe(&value);
        }
        ticket.observed(usage);
        ticket.finish(status.as_u16()).await?;
        return response
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(bytes))
            .map_err(|_| INTERNAL);
    }
    ticket.finish(error.0.as_u16()).await?;
    Err(error)
}

async fn collect(mut response: reqwest::Response) -> Result<Bytes> {
    let mut data = BytesMut::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| UPSTREAM)? {
        if data.len() + chunk.len() > 64 * 1024 * 1024 {
            return Err(UPSTREAM);
        }
        data.extend_from_slice(&chunk);
    }
    Ok(data.freeze())
}
fn stream_body(
    upstream: reqwest::Response,
    permit: OwnedSemaphorePermit,
    mut ticket: Ticket,
    sse: bool,
) -> Body {
    let status = upstream.status().as_u16();
    let chunks = async_stream::stream! {
        let _slot=permit;
        let mut parser=Sse::default();
        let mut stream=upstream.bytes_stream();
        while let Some(item)=stream.next().await{
            match item{
                Ok(bytes)=>{
                    if sse{parser.feed(&bytes);ticket.observed(parser.usage);}
                    yield Ok::<_,std::io::Error>(bytes)
                }
                Err(_)=>{
                    let _=ticket.finish(502).await;
                    yield Err(std::io::Error::other("upstream stream interrupted"));
                    return
                }
            }
        }
        if sse{parser.feed(b"\n");ticket.observed(parser.usage);}
        if ticket.finish(status).await.is_err(){yield Err(std::io::Error::other("settlement failed"));}
    };
    Body::from_stream(chunks)
}
