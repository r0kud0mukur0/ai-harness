//! Where the CLI keeps its settings and secrets.
//!
//! Settings (server URL, service-token Client ID, email) live in
//! `<config dir>/harness/config.json`. Secrets (the service-token Client Secret
//! and the `hs_` session token) go to the OS credential store: Windows
//! Credential Manager or the macOS Keychain. Where there is none (a Linux box
//! without a secret service), they fall back to `<config dir>/harness/secrets.json`
//! with mode 600.
//!
//! Environment variables override everything, for scripts and CI:
//! HARNESS_URL, HARNESS_TOKEN, CF_ACCESS_CLIENT_ID, CF_ACCESS_CLIENT_SECRET.

use std::{collections::BTreeMap, path::PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

const SERVICE: &str = "harness-cli";

/// How the CLI reaches the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Connection {
    Direct,
    Cloudflare,
    Tailscale,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub server: Option<String>,
    #[serde(default)]
    pub connection: Option<Connection>,
    #[serde(default)]
    pub service_token_id: Option<String>,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    /// Conversation `harness-cli chat -c` continues.
    #[serde(default)]
    pub last_conversation: Option<String>,
    /// `harness-cli agent -c`: "<server>|<folder>" -> agent conversation id.
    #[serde(default)]
    pub agent_sessions: BTreeMap<String, String>,
}

fn dir() -> anyhow::Result<PathBuf> {
    Ok(dirs::config_dir().context("no config directory on this system")?.join("harness"))
}

impl Config {
    pub fn load() -> anyhow::Result<Self> {
        let p = dir()?.join("config.json");
        match std::fs::read(&p) {
            Ok(b) => serde_json::from_slice(&b).with_context(|| format!("reading {p:?}")),
            Err(_) => Ok(Self::default()),
        }
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let d = dir()?;
        std::fs::create_dir_all(&d)?;
        std::fs::write(d.join("config.json"), serde_json::to_vec_pretty(self)?)?;
        Ok(())
    }

    pub fn server(&self) -> String {
        std::env::var("HARNESS_URL")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| self.server.clone())
            .map(|s| normalize_server(&s))
            .unwrap_or_default()
    }
}

/// `ai.example.com` -> `https://ai.example.com`, without a trailing slash.
pub fn normalize_server(s: &str) -> String {
    let s = s.trim().trim_end_matches('/');
    if s.is_empty() || s.contains("://") { s.to_string() } else { format!("https://{s}") }
}

/// Secret names, keyed per server so two servers do not share a session.
pub fn session_key(server: &str) -> String {
    format!("session:{server}")
}
pub const SERVICE_SECRET_KEY: &str = "cf-access-client-secret";

pub fn get_secret(name: &str) -> Option<String> {
    match keyring::Entry::new(SERVICE, name).and_then(|e| e.get_password()) {
        Ok(v) => Some(v),
        Err(keyring::Error::NoEntry) => file_secrets().ok().and_then(|m| m.get(name).cloned()),
        Err(_) => file_secrets().ok().and_then(|m| m.get(name).cloned()),
    }
}

pub fn set_secret(name: &str, value: &str) -> anyhow::Result<()> {
    match keyring::Entry::new(SERVICE, name).and_then(|e| e.set_password(value)) {
        Ok(()) => Ok(()),
        Err(_) => {
            let mut m = file_secrets().unwrap_or_default();
            m.insert(name.to_string(), value.to_string());
            write_file_secrets(&m)
        }
    }
}

pub fn delete_secret(name: &str) {
    if let Ok(e) = keyring::Entry::new(SERVICE, name) {
        let _ = e.delete_credential();
    }
    if let Ok(mut m) = file_secrets() {
        if m.remove(name).is_some() {
            let _ = write_file_secrets(&m);
        }
    }
}

fn file_secrets() -> anyhow::Result<BTreeMap<String, String>> {
    Ok(serde_json::from_slice(&std::fs::read(dir()?.join("secrets.json"))?)?)
}

fn write_file_secrets(m: &BTreeMap<String, String>) -> anyhow::Result<()> {
    use std::io::Write;
    let d = dir()?;
    std::fs::create_dir_all(&d)?;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(d.join("secrets.json"))?.write_all(&serde_json::to_vec(m)?)?;
    Ok(())
}
