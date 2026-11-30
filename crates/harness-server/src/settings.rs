//! Admin-managed server settings, stored as JSON in `server_settings`.

use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

/// Who may sign in with Google, and what happens to someone new.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AuthSettings {
    /// e.g. ["example.com"]; empty = any domain.
    pub google_allowed_domains: Vec<String>,
    /// Exact addresses that are always allowed (on top of the domains).
    pub google_allowed_emails: Vec<String>,
    /// New Google accounts: "invite" (an invite is required), "pending" or "user".
    pub google_signup: String,
}

impl Default for AuthSettings {
    fn default() -> Self {
        Self { google_allowed_domains: vec![], google_allowed_emails: vec![], google_signup: "invite".into() }
    }
}

impl AuthSettings {
    pub fn normalized(mut self) -> Result<Self, String> {
        let clean = |v: Vec<String>| -> Vec<String> {
            let mut out: Vec<String> = v
                .into_iter()
                .map(|s| s.trim().trim_start_matches('@').to_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            out.sort();
            out.dedup();
            out
        };
        self.google_allowed_domains = clean(self.google_allowed_domains);
        self.google_allowed_emails = clean(self.google_allowed_emails);
        if self.google_allowed_domains.iter().any(|d| d.contains('@') || !d.contains('.')) {
            return Err("domains look like example.com".into());
        }
        if self.google_allowed_emails.iter().any(|e| !e.contains('@')) {
            return Err("emails must contain @".into());
        }
        if !["invite", "pending", "user"].contains(&self.google_signup.as_str()) {
            return Err("google_signup must be invite, pending or user".into());
        }
        Ok(self)
    }

    /// Empty lists allow everyone (an invite is still needed for a new account).
    pub fn allows(&self, email: &str) -> bool {
        if self.google_allowed_domains.is_empty() && self.google_allowed_emails.is_empty() {
            return true;
        }
        let email = email.to_lowercase();
        let domain = email.rsplit_once('@').map(|(_, d)| d).unwrap_or("");
        self.google_allowed_emails.iter().any(|e| *e == email) || self.google_allowed_domains.iter().any(|d| d == domain)
    }
}

const AUTH_KEY: &str = "auth";

pub async fn auth(db: &PgPool) -> sqlx::Result<AuthSettings> {
    let v: Option<serde_json::Value> =
        sqlx::query_scalar("SELECT value FROM server_settings WHERE key = $1").bind(AUTH_KEY).fetch_optional(db).await?;
    Ok(v.and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default())
}

pub async fn set_auth(db: &PgPool, by: Uuid, s: &AuthSettings) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO server_settings (key, value, updated_by) VALUES ($1, $2, $3)
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_by = EXCLUDED.updated_by, updated_at = now()",
    )
    .bind(AUTH_KEY)
    .bind(serde_json::to_value(s).unwrap_or_default())
    .bind(by)
    .execute(db)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist() {
        let s = AuthSettings::default();
        assert!(s.allows("a@b.com"));
        let s = AuthSettings {
            google_allowed_domains: vec!["Example.com".into()],
            google_allowed_emails: vec![" Friend@gmail.com".into()],
            ..Default::default()
        }
        .normalized()
        .unwrap();
        assert!(s.allows("x@example.com"));
        assert!(s.allows("friend@gmail.com"));
        assert!(!s.allows("x@gmail.com"));
        assert!(!s.allows("x@notexample.com"));
        assert!(AuthSettings { google_signup: "yes".into(), ..Default::default() }.normalized().is_err());
    }
}
