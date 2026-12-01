//! sandboxd — the in-sandbox agent of the Burrow platform.
//!
//! Runs as a systemd service in each per-user LXC. It never listens on a
//! port: it dials out to the control endpoint on the Burrow VM (10.88.0.1:7443),
//! authenticates with a per-sandbox client certificate obtained at first
//! boot, and then serves exec / PTY / file / health requests, running every
//! command as the unprivileged `agent` user inside `/workspace`.

pub mod config;
pub mod exec;
pub mod files;
pub mod health;
pub mod net;
pub mod pty;
pub mod runtime;
pub mod session;
pub mod users;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use harness_sandbox_proto as proto;
use tokio_tungstenite::tungstenite::Message;

pub const DEFAULT_CONFIG: &str = "/etc/sandboxd/config.toml";
const MAX_BACKOFF: Duration = Duration::from_secs(30);

pub async fn run(cfg: config::Config, vmid: u32, hostname: String) -> Result<()> {
    prepare_workspace(&cfg)?;
    let rt = Arc::new(runtime::Runtime::new(cfg.clone())?);
    tracing::info!(vmid, %hostname, control = %cfg.control, "sandboxd starting");

    let main_loop = async {
        let mut backoff = Duration::from_secs(1);
        loop {
            match connect_once(&cfg, &rt, vmid, &hostname).await {
                Ok(()) => {
                    tracing::info!("session ended");
                    backoff = Duration::from_secs(1);
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    tracing::warn!("connection failed: {msg}");
                    if identity_rejected(&msg) {
                        tracing::warn!("control endpoint rejected our certificate; re-enrolling");
                        net::forget_identity(&cfg);
                    }
                }
            }
            tokio::time::sleep(jitter(backoff)).await;
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    };

    tokio::select! {
        _ = main_loop => Ok(()),
        _ = shutdown_signal() => {
            tracing::info!("shutting down");
            Ok(())
        }
    }
}

pub async fn connect_once(cfg: &config::Config, rt: &Arc<runtime::Runtime>, vmid: u32, hostname: &str) -> Result<()> {
    if !net::has_identity(cfg) {
        tracing::info!("no client certificate yet; enrolling");
        net::enroll(cfg, vmid, hostname).await.context("enrollment")?;
        tracing::info!("enrolled");
    }
    let mut ws = net::dial(cfg, proto::CONNECT_PATH, true).await?;
    let hello = proto::Hello {
        protocol: proto::PROTOCOL_VERSION,
        vmid,
        hostname: hostname.to_string(),
        daemon_version: env!("CARGO_PKG_VERSION").to_string(),
        capabilities: vec!["exec".into(), "pty".into(), "files".into(), "health".into(),proto::SCOPED_FILES_CAPABILITY.into()],
    };
    ws.send(Message::Text(proto::encode(&hello).into())).await?;
    let welcome = tokio::time::timeout(Duration::from_secs(15), ws.next())
        .await
        .context("no welcome from control endpoint")?
        .ok_or_else(|| anyhow!("closed before welcome"))??;
    let Message::Text(t) = welcome else { bail!("unexpected welcome frame") };
    match proto::decode::<proto::Welcome>(&t)? {
        proto::Welcome::Accepted { protocol } => {
            tracing::info!(protocol, "connected to control endpoint");
        }
        proto::Welcome::Rejected { reason } => bail!("rejected by control endpoint: {reason}"),
    }
    session::serve(ws, rt.clone()).await
}

/// Errors that mean our stored identity is no good (CA rotated, cert expired
/// or revoked, or the control plane explicitly asked us to re-enroll).
fn identity_rejected(msg: &str) -> bool {
    ["BadCertificate", "UnknownCA", "CertificateExpired", "CertificateRevoked", "CertificateUnknown", "re-enroll"]
        .iter()
        .any(|k| msg.contains(k))
}

fn jitter(d: Duration) -> Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|t| t.subsec_nanos())
        .unwrap_or(0);
    d + Duration::from_millis((nanos % 1000) as u64 * d.as_millis().min(1000) as u64 / 4000)
}

/// Make sure /workspace exists and belongs to the agent (a freshly
/// allocated Proxmox mount point is owned by container root).
fn prepare_workspace(cfg: &config::Config) -> Result<()> {
    let ws = &cfg.workspace;
    if !ws.exists() {
        std::fs::create_dir_all(ws).with_context(|| format!("creating {}", ws.display()))?;
    }
    #[cfg(unix)]
    if runtime::is_root() {
        use std::os::unix::fs::MetadataExt;
        let agent = users::lookup(&cfg.agent_user).ok_or_else(|| anyhow!("no user {}", cfg.agent_user))?;
        let meta = std::fs::metadata(ws)?;
        if meta.uid() != agent.uid {
            std::os::unix::fs::chown(ws, Some(agent.uid), Some(agent.gid))?;
            tracing::info!("chowned {} to {}", ws.display(), agent.name);
        }
        // lost+found from mkfs stays root-owned; that's fine.
    }
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_errors() {
        assert!(identity_rejected("TLS handshake: received fatal alert: UnknownCA"));
        assert!(identity_rejected("rejected by control endpoint: unknown sandbox, re-enroll"));
        assert!(!identity_rejected("connecting to 10.88.0.1:7443: Connection refused"));
    }

    #[test]
    fn jitter_bounded() {
        let d = Duration::from_secs(4);
        let j = jitter(d);
        assert!(j >= d && j <= d + Duration::from_millis(250));
    }
}
