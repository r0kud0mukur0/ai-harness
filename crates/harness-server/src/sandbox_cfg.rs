//! Settings of the sandbox workstream (egress proxy, secrets, MCP, compaction),
//! read from the environment once at start.

use std::{net::SocketAddr, path::PathBuf};

use anyhow::{Context, bail};
use harness_egress::Mode;

#[derive(Clone, Debug)]
pub struct SandboxSettings {
    /// Where the egress proxy listens (HARNESS_EGRESS_LISTEN, e.g. 10.88.0.1:3128
    /// or 0.0.0.0:3128 in a container). Unset = no proxy; sandboxes stay offline.
    pub egress_listen: Option<SocketAddr>,
    /// HARNESS_EGRESS_MODE: allowlist (default) or denylist.
    pub egress_mode: Mode,
    /// HARNESS_EGRESS_PORTS: destination ports allowed (default 80,443).
    pub egress_ports: Vec<u16>,
    /// HARNESS_EGRESS_USER_RULES=0 stops non-admins adding allow rules of their own.
    pub egress_user_rules: bool,
    /// What sandbox processes use as their proxy (HARNESS_EGRESS_PROXY_URL).
    pub egress_proxy_url: String,
    /// Days of egress log kept (HARNESS_EGRESS_LOG_DAYS, default 30).
    pub egress_log_days: i64,
    /// HARNESS_SECRETS_KEY_FILE: 32-byte key for sealed secrets (created if missing). Unset = no secrets.
    pub secrets_key_file: Option<PathBuf>,
    /// HARNESS_MCP=0 turns MCP servers off.
    pub mcp_enabled: bool,
    /// Context window of the chat models in tokens (HARNESS_CONTEXT_TOKENS, default 200000).
    pub context_tokens: usize,
    /// Compact when the prompt is estimated above this share of the window (HARNESS_COMPACT_AT, default 0.5).
    pub compact_at: f64,
    /// Model that writes summaries (HARNESS_COMPACT_MODEL, default: the title/default model).
    pub compact_model: String,
}

fn env_opt(key: &str) -> Option<String> {
    std::env::var(key).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

impl SandboxSettings {
    pub fn from_env() -> anyhow::Result<Self> {
        let egress_mode = match env_opt("HARNESS_EGRESS_MODE") {
            None => Mode::Allowlist,
            Some(m) => Mode::parse(&m).with_context(|| format!("HARNESS_EGRESS_MODE must be allowlist or denylist, not {m:?}"))?,
        };
        let egress_ports = env_opt("HARNESS_EGRESS_PORTS")
            .unwrap_or_else(|| "80,443".into())
            .split(',')
            .map(|p| p.trim().parse::<u16>().context("HARNESS_EGRESS_PORTS must be a comma-separated list of ports"))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let compact_at: f64 = env_opt("HARNESS_COMPACT_AT").map(|v| v.parse()).transpose().context("HARNESS_COMPACT_AT")?.unwrap_or(0.5);
        if !(0.1..=0.95).contains(&compact_at) {
            bail!("HARNESS_COMPACT_AT must be between 0.1 and 0.95");
        }
        Ok(Self {
            egress_listen: env_opt("HARNESS_EGRESS_LISTEN").map(|v| v.parse()).transpose().context("HARNESS_EGRESS_LISTEN must be host:port")?,
            egress_mode,
            egress_ports,
            egress_user_rules: env_opt("HARNESS_EGRESS_USER_RULES").as_deref() != Some("0"),
            egress_proxy_url: env_opt("HARNESS_EGRESS_PROXY_URL").unwrap_or_else(|| "http://10.88.0.1:3128".into()),
            egress_log_days: env_opt("HARNESS_EGRESS_LOG_DAYS").map(|v| v.parse()).transpose().context("HARNESS_EGRESS_LOG_DAYS")?.unwrap_or(30),
            secrets_key_file: env_opt("HARNESS_SECRETS_KEY_FILE").map(PathBuf::from),
            mcp_enabled: env_opt("HARNESS_MCP").as_deref() != Some("0"),
            context_tokens: env_opt("HARNESS_CONTEXT_TOKENS").map(|v| v.parse()).transpose().context("HARNESS_CONTEXT_TOKENS")?.unwrap_or(200_000),
            compact_at,
            compact_model: env_opt("HARNESS_COMPACT_MODEL").unwrap_or_default(),
        })
    }
}

/// Runtime pieces of the sandbox workstream, held in the app state.
pub struct SandboxExt {
    pub settings: SandboxSettings,
    pub sealer: Option<std::sync::Arc<crate::secrets::Sealer>>,
    /// The embedded egress proxy (None when HARNESS_EGRESS_LISTEN is unset or sandboxes are off).
    pub egress: Option<std::sync::Arc<crate::egress::DbPolicy>>,
    pub mcp: crate::mcp::Manager,
}

impl SandboxExt {
    /// Environment for commands run in a sandbox: the egress proxy, when there is one.
    pub fn exec_env(&self) -> Vec<(String, String)> {
        if self.egress.is_some() { harness_egress::proxy_env(&self.settings.egress_proxy_url) } else { Vec::new() }
    }

    pub fn invalidate_egress(&self) {
        if let Some(e) = &self.egress {
            e.invalidate();
        }
    }
}

/// Whether `user` may use a sandbox: HARNESS_SANDBOX_USERS = "all", or "admins"
/// (the default) plus users an admin switched on (`users.settings.sandbox = true`).
/// An explicit `false` turns it off for that user, admins included.
pub async fn sandbox_allowed(st: &crate::AppState, user: &crate::accounts::User) -> bool {
    if st.sandboxes.is_none() || st.cfg.sandbox_users == "none" {
        return false;
    }
    let flag: Option<bool> = sqlx::query_scalar("SELECT (settings->>'sandbox')::boolean FROM users WHERE id = $1")
        .bind(user.id)
        .fetch_optional(&st.db)
        .await
        .ok()
        .flatten();
    match flag {
        Some(f) => f,
        None => st.cfg.sandbox_users == "all" || user.is_admin(),
    }
}
