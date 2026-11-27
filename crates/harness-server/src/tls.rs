//! HTTPS on the LAN with a Let's Encrypt certificate (DNS-01 through Cloudflare).
//!
//! With split DNS (e.g. a router override), the public hostname resolves to
//! this server on the local network, so phones and browsers talk to it
//! directly instead of going out through Cloudflare. This listener has no Cloudflare
//! Access in front of it, so it only accepts private source addresses; the
//! tunnel-facing listener keeps requiring Access.
//!
//! The certificate lives in `HARNESS_TLS_DIR` (cert.pem, key.pem, acme-account.json)
//! and is renewed when it has under 30 days left; the listener reloads it in place.

use std::{
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, bail};
use axum::{
    extract::{ConnectInfo, Request},
    middleware::Next,
    response::{IntoResponse, Response},
};
use axum_server::tls_rustls::RustlsConfig;
use instant_acme::{
    Account, AccountCredentials, AuthorizationStatus, ChallengeType, Identifier, LetsEncrypt, NewAccount, NewOrder,
    OrderStatus,
};
use ipnet::IpNet;
use serde_json::{Value, json};

use crate::{AppState, error::ApiError};

const RENEW_BEFORE_DAYS: i64 = 30;

#[derive(Clone, Debug)]
pub struct LanConfig {
    pub bind: SocketAddr,
    pub domain: String,
    pub dir: PathBuf,
    pub cloudflare_token_file: Option<PathBuf>,
    /// Let's Encrypt terms accepted by the operator (HARNESS_ACME_AGREE_TOS=1).
    pub acme_agreed: bool,
    pub acme_staging: bool,
    pub nets: Vec<IpNet>,
}

impl LanConfig {
    /// `None` unless HARNESS_LAN_BIND is set.
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        let Some(bind) = env("HARNESS_LAN_BIND") else { return Ok(None) };
        let nets = env("HARNESS_LAN_NETS")
            .unwrap_or_else(|| "10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,fc00::/7,fe80::/10".into())
            .split(',')
            .map(|n| n.trim().parse::<IpNet>().with_context(|| format!("HARNESS_LAN_NETS: bad network {n:?}")))
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(Some(Self {
            bind: bind.parse().context("HARNESS_LAN_BIND must be host:port")?,
            domain: env("HARNESS_LAN_DOMAIN").context("HARNESS_LAN_DOMAIN is required with HARNESS_LAN_BIND")?,
            dir: PathBuf::from(env("HARNESS_TLS_DIR").unwrap_or_else(|| "/data/tls".into())),
            cloudflare_token_file: env("CLOUDFLARE_DNS_TOKEN_FILE").map(PathBuf::from),
            acme_agreed: env("HARNESS_ACME_AGREE_TOS").as_deref() == Some("1"),
            acme_staging: env("HARNESS_ACME_STAGING").as_deref() == Some("1"),
            nets,
        }))
    }

    fn cert(&self) -> PathBuf {
        self.dir.join("cert.pem")
    }
    fn key(&self) -> PathBuf {
        self.dir.join("key.pem")
    }
}

fn env(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.trim().is_empty())
}

/// Only private source addresses may use the LAN listener.
pub async fn require_lan(nets: Arc<Vec<IpNet>>, req: Request, next: Next) -> Response {
    let ip = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| canonical(c.0.ip()));
    match ip {
        Some(ip) if nets.iter().any(|n| n.contains(&ip)) => next.run(req).await,
        _ => ApiError::Forbidden("this address is for the local network; use the public address".into()).into_response(),
    }
}

fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    }
}

/// Days until the certificate at `path` expires (negative when expired).
fn days_left(path: &Path) -> anyhow::Result<i64> {
    let pem = std::fs::read(path)?;
    let (_, p) = x509_parser::pem::parse_x509_pem(&pem).map_err(|e| anyhow::anyhow!("reading {path:?}: {e}"))?;
    let cert = p.parse_x509().map_err(|e| anyhow::anyhow!("parsing {path:?}: {e}"))?;
    let not_after = cert.validity().not_after.timestamp();
    Ok((not_after - chrono::Utc::now().timestamp()) / 86_400)
}

/// Serve the LAN listener; obtains a certificate first if there is none.
pub async fn serve(state: AppState, cfg: LanConfig) -> anyhow::Result<()> {
    rustls::crypto::ring::default_provider().install_default().ok();
    std::fs::create_dir_all(&cfg.dir).with_context(|| format!("creating {:?}", cfg.dir))?;
    let needs = match days_left(&cfg.cert()) {
        Ok(d) => d < RENEW_BEFORE_DAYS,
        Err(_) => true,
    };
    if needs {
        issue(&cfg).await.context("obtaining the LAN certificate")?;
    }
    let tls = RustlsConfig::from_pem_file(cfg.cert(), cfg.key()).await.context("loading the LAN certificate")?;
    tracing::info!(bind = %cfg.bind, domain = %cfg.domain, days_left = days_left(&cfg.cert()).unwrap_or(-1), "LAN HTTPS listener up");

    let renew_cfg = cfg.clone();
    let renew_tls = tls.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(12 * 3600));
        tick.tick().await;
        loop {
            tick.tick().await;
            match days_left(&renew_cfg.cert()) {
                Ok(d) if d >= RENEW_BEFORE_DAYS => continue,
                _ => {}
            }
            match issue(&renew_cfg).await {
                Ok(()) => match renew_tls.reload_from_pem_file(renew_cfg.cert(), renew_cfg.key()).await {
                    Ok(()) => tracing::info!("LAN certificate renewed and reloaded"),
                    Err(e) => tracing::error!(error = %e, "reloading the renewed LAN certificate failed"),
                },
                Err(e) => tracing::error!(error = format!("{e:#}"), "renewing the LAN certificate failed; retrying in 12 h"),
            }
        }
    });

    let app = crate::api::lan_router(state, Arc::new(cfg.nets.clone()));
    axum_server::bind_rustls(cfg.bind, tls)
        .serve(app.into_make_service_with_connect_info::<SocketAddr>())
        .await
        .context("LAN listener stopped")
}

/// Order a certificate for `cfg.domain` with a DNS-01 challenge.
async fn issue(cfg: &LanConfig) -> anyhow::Result<()> {
    if !cfg.acme_agreed {
        bail!("no certificate in {:?} and HARNESS_ACME_AGREE_TOS is not 1 (Let's Encrypt terms not accepted)", cfg.dir);
    }
    let token_file = cfg.cloudflare_token_file.as_ref().context("CLOUDFLARE_DNS_TOKEN_FILE is not set")?;
    let token = std::fs::read_to_string(token_file).with_context(|| format!("reading {token_file:?}"))?.trim().to_string();
    let cf = Cloudflare::new(token, &cfg.domain).await?;

    let account = account(cfg).await?;
    let ident = Identifier::Dns(cfg.domain.clone());
    let mut order = account.new_order(&NewOrder { identifiers: &[ident] }).await.context("new ACME order")?;
    let mut records = Vec::new();
    let result = async {
        for authz in order.authorizations().await? {
            if authz.status != AuthorizationStatus::Pending {
                continue;
            }
            let ch = authz
                .challenges
                .iter()
                .find(|c| c.r#type == ChallengeType::Dns01)
                .context("no dns-01 challenge offered")?;
            let value = order.key_authorization(ch).dns_value();
            records.push(cf.add_txt(&format!("_acme-challenge.{}", cfg.domain), &value).await?);
            // Cloudflare's authoritative servers pick it up within seconds.
            tokio::time::sleep(Duration::from_secs(15)).await;
            order.set_challenge_ready(&ch.url).await?;
        }
        let mut wait = Duration::from_secs(3);
        let status = loop {
            tokio::time::sleep(wait).await;
            let st = order.refresh().await?;
            if matches!(st.status, OrderStatus::Ready | OrderStatus::Invalid | OrderStatus::Valid) {
                break st.status;
            }
            wait = (wait * 2).min(Duration::from_secs(30));
            if wait >= Duration::from_secs(30) && st.status == OrderStatus::Pending {
                bail!("the DNS challenge was not validated in time");
            }
        };
        if status == OrderStatus::Invalid {
            bail!("Let's Encrypt rejected the order: {:?}", order.state().error);
        }
        let key = rcgen::KeyPair::generate()?;
        let mut params = rcgen::CertificateParams::new(vec![cfg.domain.clone()])?;
        params.distinguished_name = rcgen::DistinguishedName::new();
        let csr = params.serialize_request(&key)?;
        if status == OrderStatus::Ready {
            order.finalize(csr.der()).await?;
        }
        let chain = loop {
            if let Some(c) = order.certificate().await? {
                break c;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        };
        write_private(&cfg.key(), key.serialize_pem().as_bytes())?;
        std::fs::write(cfg.cert(), chain)?;
        anyhow::Ok(())
    }
    .await;
    for id in records {
        if let Err(e) = cf.delete(&id).await {
            tracing::warn!(error = %e, "removing the ACME TXT record failed");
        }
    }
    result?;
    tracing::info!(domain = %cfg.domain, "obtained a Let's Encrypt certificate");
    Ok(())
}

async fn account(cfg: &LanConfig) -> anyhow::Result<Account> {
    let path = cfg.dir.join(if cfg.acme_staging { "acme-account-staging.json" } else { "acme-account.json" });
    if let Ok(raw) = std::fs::read(&path) {
        let creds: AccountCredentials = serde_json::from_slice(&raw)?;
        return Ok(Account::from_credentials(creds).await?);
    }
    let url = if cfg.acme_staging { LetsEncrypt::Staging.url() } else { LetsEncrypt::Production.url() };
    let (account, creds) = Account::create(
        &NewAccount { contact: &[], terms_of_service_agreed: true, only_return_existing: false },
        url,
        None,
    )
    .await
    .context("creating the ACME account")?;
    write_private(&path, &serde_json::to_vec(&creds)?)?;
    Ok(account)
}

fn write_private(path: &Path, data: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(path)?.write_all(data)?;
    Ok(())
}

/// Just enough of the Cloudflare API to add and remove a TXT record.
struct Cloudflare {
    http: reqwest::Client,
    token: String,
    zone: String,
}

impl Cloudflare {
    async fn new(token: String, domain: &str) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder().timeout(Duration::from_secs(20)).build()?;
        let labels: Vec<&str> = domain.split('.').collect();
        // Walk up from the full name until a zone matches (harness.example.com -> example.com).
        for i in 0..labels.len().saturating_sub(1) {
            let name = labels[i..].join(".");
            let v: Value = http
                .get("https://api.cloudflare.com/client/v4/zones")
                .query(&[("name", name.as_str())])
                .bearer_auth(&token)
                .send()
                .await?
                .json()
                .await?;
            if let Some(id) = v["result"].as_array().and_then(|a| a.first()).and_then(|z| z["id"].as_str()) {
                return Ok(Self { http, token, zone: id.to_string() });
            }
            if v["success"] == json!(false) {
                bail!("Cloudflare: {}", v["errors"]);
            }
        }
        bail!("no Cloudflare zone found for {domain} with this token")
    }

    async fn add_txt(&self, name: &str, content: &str) -> anyhow::Result<String> {
        let v: Value = self
            .http
            .post(format!("https://api.cloudflare.com/client/v4/zones/{}/dns_records", self.zone))
            .bearer_auth(&self.token)
            .json(&json!({ "type": "TXT", "name": name, "content": content, "ttl": 60 }))
            .send()
            .await?
            .json()
            .await?;
        v["result"]["id"].as_str().map(str::to_string).with_context(|| format!("Cloudflare: {}", v["errors"]))
    }

    async fn delete(&self, id: &str) -> anyhow::Result<()> {
        self.http
            .delete(format!("https://api.cloudflare.com/client/v4/zones/{}/dns_records/{id}", self.zone))
            .bearer_auth(&self.token)
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lan_ranges() {
        let nets: Vec<IpNet> = ["192.168.0.0/16", "fc00::/7"].iter().map(|n| n.parse().unwrap()).collect();
        let ok = |s: &str| nets.iter().any(|n| n.contains(&canonical(s.parse().unwrap())));
        assert!(ok("192.168.1.50"));
        assert!(ok("::ffff:192.168.1.50"));
        assert!(ok("fd12::1"));
        assert!(!ok("104.21.77.21"));
        assert!(!ok("::ffff:8.8.8.8"));
    }
}
