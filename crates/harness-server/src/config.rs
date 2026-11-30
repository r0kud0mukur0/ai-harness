use std::{net::SocketAddr, path::PathBuf};

use anyhow::{Context, bail};

/// Cloudflare Access settings. When present, every request except `/healthz`
/// and `/v1/info` must carry a valid `Cf-Access-Jwt-Assertion`.
#[derive(Clone, Debug)]
pub struct AccessConfig {
    /// e.g. `https://myteam.cloudflareaccess.com`
    pub team_domain: String,
    /// The Access application's AUD tag.
    pub audience: String,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub bind: SocketAddr,
    pub database_url: String,
    pub engine_base_url: String,
    /// File holding the engine's bearer key (ENGINE_KEY_FILE); a missing file means no key.
    pub engine_key_file: Option<PathBuf>,
    /// The key itself (ENGINE_API_KEY), used when no key file is set.
    pub engine_api_key: Option<String>,
    /// Model for new replies (HARNESS_DEFAULT_MODEL); unset = the engine's first model.
    pub default_model: Option<String>,
    pub access: Option<AccessConfig>,
    /// Tailscale gate settings (HARNESS_TAILSCALE=1); meant for `tailscale serve`.
    pub tailscale: Option<crate::tailscale::TailscaleConfig>,
    pub max_concurrent_runs: usize,
    /// Model for chat titles (HARNESS_TITLE_MODEL); unset = the default model.
    pub title_model: Option<String>,
    pub session_days: i64,
    pub searxng_url: Option<String>,
    /// Offer web_search / fetch_url to the model (HARNESS_TOOLS=0 turns them off).
    pub tools_enabled: bool,
    /// `provisioner.toml` for per-user Proxmox sandboxes (unset = no sandbox tools).
    pub provisioner_config: Option<PathBuf>,
    /// Where the sandbox control endpoint listens, overriding provisioner.toml (e.g. 0.0.0.0:7443 in a container).
    pub control_listen: Option<SocketAddr>,
    /// Who gets a sandbox: "admins" (default), "all" or "none".
    pub sandbox_users: String,
    /// Static web UI served at `/` (HARNESS_WEB_DIR; unset = API only).
    pub web_dir: Option<PathBuf>,
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.to_string())
}

fn env_opt(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
        let bind: SocketAddr = env_or("HARNESS_BIND", "127.0.0.1:3100")
            .parse()
            .context("HARNESS_BIND must be host:port")?;

        let access = match (env_opt("CF_ACCESS_TEAM_DOMAIN"), env_opt("CF_ACCESS_AUD")) {
            (Some(t), Some(a)) => Some(AccessConfig { team_domain: t.trim_end_matches('/').to_string(), audience: a }),
            (None, None) => None,
            _ => bail!("set both CF_ACCESS_TEAM_DOMAIN and CF_ACCESS_AUD, or neither"),
        };
        let tailscale = crate::tailscale::TailscaleConfig::from_env();
        // Tailscale trusts only loopback peers; it cannot authorize a public bind.
        if access.is_none() && !bind.ip().is_loopback() && env_or("HARNESS_ALLOW_NO_ACCESS", "") != "1" {
            bail!(
                "binding {bind} without Cloudflare Access verification; set CF_ACCESS_TEAM_DOMAIN/CF_ACCESS_AUD, \
                 bind to loopback for Tailscale, or set HARNESS_ALLOW_NO_ACCESS=1 for a trusted network only"
            );
        }
        Ok(Self {
            bind,
            database_url: std::env::var("DATABASE_URL").context("DATABASE_URL is required (postgres://...)")?,
            engine_base_url: env_or("ENGINE_BASE_URL", "http://127.0.0.1:11434/v1").trim_end_matches('/').to_string(),
            engine_key_file: env_opt("ENGINE_KEY_FILE").map(PathBuf::from),
            engine_api_key: env_opt("ENGINE_API_KEY"),
            default_model: env_opt("HARNESS_DEFAULT_MODEL"),
            access,
            tailscale,
            max_concurrent_runs: env_or("HARNESS_MAX_CONCURRENT_RUNS", "2").parse().context("HARNESS_MAX_CONCURRENT_RUNS")?,
            title_model: env_opt("HARNESS_TITLE_MODEL"),
            session_days: env_or("HARNESS_SESSION_DAYS", "90").parse().context("HARNESS_SESSION_DAYS")?,
            searxng_url: env_opt("SEARXNG_URL"),
            tools_enabled: env_or("HARNESS_TOOLS", "1") != "0",
            provisioner_config: env_opt("HARNESS_PROVISIONER_CONFIG").map(PathBuf::from),
            control_listen: env_opt("HARNESS_CONTROL_LISTEN").map(|v| v.parse()).transpose().context("HARNESS_CONTROL_LISTEN must be host:port")?,
            sandbox_users: env_or("HARNESS_SANDBOX_USERS", "admins"),
            web_dir: env_opt("HARNESS_WEB_DIR").map(PathBuf::from),
        })
    }
}
