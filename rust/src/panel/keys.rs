use super::*;
use chrono::{DateTime, Duration, Utc};
use ipnet::IpNet;
use std::net::IpAddr;

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Changes {
    name: Option<String>,
    group_id: Option<i64>,
    status: Option<String>,
    quota: Option<f64>,
    expires_in_days: Option<i64>,
    expires_at: Option<String>,
    concurrency: Option<i64>,
    rpm: Option<i64>,
    reset_quota: bool,
    rate_limit_5h: Option<f64>,
    rate_limit_1d: Option<f64>,
    rate_limit_7d: Option<f64>,
    ip_whitelist: Option<Vec<String>>,
    ip_blacklist: Option<Vec<String>>,
}

fn networks(items: Option<Vec<String>>, old: Vec<IpNet>) -> Result<Vec<IpNet>> {
    let Some(items) = items else { return Ok(old) };
    if items.len() > 100 {
        return Err(bad("Too many networks"));
    }
    items
        .into_iter()
        .map(|v| {
            v.parse::<IpNet>()
                .or_else(|_| v.parse::<IpAddr>().map(IpNet::from))
                .map_err(|_| bad("Expected an IP address or CIDR"))
        })
        .collect()
}
impl Changes {
    fn apply(self, app: &App, user: User, old: Option<Policy>) -> Result<Policy> {
        let base = old.unwrap_or_else(|| Policy {
            name: String::new(),
            group_id: user.group.unwrap_or_default(),
            status: "active".into(),
            quota: 0.,
            expires_at: None,
            concurrency: 0,
            rpm: 0,
            ip_whitelist: vec![],
            ip_blacklist: vec![],
            rate_limit_5h: 0.,
            rate_limit_1d: 0.,
            rate_limit_7d: 0.,
        });
        let expires_at = match (self.expires_at, self.expires_in_days) {
            (Some(v), None) if v.is_empty() => None,
            (Some(v), None) => Some(
                v.parse::<DateTime<Utc>>()
                    .map_err(|_| bad("Expected RFC3339 expiry"))?,
            ),
            (None, Some(days)) if (1..=36500).contains(&days) => {
                Some(Utc::now() + Duration::days(days))
            }
            (None, None) => base.expires_at,
            _ => return Err(bad("Invalid expiry")),
        };
        let p = Policy {
            name: self.name.unwrap_or(base.name).trim().to_owned(),
            group_id: self.group_id.unwrap_or(base.group_id),
            status: self.status.unwrap_or(base.status),
            quota: self.quota.unwrap_or(base.quota),
            expires_at,
            concurrency: self.concurrency.unwrap_or(base.concurrency),
            rpm: self.rpm.unwrap_or(base.rpm),
            ip_whitelist: networks(self.ip_whitelist, base.ip_whitelist)?,
            ip_blacklist: networks(self.ip_blacklist, base.ip_blacklist)?,
            rate_limit_5h: self.rate_limit_5h.unwrap_or(base.rate_limit_5h),
            rate_limit_1d: self.rate_limit_1d.unwrap_or(base.rate_limit_1d),
            rate_limit_7d: self.rate_limit_7d.unwrap_or(base.rate_limit_7d),
        };
        if !user.allows(p.group_id) || app.config.group(p.group_id).is_none() {
            return Err(FORBIDDEN);
        }
        if p.name.is_empty()
            || p.name.len() > 128
            || !matches!(p.status.as_str(), "active" | "inactive")
            || p.rpm < 0
            || p.concurrency < 0
            || [p.quota, p.rate_limit_5h, p.rate_limit_1d, p.rate_limit_7d]
                .iter()
                .any(|n| !(0.0..=1e9).contains(n))
        {
            return Err(bad("Invalid key policy"));
        }
        Ok(p)
    }
}

fn row(r: &AnyRow) -> Result<Value> {
    let mut value: Value =
        serde_json::from_str(&r.try_get::<String, _>(2)?).map_err(|_| INTERNAL)?;
    value["id"] = json!(r.try_get::<i64, _>(0)?);
    value["key"] = json!(r.try_get::<String, _>(1)?);
    value["quota_used"] = json!(dollars(r.try_get(3)?));
    value["created_at"] = json!(iso(r.try_get(4)?));
    Ok(value)
}
async fn detail(c: &mut AnyConnection, user: i64, id: i64) -> Result<Value> {
    row(&query(
        "SELECT id,hint,policy,used,created FROM api_keys WHERE user_id=$1 AND id=$2 AND deleted=0",
    )
    .bind(user)
    .bind(id)
    .fetch_one(c)
    .await?)
}
pub(super) async fn list(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(page): Query<Page>,
) -> Reply {
    let n = query_scalar("SELECT count(*) FROM api_keys WHERE user_id=$1 AND deleted=0")
        .bind(user.id)
        .fetch_one(&app.db.pool)
        .await?;
    let items=query("SELECT id,hint,policy,used,created FROM api_keys WHERE user_id=$1 AND deleted=0 ORDER BY id DESC LIMIT $2 OFFSET $3")
        .bind(user.id).bind(page.size()).bind(page.offset()).fetch_all(&app.db.pool).await?;
    Ok(page.reply(items.iter().map(row).collect::<Result<_>>()?, n))
}
pub(super) async fn show(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<i64>,
) -> Reply {
    let mut c = app.db.pool.acquire().await?;
    Ok(success(detail(&mut c, user.id, id).await?))
}
pub(super) async fn create(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Json(input): Json<Changes>,
) -> Reply {
    let policy = input.apply(&app, user, None)?;
    let secret = token("sk-");
    let hint = format!("{}…{}", &secret[..8], &secret[secret.len() - 4..]);
    let policy = serde_json::to_string(&policy).map_err(|_| INTERNAL)?;
    let mut tx = app.db.pool.begin().await?;
    let id = query_scalar(
        "INSERT INTO api_keys(user_id,digest,hint,policy) VALUES($1,$2,$3,$4) RETURNING id",
    )
    .bind(user.id)
    .bind(hash(&secret).to_vec())
    .bind(hint)
    .bind(policy)
    .fetch_one(&mut *tx)
    .await?;
    let mut data = detail(&mut tx, user.id, id).await?;
    audit(
        &mut tx,
        user.id,
        user.id,
        "key.created",
        json!({"key_id":id}),
    )
    .await?;
    tx.commit().await?;
    data["key"] = json!(secret);
    Ok(success(data))
}
pub(super) async fn update(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<i64>,
    Json(input): Json<Changes>,
) -> Reply {
    let mut tx = app.db.pool.begin().await?;
    app.db.lock_user(&mut tx, user.id).await?;
    let old: String =
        query_scalar("SELECT policy FROM api_keys WHERE id=$1 AND user_id=$2 AND deleted=0")
            .bind(id)
            .bind(user.id)
            .fetch_one(&mut *tx)
            .await?;
    let reset = input.reset_quota;
    let policy = input.apply(
        &app,
        user,
        Some(serde_json::from_str(&old).map_err(|_| INTERNAL)?),
    )?;
    let policy = serde_json::to_string(&policy).map_err(|_| INTERNAL)?;
    query("UPDATE api_keys SET policy=$1,used=CASE WHEN $2 THEN 0 ELSE used END WHERE id=$3 AND user_id=$4 AND deleted=0")
        .bind(policy).bind(reset).bind(id).bind(user.id).execute(&mut *tx).await?;
    let data = detail(&mut tx, user.id, id).await?;
    audit(
        &mut tx,
        user.id,
        user.id,
        "key.updated",
        json!({"key_id":id}),
    )
    .await?;
    tx.commit().await?;
    Ok(success(data))
}
pub(super) async fn remove(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<i64>,
) -> Reply {
    let mut tx = app.db.pool.begin().await?;
    app.db.lock_user(&mut tx, user.id).await?;
    if query("UPDATE api_keys SET deleted=1 WHERE id=$1 AND user_id=$2 AND deleted=0")
        .bind(id)
        .bind(user.id)
        .execute(&mut *tx)
        .await?
        .rows_affected()
        == 0
    {
        return Err(MISSING);
    }
    audit(
        &mut tx,
        user.id,
        user.id,
        "key.deleted",
        json!({"key_id":id}),
    )
    .await?;
    tx.commit().await?;
    Ok(success(Value::Null))
}
