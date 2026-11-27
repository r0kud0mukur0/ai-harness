use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

/// `/etc/sandboxd/config.toml`, baked into the template.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Control endpoint, `host:port`. Default `10.88.0.1:7443`.
    #[serde(default = "default_control")]
    pub control: String,
    /// TLS server name expected on the control endpoint's certificate.
    /// An IP literal matches an IP SAN. Default: the host part of `control`.
    #[serde(default)]
    pub server_name: Option<String>,
    /// Platform CA certificate (public), baked into the template.
    #[serde(default = "default_ca")]
    pub ca_cert: PathBuf,
    /// Where the per-sandbox key and certificate live (root-only, 0700).
    #[serde(default = "default_state")]
    pub state_dir: PathBuf,
    #[serde(default = "default_workspace")]
    pub workspace: PathBuf,
    #[serde(default = "default_agent")]
    pub agent_user: String,
    /// Override the VMID (normally parsed from the `sbx-<vmid>` hostname).
    #[serde(default)]
    pub vmid: Option<u32>,
    /// Extra environment for every command, e.g. the egress proxy.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Concurrency caps.
    #[serde(default = "default_max_execs")]
    pub max_execs: usize,
    #[serde(default = "default_max_ptys")]
    pub max_ptys: usize,
}

fn default_control() -> String {
    format!("10.88.0.1:{}", harness_sandbox_proto::DEFAULT_CONTROL_PORT)
}
fn default_ca() -> PathBuf {
    PathBuf::from("/etc/sandboxd/ca.pem")
}
fn default_state() -> PathBuf {
    PathBuf::from("/var/lib/sandboxd")
}
fn default_workspace() -> PathBuf {
    PathBuf::from(harness_sandbox_proto::WORKSPACE_ROOT)
}
fn default_agent() -> String {
    harness_sandbox_proto::AGENT_USER.to_string()
}
fn default_max_execs() -> usize {
    32
}
fn default_max_ptys() -> usize {
    8
}

impl Default for Config {
    fn default() -> Self {
        toml::from_str("").expect("defaults parse")
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("parsing {}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self> {
        Ok(toml::from_str(text)?)
    }

    pub fn server_name(&self) -> String {
        if let Some(s) = &self.server_name {
            return s.clone();
        }
        // Strip the port; handle `[v6]:port`.
        let c = self.control.as_str();
        if let Some(rest) = c.strip_prefix('[') {
            return rest.split(']').next().unwrap_or(rest).to_string();
        }
        c.rsplit_once(':').map(|(h, _)| h).unwrap_or(c).to_string()
    }

    pub fn key_path(&self) -> PathBuf {
        self.state_dir.join("client.key")
    }
    pub fn cert_path(&self) -> PathBuf {
        self.state_dir.join("client.pem")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults() {
        let c = Config::default();
        assert_eq!(c.control, "10.88.0.1:7443");
        assert_eq!(c.server_name(), "10.88.0.1");
        assert_eq!(c.workspace, PathBuf::from("/workspace"));
        assert_eq!(c.agent_user, "agent");
        assert!(c.vmid.is_none());
    }

    #[test]
    fn overrides() {
        let c = Config::parse(
            r#"
control = "ctl.example:9000"
vmid = 2005
[env]
http_proxy = "http://10.88.0.1:3128"
"#,
        )
        .unwrap();
        assert_eq!(c.server_name(), "ctl.example");
        assert_eq!(c.vmid, Some(2005));
        assert_eq!(c.env["http_proxy"], "http://10.88.0.1:3128");
    }

    #[test]
    fn rejects_unknown_keys() {
        assert!(Config::parse("bogus = 1").is_err());
    }
}
