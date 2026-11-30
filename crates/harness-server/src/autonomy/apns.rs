//! Apple Push Notification service client: token-based auth (an ES256 JWT
//! signed with the team's .p8 key) over HTTP/2.
//!
//! Env: `HARNESS_APNS_KEY_FILE` (the AuthKey_XXXX.p8), `HARNESS_APNS_KEY_ID`
//! (10 chars, from the key's name), `HARNESS_APNS_TEAM_ID` (default the Harness
//! team), `HARNESS_APNS_TOPIC` (the app's bundle id). Each device row says
//! whether its token is for the sandbox (debug builds) or production
//! (TestFlight / App Store) gateway.

use std::{
    path::PathBuf,
    sync::Mutex,
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde_json::{Value, json};

pub const DEFAULT_TEAM: &str = "YOURTEAMID";
pub const DEFAULT_TOPIC: &str = "com.example.harness";
const PRODUCTION: &str = "https://api.push.apple.com";
const SANDBOX: &str = "https://api.sandbox.push.apple.com";
/// Apple rejects tokens older than an hour and throttles refreshes more often than every 20 minutes.
const JWT_TTL: Duration = Duration::from_secs(40 * 60);

#[derive(Debug, Clone)]
pub struct ApnsConfig {
    pub key_file: PathBuf,
    pub key_id: String,
    pub team_id: String,
    pub topic: String,
}

impl ApnsConfig {
    /// `None` when push is not configured (no key file set).
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        let get = |k: &str| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let Some(key_file) = get("HARNESS_APNS_KEY_FILE") else { return Ok(None) };
        let key_id = get("HARNESS_APNS_KEY_ID").context("HARNESS_APNS_KEY_ID is required with HARNESS_APNS_KEY_FILE")?;
        if key_id.len() != 10 || !key_id.chars().all(|c| c.is_ascii_alphanumeric()) {
            bail!("HARNESS_APNS_KEY_ID must be the 10-character key id");
        }
        Ok(Some(Self {
            key_file: key_file.into(),
            key_id,
            team_id: get("HARNESS_APNS_TEAM_ID").unwrap_or_else(|| DEFAULT_TEAM.into()),
            topic: get("HARNESS_APNS_TOPIC").unwrap_or_else(|| DEFAULT_TOPIC.into()),
        }))
    }
}

pub struct Apns {
    cfg: ApnsConfig,
    key: EncodingKey,
    http: reqwest::Client,
    jwt: Mutex<Option<(String, Instant)>>,
}

/// What became of one push.
#[derive(Debug, PartialEq, Eq)]
pub enum Delivery {
    Sent,
    /// The token is dead (uninstalled, or for another environment/app): stop using it.
    BadToken(String),
    /// Worth retrying later or a configuration problem; keep the token.
    Failed(String),
}

impl Apns {
    pub fn new(cfg: ApnsConfig) -> anyhow::Result<Self> {
        let pem = std::fs::read(&cfg.key_file).with_context(|| format!("reading APNs key {}", cfg.key_file.display()))?;
        let key = EncodingKey::from_ec_pem(&pem).context("APNs key is not a PKCS#8 EC (.p8) key")?;
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(20))
            .pool_idle_timeout(Duration::from_secs(600))
            .http2_keep_alive_interval(Duration::from_secs(60))
            .build()?;
        let a = Self { cfg, key, http, jwt: Mutex::new(None) };
        a.token()?; // fail fast on a bad key
        tracing::info!(key_id = %a.cfg.key_id, topic = %a.cfg.topic, "APNs push enabled");
        Ok(a)
    }

    pub fn topic(&self) -> &str {
        &self.cfg.topic
    }

    fn token(&self) -> anyhow::Result<String> {
        let mut g = self.jwt.lock().unwrap();
        if let Some((t, at)) = g.as_ref() {
            if at.elapsed() < JWT_TTL {
                return Ok(t.clone());
            }
        }
        let mut h = Header::new(Algorithm::ES256);
        h.kid = Some(self.cfg.key_id.clone());
        let iat = chrono::Utc::now().timestamp();
        let t = jsonwebtoken::encode(&h, &json!({ "iss": self.cfg.team_id, "iat": iat }), &self.key)?;
        *g = Some((t.clone(), Instant::now()));
        Ok(t)
    }

    /// Send one alert. `payload` is the full APNs JSON (with `aps`).
    pub async fn send(&self, device_token: &str, sandbox: bool, payload: &Value, collapse_id: Option<&str>) -> Delivery {
        let jwt = match self.token() {
            Ok(t) => t,
            Err(e) => return Delivery::Failed(format!("signing APNs token: {e:#}")),
        };
        let base = if sandbox { SANDBOX } else { PRODUCTION };
        let mut req = self
            .http
            .post(format!("{base}/3/device/{device_token}"))
            .header("authorization", format!("bearer {jwt}"))
            .header("apns-topic", &self.cfg.topic)
            .header("apns-push-type", "alert")
            .header("apns-priority", "10")
            .json(payload);
        if let Some(c) = collapse_id {
            req = req.header("apns-collapse-id", c);
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => return Delivery::Failed(format!("APNs request failed: {e}")),
        };
        let status = resp.status();
        if status.is_success() {
            return Delivery::Sent;
        }
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        let reason = body["reason"].as_str().unwrap_or("unknown").to_string();
        if reason.contains("ProviderToken") {
            *self.jwt.lock().unwrap() = None;
        }
        classify(status.as_u16(), &reason)
    }
}

pub fn classify(status: u16, reason: &str) -> Delivery {
    match (status, reason) {
        (410, _) | (400, "BadDeviceToken") | (400, "DeviceTokenNotForTopic") => Delivery::BadToken(reason.to_string()),
        _ => Delivery::Failed(format!("APNs {status}: {reason}")),
    }
}

/// The alert payload the iOS app understands.
pub fn alert(title: &str, body: &str, badge: Option<i64>, data: Value) -> Value {
    let clip = |s: &str, n: usize| -> String {
        if s.chars().count() <= n { s.to_string() } else { format!("{}…", s.chars().take(n).collect::<String>()) }
    };
    let mut aps = json!({
        "alert": { "title": clip(title, 120), "body": clip(body, 400) },
        "sound": "default",
        "thread-id": "inbox",
        "mutable-content": 1,
    });
    if let Some(b) = badge {
        aps["badge"] = json!(b);
    }
    let mut p = json!({ "aps": aps });
    if let (Value::Object(o), Value::Object(d)) = (&mut p, data) {
        o.extend(d);
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_responses() {
        assert_eq!(classify(410, "Unregistered"), Delivery::BadToken("Unregistered".into()));
        assert_eq!(classify(400, "BadDeviceToken"), Delivery::BadToken("BadDeviceToken".into()));
        assert!(matches!(classify(403, "InvalidProviderToken"), Delivery::Failed(_)));
        assert!(matches!(classify(429, "TooManyRequests"), Delivery::Failed(_)));
    }

    #[test]
    fn builds_payload() {
        let p = alert("Morning brief", &"x".repeat(1000), Some(3), json!({ "inbox_id": "a", "conversation_id": "b" }));
        assert_eq!(p["aps"]["badge"], 3);
        assert_eq!(p["inbox_id"], "a");
        assert!(p["aps"]["alert"]["body"].as_str().unwrap().chars().count() <= 401);
    }

    #[test]
    fn signs_with_a_p8_key() {
        // A throwaway P-256 key in PKCS#8 form, like Apple's AuthKey_*.p8.
        let kp = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let dir = std::env::temp_dir().join(format!("apns-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("AuthKey_TEST123456.p8");
        std::fs::write(&f, kp.serialize_pem()).unwrap();
        let a = Apns::new(ApnsConfig { key_file: f, key_id: "TEST123456".into(), team_id: DEFAULT_TEAM.into(), topic: DEFAULT_TOPIC.into() }).unwrap();
        let t = a.token().unwrap();
        let h = jsonwebtoken::decode_header(&t).unwrap();
        assert_eq!(h.alg, Algorithm::ES256);
        assert_eq!(h.kid.as_deref(), Some("TEST123456"));
        assert_eq!(a.token().unwrap(), t, "token is cached");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Talks to the real sandbox gateway with a key Apple has never seen: proves TLS + HTTP/2
    /// (APNs refuses HTTP/1.1) and that the provider token is parsed. Run with `--ignored`.
    #[tokio::test]
    #[ignore = "needs internet"]
    async fn live_sandbox_rejects_an_unknown_key() {
        let kp = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let dir = std::env::temp_dir().join(format!("apns-live-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("AuthKey_LIVETEST01.p8");
        std::fs::write(&f, kp.serialize_pem()).unwrap();
        let a = Apns::new(ApnsConfig { key_file: f, key_id: "LIVETEST01".into(), team_id: DEFAULT_TEAM.into(), topic: DEFAULT_TOPIC.into() }).unwrap();
        let token = "ab".repeat(32);
        let d = a.send(&token, true, &alert("test", "test", None, json!({})), None).await;
        let _ = std::fs::remove_dir_all(dir);
        match d {
            Delivery::Failed(m) => assert!(m.starts_with("APNs 403: InvalidProviderToken"), "{m}"),
            other => panic!("unexpected {other:?}"),
        }
    }
}
