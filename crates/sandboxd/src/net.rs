//! TLS + WebSocket dialing, enrollment and on-disk identity.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use harness_sandbox_proto as proto;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use crate::config::Config;

pub type Ws = WebSocketStream<TlsStream<TcpStream>>;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub fn ws_config() -> WebSocketConfig {
    let mut c = WebSocketConfig::default();
    c.max_message_size = Some(proto::MAX_FRAME_BYTES);
    c.max_frame_size = Some(proto::MAX_FRAME_BYTES);
    c
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn roots(ca_path: &Path) -> Result<rustls::RootCertStore> {
    let mut store = rustls::RootCertStore::empty();
    for cert in CertificateDer::pem_file_iter(ca_path)
        .with_context(|| format!("reading CA {}", ca_path.display()))?
    {
        store.add(cert?)?;
    }
    if store.is_empty() {
        bail!("no CA certificate in {}", ca_path.display());
    }
    Ok(store)
}

fn client_config(cfg: &Config, with_identity: bool) -> Result<rustls::ClientConfig> {
    let builder = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_root_certificates(roots(&cfg.ca_cert)?);
    if with_identity {
        let chain: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cfg.cert_path())?
            .collect::<Result<_, _>>()?;
        let key = PrivateKeyDer::from_pem_file(cfg.key_path())?;
        Ok(builder.with_client_auth_cert(chain, key)?)
    } else {
        Ok(builder.with_no_client_auth())
    }
}

/// Dial the control endpoint and upgrade to a WebSocket on `path`.
pub async fn dial(cfg: &Config, path: &str, with_identity: bool) -> Result<Ws> {
    let tls = TlsConnector::from(Arc::new(client_config(cfg, with_identity)?));
    let server_name = ServerName::try_from(cfg.server_name())
        .map_err(|e| anyhow!("bad server name: {e}"))?;
    let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(&cfg.control))
        .await
        .context("connect timeout")?
        .with_context(|| format!("connecting to {}", cfg.control))?;
    tcp.set_nodelay(true).ok();
    let stream = tokio::time::timeout(CONNECT_TIMEOUT, tls.connect(server_name, tcp))
        .await
        .context("TLS handshake timeout")?
        .context("TLS handshake")?;
    let url = format!("wss://{}{}", cfg.control, path);
    let (ws, _resp) = tokio::time::timeout(
        CONNECT_TIMEOUT,
        tokio_tungstenite::client_async_with_config(url, stream, Some(ws_config())),
    )
    .await
    .context("WebSocket handshake timeout")?
    .context("WebSocket handshake")?;
    Ok(ws)
}

pub fn has_identity(cfg: &Config) -> bool {
    cfg.key_path().is_file() && cfg.cert_path().is_file()
}

/// Remove a stale identity so the next loop re-enrolls.
pub fn forget_identity(cfg: &Config) {
    let _ = std::fs::remove_file(cfg.cert_path());
    let _ = std::fs::remove_file(cfg.key_path());
}

/// First-boot enrollment: create a key locally, send a CSR, store the cert.
pub async fn enroll(cfg: &Config, vmid: u32, hostname: &str) -> Result<()> {
    let key = rcgen::KeyPair::generate()?;
    let mut params = rcgen::CertificateParams::new(Vec::<String>::new())?;
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, proto::client_cert_cn(vmid));
    let csr = params.serialize_request(&key)?.pem()?;

    let mut ws = dial(cfg, proto::ENROLL_PATH, false).await?;
    let req = proto::EnrollRequest {
        protocol: proto::PROTOCOL_VERSION,
        vmid,
        hostname: hostname.to_string(),
        csr_pem: csr,
    };
    ws.send(Message::Text(proto::encode(&req).into())).await?;
    let reply = tokio::time::timeout(Duration::from_secs(30), ws.next())
        .await
        .context("enrollment reply timeout")?
        .ok_or_else(|| anyhow!("control endpoint closed during enrollment"))??;
    let _ = ws.close(None).await;
    let text = match reply {
        Message::Text(t) => t,
        other => bail!("unexpected enrollment frame: {other:?}"),
    };
    match proto::decode::<proto::EnrollResponse>(&text)? {
        proto::EnrollResponse::Issued { cert_pem } => {
            store_identity(cfg, &key.serialize_pem(), &cert_pem)?;
            Ok(())
        }
        proto::EnrollResponse::Rejected { reason } => bail!("enrollment rejected: {reason}"),
    }
}

fn store_identity(cfg: &Config, key_pem: &str, cert_pem: &str) -> Result<()> {
    std::fs::create_dir_all(&cfg.state_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&cfg.state_dir, std::fs::Permissions::from_mode(0o700))?;
    }
    write_private(&cfg.key_path(), key_pem.as_bytes())?;
    write_private(&cfg.cert_path(), cert_pem.as_bytes())?;
    Ok(())
}

fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("tmp");
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// VMID from config, else from the `sbx-<vmid>` hostname set at clone time.
pub fn detect_identity(cfg: &Config) -> Result<(u32, String)> {
    let hostname = read_hostname();
    if let Some(v) = cfg.vmid {
        return Ok((v, hostname));
    }
    let vmid = proto::parse_sandbox_hostname(&hostname)
        .ok_or_else(|| anyhow!("hostname {hostname:?} is not sbx-<vmid> and no vmid configured"))?;
    Ok((vmid, hostname))
}

pub fn read_hostname() -> String {
    for p in ["/proc/sys/kernel/hostname", "/etc/hostname"] {
        if let Ok(s) = std::fs::read_to_string(p) {
            let s = s.trim();
            if !s.is_empty() {
                return s.to_string();
            }
        }
    }
    std::env::var("HOSTNAME").unwrap_or_default()
}
