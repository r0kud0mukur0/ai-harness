//! Thin Proxmox VE REST client: API-token auth, pinned node certificate,
//! UPID task polling and per-guest operation serialisation.
//!
//! Only the ~15 endpoints the sandbox lifecycle needs are implemented.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::Method;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, OwnedMutexGuard};

use crate::secret::Secret;

#[derive(Debug, thiserror::Error)]
pub enum PveError {
    #[error("HTTP: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Proxmox API {status} on {path}: {message}")]
    Api { status: u16, path: String, message: String },
    #[error("task {upid} failed: {exitstatus}{log}")]
    TaskFailed { upid: String, exitstatus: String, log: String },
    #[error("task {0} did not finish in time")]
    TaskTimeout(String),
    #[error("unexpected response from {path}: {detail}")]
    Decode { path: String, detail: String },
    #[error("TLS setup: {0}")]
    Tls(String),
    #[error("{0}")]
    Refused(String),
}

pub type Result<T> = std::result::Result<T, PveError>;

#[derive(Clone)]
pub struct PveConfig {
    /// e.g. `https://192.168.1.20:8006`
    pub base_url: String,
    /// Node name as shown by `hostname` on the PVE host.
    pub node: String,
    /// `user@realm!tokenname`
    pub token_id: String,
    pub token_secret: Secret,
    /// SHA-256 fingerprint of the node's TLS certificate (hex, `:` optional).
    pub fingerprint_sha256: String,
    pub request_timeout: Duration,
}

impl fmt::Debug for PveConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PveConfig")
            .field("base_url", &self.base_url)
            .field("node", &self.node)
            .field("token_id", &self.token_id)
            .field("token_secret", &"<redacted>")
            .field("fingerprint_sha256", &self.fingerprint_sha256)
            .finish()
    }
}

pub fn parse_fingerprint(s: &str) -> Option<[u8; 32]> {
    let hexed: String = s.chars().filter(|c| !matches!(c, ':' | ' ')).collect();
    let v = hex::decode(hexed).ok()?;
    v.try_into().ok()
}

// ---------------------------------------------------------------------------
// TLS pinning
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct PinnedCert {
    fingerprint: [u8; 32],
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for PinnedCert {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        let got: [u8; 32] = Sha256::digest(end_entity.as_ref()).into();
        if got == self.fingerprint {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(format!(
                "Proxmox certificate fingerprint mismatch (got {})",
                hex::encode(got)
            )))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct PveClient {
    http: reqwest::Client,
    api: String,
    node: String,
    auth: Secret,
    locks: Arc<std::sync::Mutex<HashMap<u32, Arc<Mutex<()>>>>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TaskStatus {
    pub status: String,
    #[serde(default)]
    pub exitstatus: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LxcStatus {
    pub vmid: Value,
    pub status: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub uptime: Option<u64>,
    #[serde(default)]
    pub mem: Option<u64>,
    #[serde(default)]
    pub maxmem: Option<u64>,
    #[serde(default)]
    pub cpu: Option<f64>,
    #[serde(default)]
    pub template: Option<Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Snapshot {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub snaptime: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PoolMember {
    #[serde(default)]
    pub vmid: Option<u32>,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub template: Option<Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct FirewallRule {
    #[serde(rename = "type")]
    pub kind: String,
    pub action: String,
    #[serde(default)]
    pub pos: Option<u32>,
    #[serde(default)]
    pub enable: Option<u8>,
}

/// Parameters for `POST /nodes/{node}/lxc/{template}/clone`.
#[derive(Debug, Clone, Default)]
pub struct CloneParams {
    pub newid: u32,
    pub hostname: String,
    pub pool: Option<String>,
    pub full: bool,
    /// Target storage (full clones only).
    pub storage: Option<String>,
    pub description: Option<String>,
}

pub type Form = Vec<(&'static str, String)>;

impl PveClient {
    pub fn new(cfg: &PveConfig) -> Result<Self> {
        let fingerprint = parse_fingerprint(&cfg.fingerprint_sha256)
            .ok_or_else(|| PveError::Tls("fingerprint_sha256 must be 32 hex bytes".into()))?;
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(|e| PveError::Tls(e.to_string()))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinnedCert { fingerprint, provider }))
            .with_no_client_auth();
        let http = reqwest::Client::builder()
            .use_preconfigured_tls(tls)
            .timeout(cfg.request_timeout)
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        Ok(PveClient {
            http,
            api: format!("{}/api2/json", cfg.base_url.trim_end_matches('/')),
            node: cfg.node.clone(),
            auth: Secret::new(format!("PVEAPIToken={}={}", cfg.token_id, cfg.token_secret.expose())),
            locks: Default::default(),
        })
    }

    pub fn node(&self) -> &str {
        &self.node
    }

    /// Serialise all operations on one guest (PVE config locks otherwise
    /// make concurrent calls fail with "can't lock file").
    pub async fn lock(&self, vmid: u32) -> OwnedMutexGuard<()> {
        let m = {
            let mut map = self.locks.lock().unwrap();
            map.entry(vmid).or_default().clone()
        };
        m.lock_owned().await
    }

    async fn call<T: DeserializeOwned>(&self, method: Method, path: &str, form: Option<&Form>) -> Result<T> {
        let url = format!("{}{}", self.api, path);
        let mut req = self
            .http
            .request(method.clone(), &url)
            .header(reqwest::header::AUTHORIZATION, self.auth.expose());
        if let Some(f) = form {
            if method == Method::GET || method == Method::DELETE {
                req = req.query(f);
            } else {
                req = req.form(f);
            }
        }
        let resp = req.send().await?;
        let status = resp.status();
        let body = resp.text().await?;
        let json: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        if !status.is_success() {
            let mut message = json
                .get("message")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            if let Some(errs) = json.get("errors").filter(|e| !e.is_null()) {
                message = format!("{message} {errs}").trim().to_string();
            }
            if message.is_empty() {
                message = status.canonical_reason().unwrap_or("error").to_string();
            }
            return Err(PveError::Api { status: status.as_u16(), path: path.to_string(), message });
        }
        let data = json.get("data").cloned().unwrap_or(Value::Null);
        serde_json::from_value(data).map_err(|e| PveError::Decode { path: path.to_string(), detail: e.to_string() })
    }

    fn lxc(&self, vmid: u32, rest: &str) -> String {
        format!("/nodes/{}/lxc/{}{}", self.node, vmid, rest)
    }

    // ---- read-only ---------------------------------------------------------

    pub async fn version(&self) -> Result<Value> {
        self.call(Method::GET, "/version", None).await
    }

    pub async fn lxc_status(&self, vmid: u32) -> Result<LxcStatus> {
        self.call(Method::GET, &self.lxc(vmid, "/status/current"), None).await
    }

    /// Whether a VMID is free cluster-wide. Uses `/cluster/nextid?vmid=`,
    /// which needs no privileges, so it also sees guests the token may not
    /// read (a status call on those would just be a 403).
    pub async fn vmid_is_free(&self, vmid: u32) -> Result<bool> {
        let form: Form = vec![("vmid", vmid.to_string())];
        match self.call::<Value>(Method::GET, "/cluster/nextid", Some(&form)).await {
            Ok(_) => Ok(true),
            Err(PveError::Api { status: 400, message, .. }) if message.contains("already exists") => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub async fn lxc_config(&self, vmid: u32) -> Result<HashMap<String, Value>> {
        self.call(Method::GET, &self.lxc(vmid, "/config"), None).await
    }

    pub async fn pool_members(&self, pool: &str) -> Result<Vec<PoolMember>> {
        #[derive(Deserialize)]
        struct Pool {
            #[serde(default)]
            members: Vec<PoolMember>,
        }
        // PVE 9 prefers GET /pools?poolid=X (returns a list).
        let form: Form = vec![("poolid", pool.to_string())];
        match self.call::<Vec<Pool>>(Method::GET, "/pools", Some(&form)).await {
            Ok(list) => Ok(list.into_iter().flat_map(|p| p.members).collect()),
            Err(PveError::Decode { .. }) => {
                let p: Pool = self.call(Method::GET, &format!("/pools/{pool}"), None).await?;
                Ok(p.members)
            }
            Err(e) => Err(e),
        }
    }

    pub async fn snapshots(&self, vmid: u32) -> Result<Vec<Snapshot>> {
        let all: Vec<Snapshot> = self.call(Method::GET, &self.lxc(vmid, "/snapshot"), None).await?;
        Ok(all.into_iter().filter(|s| s.name != "current").collect())
    }

    pub async fn firewall_rules(&self, vmid: u32) -> Result<Vec<FirewallRule>> {
        self.call(Method::GET, &self.lxc(vmid, "/firewall/rules"), None).await
    }

    pub async fn firewall_options(&self, vmid: u32) -> Result<HashMap<String, Value>> {
        self.call(Method::GET, &self.lxc(vmid, "/firewall/options"), None).await
    }

    pub async fn task_status(&self, upid: &str) -> Result<TaskStatus> {
        let path = format!("/nodes/{}/tasks/{}/status", self.node, encode_segment(upid));
        self.call(Method::GET, &path, None).await
    }

    async fn task_log_tail(&self, upid: &str) -> String {
        #[derive(Deserialize)]
        struct Line {
            #[serde(default)]
            t: String,
        }
        let path = format!("/nodes/{}/tasks/{}/log", self.node, encode_segment(upid));
        let form: Form = vec![("start", "0".into()), ("limit", "500".into())];
        match self.call::<Vec<Line>>(Method::GET, &path, Some(&form)).await {
            Ok(lines) => {
                let tail: Vec<String> = lines.into_iter().rev().take(8).map(|l| l.t).collect();
                let tail: Vec<String> = tail.into_iter().rev().collect();
                format!("\n  {}", tail.join("\n  "))
            }
            Err(_) => String::new(),
        }
    }

    /// Poll a UPID until it stops; succeed only on `OK` (or `WARNINGS: n`).
    pub async fn wait_task(&self, upid: &str, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        let mut delay = Duration::from_millis(250);
        loop {
            let st = self.task_status(upid).await?;
            if st.status == "stopped" {
                let exit = st.exitstatus.unwrap_or_default();
                if exit == "OK" || exit.starts_with("WARNINGS") {
                    return Ok(());
                }
                let log = self.task_log_tail(upid).await;
                return Err(PveError::TaskFailed { upid: upid.to_string(), exitstatus: exit, log });
            }
            if Instant::now() >= deadline {
                return Err(PveError::TaskTimeout(upid.to_string()));
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_secs(2));
        }
    }

    /// Run a call that returns a UPID (or null for synchronous variants) and
    /// wait for the task.
    async fn task(&self, method: Method, path: &str, form: Option<&Form>, timeout: Duration) -> Result<()> {
        let v: Value = self.call(method, path, form).await?;
        match v {
            Value::String(upid) if upid.starts_with("UPID:") => self.wait_task(&upid, timeout).await,
            Value::Null => Ok(()),
            other => Err(PveError::Decode { path: path.to_string(), detail: format!("expected UPID, got {other}") }),
        }
    }

    // ---- mutating ------------------------------------------------------------
    // Callers hold `lock(vmid)` around these.

    pub async fn clone_lxc(&self, template: u32, p: &CloneParams) -> Result<()> {
        let mut form: Form = vec![("newid", p.newid.to_string()), ("hostname", p.hostname.clone())];
        if let Some(pool) = &p.pool {
            form.push(("pool", pool.clone()));
        }
        form.push(("full", if p.full { "1" } else { "0" }.into()));
        if p.full {
            if let Some(s) = &p.storage {
                form.push(("storage", s.clone()));
            }
        }
        if let Some(d) = &p.description {
            form.push(("description", d.clone()));
        }
        self.task(Method::POST, &self.lxc(template, "/clone"), Some(&form), Duration::from_secs(600)).await
    }

    pub async fn update_config(&self, vmid: u32, form: &Form) -> Result<()> {
        // Allocating a new mount point can take a while; PUT may return a UPID.
        self.task(Method::PUT, &self.lxc(vmid, "/config"), Some(form), Duration::from_secs(300)).await
    }

    pub async fn set_firewall_options(&self, vmid: u32, form: &Form) -> Result<()> {
        let _: Value = self.call(Method::PUT, &self.lxc(vmid, "/firewall/options"), Some(form)).await?;
        Ok(())
    }

    pub async fn add_firewall_rule(&self, vmid: u32, form: &Form) -> Result<()> {
        let _: Value = self.call(Method::POST, &self.lxc(vmid, "/firewall/rules"), Some(form)).await?;
        Ok(())
    }

    pub async fn start(&self, vmid: u32) -> Result<()> {
        self.task(Method::POST, &self.lxc(vmid, "/status/start"), Some(&vec![]), Duration::from_secs(120)).await
    }

    /// Hard stop.
    pub async fn stop(&self, vmid: u32) -> Result<()> {
        self.task(Method::POST, &self.lxc(vmid, "/status/stop"), Some(&vec![]), Duration::from_secs(120)).await
    }

    /// Clean shutdown, forced after `timeout_s`.
    pub async fn shutdown(&self, vmid: u32, timeout_s: u32) -> Result<()> {
        let form: Form = vec![("timeout", timeout_s.to_string()), ("forceStop", "1".into())];
        self.task(
            Method::POST,
            &self.lxc(vmid, "/status/shutdown"),
            Some(&form),
            Duration::from_secs(timeout_s as u64 + 60),
        )
        .await
    }

    pub async fn snapshot(&self, vmid: u32, name: &str, description: Option<&str>) -> Result<()> {
        let mut form: Form = vec![("snapname", name.to_string())];
        if let Some(d) = description {
            form.push(("description", d.to_string()));
        }
        self.task(Method::POST, &self.lxc(vmid, "/snapshot"), Some(&form), Duration::from_secs(300)).await
    }

    pub async fn rollback(&self, vmid: u32, name: &str) -> Result<()> {
        let path = self.lxc(vmid, &format!("/snapshot/{}/rollback", encode_segment(name)));
        self.task(Method::POST, &path, Some(&vec![]), Duration::from_secs(300)).await
    }

    pub async fn delete_snapshot(&self, vmid: u32, name: &str) -> Result<()> {
        let path = self.lxc(vmid, &format!("/snapshot/{}", encode_segment(name)));
        self.task(Method::DELETE, &path, None, Duration::from_secs(300)).await
    }

    pub async fn destroy(&self, vmid: u32) -> Result<()> {
        let form: Form = vec![("destroy-unreferenced-disks", "1".into()), ("purge", "1".into())];
        self.task(Method::DELETE, &self.lxc(vmid, ""), Some(&form), Duration::from_secs(300)).await
    }

    /// Reassign a volume (e.g. the `mp0` workspace) to another container.
    pub async fn move_volume_to(&self, vmid: u32, volume: &str, target_vmid: u32, target_volume: &str) -> Result<()> {
        let form: Form = vec![
            ("volume", volume.to_string()),
            ("target-vmid", target_vmid.to_string()),
            ("target-volume", target_volume.to_string()),
        ];
        self.task(Method::POST, &self.lxc(vmid, "/move_volume"), Some(&form), Duration::from_secs(300)).await
    }
}

fn encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b':' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_forms() {
        let colon = "AB:".repeat(31) + "AB";
        assert_eq!(parse_fingerprint(&colon), Some([0xAB; 32]));
        assert_eq!(parse_fingerprint(&"ab".repeat(32)), Some([0xAB; 32]));
        assert_eq!(parse_fingerprint("abcd"), None);
        assert_eq!(parse_fingerprint("zz"), None);
    }

    #[test]
    fn upid_encoding() {
        let upid = "UPID:pve:000A1B2C:0123ABCD:6745F00D:vzclone:2001:harness@pve!provisioner:";
        let e = encode_segment(upid);
        assert!(e.contains("harness%40pve%21provisioner"));
        assert!(!e.contains('/'));
        assert_eq!(encode_segment("pre-run_1"), "pre-run_1");
    }

    #[test]
    fn debug_redacts_secret() {
        let cfg = PveConfig {
            base_url: "https://x:8006".into(),
            node: "pve".into(),
            token_id: "harness@pve!provisioner".into(),
            token_secret: Secret::new("super-secret-value".into()),
            fingerprint_sha256: "00".repeat(32),
            request_timeout: Duration::from_secs(5),
        };
        let s = format!("{cfg:?}");
        assert!(!s.contains("super-secret-value"));
        let c = PveClient::new(&cfg).unwrap();
        assert!(!format!("{:?}", c.auth).contains("super-secret-value"));
    }
}
