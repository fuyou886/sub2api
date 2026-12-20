use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Adjustment {
    pub(super) operation: String,
    pub(super) balance: f64,
}
pub(super) async fn balance(
    State(app): State<App>,
    Path(id): Path<i64>,
    Json(input): Json<Adjustment>,
) -> Reply {
    if !(0.0..=1e9).contains(&input.balance) || id <= 1 {
        return Err(bad("Invalid amount or user"));
    }
    let mut tx = app.db.pool.begin().await?;
    app.db.lock_user(&mut tx, id).await?;
    let amount = micros(input.balance);
    let old: i64 = query_scalar("SELECT balance FROM users WHERE id=$1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    let new = match input.operation.as_str() {
        "set" => amount,
        "add" => old + amount,
        "subtract" if old >= amount => old - amount,
        _ => return Err(bad("Invalid operation or insufficient balance")),
    };
    if new > micros(1e9) {
        return Err(bad("Balance limit reached"));
    }
    query("UPDATE users SET balance=$1 WHERE id=$2")
        .bind(new)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let data = user_data(&mut tx, id).await?;
    audit(
        &mut tx,
        1,
        id,
        "balance.adjusted",
        json!({"before":dollars(old),"after":dollars(new),"operation":input.operation}),
    )
    .await?;
    tx.commit().await?;
    Ok(success(data))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Assign {
    pub(super) user_id: i64,
    pub(super) group_id: i64,
    pub(super) validity_days: i64,
    #[serde(default)]
    pub(super) daily_limit: f64,
}
pub(super) async fn assign(State(app): State<App>, Json(input): Json<Assign>) -> Reply {
    if app.config.group(input.group_id).is_none()
        || !(1..=36500).contains(&input.validity_days)
        || !(0.0..=1e9).contains(&input.daily_limit)
    {
        return Err(bad("Invalid subscription"));
    }
    let expires = now() + input.validity_days * 86400;
    let mut tx = app.db.pool.begin().await?;
    app.db.lock_user(&mut tx, input.user_id).await?;
    let group: i64 = query_scalar("SELECT group_id FROM users WHERE id=$1 AND id<>1")
        .bind(input.user_id)
        .fetch_one(&mut *tx)
        .await?;
    if group != input.group_id {
        return Err(bad("User belongs to another group"));
    }
    query("INSERT INTO subscriptions(user_id,group_id,expires,daily_limit) VALUES($1,$2,$3,$4)
            ON CONFLICT(user_id,group_id) DO UPDATE SET expires=excluded.expires,daily_limit=excluded.daily_limit")
        .bind(input.user_id).bind(group).bind(expires).bind(micros(input.daily_limit)).execute(&mut *tx).await?;
    audit(
        &mut tx,
        1,
        input.user_id,
        "subscription.assigned",
        json!({"group_id":group,"expires":iso(expires),"daily_limit":input.daily_limit}),
    )
    .await?;
    tx.commit().await?;
    Ok(success(
        json!({"user_id":input.user_id,"group_id":group,"expires_at":iso(expires),"daily_limit":input.daily_limit}),
    ))
}
pub(super) async fn subscriptions(
    State(app): State<App>,
    Extension(user): Extension<User>,
) -> Reply {
    plans(app, user, false).await
}
pub(super) async fn active(State(app): State<App>, Extension(user): Extension<User>) -> Reply {
    plans(app, user, true).await
}
async fn plans(app: App, user: User, active: bool) -> Reply {
    let rows:Vec<(i64,i64,i64,i64)>=query_as(
        "SELECT group_id,expires,daily_limit,CAST(COALESCE((SELECT sum(cost) FROM requests r
            WHERE r.user_id=s.user_id AND r.group_id=s.group_id AND r.subscription=1 AND started>=$2),0) AS BIGINT)
         FROM subscriptions s WHERE user_id=$1 AND expires>$3")
        .bind(user.id).bind(now()/86400*86400).bind(if active{now()}else{0}).fetch_all(&app.db.pool).await?;
    Ok(success(Value::Array(rows.into_iter().map(|(g,expires,limit,used)|json!({
        "user_id":user.id,"group_id":g,"status":if expires>now(){"active"}else{"expired"},
        "expires_at":iso(expires),"daily_limit":dollars(limit),"daily_usage":dollars(used)
    })).collect())))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Batch {
    pub(super) count: u32,
    pub(super) r#type: String,
    pub(super) value: f64,
}
pub(super) async fn generate(State(app): State<App>, Json(input): Json<Batch>) -> Reply {
    if !(1..=100).contains(&input.count)
        || input.r#type != "balance"
        || !(1e-6..=1e9).contains(&input.value)
    {
        return Err(bad("Expected 1–100 balance codes with a positive value"));
    }
    let mut tx = app.db.pool.begin().await?;
    let mut items = vec![];
    for _ in 0..input.count {
        let code = token("sub-");
        query("INSERT INTO redeem_codes(digest,amount) VALUES($1,$2)")
            .bind(hash(&code).to_vec())
            .bind(micros(input.value))
            .execute(&mut *tx)
            .await?;
        items.push(json!({"code":code,"value":input.value,"type":"balance"}));
    }
    audit(
        &mut tx,
        1,
        1,
        "codes.generated",
        json!({"quantity":input.count,"value":input.value}),
    )
    .await?;
    tx.commit().await?;
    Ok(success(json!(items)))
}
#[derive(Deserialize)]
pub(super) struct Code {
    pub(super) code: String,
}
pub(super) async fn redeem(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Json(input): Json<Code>,
) -> Reply {
    app.throttle(&format!("redeem:{}", user.id), 20).await?;
    let mut tx = app.db.pool.begin().await?;
    app.db.lock_user(&mut tx, user.id).await?;
    let amount:i64=query_scalar("UPDATE redeem_codes SET redeemed_by=$1,redeemed_at=$2 WHERE digest=$3 AND redeemed_by IS NULL RETURNING amount")
        .bind(user.id).bind(now()).bind(hash(input.code.trim()).to_vec())
        .fetch_optional(&mut *tx).await?.ok_or(bad("Invalid or used code"))?;
    if query("UPDATE users SET balance=balance+$1 WHERE id=$2 AND balance+$1<=$3")
        .bind(amount)
        .bind(user.id)
        .bind(micros(1e9))
        .execute(&mut *tx)
        .await?
        .rows_affected()
        != 1
    {
        return Err(bad("Balance limit reached"));
    }
    let profile = user_data(&mut tx, user.id).await?;
    audit(
        &mut tx,
        user.id,
        user.id,
        "code.redeemed",
        json!({"credit":dollars(amount)}),
    )
    .await?;
    tx.commit().await?;
    Ok(success(
        json!({"type":"balance","value":dollars(amount),"balance":profile["balance"]}),
    ))
}
pub(super) async fn history(State(app): State<App>, Extension(user): Extension<User>) -> Reply {
    let rows:Vec<(i64,i64)>=query_as("SELECT amount,redeemed_at FROM redeem_codes WHERE redeemed_by=$1 ORDER BY redeemed_at DESC LIMIT 100")
        .bind(user.id).fetch_all(&app.db.pool).await?;
    Ok(success(Value::Array(
        rows.into_iter()
            .map(|(amount, t)| json!({"type":"balance","value":dollars(amount),"used_at":iso(t)}))
            .collect(),
    )))
}
