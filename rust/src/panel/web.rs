//! HTML forms call the same domain handlers as the JSON API. Only this router
//! accepts browser cookies. External API and model routes require explicit keys.
use super::*;
use axum::{
    Form,
    http::{HeaderValue, header},
    response::{Html, IntoResponse, Redirect},
};
use hmac::{Hmac, Mac};
use maud::{Markup, html};
use sha2::Sha256;
use std::{collections::HashMap, net::SocketAddr};
mod views;

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/",get(index))
        .route("/console/login",post(sign_in))
        .route("/console/action",post(submit))
        .layer(DefaultBodyLimit::max(16384))
        .layer(middleware::map_response(|mut r:Response|async move{
            r.headers_mut().insert(header::CONTENT_SECURITY_POLICY,HeaderValue::from_static(
                "default-src 'none'; img-src 'self'; style-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'"));
            r.headers_mut().insert(header::REFERRER_POLICY,HeaderValue::from_static("same-origin"));
            r
        }))
}
fn response(content: Markup) -> Response {
    Html(content.into_string()).into_response()
}
fn failure(error: Error) -> Response {
    let hint = match error.0.as_u16() {
        401 => "登录信息无效或会话过期，请重新登录。",
        403 => "无权执行此操作。请检查登录身份和站点地址。",
        409 => "表单已提交或数据有冲突，请刷新后核对。",
        429 => "操作过于频繁，请稍后重试。",
        500.. => "服务暂时不可用，请稍后重试。",
        _ => "操作未完成，请检查输入和账户状态。",
    };
    let mut r = response(views::layout(
        "",
        html! {article #notice .error { (hint) " " a href="/" {"返回控制台"} }},
    ));
    *r.status_mut() = error.0;
    r
}
fn local(host: &str) -> bool {
    host.parse::<axum::http::uri::Authority>()
        .is_ok_and(|a| matches!(a.host(), "127.0.0.1" | "localhost" | "[::1]"))
}
fn host(headers: &HeaderMap) -> Result<&str> {
    headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .ok_or(FORBIDDEN)
}
fn origin(headers: &HeaderMap) -> Result<()> {
    let domain = host(headers)?;
    let from = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .ok_or(FORBIDDEN)?;
    if from == format!("https://{domain}") || (local(domain) && from == format!("http://{domain}"))
    {
        Ok(())
    } else {
        Err(FORBIDDEN)
    }
}
fn cookie_name(domain: &str) -> &'static str {
    if local(domain) {
        "sub2api_local"
    } else {
        "__Host-sub2api"
    }
}
fn set_cookie(headers: &HeaderMap, secret: &str) -> Result<Response> {
    let domain = host(headers)?;
    let mut r = Redirect::to("/").into_response();
    let expires = if secret.is_empty() { "; Max-Age=0" } else { "" };
    let secure = if local(domain) { "" } else { "; Secure" };
    r.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&format!(
            "{}={secret}; Path=/; HttpOnly; SameSite=Strict{secure}{expires}",
            cookie_name(domain)
        ))
        .map_err(|_| INTERNAL)?,
    );
    Ok(r)
}
fn admin_digest(app: &App, secret: &str) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(&app.admin).expect("valid HMAC key");
    mac.update(secret.as_bytes());
    mac.finalize().into_bytes().into()
}
async fn session(app: &App, h: &HeaderMap) -> Result<Option<User>> {
    let name = cookie_name(host(h)?);
    let Some(raw) = h
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(';'))
        .filter_map(|v| v.trim().split_once('='))
        .find_map(|(k, v)| (k == name && v.len() < 128).then_some(v))
    else {
        return Ok(None);
    };
    let admin = raw.starts_with("operator-");
    let digest = if admin {
        admin_digest(app, raw)
    } else {
        hash(raw)
    };
    let account: Option<(i64, Option<i64>)> = query_as(
        "SELECT u.id,u.group_id FROM users u JOIN sessions s ON s.user_id=u.id
        WHERE s.digest=$1 AND s.expires>$2 AND u.active=1",
    )
    .bind(digest.to_vec())
    .bind(now())
    .fetch_optional(&app.db.pool)
    .await?;
    Ok(account
        .filter(|(id, _)| (*id == 1) == admin)
        .map(|(id, group)| User { id, group, digest }))
}

#[derive(Deserialize)]
struct LoginForm {
    role: String,
    email: Option<String>,
    password: String,
}
async fn sign_in(
    State(app): State<App>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    h: HeaderMap,
    Form(form): Form<LoginForm>,
) -> Response {
    async {
        origin(&h)?;
        let secret = match form.role.as_str() {
            "admin" => {
                app.throttle(&format!("admin-login:{}", addr.ip().to_canonical()), 10)
                    .await?;
                if !bool::from(hash(form.password.trim()).ct_eq(&app.admin)) {
                    return Err(AUTH);
                }
                let value = token("operator-");
                let mut tx = app.db.pool.begin().await?;
                query("DELETE FROM sessions WHERE expires<=$1")
                    .bind(now())
                    .execute(&mut *tx)
                    .await?;
                query("INSERT INTO sessions(digest,user_id,expires) VALUES($1,1,$2)")
                    .bind(admin_digest(&app, &value).to_vec())
                    .bind(now() + 3600)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
                value
            }
            "user" => {
                let data = login(
                    State(app.clone()),
                    ConnectInfo(addr),
                    Json(Login {
                        email: form.email.ok_or(AUTH)?,
                        password: form.password,
                    }),
                )
                .await?
                .0;
                data["data"]["access_token"]
                    .as_str()
                    .ok_or(INTERNAL)?
                    .to_owned()
            }
            _ => return Err(AUTH),
        };
        if let Some(old) = session(&app, &h).await? {
            let _ = logout(State(app.clone()), Extension(old)).await?;
        }
        set_cookie(&h, &secret)
    }
    .await
    .unwrap_or_else(failure)
}

#[derive(Deserialize)]
struct Screen {
    admin: Option<bool>,
    tab: Option<String>,
    page: Option<i64>,
    saved: Option<bool>,
}
async fn index(State(app): State<App>, h: HeaderMap, Query(screen): Query<Screen>) -> Response {
    async {
        let Some(user) = session(&app, &h).await? else {
            return Ok(response(views::welcome(screen.admin.unwrap_or(false))));
        };
        let tab = screen.tab.as_deref().unwrap_or("keys");
        if !matches!(tab, "keys" | "usage" | "plans" | "orders") && user.id != 1 {
            return Err(FORBIDDEN);
        }
        let page = || {
            Query(Page {
                page: screen.page,
                page_size: Some(50),
            })
        };
        let state = || State(app.clone());
        let actor = Extension(user);
        let me = profile(state(), actor).await?.0;
        let metrics = if user.id == 1 {
            operations::dashboard(state()).await?
        } else {
            stats(state(), actor).await?
        }
        .0;
        let data = match tab {
            "keys" => keys::list(state(), actor, page()).await?,
            "usage" => history(state(), actor, page()).await?,
            "plans" => credits::subscriptions(state(), actor).await?,
            "orders" => payment::list(state(), actor, page()).await?,
            "accounts" => accounts(state(), page()).await?,
            "users" => users(state(), page()).await?,
            "audit" => {
                operations::logs(
                    state(),
                    Query(operations::Filter {
                        page: screen.page,
                        page_size: Some(50),
                        user_id: None,
                        action: None,
                    }),
                )
                .await?
            }
            _ => return Err(MISSING),
        }
        .0;
        let ctx = views::Context {
            app: &app,
            user,
            tab,
            stats: &metrics["data"],
            me: &me["data"],
            data: &data["data"],
        };
        Ok(response(ctx.render(screen.saved.unwrap_or(false))))
    }
    .await
    .unwrap_or_else(failure)
}

type Fields = HashMap<String, String>;
fn field<'a>(fields: &'a Fields, key: &str) -> Result<&'a str> {
    fields
        .get(key)
        .map(String::as_str)
        .ok_or(bad("Missing field"))
}
fn number<T: std::str::FromStr>(fields: &Fields, key: &str) -> Result<T> {
    field(fields, key)?
        .parse()
        .map_err(|_| bad("Invalid number"))
}
fn signed_form(user: User, op: &str, nonce: &str) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(&user.digest).expect("valid HMAC key");
    mac.update(format!("web:{op}:{nonce}").as_bytes());
    mac
}
fn controls(user: User, op: &str) -> Markup {
    let nonce = format!("{}-{}", now(), uuid::Uuid::new_v4().simple());
    let sig = hex::encode(signed_form(user, op, &nonce).finalize().into_bytes());
    html! {input type="hidden" name="op" value=(op);
    input type="hidden" name="nonce" value=(nonce);
    input type="hidden" name="csrf" value=(sig);}
}
async fn consume(app: &App, user: User, op: &str, form: &Fields) -> Result<()> {
    let nonce = field(form, "nonce")?;
    let ts: i64 = nonce
        .split_once('-')
        .and_then(|(ts, _)| ts.parse().ok())
        .ok_or(FORBIDDEN)?;
    if now().abs_diff(ts) > 3600 {
        return Err(FORBIDDEN);
    }
    let tag = hex::decode(field(form, "csrf")?).map_err(|_| FORBIDDEN)?;
    signed_form(user, op, nonce)
        .verify_slice(&tag)
        .map_err(|_| FORBIDDEN)?;
    let mut tx = app.db.pool.begin().await?;
    query("DELETE FROM submitted_forms WHERE expires<$1")
        .bind(now())
        .execute(&mut *tx)
        .await?;
    let added = query(
        "INSERT INTO submitted_forms(nonce,expires) VALUES($1,$2) ON CONFLICT(nonce) DO NOTHING",
    )
    .bind(nonce)
    .bind(ts + 3600)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    if added == 1 {
        Ok(())
    } else {
        Err(Error(StatusCode::CONFLICT, "Already submitted"))
    }
}
async fn submit(State(app): State<App>, h: HeaderMap, Form(form): Form<Fields>) -> Response {
    execute(&app, &h, &form).await.unwrap_or_else(failure)
}
async fn execute(app: &App, h: &HeaderMap, f: &Fields) -> Result<Response> {
    origin(h)?;
    let user = session(app, h).await?.ok_or(AUTH)?;
    let op = field(f, "op")?;
    consume(app, user, op, f).await?;
    let state = State(app.clone());
    let actor = Extension(user);
    let id = || number::<i64>(f, "id");
    let confirm = || {
        if field(f, "confirm")? == "yes" {
            Ok(())
        } else {
            Err(FORBIDDEN)
        }
    };
    let active = || match field(f, "status")? {
        "active" => Ok(true),
        "inactive" => Ok(false),
        _ => Err(bad("Invalid status")),
    };
    let tab = match op {
        "logout" => {
            let _ = logout(state, actor).await?;
            return set_cookie(h, "");
        }
        "create" => {
            let quota = field(f, "quota")?.trim();
            let rpm = field(f, "rpm")?.trim();
            let body = json!({"name":field(f,"name")?,"group_id":number::<i64>(f,"group_id")?,
                "quota":if quota.is_empty(){0.}else{number::<f64>(f,"quota")?},
                "rpm":if rpm.is_empty(){0}else{number::<i64>(f,"rpm")?}});
            let input = serde_json::from_value(body).map_err(|_| bad("Invalid key settings"))?;
            let result = keys::create(state, actor, Json(input)).await?.0;
            return Ok(response(views::secret(
                &result["data"]["key"],
                "API 密钥",
                "keys",
            )));
        }
        "toggle-key" => {
            let body = json!({"status":if active()?{"active"}else{"inactive"}});
            let _ = keys::update(
                state,
                actor,
                Path(id()?),
                Json(serde_json::from_value(body).map_err(|_| INTERNAL)?),
            )
            .await?;
            "keys"
        }
        "remove-key" => {
            confirm()?;
            let _ = keys::remove(state, actor, Path(id()?)).await?;
            "keys"
        }
        "redeem" => {
            let _ = credits::redeem(
                state,
                actor,
                Json(credits::Code {
                    code: field(f, "code")?.to_owned(),
                }),
            )
            .await?;
            "plans"
        }
        "check-order" | "cancel-order" => {
            let cancel = op == "cancel-order";
            if cancel {
                confirm()?;
            }
            let _ =
                payment::refresh(app.clone(), user, field(f, "order")?.to_owned(), cancel).await?;
            "orders"
        }
        _ if user.id != 1 => return Err(FORBIDDEN),
        "generate" => {
            let result = credits::generate(
                state,
                Json(credits::Batch {
                    r#type: "balance".to_owned(),
                    count: 1,
                    value: number(f, "value")?,
                }),
            )
            .await?
            .0;
            return Ok(response(views::secret(
                &result["data"][0]["code"],
                "余额兑换码",
                "plans",
            )));
        }
        "add" => {
            let input = NewUser {
                email: field(f, "email")?.to_owned(),
                password: field(f, "password")?.to_owned(),
                group_id: number(f, "group_id")?,
                balance: Some(number(f, "balance")?),
                concurrency: None,
            };
            let _ = create_user(state, Json(input)).await?;
            "users"
        }
        "toggle-user" => {
            let status = if active()? { "active" } else { "disabled" };
            let _ = update_user(
                state,
                Path(id()?),
                Json(UpdateUser {
                    status: Some(status.to_owned()),
                    concurrency: None,
                    group_id: None,
                }),
            )
            .await?;
            "users"
        }
        "assign" => {
            confirm()?;
            let uid = number(f, "user_id")?;
            let account = show_user(state.clone(), Path(uid)).await?.0;
            let group = account["data"]["group_id"].as_i64().ok_or(FORBIDDEN)?;
            let _ = credits::assign(
                state,
                Json(credits::Assign {
                    user_id: uid,
                    group_id: group,
                    validity_days: number(f, "validity_days")?,
                    daily_limit: number(f, "daily_limit")?,
                }),
            )
            .await?;
            "users"
        }
        "balance" => {
            confirm()?;
            let _ = credits::balance(
                state,
                Path(number(f, "user_id")?),
                Json(credits::Adjustment {
                    balance: number(f, "balance")?,
                    operation: field(f, "operation")?.to_owned(),
                }),
            )
            .await?;
            "users"
        }
        _ => return Err(MISSING),
    };
    Ok(Redirect::to(&format!("/?tab={tab}&saved=true")).into_response())
}
