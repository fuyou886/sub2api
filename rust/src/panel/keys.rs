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

fn row(r: &Row<'_>) -> rusqlite::Result<Value> {
    let mut value: Value =
        serde_json::from_str(&r.get::<_, String>(2)?).map_err(|_| rusqlite::Error::InvalidQuery)?;
    value["id"] = json!(r.get::<_, i64>(0)?);
    value["key"] = json!(r.get::<_, String>(1)?);
    value["quota_used"] = json!(dollars(r.get(3)?));
    value["created_at"] = json!(iso(r.get(4)?));
    Ok(value)
}
fn detail(c: &Connection, user: i64, id: i64) -> Result<Value> {
    Ok(c.query_row(
        "SELECT id,hint,policy,used,created FROM api_keys WHERE user_id=? AND id=?
            AND deleted=0",
        params![user, id],
        row,
    )?)
}
pub(super) async fn list(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(page): Query<Page>,
) -> Reply {
    app.db
        .run(move |db| {
            let n = db.query_row(
                "SELECT count(*) FROM api_keys WHERE user_id=? AND deleted=0",
                [user.id],
                |r| r.get(0),
            )?;
            let mut stmt = db.prepare(
                "SELECT id,hint,policy,used,created FROM api_keys WHERE user_id=? AND
            deleted=0 ORDER BY id DESC LIMIT ? OFFSET ?",
            )?;
            let items = stmt
                .query_map(params![user.id, page.size(), page.offset()], row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(page.reply(items, n))
        })
        .await
}
pub(super) async fn show(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<i64>,
) -> Reply {
    Ok(success(
        app.db.run(move |db| detail(db, user.id, id)).await?,
    ))
}
pub(super) async fn create(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Json(input): Json<Changes>,
) -> Reply {
    let policy = input.apply(&app, user, None)?;
    let secret = token("sk-");
    let hint = format!("{}…{}", &secret[..8], &secret[secret.len() - 4..]);
    app.db
        .run(move |db| {
            let policy = serde_json::to_string(&policy).map_err(|_| INTERNAL)?;
            db.execute(
                "INSERT INTO api_keys(user_id,digest,hint,policy) VALUES(?,?,?,?)",
                params![user.id, hash(&secret), hint, policy],
            )?;
            let mut data = detail(db, user.id, db.last_insert_rowid())?;
            data["key"] = json!(secret);
            Ok(success(data))
        })
        .await
}
pub(super) async fn update(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<i64>,
    Json(input): Json<Changes>,
) -> Reply {
    app.db
        .clone()
        .run(move |db| {
            let old: String = db.query_row(
                "SELECT policy FROM api_keys WHERE id=? AND user_id=? AND deleted=0",
                params![id, user.id],
                |r| r.get(0),
            )?;
            let reset = input.reset_quota;
            let policy = input.apply(
                &app,
                user,
                Some(serde_json::from_str(&old).map_err(|_| INTERNAL)?),
            )?;
            let policy = serde_json::to_string(&policy).map_err(|_| INTERNAL)?;
            db.execute(
                "UPDATE api_keys SET policy=?,used=CASE WHEN ? THEN 0 ELSE used END WHERE
            id=? AND user_id=?",
                params![policy, reset, id, user.id],
            )?;
            Ok(success(detail(db, user.id, id)?))
        })
        .await
}
pub(super) async fn remove(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<i64>,
) -> Reply {
    app.db
        .run(move |db| {
            if db.execute(
                "UPDATE api_keys SET deleted=1 WHERE id=? AND user_id=? AND deleted=0",
                params![id, user.id],
            )? == 0
            {
                return Err(MISSING);
            }
            Ok(success(Value::Null))
        })
        .await
}
