//! Stripe PaymentIntent transport. This module has no authority to change balances.
use crate::{config::segment, db::now, error::*};
use anyhow::{Context, ensure};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use sha2::Sha256;
use std::{net::SocketAddr, time::Duration};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub live: bool,
    pub min_cents: i64,
    pub max_cents: i64,
    // Only for integration tests with a fixed dummy credential.
    pub mock_server: Option<SocketAddr>,
}

pub struct Stripe {
    pub public: String,
    pub live: bool,
    pub min: i64,
    pub max: i64,
    webhook: String,
    secret: String,
    endpoint: String,
    client: reqwest::Client,
}
#[derive(Deserialize)]
pub struct Intent {
    pub id: String,
    pub object: String,
    pub status: String,
    pub currency: String,
    pub amount: i64,
    pub amount_received: i64,
    pub livemode: bool,
    pub metadata: std::collections::HashMap<String, String>,
    pub client_secret: Option<String>,
}
impl Intent {
    pub fn order(&self) -> Option<&str> {
        self.metadata.get("orderId").map(String::as_str)
    }
    pub fn matches(&self, order: &str, cents: i64, live: bool) -> bool {
        self.livemode == live
            && self.object == "payment_intent"
            && self.currency == "usd"
            && self.amount == cents
            && self.order() == Some(order)
            && self.id.starts_with("pi_")
            && segment(&self.id)
    }
}
impl Stripe {
    pub fn new(cfg: &Settings, read: &impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        ensure!(
            (50..=99_999_999).contains(&cfg.min_cents)
                && (cfg.min_cents..=99_999_999).contains(&cfg.max_cents),
            "invalid Stripe USD limits"
        );
        let secret = read("SUB2API_STRIPE_SECRET").context("missing Stripe secret")?;
        let public = read("SUB2API_STRIPE_PUBLIC").context("missing Stripe public key")?;
        let webhook = read("SUB2API_STRIPE_WEBHOOK").context("missing Stripe endpoint secret")?;
        let mode = if cfg.live { "live" } else { "test" };
        ensure!(
            secret.starts_with(&format!("sk_{mode}_"))
                && public.starts_with(&format!("pk_{mode}_"))
                && webhook.starts_with("whsec_")
                && [&secret, &public, &webhook]
                    .iter()
                    .all(|s| s.len() >= 20 && s.bytes().all(|b| b.is_ascii_graphic())),
            "Stripe credentials must match the configured mode"
        );
        let endpoint = if let Some(addr) = cfg.mock_server {
            ensure!(
                !cfg.live && addr.ip().is_loopback() && secret == "sk_test_local_fixture_only",
                "invalid test provider"
            );
            format!("http://{addr}/v1/payment_intents")
        } else {
            "https://api.stripe.com/v1/payment_intents".to_owned()
        };
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()?;
        Ok(Self {
            public,
            secret,
            webhook,
            live: cfg.live,
            min: cfg.min_cents,
            max: cfg.max_cents,
            endpoint,
            client,
        })
    }
    async fn execute(&self, request: reqwest::RequestBuilder) -> Result<Intent> {
        let mut response = request
            .bearer_auth(&self.secret)
            .send()
            .await
            .map_err(|_| UPSTREAM)?;
        if !response.status().is_success() {
            return Err(UPSTREAM);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| UPSTREAM)? {
            if body.len() + chunk.len() > 512 * 1024 {
                return Err(UPSTREAM);
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body).map_err(|_| UPSTREAM)
    }
    pub async fn create(&self, id: &str, cents: i64) -> Result<Intent> {
        let request = self
            .client
            .post(&self.endpoint)
            .header("Idempotency-Key", format!("sub2api-{id}"))
            .form(&[
                ("amount", cents.to_string()),
                ("currency", "usd".to_owned()),
                ("metadata[orderId]", id.to_owned()),
                ("payment_method_types[]", "card".to_owned()),
                ("description", "Sub2API balance".to_owned()),
            ]);
        self.execute(request).await
    }
    pub async fn fetch(&self, id: &str, cancel: bool) -> Result<Intent> {
        if !id.starts_with("pi_") || !segment(id) {
            return Err(INTERNAL);
        }
        let url = format!("{}/{id}", self.endpoint);
        let request = if cancel {
            self.client
                .post(format!("{url}/cancel"))
                .header("Idempotency-Key", format!("cancel-{id}"))
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body("")
        } else {
            self.client.get(url)
        };
        self.execute(request).await
    }
    // Verify the exact request bytes before deserializing any event fields.
    pub fn verify(&self, signature: &str, body: &[u8]) -> Result<()> {
        let entries = signature
            .split(',')
            .filter_map(|field| field.trim().split_once('='));
        let mut times = entries.clone().filter(|(name, _)| *name == "t");
        let (_, ts) = times.next().ok_or(AUTH)?;
        if times.next().is_some() || now().abs_diff(ts.parse().map_err(|_| AUTH)?) > 300 {
            return Err(AUTH);
        }
        let mut mac =
            Hmac::<Sha256>::new_from_slice(self.webhook.as_bytes()).map_err(|_| INTERNAL)?;
        mac.update(ts.as_bytes());
        mac.update(b".");
        mac.update(body);
        let mut valid = false;
        for (_, sig) in entries.filter(|(name, _)| *name == "v1") {
            let mut tag = [0u8; 32];
            if hex::decode_to_slice(sig, &mut tag).is_ok() {
                valid |= mac.clone().verify_slice(&tag).is_ok()
            }
        }
        if valid { Ok(()) } else { Err(AUTH) }
    }
}
