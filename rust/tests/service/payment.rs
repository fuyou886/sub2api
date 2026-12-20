use super::*;
use axum::{
    Form,
    extract::Path,
    routing::{get, post},
};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::collections::HashMap;
pub const HOOK: &str = "whsec_local_integration_test_only";

fn intent(order: &str, status: &str) -> Value {
    json!({"object":"payment_intent","id":format!("pi_{order}"),"livemode":false,
        "metadata":{"orderId":order},"amount":123,"currency":"usd","status":status,
        "amount_received":if status=="succeeded" {123}else{0},"client_secret":"private_client_secret"})
}
pub(super) fn routes() -> Router {
    Router::new()
        .route(
            "/v1/payment_intents",
            post(
                |h: HeaderMap, Form(body): Form<HashMap<String, String>>| async move {
                    assert_eq!(h["authorization"], "Bearer sk_test_local_fixture_only");
                    let id = &body["metadata[orderId]"];
                    assert_eq!(h["idempotency-key"], format!("sub2api-{id}"));
                    assert_eq!(body["amount"], "123");
                    assert_eq!(body["currency"], "usd");
                    Json(intent(id, "requires_payment_method"))
                },
            ),
        )
        .route(
            "/v1/payment_intents/{id}",
            get(|Path(id): Path<String>| async move {
                Json(intent(id.strip_prefix("pi_").unwrap(), "succeeded"))
            }),
        )
        .route(
            "/v1/payment_intents/{id}/cancel",
            post(|Path(id): Path<String>| async move {
                Json(intent(id.strip_prefix("pi_").unwrap(), "canceled"))
            }),
        )
}
fn callback(f: &Fixture, base: &str, pi: &Value, age: i64) -> RequestBuilder {
    let body=json!({"id":"evt_sample","type":"payment_intent.succeeded","livemode":false,"data":{"object":pi}}).to_string();
    let ts = chrono::Utc::now().timestamp() - age;
    let mut mac = Hmac::<Sha256>::new_from_slice(HOOK.as_bytes()).unwrap();
    mac.update(format!("{ts}.{body}").as_bytes());
    let tag = hex::encode(mac.finalize().into_bytes());
    f.client
        .post(format!("{base}/api/v1/payment/webhook/stripe"))
        .header("Stripe-Signature", format!("t={ts},v1=old,v1={tag}"))
        .body(body)
}
async fn sign_in(f: &Fixture) -> String {
    let email = format!("{}@example.test", uuid::Uuid::new_v4());
    let credentials = json!({"email":email,"password":"test-password-only","group_id":1});
    ok(f.post("/api/v1/admin/users", ADMIN, credentials.clone())).await;
    ok(f.post("/api/v1/auth/login", "", credentials)).await["data"]["access_token"]
        .as_str()
        .unwrap()
        .to_owned()
}
fn create(f: &Fixture, session: &str, key: &str, amount: f64) -> RequestBuilder {
    f.post(
        "/api/v1/payment/orders",
        session,
        json!({"payment_type":"stripe","order_type":"balance","amount":amount}),
    )
    .header("Idempotency-Key", key)
}
pub(super) async fn concurrent_credit(f: &Fixture, session: &str, second: &str) {
    let start = ok(f.get("/api/v1/auth/me", session)).await["data"]["balance"]
        .as_f64()
        .unwrap();
    let order = ok(create(f, session, "order1", 1.23)).await;
    let id = order["data"]["id"].as_str().unwrap();
    assert_eq!(order["data"]["client_secret"], "private_client_secret");
    check(create(f, session, "order1", 2.), 409).await;
    let pi = intent(id, "succeeded");
    let (a, b, c) = tokio::join!(
        ok(callback(f, &f.base, &pi, 0)),
        ok(callback(f, second, &pi, 0)),
        ok(f.post(
            "/api/v1/payment/orders/verify",
            session,
            json!({"order_id":id})
        ))
    );
    assert_eq!(a, b);
    assert_eq!(c["data"]["status"], "paid");
    assert_eq!(
        ok(create(f, session, "order1", 1.23)).await["data"]["id"],
        id
    );
    assert_eq!(
        ok(f.get("/api/v1/auth/me", session)).await["data"]["balance"],
        start + 1.23
    );
    let orders = ok(f.get("/api/v1/admin/payment/orders", ADMIN)).await;
    assert!(!orders.to_string().contains("private_client_secret"));
    assert_eq!(
        ok(f.get("/api/v1/admin/payment/dashboard", ADMIN)).await["data"]["paid_amount"],
        1.23
    );
}
#[tokio::test]
async fn stripe_settlement_is_idempotent_and_checks_ownership() {
    let f = Fixture::with_options(false, true).await;
    let session = sign_in(&f).await;
    let other = sign_in(&f).await;
    assert_eq!(
        ok(f.get("/api/v1/payment/config", &session)).await["data"]["live"],
        false
    );
    check(create(&f, &session, "too-small", 0.49), 400).await;
    check(create(&f, &session, "fraction", 1.234), 400).await;
    check(create(&f, &session, "too-large", 1000.), 400).await;
    check(create(&f, ADMIN, "invalid", 1.23), 403).await;
    concurrent_credit(&f, &session, &f.base).await;
    operations::verify_audit(&f).await;
    let orders = ok(f.get("/api/v1/payment/orders/my", &session)).await;
    assert_eq!(orders["data"]["total"], 1);
    let id = orders["data"]["items"][0]["id"].as_str().unwrap();
    let path = format!("/api/v1/payment/orders/{id}");
    check(f.get(&path, &other), 404).await;
    check(f.post(&format!("{path}/cancel"), &other, json!({})), 404).await;
    check(f.post(&format!("{path}/cancel"), &session, json!({})), 409).await;
    check(f.get("/api/v1/admin/payment/orders", &other), 403).await;
}
#[tokio::test]
async fn stripe_rejects_tampering_stale_events_and_credit_after_cancellation() {
    let f = Fixture::with_options(false, true).await;
    let session = sign_in(&f).await;
    let order = ok(create(&f, &session, "cancel", 1.23)).await;
    let id = order["data"]["id"].as_str().unwrap();
    let pi = intent(id, "succeeded");
    check(callback(&f, &f.base, &pi, 301), 401).await;
    check(callback(&f, &f.base, &pi, -350), 401).await;
    check(callback(&f, &f.base, &pi, 0).body("changed"), 401).await;
    for (k, v) in [
        ("currency", json!("eur")),
        ("livemode", json!(true)),
        ("amount_received", json!(122)),
        ("amount", json!(124)),
        ("id", json!("pi_other")),
    ] {
        let mut changed = pi.clone();
        changed[k] = v;
        check(callback(&f, &f.base, &changed, 0), 409).await;
    }
    let cancel = format!("/api/v1/payment/orders/{id}/cancel");
    assert_eq!(
        ok(f.post(&cancel, &session, json!({}))).await["data"]["status"],
        "canceled"
    );
    check(callback(&f, &f.base, &pi, 0), 409).await;
    assert_eq!(
        ok(f.get("/api/v1/auth/me", &session)).await["data"]["balance"],
        0.
    );
}
#[tokio::test]
async fn stripe_is_opt_in() {
    let f = Fixture::start().await;
    assert_eq!(
        ok(f.get("/api/v1/payment/config", ADMIN)).await["data"]["enabled"],
        false
    );
    check(create(&f, ADMIN, "no", 1.23), 404).await;
    check(f.post("/api/v1/payment/webhook/stripe", "", json!({})), 404).await;
}
