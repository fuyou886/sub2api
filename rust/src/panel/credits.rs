use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Adjustment {
    operation: String,
    balance: f64,
}
pub(super) async fn balance(
    State(app): State<App>,
    Path(id): Path<i64>,
    Json(input): Json<Adjustment>,
) -> Reply {
    if !(0.0..=1e9).contains(&input.balance) || id <= 1 {
        return Err(bad("Invalid amount or user"));
    }
    let amount = micros(input.balance);
    app.db
        .run(move |db| {
            let old: i64 =
                db.query_row("SELECT balance FROM users WHERE id=?", [id], |r| r.get(0))?;
            let new = match input.operation.as_str() {
                "set" => amount,
                "add" => old + amount,
                "subtract" if old >= amount => old - amount,
                _ => return Err(bad("Invalid operation or insufficient balance")),
            };
            if new > micros(1e9) {
                return Err(bad("Balance limit reached"));
            }
            db.execute("UPDATE users SET balance=? WHERE id=?", params![new, id])?;
            Ok(success(user_data(db, id)?))
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Assign {
    user_id: i64,
    group_id: i64,
    validity_days: i64,
    #[serde(default)]
    daily_limit: f64,
}
pub(super) async fn assign(State(app): State<App>, Json(input): Json<Assign>) -> Reply {
    if app.config.group(input.group_id).is_none()
        || !(1..=36500).contains(&input.validity_days)
        || !(0.0..=1e9).contains(&input.daily_limit)
    {
        return Err(bad("Invalid subscription"));
    }
    let expires = now() + input.validity_days * 86400;
    app.db.run(move |db| {
        let group:i64=db.query_row("SELECT group_id FROM users WHERE id=? AND id<>1",[input.user_id],|r|r.get(0))?;
        if group!=input.group_id{return Err(bad("User belongs to another group"))}
        db.execute("INSERT INTO subscriptions(user_id,group_id,expires,daily_limit) VALUES(?,?,?,?)
            ON CONFLICT(user_id,group_id) DO UPDATE SET expires=excluded.expires,daily_limit=excluded.daily_limit",
            params![input.user_id,group,expires,micros(input.daily_limit)])?;
        Ok(success(json!({"user_id":input.user_id,"group_id":group,"expires_at":iso(expires),"daily_limit":input.daily_limit})))
    }).await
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
    app.db.run(move |db| {
        let mut stmt=db.prepare("SELECT group_id,expires,daily_limit,COALESCE((SELECT sum(cost) FROM requests
            r WHERE r.user_id=s.user_id AND r.group_id=s.group_id AND r.subscription=1
            AND started>=unixepoch('now','start of day')),0) FROM subscriptions s WHERE
            user_id=? AND (NOT ? OR expires>unixepoch())")?;
        let data=stmt.query_map(params![user.id,active],|r| {
            let expires:i64=r.get(1)?;
            Ok(json!({"user_id":user.id,"group_id":r.get::<_,i64>(0)?,"status":if expires>now(){"active"}else{"expired"},"expires_at":iso(expires),"daily_limit":dollars(r.get(2)?),"daily_usage":dollars(r.get(3)?)}))
        })?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(success(json!(data)))
    }).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Batch {
    count: u32,
    r#type: String,
    value: f64,
}
pub(super) async fn generate(State(app): State<App>, Json(input): Json<Batch>) -> Reply {
    if !(1..=100).contains(&input.count)
        || input.r#type != "balance"
        || !(1e-6..=1e9).contains(&input.value)
    {
        return Err(bad("Expected 1–100 balance codes with a positive value"));
    }
    app.db
        .run(move |db| {
            let tx = db.transaction()?;
            let mut items = vec![];
            for _ in 0..input.count {
                let code = token("sub-");
                tx.execute(
                    "INSERT INTO redeem_codes(digest,amount) VALUES(?,?)",
                    params![hash(&code), micros(input.value)],
                )?;
                items.push(json!({"code":code,"value":input.value,"type":"balance"}));
            }
            tx.commit()?;
            Ok(success(json!(items)))
        })
        .await
}
#[derive(Deserialize)]
pub(super) struct Code {
    code: String,
}
pub(super) async fn redeem(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Json(input): Json<Code>,
) -> Reply {
    app.db
        .run(move |db| {
            let tx = db.transaction()?;
            let amount: i64 = tx
                .query_row(
                    "UPDATE redeem_codes SET redeemed_by=?,redeemed_at=unixepoch() WHERE digest=?
            AND redeemed_by IS NULL RETURNING amount",
                    params![user.id, hash(input.code.trim())],
                    |r| r.get(0),
                )
                .optional()?
                .ok_or(bad("Invalid or used code"))?;
            if tx.execute(
                "UPDATE users SET balance=balance+? WHERE id=? AND balance+?<=?",
                params![amount, user.id, amount, micros(1e9)],
            )? != 1
            {
                return Err(bad("Balance limit reached"));
            }
            let profile = user_data(&tx, user.id)?;
            tx.commit()?;
            Ok(success(
                json!({"type":"balance","value":dollars(amount),"balance":profile["balance"]}),
            ))
        })
        .await
}
pub(super) async fn history(State(app): State<App>, Extension(user): Extension<User>) -> Reply {
    app.db.run(move |db| {
        let mut stmt=db.prepare("SELECT amount,redeemed_at FROM redeem_codes WHERE redeemed_by=? ORDER BY
            redeemed_at DESC LIMIT 100")?;
        let data=stmt.query_map([user.id],|r|Ok(json!({"type":"balance","value":dollars(r.get(0)?),"used_at":iso(r.get(1)?)})))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(success(json!(data)))
    }).await
}
