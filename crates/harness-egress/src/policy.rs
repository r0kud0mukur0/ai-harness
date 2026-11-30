//! Who may reach what.
//!
//! A [`ClientPolicy`] is resolved per connection from the client's source
//! address (sandbox addresses are pinned by the Proxmox ipfilter, so the
//! address identifies the sandbox and therefore its owner).
//!
//! Evaluation order, first match wins:
//! 1. an admin `deny` rule,
//! 2. one of the user's own `deny` rules,
//! 3. any `allow` rule,
//! 4. the mode's default (`allowlist` denies, `denylist` allows).
//!
//! Address checks (no private, loopback, link-local, … targets) come after the
//! name decision and cannot be overridden by any rule.

use std::{fmt, future::Future, net::IpAddr, time::SystemTime};

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Only hosts matching an `allow` rule are reachable.
    #[default]
    Allowlist,
    /// Every public host is reachable except those matching a `deny` rule.
    Denylist,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Allowlist => "allowlist",
            Mode::Denylist => "denylist",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "allowlist" => Some(Mode::Allowlist),
            "denylist" => Some(Mode::Denylist),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Allow,
    Deny,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Action::Allow => "allow",
            Action::Deny => "deny",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "allow" => Some(Action::Allow),
            "deny" => Some(Action::Deny),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    /// `example.com` (that host only) or `*.example.com` (it and every subdomain).
    pub pattern: String,
    pub action: Action,
    /// Set by an administrator; admin denies beat user allows.
    #[serde(default)]
    pub admin: bool,
}

/// A secret the proxy may write into request headers for some hosts.
#[derive(Clone)]
pub struct SecretBinding {
    pub name: String,
    /// Host patterns (same syntax as rules) the secret may be sent to.
    pub hosts: Vec<String>,
    pub value: String,
}

impl fmt::Debug for SecretBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretBinding").field("name", &self.name).field("hosts", &self.hosts).finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub struct ClientPolicy {
    /// Who this is, for the audit log (e.g. the owning user's id).
    pub subject: String,
    pub mode: Mode,
    pub rules: Vec<Rule>,
    /// Destination ports that may be used (CONNECT and plain HTTP).
    pub ports: Vec<u16>,
    pub secrets: Vec<SecretBinding>,
}

impl ClientPolicy {
    pub fn new(subject: impl Into<String>, mode: Mode, rules: Vec<Rule>) -> Self {
        Self { subject: subject.into(), mode, rules, ports: vec![80, 443], secrets: Vec::new() }
    }

    /// Whether `host` (already normalised) may be contacted by name. `Err` holds the reason.
    pub fn decide_host(&self, host: &str) -> Result<(), String> {
        let hit = |admin: Option<bool>, action: Action| {
            self.rules
                .iter()
                .find(|r| r.action == action && admin.is_none_or(|a| r.admin == a) && pattern_matches(&r.pattern, host))
        };
        if let Some(r) = hit(Some(true), Action::Deny) {
            return Err(format!("blocked by an administrator rule ({})", r.pattern));
        }
        if let Some(r) = hit(Some(false), Action::Deny) {
            return Err(format!("blocked by your rule ({})", r.pattern));
        }
        if hit(None, Action::Allow).is_some() {
            return Ok(());
        }
        match self.mode {
            Mode::Allowlist => Err(format!("{host} is not on the allow list")),
            Mode::Denylist => Ok(()),
        }
    }

    pub fn port_allowed(&self, port: u16) -> bool {
        self.ports.contains(&port)
    }

    pub fn secret(&self, name: &str) -> Option<&SecretBinding> {
        self.secrets.iter().find(|s| s.name == name)
    }
}

/// Lowercase, trim and validate a rule pattern. Accepts `host.name` and `*.host.name`.
pub fn normalize_pattern(p: &str) -> Result<String, String> {
    let p = p.trim().trim_end_matches('.').to_ascii_lowercase();
    let (wild, base) = match p.strip_prefix("*.") {
        Some(b) => (true, b),
        None => (false, p.as_str()),
    };
    if base.is_empty() || base.len() > 253 {
        return Err("empty or too long".into());
    }
    if base.parse::<IpAddr>().is_ok() {
        return Err("use a host name, not an address".into());
    }
    for label in base.split('.') {
        let ok = !label.is_empty()
            && label.len() <= 63
            && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !label.starts_with('-')
            && !label.ends_with('-');
        if !ok {
            return Err(format!("{p:?} is not a valid host name pattern"));
        }
    }
    // `*.com` would open a whole top-level domain; require at least two labels under a wildcard.
    if wild && !base.contains('.') {
        return Err("a wildcard needs at least a second-level domain (e.g. *.example.com)".into());
    }
    Ok(if wild { format!("*.{base}") } else { base.to_string() })
}

/// Normalise a request host for matching (lowercase, no trailing dot, no brackets).
pub fn normalize_host(h: &str) -> String {
    h.trim().trim_start_matches('[').trim_end_matches(']').trim_end_matches('.').to_ascii_lowercase()
}

pub fn pattern_matches(pattern: &str, host: &str) -> bool {
    match pattern.strip_prefix("*.") {
        Some(base) => host == base || (host.len() > base.len() + 1 && host.ends_with(base) && host.as_bytes()[host.len() - base.len() - 1] == b'.'),
        None => host == pattern,
    }
}

pub const PLACEHOLDER_OPEN: &str = "{{secret:";

/// Replace `{{secret:NAME}}` placeholders with secret values. Fails if a named
/// secret is unknown or not bound to `host`, so a placeholder is never sent on
/// unfilled and a secret never reaches a host it was not given for.
/// Returns the filled value and the names used.
pub fn fill_placeholders(value: &str, secrets: &[SecretBinding], host: &str) -> Result<(String, Vec<String>), String> {
    if !value.contains(PLACEHOLDER_OPEN) {
        return Ok((value.to_string(), Vec::new()));
    }
    let host = normalize_host(host);
    let mut out = String::with_capacity(value.len() + 32);
    let mut names = Vec::new();
    let mut rest = value;
    while let Some(i) = rest.find(PLACEHOLDER_OPEN) {
        out.push_str(&rest[..i]);
        let after = &rest[i + PLACEHOLDER_OPEN.len()..];
        let j = after.find("}}").ok_or("unterminated {{secret:…}} placeholder")?;
        let name = after[..j].trim();
        let s = secrets.iter().find(|s| s.name == name).ok_or_else(|| format!("no secret named {name:?}"))?;
        if !s.hosts.iter().any(|p| pattern_matches(p, &host)) {
            return Err(format!("secret {name:?} may not be sent to {host}"));
        }
        out.push_str(&s.value);
        names.push(name.to_string());
        rest = &after[j + 2..];
    }
    out.push_str(rest);
    if out.contains(['\r', '\n']) {
        return Err("secret value contains a line break".into());
    }
    Ok((out, names))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Decision {
    Allowed,
    Denied,
}

impl Decision {
    pub fn as_str(self) -> &'static str {
        match self {
            Decision::Allowed => "allowed",
            Decision::Denied => "denied",
        }
    }
}

/// One proxied (or refused) request.
#[derive(Clone, Debug, Serialize)]
pub struct LogEntry {
    #[serde(with = "unix_ms")]
    pub at: SystemTime,
    /// [`ClientPolicy::subject`], or `None` for an unknown client.
    pub subject: Option<String>,
    pub client: IpAddr,
    pub method: String,
    pub host: String,
    pub port: u16,
    pub decision: Decision,
    pub reason: String,
    pub bytes_up: u64,
    pub bytes_down: u64,
    pub duration_ms: u64,
    /// Names (never values) of secrets written into the request.
    pub secrets: Vec<String>,
}

mod unix_ms {
    use std::time::{SystemTime, UNIX_EPOCH};

    pub fn serialize<S: serde::Serializer>(t: &SystemTime, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u64(t.duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0))
    }
}

/// Where policies come from and where the audit log goes.
pub trait PolicySource: Send + Sync + 'static {
    /// The policy for a connecting client, or `None` to refuse it outright.
    fn policy_for(&self, client: IpAddr) -> impl Future<Output = Option<ClientPolicy>> + Send;
    /// Record a finished request. Must not block.
    fn record(&self, entry: LogEntry);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(p: &str, a: Action, admin: bool) -> Rule {
        Rule { pattern: p.into(), action: a, admin }
    }

    #[test]
    fn patterns() {
        assert!(pattern_matches("*.github.com", "github.com"));
        assert!(pattern_matches("*.github.com", "api.github.com"));
        assert!(!pattern_matches("*.github.com", "evilgithub.com"));
        assert!(pattern_matches("pypi.org", "pypi.org"));
        assert!(!pattern_matches("pypi.org", "files.pypi.org"));
        assert_eq!(normalize_pattern(" *.GitHub.com. ").unwrap(), "*.github.com");
        assert!(normalize_pattern("*.com").is_err());
        assert!(normalize_pattern("10.0.0.1").is_err());
        assert!(normalize_pattern("a b.com").is_err());
        assert!(normalize_pattern("-x.com").is_err());
    }

    #[test]
    fn allowlist_order() {
        let p = ClientPolicy::new(
            "u",
            Mode::Allowlist,
            vec![rule("*.example.com", Action::Allow, false), rule("bad.example.com", Action::Deny, true), rule("pypi.org", Action::Allow, true)],
        );
        assert!(p.decide_host("www.example.com").is_ok());
        assert!(p.decide_host("bad.example.com").is_err());
        assert!(p.decide_host("pypi.org").is_ok());
        assert!(p.decide_host("other.org").is_err());
    }

    #[test]
    fn denylist_and_user_cannot_override_admin_deny() {
        let p = ClientPolicy::new(
            "u",
            Mode::Denylist,
            vec![rule("*.tracker.net", Action::Deny, true), rule("x.tracker.net", Action::Allow, false), rule("mine.org", Action::Deny, false)],
        );
        assert!(p.decide_host("anything.com").is_ok());
        assert!(p.decide_host("x.tracker.net").is_err());
        assert!(p.decide_host("mine.org").is_err());
    }
}
