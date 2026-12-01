//! `provisioner.toml` (on the Burrow VM, e.g. `/opt/burrow/sandbox/provisioner.toml`).
//!
//! ```toml
//! [proxmox]
//! url = "https://10.0.0.10:8006"
//! node = "pve"
//! token_id = "burrow@pve!provisioner"
//! token_secret_file = "/opt/burrow/sandbox/secrets/proxmox-token"
//! fingerprint_sha256 = "AB:CD:..."
//!
//! [sandbox]
//! template_vmid = 9000
//!
//! [control]
//! listen = "10.88.0.1:7443"
//! ca_cert = "/opt/burrow/sandbox/pki/sandbox-ca.pem"
//! ca_key = "/opt/burrow/sandbox/secrets/sandbox-ca.key"
//! server_cert = "/opt/burrow/sandbox/pki/control.pem"
//! server_key = "/opt/burrow/sandbox/secrets/control.key"
//! ```

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::control::{ControlConfig, PeerBinding};
use crate::pve::PveConfig;
use crate::sandbox::SandboxSettings;
use crate::secret::Secret;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileConfig {
    pub proxmox: ProxmoxSection,
    pub sandbox: SandboxSettings,
    pub control: ControlSection,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProxmoxSection {
    pub url: String,
    pub node: String,
    pub token_id: String,
    pub token_secret_file: PathBuf,
    pub fingerprint_sha256: String,
    #[serde(default = "d_timeout")]
    pub request_timeout_s: u64,
}

fn d_timeout() -> u64 {
    30
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlSection {
    pub listen: SocketAddr,
    pub ca_cert: PathBuf,
    pub ca_key: PathBuf,
    pub server_cert: PathBuf,
    pub server_key: PathBuf,
}

impl FileConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }

    pub fn pve(&self) -> Result<PveConfig> {
        Ok(PveConfig {
            base_url: self.proxmox.url.clone(),
            node: self.proxmox.node.clone(),
            token_id: self.proxmox.token_id.clone(),
            token_secret: Secret::from_file(&self.proxmox.token_secret_file)?,
            fingerprint_sha256: self.proxmox.fingerprint_sha256.clone(),
            request_timeout: Duration::from_secs(self.proxmox.request_timeout_s),
        })
    }

    pub fn control(&self) -> Result<ControlConfig> {
        let read = |p: &Path| std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()));
        Ok(ControlConfig {
            listen: self.control.listen,
            ca_cert_pem: read(&self.control.ca_cert)?,
            ca_key_pem: Secret::from_file(&self.control.ca_key)?.expose().to_string() + "\n",
            server_cert_pem: read(&self.control.server_cert)?,
            server_key_pem: Secret::from_file(&self.control.server_key)?.expose().to_string() + "\n",
            binding: PeerBinding::Plan(self.sandbox.plan),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_example() {
        let doc = include_str!("config.rs");
        let example: String = doc
            .lines()
            .skip_while(|l| !l.starts_with("//! ```toml"))
            .skip(1)
            .take_while(|l| !l.starts_with("//! ```"))
            .map(|l| l.trim_start_matches("//!").trim_start())
            .collect::<Vec<_>>()
            .join("\n");
        let c: FileConfig = toml::from_str(&example).unwrap();
        assert_eq!(c.sandbox.template_vmid, 9000);
        assert_eq!(c.control.listen.port(), 7443);
        assert_eq!(c.proxmox.request_timeout_s, 30);
    }
}
