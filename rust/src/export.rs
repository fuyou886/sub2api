//! Read the account backup produced by backend/internal/handler/admin/account_data.go.
//! Routing, prices, group membership and URLs are always controlled by local config.
use crate::{
    config::{Account, Platform},
    db::now,
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use url::Url;

pub struct Export(Vec<Value>);
impl Export {
    pub fn load(path: &str) -> Result<Self> {
        ensure!(
            std::fs::metadata(path)?.len() <= 64 * 1024 * 1024,
            "export exceeds 64 MiB"
        );
        Self::parse(&std::fs::read(path)?)
    }
    fn parse(bytes: &[u8]) -> Result<Self> {
        let mut parsed: Value = serde_json::from_slice(bytes)
            .map_err(|_| anyhow::anyhow!("invalid account export JSON"))?;
        let data = if parsed.get("data").is_some() {
            &mut parsed["data"]
        } else {
            &mut parsed
        };
        ensure!(
            data.get("version").is_none_or(|v| v == 1)
                && matches!(
                    data.get("type").and_then(Value::as_str),
                    None | Some("sub2api-data" | "sub2api-bundle")
                ),
            "unsupported account export version"
        );
        let Value::Array(rows) = data["accounts"].take() else {
            anyhow::bail!("expected account export with accounts array")
        };
        Ok(Self(rows))
    }
    pub fn resolve(&self, account: &Account, name: &str) -> Result<(String, Option<i64>)> {
        let mut matches = self.0.iter().filter(|v| v["name"] == name);
        let item = matches.next().context("exported account not found")?;
        ensure!(matches.next().is_none(), "ambiguous exported account name");
        let expires = item["expires_at"].as_i64();
        ensure!(
            expires.is_none_or(|v| v > now()),
            "exported account expired"
        );
        ensure!(
            item["type"] == "apikey" && item["proxy_key"].is_null(),
            "only direct API key accounts can be loaded from a backup"
        );
        let (platform, base) = match account.platform {
            Platform::Openai => ("openai", "https://api.openai.com/v1"),
            Platform::Anthropic => ("anthropic", "https://api.anthropic.com/v1"),
            Platform::Gemini => ("gemini", "https://generativelanguage.googleapis.com/v1beta"),
            Platform::Grok => ("grok", "https://api.x.ai/v1"),
            Platform::Seedance => ("openai", "https://ark.cn-beijing.volces.com/api/v3"),
        };
        ensure!(item["platform"] == platform, "exported platform mismatch");
        let credentials = &item["credentials"];
        let original = credentials["base_url"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(base);
        let source = Url::parse(original).context("invalid export origin")?;
        let destination = Url::parse(&account.base_url)?;
        ensure!(
            source.origin() == destination.origin()
                && source.username().is_empty()
                && source.password().is_none()
                && source.query().is_none()
                && source.fragment().is_none(),
            "account origin mismatch"
        );
        let key = credentials["api_key"]
            .as_str()
            .context("missing exported API key")?;
        Ok((key.to_owned(), expires))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;
    use serde_json::json;
    #[test]
    fn backup_never_supplies_the_destination() {
        let mut config = Config::parse(include_str!("../config.example.toml")).unwrap();
        let a = &mut config.accounts[0];
        let row = json!({"name":"provider","type":"apikey","platform":"openai","credentials":{"api_key":"fixture-key"}});
        let read = |v: Value| Export::parse(v.to_string().as_bytes()).unwrap();
        let e = read(json!({"data":{"accounts":[row]}}));
        assert_eq!(e.resolve(a, "provider").unwrap().0, "fixture-key");
        assert!(
            read(json!({"accounts":[row,row]}))
                .resolve(a, "provider")
                .is_err()
        );
        a.base_url = "https://another.example/v1".into();
        assert!(e.resolve(a, "provider").is_err());
    }
}
