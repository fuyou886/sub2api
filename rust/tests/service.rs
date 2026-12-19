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

const ADMIN: &str = "admin-local-integration-test-value-123456";
const SSE: &str =
    "data: {\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2}}\n\ndata: [DONE]\n\n";

struct Fixture {
    _dir: tempfile::TempDir,
    base: String,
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
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let provider = Router::new().fallback(move |u, h, b| {
            counter.fetch_add(1, Ordering::SeqCst);
            upstream(u, h, b)
        });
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
        let cfg = Config::parse(&text).unwrap();
        let gateway = application(cfg, |k| {
            Some(if k == "SUB2API_ADMIN_TOKEN" {
                ADMIN.to_string()
            } else {
                format!("provider-{k}")
            })
        })
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let gateway = serve(listener, gateway);
        Self {
            _dir: dir,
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
    let app = build().unwrap();
    assert!(build().is_err(), "concurrent use of one database must fail");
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
    let app = build().unwrap();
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
