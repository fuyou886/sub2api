use super::*;
pub(super) async fn limit(f: &Fixture, other: &str) {
    let bad = json!({"email":"missing@example.test","password":"invalid"});
    for i in 0..11 {
        let server = if i % 2 == 0 { &f.base } else { other };
        check(
            f.client
                .post(format!("{server}/api/v1/auth/login"))
                .header("x-forwarded-for", format!("10.10.0.{i}"))
                .json(&bad),
            if i == 10 { 429 } else { 401 },
        )
        .await;
    }
    check(
        f.post(
            "/api/v1/auth/login",
            "",
            json!({"email":"other@example.test","password":"invalid"}),
        ),
        401,
    )
    .await;
}
#[tokio::test]
async fn login_limit_ignores_spoofed_addresses() {
    let f = Fixture::start().await;
    limit(&f, &f.base).await;
}
pub(super) async fn verify_audit(f: &Fixture) {
    let entries = ok(f.get(
        "/api/v1/admin/audit-logs?page=1&page_size=1&action=order.paid",
        ADMIN,
    ))
    .await;
    assert_eq!(entries["data"]["total"], 1);
    let row = &entries["data"]["items"][0];
    assert_eq!(row["details"]["cents"], 123);
    let id = row["id"].as_str().unwrap();
    assert_eq!(
        ok(f.get(&format!("/api/v1/admin/audit-logs/{id}"), ADMIN)).await["data"],
        *row
    );
    let data = ok(f.get("/api/v1/admin/dashboard/stats", ADMIN)).await;
    assert!(data["data"]["total_users"].as_i64().unwrap() >= 1);
}
#[tokio::test]
async fn audit_records_successful_changes_without_secrets() {
    let f = Fixture::start().await;
    let user = json!({"email":"local@example.test","password":"private-local-secret","group_id":1});
    let created = ok(f.post("/api/v1/admin/users", ADMIN, user.clone())).await;
    check(f.post("/api/v1/admin/users", ADMIN, user.clone()), 409).await;
    let id = created["data"]["id"].as_i64().unwrap();
    let login = ok(f.post("/api/v1/auth/login", "", user)).await;
    let token = login["data"]["access_token"].as_str().unwrap();
    let key = f.key(json!({})).await;
    ok(f.chat(&key)).await;
    let video = ok(f.post("/videos", &key, json!({"model":"video","duration":5}))).await;
    assert_eq!(video["id"], "job-1");
    let stats = ok(f.get("/api/v1/admin/dashboard/stats", ADMIN)).await;
    assert_eq!(stats["data"]["total_requests"], 1);
    assert_eq!(stats["data"]["total_actual_cost"], 0.04);
    assert_eq!(stats["data"]["reserved_cost"], 1.);
    assert_eq!(stats["data"]["pending_tasks"], 1);
    let codes = ok(f.post(
        "/api/v1/admin/redeem-codes/generate",
        ADMIN,
        json!({"count":1,"type":"balance","value":0.25}),
    ))
    .await;
    let code = codes["data"][0]["code"].as_str().unwrap();
    ok(f.post("/api/v1/redeem", token, json!({"code":code}))).await;
    check(f.get("/api/v1/admin/audit-logs", token), 403).await;
    check(f.get("/api/v1/admin/dashboard/stats", token), 403).await;
    let entries = ok(f.get("/api/v1/admin/audit-logs?page_size=100", ADMIN)).await;
    assert_eq!(entries["data"]["total"], 4);
    for secret in [
        token,
        code,
        &key,
        "private-local-secret",
        "local@example.test",
        ADMIN,
    ] {
        assert!(!entries.to_string().contains(secret));
    }
    let filtered = ok(f.get(
        &format!("/api/v1/admin/audit-logs?user_id={id}&action=code.redeemed"),
        ADMIN,
    ))
    .await;
    assert_eq!(filtered["data"]["total"], 1);
    assert_eq!(filtered["data"]["items"][0]["details"]["credit"], 0.25);
}
