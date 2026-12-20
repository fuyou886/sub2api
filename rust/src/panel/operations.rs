use super::*;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/admin/dashboard/stats", get(dashboard))
        .route("/admin/audit-logs", get(logs))
        .route("/admin/audit-logs/{id}", get(log))
}

#[derive(Deserialize)]
pub(super) struct Filter {
    pub(super) page: Option<i64>,
    pub(super) page_size: Option<i64>,
    pub(super) user_id: Option<i64>,
    pub(super) action: Option<String>,
}
fn event(r: &AnyRow) -> Result<Value> {
    let details: Value =
        serde_json::from_str(&r.try_get::<String, _>("details")?).map_err(|_| INTERNAL)?;
    Ok(
        json!({"id":r.try_get::<String,_>("id")?,"actor_id":r.try_get::<i64,_>("actor")?,
        "user_id":r.try_get::<i64,_>("subject")?,"created_at":iso(r.try_get("created")?),
        "action":r.try_get::<String,_>("action")?,"details":details}),
    )
}
pub(super) async fn logs(State(app): State<App>, Query(filter): Query<Filter>) -> Reply {
    let user = filter.user_id.unwrap_or(0);
    let action = filter.action.unwrap_or_default();
    if user < 0 || (!action.is_empty() && !crate::config::segment(&action)) {
        return Err(bad("Invalid audit filter"));
    }
    let total = query_scalar(
        "SELECT count(*) FROM audit_events WHERE (subject=$1 OR $1=0) AND (action=$2 OR $2='')",
    )
    .bind(user)
    .bind(&action)
    .fetch_one(&app.db.pool)
    .await?;
    let page = Page {
        page: filter.page,
        page_size: filter.page_size,
    };
    let rows = query(
        "SELECT * FROM audit_events WHERE (subject=$1 OR $1=0) AND (action=$2 OR $2='')
        ORDER BY created DESC,id DESC LIMIT $3 OFFSET $4",
    )
    .bind(user)
    .bind(action)
    .bind(page.size())
    .bind(page.offset())
    .fetch_all(&app.db.pool)
    .await?;
    Ok(page.reply(rows.iter().map(event).collect::<Result<_>>()?, total))
}
async fn log(State(app): State<App>, Path(id): Path<String>) -> Reply {
    let row = query("SELECT * FROM audit_events WHERE id=$1")
        .bind(id)
        .fetch_one(&app.db.pool)
        .await?;
    Ok(success(event(&row)?))
}
pub(super) async fn dashboard(State(app): State<App>) -> Reply {
    let today = now() / 86400 * 86400;
    let r=query("SELECT
        (SELECT count(*) FROM users WHERE id<>1) AS total_users,
        (SELECT count(*) FROM api_keys WHERE deleted=0) AS total_api_keys,
        count(*) FILTER(WHERE status=0) AS in_flight,
        count(*) FILTER(WHERE status=102) AS deferred,
        count(*) FILTER(WHERE status>=200) AS total_requests,
        count(*) FILTER(WHERE started>=$1 AND status>=200) AS today_requests,
        count(*) FILTER(WHERE started>=$1 AND status>=400) AS today_errors,
        count(*) FILTER(WHERE started>=$1 AND status=499) AS today_disconnects,
        CAST(COALESCE(sum(input+output+cache_read+cache_write) FILTER(WHERE status>=200),0) AS BIGINT) AS tokens,
        CAST(COALESCE(sum(cost) FILTER(WHERE status>=200),0) AS BIGINT) AS actual_cost,
        CAST(COALESCE(sum(cost) FILTER(WHERE started>=$1 AND status>=200),0) AS BIGINT) AS today_cost,
        CAST(COALESCE(sum(cost) FILTER(WHERE status IN (0,102)),0) AS BIGINT) AS held FROM requests")
        .bind(today).fetch_one(&app.db.pool).await?;
    let number = |name: &str| r.try_get::<i64, _>(name);
    Ok(success(json!({
        "total_users":number("total_users")?,"total_api_keys":number("total_api_keys")?,
        "total_accounts":app.pool.len(),"total_requests":number("total_requests")?,
        "today_requests":number("today_requests")?,"today_errors":number("today_errors")?,
        "today_disconnects":number("today_disconnects")?,"in_flight":number("in_flight")?,
        "pending_tasks":number("deferred")?,"total_tokens":number("tokens")?,
        "total_actual_cost":dollars(number("actual_cost")?),"today_actual_cost":dollars(number("today_cost")?),
        "reserved_cost":dollars(number("held")?),"day_start":iso(today)
    })))
}
