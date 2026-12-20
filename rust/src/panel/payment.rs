//! USD balance top-ups. The order, credit ledger and balance commit atomically.
use super::*;
use crate::{
    config::segment,
    stripe::{Intent, Stripe},
};
use axum::body::Bytes;
use uuid::Uuid;

const CONFLICT: Error = Error(StatusCode::CONFLICT, "Order state or amount does not match");
fn provider(app: &App) -> Result<&Stripe> {
    app.stripe.as_ref().ok_or(MISSING)
}

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/payment/config", get(config))
        .route("/payment/checkout-info", get(config))
        .route("/payment/orders", post(create))
        .route("/payment/orders/my", get(list))
        .route("/payment/orders/{id}", get(show))
        .route("/payment/orders/{id}/cancel", post(cancel))
        .route("/payment/orders/verify", post(verify))
}
pub(super) fn admin() -> Router<App> {
    Router::new()
        .route("/admin/payment/orders", get(list))
        .route("/admin/payment/orders/{id}", get(show))
        .route("/admin/payment/orders/{id}/cancel", post(cancel))
        .route("/admin/payment/dashboard", get(dashboard))
}
async fn config(State(app): State<App>) -> Json<Value> {
    success(match &app.stripe {
        None => json!({"enabled":false,"balance_disabled":true}),
        Some(p) => {
            json!({"enabled":true,"balance_disabled":false,"stripe_publishable_key":p.public,
          "currency":"USD","live":p.live,"global_min":usd(p.min),"global_max":usd(p.max),"methods":{"stripe":{"min":usd(p.min),"max":usd(p.max)}}})
        }
    })
}
fn usd(cents: i64) -> f64 {
    cents as f64 / 100.
}
struct Order {
    id: String,
    owner: i64,
    live: bool,
    cents: i64,
    created: i64,
    updated: i64,
    status: String,
    intent: Option<String>,
}
impl Order {
    fn read(row: &AnyRow) -> Result<Self> {
        Ok(Self {
            id: row.try_get("id")?,
            owner: row.try_get("user_id")?,
            live: row.try_get::<i64, _>("live")? != 0,
            cents: row.try_get("cents")?,
            created: row.try_get("created")?,
            updated: row.try_get("updated")?,
            status: row.try_get("status")?,
            intent: row.try_get("intent")?,
        })
    }
    fn view(&self) -> Value {
        json!({"id":self.id,"order_id":self.id,"user_id":self.owner,"live":self.live,
            "amount":usd(self.cents),"pay_amount":usd(self.cents),"amount_cents":self.cents,
            "order_type":"balance","payment_type":"stripe","currency":"USD",
            "created_at":iso(self.created),"updated_at":iso(self.updated),"status":self.status})
    }
    async fn load(db: &Db, owner: i64, id: &str) -> Result<Self> {
        let row = query("SELECT * FROM payment_orders WHERE id=$1 AND (user_id=$2 OR $2=1)")
            .bind(id)
            .bind(owner)
            .fetch_one(&db.pool)
            .await?;
        Self::read(&row)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewOrder {
    payment_type: String,
    order_type: Option<String>,
    amount: serde_json::Number,
}
fn amount(input: &serde_json::Number) -> Result<i64> {
    let raw = input.to_string();
    let (whole, decimal) = raw.split_once('.').unwrap_or((&raw, ""));
    let invalid = bad("Expected a positive USD amount with at most two decimal places");
    if whole.len() > 6
        || decimal.len() > 2
        || !whole
            .bytes()
            .chain(decimal.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return Err(invalid);
    }
    format!("{whole}{decimal:0<2}").parse().map_err(|_| invalid)
}
async fn create(
    State(app): State<App>,
    Extension(user): Extension<User>,
    headers: HeaderMap,
    Json(input): Json<NewOrder>,
) -> Reply {
    let p = provider(&app)?;
    if user.id == 1 {
        return Err(FORBIDDEN);
    }
    app.throttle(&format!("payment:{}", user.id), 30).await?;
    let cents = amount(&input.amount)?;
    if input.payment_type != "stripe"
        || input.order_type.is_some_and(|s| s != "balance")
        || !(p.min..=p.max).contains(&cents)
    {
        return Err(bad("Unsupported payment type or amount"));
    }
    let idem = headers
        .get("idempotency-key")
        .and_then(|h| h.to_str().ok())
        .filter(|s| segment(s))
        .ok_or(bad("Supply a unique Idempotency-Key"))?;
    // Bind the retry key to its owner and amount before any external call.
    let mut tx = app.db.pool.begin().await?;
    app.db.lock_user(&mut tx, user.id).await?;
    let row = query("SELECT * FROM payment_orders WHERE user_id=$1 AND idem=$2")
        .bind(user.id)
        .bind(idem)
        .fetch_optional(&mut *tx)
        .await?;
    let order = if let Some(row) = row {
        let order = Order::read(&row)?;
        if order.cents != cents || order.live != p.live {
            return Err(CONFLICT);
        }
        order
    } else {
        let recent: i64 =
            query_scalar("SELECT count(*) FROM payment_orders WHERE user_id=$1 AND created>$2")
                .bind(user.id)
                .bind(now() - 3600)
                .fetch_one(&mut *tx)
                .await?;
        if recent >= 20 {
            return Err(BUSY);
        }
        let id = format!("sub_{}", Uuid::new_v4().simple());
        let row = query(
            "INSERT INTO payment_orders(id,user_id,idem,live,cents,created,updated,status)
        VALUES($1,$2,$3,$4,$5,$6,$6,'creating') RETURNING *",
        )
        .bind(&id)
        .bind(user.id)
        .bind(idem)
        .bind(i64::from(p.live))
        .bind(cents)
        .bind(now())
        .fetch_one(&mut *tx)
        .await?;
        audit(
            &mut tx,
            user.id,
            user.id,
            "order.created",
            json!({"id":id,"cents":cents,"live":p.live}),
        )
        .await?;
        Order::read(&row)?
    };
    tx.commit().await?;
    let pi = match order.status.as_str() {
        "creating" if now() - order.created < 23 * 3600 => {
            let pi = p.create(&order.id, cents).await?;
            if !pi.matches(&order.id, cents, p.live) {
                return Err(UPSTREAM);
            }
            query("UPDATE payment_orders SET status='pending',intent=$1,updated=$2 WHERE id=$3 AND status='creating'")
                .bind(&pi.id).bind(now()).bind(&order.id).execute(&app.db.pool).await?;
            pi
        }
        "creating" => return Err(CONFLICT),
        "pending" => {
            p.fetch(order.intent.as_deref().ok_or(INTERNAL)?, false)
                .await?
        }
        _ => return Ok(success(order.view())),
    };
    let current = settle(&app, &order.id, &pi).await?;
    let mut response = current.view();
    if current.status == "pending" {
        response["client_secret"] = json!(pi.client_secret.ok_or(UPSTREAM)?);
        response["stripe_publishable_key"] = json!(p.public);
    }
    Ok(success(response))
}
async fn settle(app: &App, id: &str, pi: &Intent) -> Result<Order> {
    let stripe = provider(app)?;
    let order = Order::load(&app.db, 1, id).await?;
    if order.live != stripe.live
        || !pi.matches(id, order.cents, stripe.live)
        || order.intent.as_deref() != Some(pi.id.as_str())
    {
        return Err(CONFLICT);
    }
    let status = match pi.status.as_str() {
        "succeeded" if pi.amount_received == order.cents => "paid",
        "succeeded" => return Err(CONFLICT),
        "canceled" => "canceled",
        _ => return Ok(order),
    };
    let mut tx = app.db.pool.begin().await?;
    app.db.lock_user(&mut tx, order.owner).await?;
    let changed=query("UPDATE payment_orders SET status=$1,updated=$2 WHERE id=$3 AND intent=$4 AND status='pending'")
        .bind(status).bind(now()).bind(id).bind(&pi.id).execute(&mut *tx).await?.rows_affected();
    if changed == 1 {
        if status == "paid" {
            query("INSERT INTO payment_credits(order_id,intent,user_id,cents,created) VALUES($1,$2,$3,$4,$5)")
                .bind(id).bind(&pi.id).bind(order.owner).bind(order.cents).bind(now()).execute(&mut *tx).await?;
            let credit = order.cents * 10_000;
            let updated = query("UPDATE users SET balance=balance+$1 WHERE id=$2 AND balance<=$3")
                .bind(credit)
                .bind(order.owner)
                .bind(micros(1e9) - credit)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            if updated != 1 {
                return Err(CONFLICT);
            }
        }
        audit(
            &mut tx,
            0,
            order.owner,
            if status == "paid" {
                "order.paid"
            } else {
                "order.canceled"
            },
            json!({"id":id,"cents":order.cents,"live":order.live}),
        )
        .await?;
    }
    tx.commit().await?;
    let current = Order::load(&app.db, 1, id).await?;
    if current.status != status {
        return Err(CONFLICT);
    }
    Ok(current)
}

pub(super) async fn refresh(app: App, user: User, id: String, cancel: bool) -> Reply {
    let p = provider(&app)?;
    app.throttle(&format!("payment:{}", user.id), 30).await?;
    let order = Order::load(&app.db, user.id, &id).await?;
    if order.live != p.live {
        return Err(CONFLICT);
    }
    if order.status != "pending" {
        if cancel && order.status != "canceled" {
            return Err(CONFLICT);
        }
        return Ok(success(order.view()));
    }
    let intent = p
        .fetch(order.intent.as_deref().ok_or(CONFLICT)?, cancel)
        .await?;
    let updated = settle(&app, &id, &intent).await?;
    if cancel && updated.status != "canceled" {
        return Err(CONFLICT);
    }
    Ok(success(updated.view()))
}
#[derive(Deserialize)]
struct Verify {
    order_id: String,
}
async fn verify(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Json(input): Json<Verify>,
) -> Reply {
    refresh(app, user, input.order_id, false).await
}
async fn cancel(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> Reply {
    refresh(app, user, id, true).await
}
async fn show(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> Reply {
    Ok(success(Order::load(&app.db, user.id, &id).await?.view()))
}
pub(super) async fn list(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(page): Query<Page>,
) -> Reply {
    let owner = user.id;
    let total = query_scalar("SELECT count(*) FROM payment_orders WHERE user_id=$1 OR $1=1")
        .bind(owner)
        .fetch_one(&app.db.pool)
        .await?;
    let rows=query("SELECT * FROM payment_orders WHERE user_id=$1 OR $1=1 ORDER BY created DESC,id DESC LIMIT $2 OFFSET $3")
        .bind(owner).bind(page.size()).bind(page.offset()).fetch_all(&app.db.pool).await?;
    Ok(page.reply(
        rows.iter()
            .map(|r| Ok(Order::read(r)?.view()))
            .collect::<Result<_>>()?,
        total,
    ))
}
async fn dashboard(State(app): State<App>) -> Reply {
    let (n, paid, cents, pending): (i64, i64, i64, i64) = query_as(
        "SELECT count(*), count(*) FILTER(WHERE status='paid'),
        CAST(COALESCE(sum(cents) FILTER(WHERE status='paid'),0) AS BIGINT),
        count(*) FILTER(WHERE status IN ('creating','pending')) FROM payment_orders",
    )
    .fetch_one(&app.db.pool)
    .await?;
    Ok(success(
        json!({"total_orders":n,"paid_orders":paid,"pending_orders":pending,"paid_amount":usd(cents),"currency":"USD"}),
    ))
}

pub(super) async fn webhook(State(app): State<App>, headers: HeaderMap, body: Bytes) -> Reply {
    let p = provider(&app)?;
    let sig = headers
        .get("stripe-signature")
        .and_then(|s| s.to_str().ok())
        .ok_or(AUTH)?;
    p.verify(sig, &body)?;
    let event: Value = serde_json::from_slice(&body).map_err(|_| bad("Invalid event"))?;
    let status = match event["type"].as_str() {
        Some("payment_intent.succeeded") => "succeeded",
        Some("payment_intent.canceled") => "canceled",
        _ => return Ok(success(Value::Null)),
    };
    if event["livemode"] != p.live {
        return Err(CONFLICT);
    }
    let pi: Intent = serde_json::from_value(event["data"]["object"].clone())
        .map_err(|_| bad("Invalid payment intent"))?;
    if pi.status != status {
        return Err(CONFLICT);
    }
    if let Some(id) = pi.order().filter(|id| id.starts_with("sub_")) {
        settle(&app, id, &pi).await?;
    }
    Ok(success(Value::Null))
}
