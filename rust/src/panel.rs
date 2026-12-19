use crate::{
    App,
    db::*,
    error::*,
    usage::{dollars, micros},
};
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier, password_hash::SaltString};
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::Response,
    routing::{get, post},
};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use subtle::ConstantTimeEq;

mod credits;
mod keys;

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
        .merge(admin_routes())
        .route_layer(middleware::from_fn_with_state(app, authenticate));
    protected
        .route("/auth/login", post(login))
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
        app.db
            .run(move |db| {
                db.query_row(
                    "SELECT u.id,u.group_id FROM sessions s JOIN users u ON u.id=s.user_id
                WHERE s.digest=? AND s.expires>unixepoch() AND u.active=1",
                    [digest],
                    |r| {
                        Ok(User {
                            id: r.get(0)?,
                            group: r.get(1)?,
                            digest,
                        })
                    },
                )
                .optional()?
                .ok_or(AUTH)
            })
            .await?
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
fn user_row(r: &Row<'_>) -> rusqlite::Result<Value> {
    let id = r.get::<_, i64>(0)?;
    Ok(
        json!({"id":id,"email":r.get::<_,String>(1)?,"role":if id==1{"admin"}else{"user"},"status":if r.get::<_,bool>(2)?{"active"}else{"disabled"},"balance":dollars(r.get(3)?),"concurrency":r.get::<_,i64>(4)?,"group_id":r.get::<_,Option<i64>>(5)?}),
    )
}
fn user_data(c: &Connection, id: i64) -> Result<Value> {
    Ok(c.query_row(
        "SELECT id,email,active,balance,concurrency,group_id FROM users WHERE id=?",
        [id],
        user_row,
    )?)
}

#[derive(Deserialize)]
struct Login {
    email: String,
    password: String,
}
async fn login(State(app): State<App>, Json(input): Json<Login>) -> Reply {
    if input.email.len() > 254 || input.password.len() > 512 {
        return Err(AUTH);
    }
    let permit = app.hashing.clone().try_acquire_owned().map_err(|_| BUSY)?;
    let (id, encoded): (i64, String) = app
        .db
        .run(move |db| {
            db.query_row(
                "SELECT id,password FROM users WHERE email=? AND active=1 AND password IS NOT NULL",
                [input.email.trim()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .ok_or(AUTH)
        })
        .await?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let parsed = PasswordHash::new(&encoded).map_err(|_| INTERNAL)?;
        Argon2::default()
            .verify_password(input.password.as_bytes(), &parsed)
            .map_err(|_| AUTH)
    })
    .await
    .map_err(|_| INTERNAL)??;
    let data=app.db.run(move |db| {
        let secret=token("session-");
        db.execute("DELETE FROM sessions WHERE expires<=unixepoch()",[])?;
        db.execute("INSERT INTO sessions(digest,user_id,expires) VALUES(?,?,unixepoch()+86400)",params![hash(&secret),id])?;
        Ok(json!({"access_token":secret,"token_type":"Bearer","expires_in":86400,"user":user_data(db,id)?}))
    }).await?;
    Ok(success(data))
}
async fn profile(State(app): State<App>, Extension(user): Extension<User>) -> Reply {
    Ok(success(app.db.run(move |c| user_data(c, user.id)).await?))
}
async fn logout(State(app): State<App>, Extension(user): Extension<User>) -> Reply {
    app.db
        .run(move |c| {
            c.execute("DELETE FROM sessions WHERE digest=?", [user.digest])?;
            Ok(())
        })
        .await?;
    Ok(success(Value::Null))
}
async fn users(State(app): State<App>, Query(page): Query<Page>) -> Reply {
    app.db
        .run(move |db| {
            let n = db.query_row("SELECT count(*) FROM users", [], |r| r.get(0))?;
            let mut stmt = db.prepare(
                "SELECT id,email,active,balance,concurrency,group_id FROM users ORDER BY id
            DESC LIMIT ? OFFSET ?",
            )?;
            let items = stmt
                .query_map(params![page.size(), page.offset()], user_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(page.reply(items, n))
        })
        .await
}
async fn show_user(State(app): State<App>, Path(id): Path<i64>) -> Reply {
    Ok(success(app.db.run(move |c| user_data(c, id)).await?))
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
    Ok(success(
        app.db
            .run(move |db| {
                let n = db.execute(
                    "INSERT OR IGNORE INTO users(email,password,balance,concurrency,group_id)
            VALUES(?,?,?,?,?)",
                    params![email, encoded, micros(balance), slots, input.group_id],
                )?;
                if n == 0 {
                    return Err(Error(StatusCode::CONFLICT, "Email already exists"));
                }
                user_data(db, db.last_insert_rowid())
            })
            .await?,
    ))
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
    Ok(success(app.db.run(move |db| {
        let tx=db.transaction()?;
        tx.execute("UPDATE users SET
            active=COALESCE(?,active),concurrency=COALESCE(?,concurrency),group_id=COALESCE(?,group_id)
            WHERE id=?",params![active,input.concurrency,input.group_id,id])?;
        if active==Some(false){tx.execute("DELETE FROM sessions WHERE user_id=?",[id])?;}
        let data=user_data(&tx,id)?;
        tx.commit()?;
        Ok(data)
    }).await?))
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
async fn accounts(State(app): State<App>, Query(page): Query<Page>) -> Json<Value> {
    let rows=app.config.accounts.iter().zip(&app.pool).enumerate().skip(page.offset() as usize).take(page.size() as usize).map(|(i,(a,p))| {
        let until=p.retry_at.load(Ordering::Relaxed);
        json!({"id":i+1,"name":a.name,"platform":a.platform,"group_ids":a.groups,"models":a.models.keys().collect::<Vec<_>>(),"concurrency":a.concurrency,"in_flight":a.concurrency-p.slots.available_permits(),"status":if p.expires.is_some_and(|t|t<=now()){"expired"}else if until>now(){"cooldown"}else{"active"},"retry_at":until})
    }).collect();
    page.reply(rows, app.config.accounts.len() as i64)
}
async fn history(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(page): Query<Page>,
) -> Reply {
    app.db.run(move |db| {
        let n=db.query_row("SELECT count(*) FROM requests WHERE user_id=?",[user.id],|r|r.get(0))?;
        let mut stmt=db.prepare("SELECT
            id,key_id,model,started,duration_ms,status,input,output,cache_read,cache_write,cost
            FROM requests WHERE user_id=? ORDER BY id DESC LIMIT ? OFFSET ?")?;
        let rows=stmt.query_map(params![user.id,page.size(),page.offset()],|r| {
            let get=|i|r.get::<_,i64>(i);
            Ok(json!({"id":get(0)?,"api_key_id":get(1)?,"model":r.get::<_,String>(2)?,"created_at":iso(get(3)?),"duration_ms":r.get::<_,Option<i64>>(4)?,"status":get(5)?,"input_tokens":get(6)?,"output_tokens":get(7)?,"cache_read_tokens":get(8)?,"cache_creation_tokens":get(9)?,"actual_cost":dollars(get(10)?)}))
        })?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(page.reply(rows,n))
    }).await
}
async fn stats(State(app): State<App>, Extension(user): Extension<User>) -> Reply {
    app.db.run(move |db| {
        let data=db.query_row("SELECT
            count(*),total(input+output+cache_read+cache_write),total(cost),count(*)
            FILTER(WHERE started>=unixepoch('now','start of day')) FROM requests WHERE
            user_id=? AND (status BETWEEN 200 AND 299 OR (status IN (499,502) AND cost>0))",[user.id],|r| {
            Ok(json!({"total_requests":r.get::<_,i64>(0)?,"total_tokens":r.get::<_,f64>(1)? as i64,"total_actual_cost":dollars(r.get::<_,f64>(2)? as i64),"today_requests":r.get::<_,i64>(3)?}))
        })?;
        Ok(success(data))
    }).await
}
