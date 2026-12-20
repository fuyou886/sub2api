use axum::{
    Json, Router,
    body::{Body, Bytes},
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use reqwest::{Client, RequestBuilder};
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use sub2api::{Config, application};
use tokio::net::TcpListener;

#[path = "service/console.rs"]
mod console;
#[path = "service/operations.rs"]
mod operations;
#[path = "service/payment.rs"]
mod payment;

const ADMIN: &str = "admin-local-integration-test-value-123456";
const SSE: &str =
    "data: {\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2}}\n\ndata: [DONE]\n\n";

struct Fixture {
    _dir: tempfile::TempDir,
    base: String,
    config: String,
    client: Client,
    calls: Arc<AtomicUsize>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort()
        }
    }
}
fn serve(listener: TcpListener, app: Router) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    })
}
async fn upstream(uri: Uri, h: HeaderMap, body: Bytes) -> Response {
    let path = uri.path();
    if path.starts_with("/busy/") {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [("retry-after", "20")],
            "private error body",
        )
            .into_response();
    }
    if path.ends_with("/images/edits") {
        let body = String::from_utf8_lossy(&body);
        return Json(
            json!({"mapped":body.contains("internal-image"),"filename":body.contains("test.png")}),
        )
        .into_response();
    }
    if path.ends_with("/videos/generations") || path.ends_with("/contents/generations/tasks") {
        return Json(json!({"id":"job-1","status":"pending"})).into_response();
    }
    if path.ends_with("/job-1/content") {
        return ([("content-type", "video/mp4")], "binary").into_response();
    }
    if path.ends_with("/videos/job-1") {
        return Json(json!({"status":"done","video":{"url":"https://example.invalid/result"}}))
            .into_response();
    }
    if path.ends_with("/job-1") {
        return Json(json!({"id":"job-1","status":"succeeded"})).into_response();
    }
    let data: Value = serde_json::from_slice(&body).unwrap();
    if data["system"] == "Answer briefly" {
        assert_eq!(path, "/v1/messages");
        assert_eq!(data["messages"][0], json!({"role":"user","content":"test"}));
        assert_eq!(data["max_tokens"], 12);
        assert_eq!(data["model"], "internal-claude");
        if data["stream"] == true {
            let events = [
                json!({"type":"message_start","message":{"usage":{"input_tokens":7}}}),
                json!({"type":"content_block_delta","delta":{"type":"text_delta","text":"hello"}}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3}}),
                json!({"type":"message_stop"}),
            ];
            return event_response(&events);
        }
        return Json(json!({"content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn","usage":{"input_tokens":7,"output_tokens":3}})).into_response();
    }
    if data["systemInstruction"]["parts"][0]["text"] == "Answer briefly" {
        assert_eq!(data["contents"][0]["parts"][0]["text"], "test");
        assert_eq!(data["generationConfig"]["maxOutputTokens"], 12);
        let event = json!({"candidates":[{"content":{"parts":[{"thought":true,"text":"hidden"},{"text":"hello"}]},"finishReason":"STOP"}],
            "usageMetadata":{"promptTokenCount":7,"candidatesTokenCount":3}});
        if path.ends_with(":streamGenerateContent") {
            assert_eq!(uri.query(), Some("alt=sse"));
            return event_response(&[event]);
        }
        assert_eq!(path, "/v1beta/models/gemini-flash:generateContent");
        return Json(event).into_response();
    }
    if data["stream"] == true {
        let slow = data["slow"] == true;
        let parts = async_stream::stream! {
            yield Ok::<_,std::io::Error>(&SSE[..8]);
            if slow {tokio::time::sleep(Duration::from_secs(4)).await;}
            yield Ok::<_,std::io::Error>(&SSE[8..]);
        };
        return (
            [("content-type", "text/event-stream; charset=utf-8")],
            Body::from_stream(parts),
        )
            .into_response();
    }
    if data["redirect"] == true {
        return (
            StatusCode::TEMPORARY_REDIRECT,
            [("location", "/trap")],
            "hidden",
        )
            .into_response();
    }
    Json(
        json!({"auth":h.get("authorization").and_then(|v|v.to_str().ok()),
        "x_api_key":h.get("x-api-key").and_then(|v|v.to_str().ok()),
        "google_key":h.get("x-goog-api-key").and_then(|v|v.to_str().ok()),
        "cookie":h.contains_key("cookie"),"uri":uri.to_string(),"received":data,
        "usage":{"prompt_tokens":10,"completion_tokens":2}}),
    )
    .into_response()
}
impl Fixture {
    async fn start() -> Self {
        Self::configured(false).await
    }
    async fn configured(cluster: bool) -> Self {
        Self::with_options(cluster, cluster).await
    }
    async fn with_options(cluster: bool, stripe: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let handler = move |u, h, b| {
            counter.fetch_add(1, Ordering::SeqCst);
            upstream(u, h, b)
        };
        let provider = Router::new()
            .merge(payment::routes())
            .route(
                "/v1/responses",
                axum::routing::get(socket_provider).post(handler.clone()),
            )
            .fallback(handler);
        let remote = serve(listener, provider);
        let text = format!(
            r#"
listen="127.0.0.1:0"
database="{}"
max_body_bytes=2048
[[groups]]
id=1
name="pool"
rate_multiplier=2.0
allow_media=true
[[groups]]
id=2
name="limited"
[[accounts]]
name="throttled"
platform="openai"
secret_env="OPENAI"
base_url="http://{address}/busy/v1"
groups=[1]
models={{chat="internal"}}
[[accounts]]
name="primary"
platform="openai"
secret_env="OPENAI"
base_url="http://{address}/v1"
groups=[1,2]
priority=1
models={{chat="internal",image="internal-image"}}
[[accounts]]
name="claude"
platform="anthropic"
secret_env="CLAUDE"
base_url="http://{address}/v1"
groups=[1]
models={{sonnet="internal-claude"}}
[[accounts]]
name="gemini"
platform="gemini"
secret_env="GEMINI"
base_url="http://{address}/v1beta"
groups=[1]
models={{flash="gemini-flash"}}
[[accounts]]
name="grok"
platform="grok"
secret_env="XAI"
base_url="http://{address}/v1"
groups=[1]
models={{video="grok-video"}}
[[accounts]]
name="ark"
platform="seedance"
secret_env="ARK"
base_url="http://{address}/api/v3"
groups=[1]
models={{seed="ep-1"}}
[prices.chat]
input_cost_per_token=0.001
output_cost_per_token=0.005
[prices.video]
per_second=0.1
[prices.seed]
per_request=1.0
[prices.sonnet]
[prices.flash]
[prices.image]
"#,
            dir.path().join("test.db").display()
        );
        let text = if cluster {
            format!(
                "redis_namespace='test-{}'\n{}",
                uuid::Uuid::new_v4(),
                text.replace(dir.path().join("test.db").to_str().unwrap(), "postgres")
                    .replace("priority=1", "priority=1\nconcurrency=1")
            )
        } else {
            text
        };
        let text = if stripe {
            format!(
                "{text}\n[stripe]\nlive=false\nmin_cents=50\nmax_cents=10000\nmock_server='{address}'\n"
            )
        } else {
            text
        };
        let gateway = test_router(&text).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let gateway = serve(listener, gateway);
        Self {
            _dir: dir,
            config: text,
            base,
            client: Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap(),
            calls,
            tasks: vec![remote, gateway],
        }
    }
    fn get(&self, path: &str, key: &str) -> RequestBuilder {
        self.client
            .get(format!("{}{path}", self.base))
            .bearer_auth(key)
    }
    fn post(&self, path: &str, key: &str, body: Value) -> RequestBuilder {
        self.client
            .post(format!("{}{path}", self.base))
            .bearer_auth(key)
            .json(&body)
    }
    async fn key(&self, mut opts: Value) -> String {
        opts["name"] = json!("sample");
        if opts.get("group_id").is_none() {
            opts["group_id"] = json!(1)
        }
        ok(self.post("/api/v1/keys", ADMIN, opts)).await["data"]["key"]
            .as_str()
            .unwrap()
            .to_owned()
    }
    fn chat(&self, key: &str) -> RequestBuilder {
        self.post(
            "/v1/chat/completions",
            key,
            json!({"model":"chat","messages":[]}),
        )
    }
    fn count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}
async fn check(req: RequestBuilder, code: u16) -> Value {
    let response = req.send().await.unwrap();
    let status = response.status();
    let value = response.text().await.unwrap();
    assert_eq!(status.as_u16(), code, "{value}");
    serde_json::from_str(&value).unwrap()
}
async fn ok(req: RequestBuilder) -> Value {
    check(req, 200).await
}
#[tokio::test]
async fn auth_catalog_and_billing() {
    let f = Fixture::start().await;
    let k = f.key(json!({})).await;
    check(f.chat("unknown"), 401).await;
    check(f.chat(&k).header("x-api-key", "other"), 401).await;
    check(f.get("/models?key=deprecated", &k), 400).await;
    let data = ok(f.get("/v1/models", &k)).await;
    assert_eq!(data["data"].as_array().unwrap().len(), 6);
    let r = f.get("/models/chat", &k).send().await.unwrap();
    let etag = r.headers()["etag"].clone();
    assert_eq!(
        f.get("/v1/models/chat", &k)
            .header("if-none-match", etag)
            .send()
            .await
            .unwrap()
            .status(),
        304
    );
    check(f.get("/models/private", &k), 404).await;
    let billing = ok(f.get("/v1/sub2api/billing?include=group", &k)).await;
    assert_eq!(billing["group_name"], "pool");
    assert_eq!(billing["effective_rate_multiplier"], 2.);
    let list = ok(f.get("/api/v1/keys", ADMIN)).await;
    assert!(!list.to_string().contains(&k));
    assert!(
        !ok(f.get("/api/v1/admin/accounts", ADMIN))
            .await
            .to_string()
            .contains("provider-")
    );
    assert_eq!(f.count(), 0);
}
#[tokio::test]
async fn reject_ambiguous_or_unauthorized_requests() {
    let f = Fixture::start().await;
    let k = f.key(json!({"group_id":2})).await;
    check(
        f.chat(&k).body(r#"{"model":"chat","model":"private"}"#),
        400,
    )
    .await;
    check(f.chat(&k).body("a".repeat(3000)), 413).await;
    check(
        f.post("/v1/images/generations", &k, json!({"model":"image"})),
        403,
    )
    .await;
    check(f.post("/v1/messages", &k, json!({"model":"sonnet"})), 403).await;
    check(
        f.post("/responses/unsafe", &k, json!({"model":"chat"})),
        404,
    )
    .await;
    let blocked = f.key(json!({"ip_blacklist":["127.0.0.0/8"]})).await;
    check(
        f.chat(&blocked).header("x-forwarded-for", "203.0.113.1"),
        403,
    )
    .await;
    let expired = f.key(json!({"expires_at":"2020-01-01T00:00:00Z"})).await;
    check(f.chat(&expired), 403).await;
    assert_eq!(ok(f.get("/v1/usage", &expired)).await["status"], "expired");
    assert_eq!(f.count(), 0);
}
#[tokio::test]
async fn retry_is_billed_once_and_cooldown_is_observable() {
    let f = Fixture::start().await;
    let k = f
        .key(json!({"quota":0.08,"ip_whitelist":["127.0.0.1"]}))
        .await;
    let data = ok(f.chat(&k).header("cookie", "untrusted")).await;
    assert_eq!(data["auth"], "Bearer provider-OPENAI");
    assert_eq!(data["cookie"], false);
    assert_eq!(data["received"]["model"], "internal");
    assert_eq!(f.count(), 2);
    assert_eq!(
        ok(f.get("/api/v1/admin/accounts", ADMIN)).await["data"]["items"][0]["status"],
        "cooldown"
    );
    ok(f.post("/responses", &k, json!({"model":"chat"}))).await;
    assert_eq!(f.count(), 3);
    check(f.chat(&k), 429).await;
    let usage = ok(f.get("/v1/usage", &k)).await;
    assert_eq!(usage["quota"]["used"], 0.08);
    assert_eq!(usage["usage"]["total"]["requests"], 2);
    assert_eq!(usage["usage"]["total"]["total_tokens"], 24);
    assert_eq!(usage["status"], "quota_exhausted");
}
#[tokio::test]
async fn upstream_redirect_is_not_followed() {
    let f = Fixture::start().await;
    let k = f.key(json!({"group_id":2})).await;
    let response = check(
        f.post("/responses", &k, json!({"model":"chat","redirect":true})),
        502,
    )
    .await;
    assert!(!response.to_string().contains("hidden"));
    assert_eq!(f.count(), 1);
}
#[tokio::test]
async fn provider_native_protocols() {
    let f = Fixture::start().await;
    let k = f.key(json!({})).await;
    let data = ok(f
        .client
        .post(format!("{}/v1/messages", f.base))
        .header("x-api-key", &k)
        .json(&json!({"model":"sonnet"})))
    .await;
    assert_eq!(data["x_api_key"], "provider-CLAUDE");
    assert_eq!(data["received"]["model"], "internal-claude");
    let path = "/v1beta/models/flash:generateContent";
    let data = ok(f
        .client
        .post(format!("{}{path}?key={k}", f.base))
        .json(&json!({"contents":[]})))
    .await;
    assert_eq!(data["google_key"], "provider-GEMINI");
    assert_eq!(data["uri"], "/v1beta/models/gemini-flash:generateContent");
    let err = check(f.post(path, "invalid", json!({})), 401).await;
    assert_eq!(err["error"]["status"], "UNAUTHENTICATED");
    let form = reqwest::multipart::Form::new().text("model", "image").part(
        "image",
        reqwest::multipart::Part::bytes(vec![0, 1, 2]).file_name("test.png"),
    );
    let data = ok(f
        .client
        .post(format!("{}/v1/images/edits", f.base))
        .bearer_auth(&k)
        .multipart(form))
    .await;
    assert_eq!(data, json!({"mapped":true,"filename":true}));
}
#[tokio::test]
async fn sse_bytes_and_window_limits() {
    let f = Fixture::start().await;
    let k = f.key(json!({"rate_limit_5h":0.04})).await;
    let response = f
        .post(
            "/chat/completions",
            &k,
            json!({"model":"chat","stream":true}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.text().await.unwrap(), SSE);
    check(f.chat(&k), 429).await;
    assert_eq!(
        ok(f.get("/v1/usage", &k)).await["usage"]["today"]["cost"],
        0.04
    );
}
#[tokio::test]
async fn disconnect_releases_slot() {
    let f = Fixture::start().await;
    let k = f.key(json!({"concurrency":1})).await;
    let mut stream = f
        .post(
            "/responses",
            &k,
            json!({"model":"chat","stream":true,"slow":true}),
        )
        .send()
        .await
        .unwrap();
    assert!(stream.chunk().await.unwrap().is_some());
    check(f.chat(&k), 429).await;
    drop(stream);
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(25)).await;
        if f.chat(&k).send().await.unwrap().status() == 200 {
            return;
        }
    }
    panic!("slot was not released on disconnect");
}
#[tokio::test]
async fn video_tasks_are_bound_to_the_issuing_key() {
    let f = Fixture::start().await;
    let k = f.key(json!({"quota":1.0})).await;
    let other = f.key(json!({})).await;
    let task = ok(f.post("/videos", &k, json!({"model":"video","duration":5}))).await;
    assert_eq!(task["id"], "job-1");
    check(f.get("/v1/videos/job-1", &other), 404).await;
    assert_eq!(ok(f.get("/v1/usage", &k)).await["quota"]["used"], 0.);
    check(
        f.post("/videos", &k, json!({"model":"video","duration":1})),
        429,
    )
    .await;
    let _ = tokio::join!(
        ok(f.get("/v1/videos/job-1", &k)),
        ok(f.get("/videos/generations/job-1", &k))
    );
    assert_eq!(ok(f.get("/v1/usage", &k)).await["quota"]["used"], 1.);
    let bytes = f
        .get("/videos/job-1/content", &k)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(&bytes[..], b"binary");
    check(f.post("/videos", &k, json!({"model":"video"})), 429).await;
    ok(f.post(
        "/v3/contents/generations/tasks",
        &other,
        json!({"model":"seed"}),
    ))
    .await;
    ok(f.get("/api/v3/contents/generations/tasks/job-1", &other)).await;
    check(f.get("/contents/generations/tasks/job-1", &k), 404).await;
}
#[tokio::test]
async fn user_isolation_redeem_and_subscription() {
    let f = Fixture::start().await;
    let u = json!({"email":"demo@example.test","password":"sample-password","group_id":1});
    let id = ok(f.post("/api/v1/admin/users", ADMIN, u.clone())).await["data"]["id"]
        .as_i64()
        .unwrap();
    let login = ok(f.post("/api/v1/auth/login", "", u)).await;
    let session = login["data"]["access_token"].as_str().unwrap();
    check(f.get("/api/v1/admin/users", session), 403).await;
    check(
        f.post(
            "/api/v1/keys",
            session,
            json!({"name":"other","group_id":2}),
        ),
        403,
    )
    .await;
    let key = ok(f.post("/api/v1/keys", session, json!({"name":"owned"}))).await;
    let k = key["data"]["key"].as_str().unwrap();
    check(f.chat(k), 403).await;
    check(
        f.get(&format!("/api/v1/keys/{}", key["data"]["id"]), ADMIN),
        404,
    )
    .await;
    let codes = ok(f.post(
        "/api/v1/admin/redeem-codes/generate",
        ADMIN,
        json!({"count":1,"type":"balance","value":1}),
    ))
    .await;
    let redeem = || {
        f.post(
            "/api/v1/redeem",
            session,
            json!({"code":codes["data"][0]["code"]}),
        )
        .send()
    };
    let (a, b) = tokio::join!(redeem(), redeem());
    let mut statuses = [a.unwrap().status().as_u16(), b.unwrap().status().as_u16()];
    statuses.sort();
    assert_eq!(statuses, [200, 400]);
    ok(f.chat(k)).await;
    let balance = || ok(f.get("/api/v1/auth/me", session));
    assert_eq!(balance().await["data"]["balance"], 0.96);
    ok(f.post(
        "/api/v1/admin/subscriptions/assign",
        ADMIN,
        json!({"user_id":id,"group_id":1,"validity_days":7,"daily_limit":0.04}),
    ))
    .await;
    ok(f.chat(k)).await;
    check(f.chat(k), 429).await;
    assert_eq!(balance().await["data"]["balance"], 0.96);
    ok(f.post("/api/v1/auth/logout", session, json!({}))).await;
    check(f.get("/api/v1/auth/me", session), 401).await;
}
#[tokio::test]
async fn update_disable_and_delete_key() {
    let f = Fixture::start().await;
    let k = f.key(json!({"rpm":1})).await;
    ok(f.chat(&k)).await;
    check(f.chat(&k), 429).await;
    let url = format!("{}/api/v1/keys/1", f.base);
    ok(f.client
        .put(&url)
        .bearer_auth(ADMIN)
        .json(&json!({"status":"inactive"})))
    .await;
    check(f.chat(&k), 401).await;
    ok(f.client.delete(url).bearer_auth(ADMIN)).await;
    check(f.get("/api/v1/keys/1", ADMIN), 404).await;
    assert_eq!(ok(f.get("/api/v1/usage", ADMIN)).await["data"]["total"], 1);
}

#[tokio::test]
async fn oauth_refresh_is_shared_and_keys_survive_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("state.db");
    let tokens = Arc::new(AtomicUsize::new(0));
    let count = tokens.clone();
    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = upstream_listener.local_addr().unwrap();
    let token_service=Router::new().route("/token",axum::routing::post(move|text:String|{
        count.fetch_add(1,Ordering::SeqCst);
        async move{
            assert!(text.contains("grant_type=refresh_token"));
            assert!(text.contains("refresh_token=provider-refresh"));
            Json(json!({"access_token":"short-lived","token_type":"Bearer","expires_in":3600}))
        }
    })).fallback(upstream);
    let remote = serve(upstream_listener, token_service);
    let config = include_str!("../config.example.toml")
        .replace("data/sub2api.db", db.to_str().unwrap())
        .replace("https://api.openai.com", &format!("http://{addr}"))
        + &format!("\n[accounts.refresh]\ntoken_url='http://{addr}/token'\nclient_id='test'\n");
    let build = || {
        application(Config::parse(&config).unwrap(), |name| {
            Some(if name == "SUB2API_ADMIN_TOKEN" {
                ADMIN.into()
            } else {
                "provider-refresh".into()
            })
        })
    };
    let app = build().await.unwrap();
    assert!(
        build().await.is_err(),
        "concurrent use of one database must fail"
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = serve(listener, app);
    let client = Client::builder()
        .no_proxy()
        .pool_max_idle_per_host(0)
        .build()
        .unwrap();
    let key = ok(client
        .post(format!("{base}/api/v1/keys"))
        .bearer_auth(ADMIN)
        .json(&json!({"name":"test","group_id":1})))
    .await;
    let k = key["data"]["key"].as_str().unwrap();
    let call = || {
        ok(client
            .post(format!("{base}/v1/responses"))
            .bearer_auth(k)
            .json(&json!({"model":"fast"})))
    };
    let (a, b) = tokio::join!(call(), call());
    assert_eq!(a["auth"], "Bearer short-lived");
    assert_eq!(a, b);
    assert_eq!(tokens.load(Ordering::SeqCst), 1);
    server.abort();
    let _ = server.await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let app = build().await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/usage", listener.local_addr().unwrap());
    let server = serve(listener, app);
    let usage = ok(client.get(url).bearer_auth(k)).await;
    assert_eq!(usage["usage"]["total"]["requests"], 2);
    assert!(usage["usage"]["total"]["cost"].as_f64().unwrap() > 0.0);
    server.abort();
    remote.abort();
}

#[test]
fn configuration_fails_closed() {
    let example = include_str!("../config.example.toml");
    assert!(Config::parse(example).is_ok());
    for (from, to) in [
        ("https://api.openai.com", "http://api.openai.com"),
        ("https://api.openai.com", "https://token@api.openai.com"),
        ("gpt-4.1-mini", "unknown-unpriced"),
        ("groups = [1]", "groups = [90]"),
        ("priority = 0", "priority = 0\nsecret = 'oops'"),
    ] {
        assert!(Config::parse(&example.replace(from, to)).is_err(), "{to}");
    }
}

fn event_response(events: &[Value]) -> Response {
    let data: String = events
        .iter()
        .map(|v| format!("data: {v}\r\n\r\n"))
        .collect();
    let stream = async_stream::stream! {
        for part in data.as_bytes().chunks(7){
            yield Ok::<_,std::io::Error>(Bytes::copy_from_slice(part));
        }
    };
    (
        [("content-type", "text/event-stream")],
        Body::from_stream(stream),
    )
        .into_response()
}

#[tokio::test]
async fn native_text_models_also_serve_chat_clients() {
    let f = Fixture::start().await;
    let k = f.key(json!({})).await;
    for model in ["sonnet", "flash"] {
        let chat = |stream| {
            f.post(
                "/v1/chat/completions",
                &k,
                json!({
                    "model":model,"stream":stream,"max_completion_tokens":12,
                    "stream_options":{"include_usage":true},
                    "messages":[{"role":"system","content":"Answer briefly"},
                    {"role":"user","content":[{"type":"text","text":"test"}]}]
                }),
            )
        };
        let data = ok(chat(false)).await;
        assert_eq!(data["model"], model);
        assert_eq!(data["choices"][0]["message"]["content"], "hello");
        assert_eq!(data["choices"][0]["finish_reason"], "stop");
        assert_eq!(data["usage"]["total_tokens"], 10);
        let response = chat(true).send().await.unwrap().text().await.unwrap();
        assert!(response.ends_with("data: [DONE]\n\n"));
        assert!(!response.contains("hidden"));
        let parts: Vec<Value> = response
            .lines()
            .filter_map(|s| s.strip_prefix("data: "))
            .filter(|line| *line != "[DONE]")
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(parts[0]["choices"][0]["delta"]["role"], "assistant");
        assert_eq!(parts[1]["choices"][0]["delta"]["content"], "hello");
        assert_eq!(parts[2]["choices"][0]["finish_reason"], "stop");
        assert_eq!(parts[3]["usage"]["total_tokens"], 10);
        assert!(
            parts
                .iter()
                .all(|event| event["id"] == parts[0]["id"] && event["model"] == model)
        );
    }
    let usage = ok(f.get("/v1/usage", &k)).await;
    assert_eq!(usage["usage"]["total"]["total_tokens"], 40);
    check(
        f.post(
            "/v1/chat/completions",
            &k,
            json!({"model":"flash","messages":[],"tools":[]}),
        ),
        400,
    )
    .await;
    assert_eq!(f.count(), 4);
}

async fn test_router(text: &str) -> Router {
    application(Config::parse(text).unwrap(), |k| match k {
        "SUB2API_ADMIN_TOKEN" => Some(ADMIN.to_string()),
        "SUB2API_STRIPE_SECRET" => Some("sk_test_local_fixture_only".to_owned()),
        "SUB2API_STRIPE_PUBLIC" => Some("pk_test_local_fixture_only".to_owned()),
        "SUB2API_STRIPE_WEBHOOK" => Some(payment::HOOK.to_owned()),
        "SUB2API_DATABASE_URL" => std::env::var("TEST_POSTGRES_URL").ok(),
        "SUB2API_REDIS_URL" => std::env::var("TEST_REDIS_URL").ok(),
        _ => Some(format!("provider-{k}")),
    })
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires a dedicated empty PostgreSQL test database and Redis"]
async fn two_nodes_share_policy_cooldowns_and_admission() {
    let uri = url::Url::parse(&std::env::var("TEST_POSTGRES_URL").unwrap()).unwrap();
    assert!(
        uri.path().starts_with("/sub2api_test_"),
        "use a fresh sub2api_test_* database"
    );
    let mut first = Fixture::configured(true).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let second = format!("http://{}", listener.local_addr().unwrap());
    let app = test_router(&first.config).await;
    first.tasks.push(serve(listener, app));
    ok(first.get("/ready", ADMIN)).await;
    let client = &first.client;
    let key = first.key(json!({"concurrency":1})).await;
    let other = first.key(json!({})).await;
    let second_get =
        |url: &str, credential: &str| client.get(format!("{second}{url}")).bearer_auth(credential);
    let second_chat = |k: &str| {
        client
            .post(format!("{second}/v1/chat/completions"))
            .bearer_auth(k)
            .json(&json!({"model":"chat","messages":[]}))
    };
    let mut stream = first
        .post(
            "/responses",
            &key,
            json!({"model":"chat","stream":true,"slow":true}),
        )
        .send()
        .await
        .unwrap();
    assert!(stream.chunk().await.unwrap().is_some());
    // Simulate a worker dying during a request. Registering a third worker
    // recovers its stale hold without touching the live stream above.
    let pg = sqlx::PgPool::connect(uri.as_str()).await.unwrap();
    sqlx::query("INSERT INTO sub2api_rust.nodes VALUES ('stopped',0)")
        .execute(&pg)
        .await
        .unwrap();
    sqlx::query("INSERT INTO sub2api_rust.requests (key_id,user_id,group_id,model,subscription,cost,worker)
                 SELECT id,user_id,1,'chat',0,500,'stopped' FROM sub2api_rust.api_keys ORDER BY id LIMIT 1")
        .execute(&pg).await.unwrap();
    let recovery = test_router(&first.config).await;
    let recovered: (i64, i64) =
        sqlx::query_as("SELECT status,cost FROM sub2api_rust.requests WHERE worker='stopped'")
            .fetch_one(&pg)
            .await
            .unwrap();
    assert_eq!(recovered, (499, 0));
    drop(recovery);
    pg.close().await;
    let accounts = ok(second_get("/api/v1/admin/accounts", ADMIN)).await;
    assert_eq!(accounts["data"]["items"][0]["status"], "cooldown");
    assert_eq!(accounts["data"]["items"][1]["in_flight"], 1);
    check(second_chat(&key), 429).await;
    check(second_chat(&other), 503).await;
    assert_eq!(first.count(), 2);
    drop(stream);
    for _ in 0..40 {
        if ok(second_get("/api/v1/admin/accounts", ADMIN)).await["data"]["items"][1]["in_flight"]
            == 0
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    ok(second_chat(&other)).await;
    assert_eq!(
        ok(first.get("/v1/usage", &other)).await["usage"]["total"]["cost"],
        0.04
    );
    let username = format!("{}@example.test", uuid::Uuid::new_v4());
    let user = json!({"email":username,"password":"local-test-only","group_id":1});
    let owner = ok(first.post("/api/v1/admin/users", ADMIN, user.clone())).await["data"]["id"]
        .as_i64()
        .unwrap();
    let login = ok(first.post("/api/v1/auth/login", "", user)).await;
    let session = login["data"]["access_token"].as_str().unwrap();
    let code = ok(first.post(
        "/api/v1/admin/redeem-codes/generate",
        ADMIN,
        json!({"count":1,"value":1,"type":"balance"}),
    ))
    .await;
    let body = json!({"code":code["data"][0]["code"]});
    let (a, b) = tokio::join!(
        first.post("/api/v1/redeem", session, body.clone()).send(),
        client
            .post(format!("{second}/api/v1/redeem"))
            .bearer_auth(session)
            .json(&body)
            .send()
    );
    let mut statuses = [a.unwrap().status().as_u16(), b.unwrap().status().as_u16()];
    statuses.sort();
    assert_eq!(statuses, [200, 400]);
    let adjust = json!({"balance":0.25,"operation":"add"});
    let path = format!("/api/v1/admin/users/{owner}/balance");
    let _ = tokio::join!(
        ok(first.post(&path, ADMIN, adjust.clone())),
        ok(client
            .post(format!("{second}{path}"))
            .bearer_auth(ADMIN)
            .json(&adjust))
    );
    assert_eq!(
        ok(second_get("/api/v1/auth/me", session)).await["data"]["balance"],
        1.5
    );
    ok(first.post(
        "/api/v1/admin/subscriptions/assign",
        ADMIN,
        json!({"user_id":owner,"group_id":1,"validity_days":1,"daily_limit":0.04}),
    ))
    .await;
    let owned = ok(first.post("/api/v1/keys", session, json!({"name":"second"}))).await;
    let k = owned["data"]["key"].as_str().unwrap();
    ok(second_chat(k)).await;
    check(first.chat(k), 429).await;
    assert_eq!(
        ok(second_get("/api/v1/subscriptions/active", session)).await["data"][0]["daily_usage"],
        0.04
    );
    ok(first.post("/videos", &other, json!({"model":"video","duration":5}))).await;
    let _ = tokio::join!(
        ok(first.get("/videos/job-1", &other)),
        ok(second_get("/videos/job-1", &other))
    );
    assert_eq!(
        ok(second_get("/v1/usage", &other)).await["usage"]["total"]["cost"],
        1.04
    );
    payment::concurrent_credit(&first, session, &second).await;
    operations::limit(&first, &second).await;
    operations::verify_audit(&first).await;
    console::forms(&first, &second).await;
    ok(client
        .put(format!("{second}/api/v1/admin/users/{owner}"))
        .bearer_auth(ADMIN)
        .json(&json!({"status":"disabled"})))
    .await;
    check(first.get("/api/v1/auth/me", session), 401).await;
    check(first.chat(k), 401).await;
}

async fn socket_provider(h: HeaderMap, ws: axum::extract::WebSocketUpgrade) -> Response {
    use axum::extract::ws::Message;
    assert_eq!(h["authorization"], "Bearer provider-OPENAI");
    assert_eq!(h["openai-beta"], "responses_websockets=2026-02-06");
    assert!(!h.contains_key("cookie"));
    ws.on_upgrade(|mut socket|async move{
        let mut round=0;
        while let Some(Ok(Message::Text(request)))=socket.recv().await{
            let v:Value=serde_json::from_str(&request).unwrap();
            assert_eq!(v["model"],"internal");
            round+=1;
            let id=format!("resp_{round}");
            if v["input"]=="fail" {
                socket.send(Message::Text(json!({"type":"error","message":"private provider detail"}).to_string().into())).await.unwrap();
                continue;
            }
            socket.send(Message::Text(json!({"type":"response.created","response":{"id":id}}).to_string().into())).await.unwrap();
            if v["input"]=="wait"{continue;}
            socket.send(Message::Text(json!({"type":"response.output_text.delta","delta":"hello"}).to_string().into())).await.unwrap();
            socket.send(Message::Text(json!({"type":"response.completed","response":{"id":id,"usage":{"input_tokens":5,"output_tokens":3}}}).to_string().into())).await.unwrap();
        }
    })
}
type ClientSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
async fn dial(
    f: &Fixture,
    path: &str,
    key: &str,
) -> Result<ClientSocket, tokio_tungstenite::tungstenite::Error> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut req = format!("{}{path}", f.base.replacen("http", "ws", 1))
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("Authorization", format!("Bearer {key}").parse().unwrap());
    req.headers_mut()
        .insert("Cookie", "private".parse().unwrap());
    tokio_tungstenite::connect_async(req).await.map(|(s, _)| s)
}
async fn ws_send(s: &mut ClientSocket, v: Value) {
    use futures_util::SinkExt;
    s.send(tokio_tungstenite::tungstenite::Message::Text(
        v.to_string().into(),
    ))
    .await
    .unwrap();
}
async fn ws_next(s: &mut ClientSocket) -> Value {
    use futures_util::StreamExt;
    let reply = tokio::time::timeout(Duration::from_secs(3), s.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    serde_json::from_str(reply.to_text().unwrap()).unwrap()
}
#[tokio::test]
async fn responses_websocket_reuses_upstream_and_checks_each_turn() {
    let f = Fixture::start().await;
    let key = f.key(json!({"group_id":2,"quota":0.04})).await;
    assert!(
        matches!(dial(&f,"/v1/responses","invalid").await, Err(tokio_tungstenite::tungstenite::Error::Http(r)) if r.status()==401)
    );
    let mut s = dial(&f, "/backend-api/codex/responses", &key)
        .await
        .unwrap();
    let create = json!({"type":"response.create","model":"chat","input":"start"});
    let follow = json!({"type":"response.create","model":"chat","previous_response_id":"resp_1","input":"next"});
    ws_send(&mut s, follow.clone()).await;
    assert_eq!(ws_next(&mut s).await["status"], 400);
    for (req, id) in [(create.clone(), "resp_1"), (follow, "resp_2")] {
        ws_send(&mut s, req).await;
        assert_eq!(ws_next(&mut s).await["response"]["id"], id);
        assert_eq!(ws_next(&mut s).await["delta"], "hello");
        assert_eq!(ws_next(&mut s).await["type"], "response.completed");
    }
    ws_send(&mut s, create.clone()).await;
    assert_eq!(ws_next(&mut s).await["status"], 429);
    assert_eq!(ok(f.get("/v1/usage", &key)).await["quota"]["used"], 0.04);
    ok(f.client
        .delete(format!("{}/api/v1/keys/1", f.base))
        .bearer_auth(ADMIN))
    .await;
    ws_send(&mut s, create).await;
    assert_eq!(ws_next(&mut s).await["status"], 401);
}
#[tokio::test]
async fn websocket_cancel_failure_and_disconnect_release_capacity() {
    let f = Fixture::start().await;
    let key = f
        .key(json!({"group_id":2,"concurrency":1,"quota":1.0}))
        .await;
    let mut s = dial(&f, "/responses", &key).await.unwrap();
    let wait = json!({"type":"response.create","model":"chat","input":"wait"});
    ws_send(&mut s, wait.clone()).await;
    assert_eq!(ws_next(&mut s).await["type"], "response.created");
    check(f.chat(&key), 429).await;
    ws_send(&mut s, wait.clone()).await;
    assert_eq!(ws_next(&mut s).await["status"], 409);
    ws_send(&mut s, json!({"type":"response.cancel"})).await;
    assert_eq!(ws_next(&mut s).await["type"], "response.cancelled");
    ws_send(
        &mut s,
        json!({"type":"response.create","model":"chat","input":"fail"}),
    )
    .await;
    let error = ws_next(&mut s).await;
    assert_eq!(error["status"], 502);
    assert!(!error.to_string().contains("private"));
    ws_send(&mut s, wait).await;
    assert_eq!(ws_next(&mut s).await["type"], "response.created");
    drop(s);
    for _ in 0..40 {
        let accounts = ok(f.get("/api/v1/admin/accounts", ADMIN)).await;
        if accounts["data"]["items"][1]["in_flight"] == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(ok(f.get("/v1/usage", &key)).await["quota"]["used"], 0.);
    ok(f.chat(&key)).await;
}
