use super::*;

fn field<'a>(form: &'a str, name: &str) -> &'a str {
    form.split_once(&format!("name=\"{name}\" value=\""))
        .unwrap()
        .1
        .split_once('"')
        .unwrap()
        .0
}
pub(super) async fn forms(f: &Fixture, second: &str) {
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .unwrap();
    let login = |origin: &str| {
        client
            .post(format!("{}/console/login", f.base))
            .header("Origin", origin)
            .form(&[("role", "admin"), ("password", ADMIN)])
    };
    assert_eq!(
        login("https://wrong.example")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    let ok = login(&f.base).send().await.unwrap();
    assert_eq!(ok.status(), 303);
    let cookie = ok.headers()["set-cookie"].to_str().unwrap();
    assert!(
        cookie.contains("HttpOnly")
            && cookie.contains("SameSite=Strict")
            && !cookie.contains(ADMIN)
    );
    let value = cookie.split(';').next().unwrap();
    let get = |dest: &str| {
        client
            .get(format!("{second}{dest}"))
            .header("cookie", value)
    };
    let page = get("/").send().await.unwrap();
    assert_eq!(page.headers()["cache-control"], "no-store");
    let html = page.text().await.unwrap();
    assert!(!html.contains("<script") && !html.contains(ADMIN) && !html.contains(value));
    assert_eq!(
        get("/api/v1/admin/users").send().await.unwrap().status(),
        401
    );
    let create = html.split_once("data-op=\"create\"").unwrap().1;
    let form = [
        ("op", "create"),
        ("nonce", field(create, "nonce")),
        ("csrf", field(create, "csrf")),
        ("name", "<b>untrusted</b>"),
        ("group_id", "1"),
        ("quota", ""),
        ("rpm", ""),
    ];
    let submit = |site: &str| {
        client
            .post(format!("{site}/console/action"))
            .header("Origin", site)
            .header("cookie", value)
    };
    let mut altered = form;
    altered[2] = ("csrf", "00");
    assert_eq!(
        submit(&f.base)
            .form(&altered)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    let receipt = submit(&f.base).form(&form).send().await.unwrap();
    assert_eq!(receipt.status(), 200);
    assert!(receipt.text().await.unwrap().contains("sk-"));
    assert_eq!(
        submit(second).form(&form).send().await.unwrap().status(),
        409
    );
    let page = get("/").send().await.unwrap().text().await.unwrap();
    assert!(page.contains("&lt;b&gt;untrusted&lt;/b&gt;"));
    let logout = page.split_once("data-op=\"logout\"").unwrap().1;
    let r = submit(second)
        .form(&[
            ("op", "logout"),
            ("nonce", field(logout, "nonce")),
            ("csrf", field(logout, "csrf")),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 303);
    assert!(
        r.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .contains("Max-Age=0")
    );
    assert!(
        get("/")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
            .contains("id=\"welcome\"")
    );
}
#[tokio::test]
async fn console_forms_require_origin_single_use_and_explicit_api_auth() {
    let f = Fixture::start().await;
    forms(&f, &f.base).await;
}
