use crate::{
    App,
    db::*,
    error::*,
    usage::{dollars, micros},
};
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier, password_hash::SaltString};
use axum::{
    Extension, Json, Router,
    extract::{ConnectInfo, DefaultBodyLimit, Path, Query, Request, State},
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::Response,
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{AnyConnection, Row, any::AnyRow, query, query_as, query_scalar};

use subtle::ConstantTimeEq;

mod credits;
mod keys;
mod operations;
mod payment;
pub(crate) mod web;

pub fn routes(app: App) -> Router<App> {
    let protected = Router::new()
        .route("/auth/me", get(profile))
        .route("/auth/logout", post(logout))
        .route("/user/profile", get(profile))
        .route("/groups/available", get(groups))
        .route("/groups/rates", get(rates))
        .route("/keys", get(keys::list).post(keys::create))
        .route(
            "/keys/{id}",
            get(keys::show).put(keys::update).delete(keys::remove),
        )
        .route("/usage", get(history))
        .route("/usage/stats", get(stats))
        .route("/usage/dashboard/stats", get(stats))
        .route("/subscriptions", get(credits::subscriptions))
        .route("/subscriptions/active", get(credits::active))
        .route("/redeem", post(credits::redeem))
        .route("/redeem/history", get(credits::history))
        .merge(payment::routes())
        .merge(admin_routes())
        .route_layer(middleware::from_fn_with_state(app, authenticate));
    protected
        .route("/auth/login", post(login))
        .route("/payment/webhook/stripe", post(payment::webhook))
        .layer(DefaultBodyLimit::max(64 * 1024))
}
async fn require_admin(
    Extension(user): Extension<User>,
    req: Request,
    next: Next,
) -> Result<Response> {
    if user.id != 1 {
        return Err(FORBIDDEN);
    }
    Ok(next.run(req).await)
}
fn admin_routes() -> Router<App> {
    Router::new()
        .route("/admin/users", get(users).post(create_user))
        .route("/admin/users/{id}", get(show_user).put(update_user))
        .route("/admin/users/{id}/balance", post(credits::balance))
        .route("/admin/accounts", get(accounts))
        .route("/admin/groups/all", get(groups))
        .route("/admin/redeem-codes/generate", post(credits::generate))
        .route("/admin/subscriptions/assign", post(credits::assign))
        .merge(payment::admin())
        .merge(operations::routes())
        .route_layer(middleware::from_fn(require_admin))
}

#[derive(Clone, Copy)]
struct User {
    id: i64,
    group: Option<i64>,
    digest: [u8; 32],
}
impl User {
    fn allows(self, group: i64) -> bool {
        self.group.is_none_or(|id| id == group)
    }
}

async fn authenticate(State(app): State<App>, mut req: Request, next: Next) -> Result<Response> {
    let headers = req.headers();
    let secret = bearer(headers)
        .or_else(|| headers.get("x-admin-key")?.to_str().ok())
        .ok_or(AUTH)?;
    let digest = hash(secret);
    let user = if bool::from(digest.ct_eq(&app.admin)) {
        User {
            id: 1,
            group: None,
            digest,
        }
    } else {
        let (id, group) = query_as(
            "SELECT u.id,u.group_id FROM sessions s JOIN users u ON u.id=s.user_id
            WHERE s.digest=$1 AND s.expires>$2 AND u.active=1 AND u.id<>1",
        )
        .bind(digest.to_vec())
        .bind(now())
        .fetch_optional(&app.db.pool)
        .await?
        .ok_or(AUTH)?;
        User { id, group, digest }
    };
    req.extensions_mut().insert(user);
    Ok(next.run(req).await)
}
fn bearer(headers: &HeaderMap) -> Option<&str> {
    let (scheme, secret) = headers
        .get("authorization")?
        .to_str()
        .ok()?
        .split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then_some(secret.trim())
}
fn success(data: Value) -> Json<Value> {
    Json(json!({"code":0,"message":"success","data":data}))
}
type Reply = Result<Json<Value>>;

#[derive(Deserialize)]
struct Page {
    page: Option<i64>,
    page_size: Option<i64>,
}
impl Page {
    fn size(&self) -> i64 {
        self.page_size.unwrap_or(20).clamp(1, 100)
    }
    fn number(&self) -> i64 {
        self.page.unwrap_or(1).clamp(1, 1_000_000)
    }
    fn offset(&self) -> i64 {
        (self.number() - 1) * self.size()
    }
    fn reply(&self, items: Vec<Value>, total: i64) -> Json<Value> {
        success(
            json!({"items":items,"total":total,"page":self.number(),"page_size":self.size(),"pages":((total+self.size()-1)/self.size()).max(1)}),
        )
    }
}
fn user_row(r: &AnyRow) -> Result<Value> {
    let id = r.try_get::<i64, _>(0)?;
    Ok(json!({
        "id":id,"email":r.try_get::<String,_>(1)?,"role":if id==1{"admin"}else{"user"},
        "status":if r.try_get::<i64,_>(2)?==1{"active"}else{"disabled"},
        "balance":dollars(r.try_get(3)?),"concurrency":r.try_get::<i64,_>(4)?,"group_id":r.try_get::<Option<i64>,_>(5)?
    }))
}
async fn user_data(c: &mut AnyConnection, id: i64) -> Result<Value> {
    user_row(
        &query("SELECT id,email,active,balance,concurrency,group_id FROM users WHERE id=$1")
            .bind(id)
            .fetch_one(c)
            .await?,
    )
}

#[derive(Deserialize)]
struct Login {
    email: String,
    password: String,
}
async fn login(
    State(app): State<App>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Json(input): Json<Login>,
) -> Reply {
    let ip = addr.ip().to_canonical();
    app.throttle(&format!("login:{ip}"), 60).await?;
    if input.email.len() > 254 || input.password.len() > 512 {
        return Err(AUTH);
    }
    app.throttle(
        &format!("login:{ip}:{}", input.email.trim().to_lowercase()),
        10,
    )
    .await?;
    let permit = app.hashing.clone().try_acquire_owned().map_err(|_| BUSY)?;
    let (id, encoded): (i64, String) = query_as(
        "SELECT id,password FROM users WHERE lower(email)=$1 AND active=1 AND password IS NOT NULL",
    )
    .bind(input.email.trim().to_lowercase())
    .fetch_optional(&app.db.pool)
    .await?
    .ok_or(AUTH)?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let parsed = PasswordHash::new(&encoded).map_err(|_| INTERNAL)?;
        Argon2::default()
            .verify_password(input.password.as_bytes(), &parsed)
            .map_err(|_| AUTH)
    })
    .await
    .map_err(|_| INTERNAL)??;
    let secret = token("session-");
    let mut tx = app.db.pool.begin().await?;
    app.db.lock_user(&mut tx, id).await?;
    let user = user_data(&mut tx, id).await?;
    if user["status"] != "active" {
        return Err(AUTH);
    }
    query("DELETE FROM sessions WHERE expires<=$1")
        .bind(now())
        .execute(&mut *tx)
        .await?;
    query("INSERT INTO sessions(digest,user_id,expires) VALUES($1,$2,$3)")
        .bind(hash(&secret).to_vec())
        .bind(id)
        .bind(now() + 86400)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(success(
        json!({"access_token":secret,"token_type":"Bearer","expires_in":86400,"user":user}),
    ))
}
async fn profile(State(app): State<App>, Extension(user): Extension<User>) -> Reply {
    show_user(State(app), Path(user.id)).await
}
async fn logout(State(app): State<App>, Extension(user): Extension<User>) -> Reply {
    query("DELETE FROM sessions WHERE digest=$1")
        .bind(user.digest.to_vec())
        .execute(&app.db.pool)
        .await?;
    Ok(success(Value::Null))
}
async fn users(State(app): State<App>, Query(page): Query<Page>) -> Reply {
    let n = query_scalar("SELECT count(*) FROM users")
        .fetch_one(&app.db.pool)
        .await?;
    let rows=query("SELECT id,email,active,balance,concurrency,group_id FROM users ORDER BY id DESC LIMIT $1 OFFSET $2")
        .bind(page.size()).bind(page.offset()).fetch_all(&app.db.pool).await?;
    Ok(page.reply(rows.iter().map(user_row).collect::<Result<_>>()?, n))
}
async fn show_user(State(app): State<App>, Path(id): Path<i64>) -> Reply {
    let mut conn = app.db.pool.acquire().await?;
    Ok(success(user_data(&mut conn, id).await?))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewUser {
    email: String,
    password: String,
    balance: Option<f64>,
    concurrency: Option<i64>,
    group_id: i64,
}
async fn create_user(State(app): State<App>, Json(input): Json<NewUser>) -> Reply {
    let email = input.email.trim().to_lowercase();
    let slots = input.concurrency.unwrap_or(4);
    let balance = input.balance.unwrap_or_default();
    if !email
        .split_once('@')
        .is_some_and(|(a, b)| !a.is_empty() && !b.is_empty() && !b.contains('@'))
        || email.chars().any(char::is_whitespace)
        || email.len() > 254
        || !(10..=512).contains(&input.password.len())
        || !(1..=10000).contains(&slots)
        || !(0.0..=1e9).contains(&balance)
        || app.config.group(input.group_id).is_none()
    {
        return Err(bad(
            "Check email, password length (10-512 bytes), balance, group and concurrency",
        ));
    }
    let permit = app.hashing.clone().try_acquire_owned().map_err(|_| BUSY)?;
    let encoded = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let salt = SaltString::encode_b64(uuid::Uuid::new_v4().as_bytes()).map_err(|_| INTERNAL)?;
        Argon2::default()
            .hash_password(input.password.as_bytes(), &salt)
            .map(|h| h.to_string())
            .map_err(|_| INTERNAL)
    })
    .await
    .map_err(|_| INTERNAL)??;
    let mut tx = app.db.pool.begin().await?;
    let id = query_scalar(
        "INSERT INTO users(email,password,balance,concurrency,group_id)
        VALUES($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING RETURNING id",
    )
    .bind(email)
    .bind(encoded)
    .bind(micros(balance))
    .bind(slots)
    .bind(input.group_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Error(StatusCode::CONFLICT, "Email already exists"))?;
    let data = user_data(&mut tx, id).await?;
    audit(&mut tx,1,id,"user.created",json!({"initial_balance":balance,"group_id":data["group_id"],"concurrency":data["concurrency"]})).await?;
    tx.commit().await?;
    Ok(success(data))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateUser {
    status: Option<String>,
    concurrency: Option<i64>,
    group_id: Option<i64>,
}
async fn update_user(
    State(app): State<App>,
    Path(id): Path<i64>,
    Json(input): Json<UpdateUser>,
) -> Reply {
    if id == 1
        || input
            .group_id
            .is_some_and(|i| app.config.group(i).is_none())
        || input.concurrency.is_some_and(|n| !(1..=10000).contains(&n))
    {
        return Err(bad("Invalid user, group or concurrency"));
    }
    let active = match input.status.as_deref() {
        Some("active") => Some(true),
        Some("disabled") => Some(false),
        None => None,
        _ => return Err(bad("Invalid status")),
    };
    let mut tx = app.db.pool.begin().await?;
    query(
        "UPDATE users SET active=COALESCE($1,active),concurrency=COALESCE($2,concurrency),
        group_id=COALESCE($3,group_id) WHERE id=$4",
    )
    .bind(active.map(i64::from))
    .bind(input.concurrency)
    .bind(input.group_id)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    if active == Some(false) {
        query("DELETE FROM sessions WHERE user_id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    let data = user_data(&mut tx, id).await?;
    audit(&mut tx,1,id,"user.updated",json!({"status":data["status"],"group_id":data["group_id"],"concurrency":data["concurrency"]})).await?;
    tx.commit().await?;
    Ok(success(data))
}
async fn groups(State(app): State<App>, Extension(user): Extension<User>) -> Json<Value> {
    success(json!(
        app.config
            .groups
            .iter()
            .filter(|g| user.allows(g.id))
            .collect::<Vec<_>>()
    ))
}
async fn rates(State(app): State<App>, Extension(user): Extension<User>) -> Json<Value> {
    let mut map = json!({});
    for g in &app.config.groups {
        if user.allows(g.id) {
            map[g.id.to_string()] = json!(g.rate_multiplier);
        }
    }
    success(map)
}
async fn accounts(State(app): State<App>, Query(page): Query<Page>) -> Reply {
    let mut rows = Vec::new();
    for (i, a) in app
        .config
        .accounts
        .iter()
        .enumerate()
        .skip(page.offset() as usize)
        .take(page.size() as usize)
    {
        let (active, until) = app.account_status(i).await?;
        let status = if app.pool[i].expires.is_some_and(|t| t <= now()) {
            "expired"
        } else if until > now() {
            "cooldown"
        } else {
            "active"
        };
        rows.push(
            json!({"id":i+1,"name":a.name,"platform":a.platform,"group_ids":a.groups,
            "models":a.models.keys().collect::<Vec<_>>(),"concurrency":a.concurrency,
            "in_flight":active,"status":status,"retry_at":until}),
        );
    }
    Ok(page.reply(rows, app.config.accounts.len() as i64))
}
async fn history(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(page): Query<Page>,
) -> Reply {
    let n = query_scalar("SELECT count(*) FROM requests WHERE user_id=$1")
        .bind(user.id)
        .fetch_one(&app.db.pool)
        .await?;
    let rows = query(
        "SELECT id,key_id,model,started,duration_ms,status,input,output,cache_read,cache_write,cost
        FROM requests WHERE user_id=$1 ORDER BY id DESC LIMIT $2 OFFSET $3",
    )
    .bind(user.id)
    .bind(page.size())
    .bind(page.offset())
    .fetch_all(&app.db.pool)
    .await?;
    let items=rows.into_iter().map(|r|{
        let get=|i:usize|r.try_get::<i64,_>(i);
        Ok(json!({
            "id":get(0)?,"api_key_id":get(1)?,"model":r.try_get::<String,_>(2)?,"created_at":iso(get(3)?),
            "duration_ms":r.try_get::<Option<i64>,_>(4)?,"status":get(5)?,"input_tokens":get(6)?,
            "output_tokens":get(7)?,"cache_read_tokens":get(8)?,"cache_creation_tokens":get(9)?,"actual_cost":dollars(get(10)?)
        }))
    }).collect::<Result<Vec<_>>>()?;
    Ok(page.reply(items, n))
}
async fn stats(State(app): State<App>, Extension(user): Extension<User>) -> Reply {
    let (requests,tokens,cost,today):(i64,i64,i64,i64)=query_as(
        "SELECT count(*),CAST(COALESCE(sum(input+output+cache_read+cache_write),0) AS BIGINT),
            CAST(COALESCE(sum(cost),0) AS BIGINT),count(*) FILTER(WHERE started>=$2)
         FROM requests WHERE user_id=$1 AND (status BETWEEN 200 AND 299 OR (status IN (499,502) AND cost>0))")
        .bind(user.id).bind(now()/86400*86400).fetch_one(&app.db.pool).await?;
    Ok(success(
        json!({"total_requests":requests,"total_tokens":tokens,"total_actual_cost":dollars(cost),"today_requests":today}),
    ))
}

async fn audit(
    tx: &mut AnyConnection,
    actor: i64,
    subject: i64,
    action: &str,
    details: Value,
) -> Result<()> {
    query("INSERT INTO audit_events(id,actor,subject,action,details,created) VALUES($1,$2,$3,$4,$5,$6)")
        .bind(uuid::Uuid::new_v4().to_string()).bind(actor).bind(subject).bind(action)
        .bind(details.to_string()).bind(now()).execute(tx).await?;
    Ok(())
}
