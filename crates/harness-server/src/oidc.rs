//! Google sign-in. Harness is an OIDC relying party of Google (authorization
//! code + PKCE + nonce, ID token verified against Google's JWKS) and the
//! OAuth authorization server of its own first-party apps: the web UI and the
//! iPhone app each run PKCE against Harness and get a normal device session.
//!
//! Configuration (all optional; without a client file Google sign-in is off):
//! - `HARNESS_GOOGLE_CLIENT_FILE`: JSON `{"client_id", "client_secret"}` or the
//!   file Google Cloud Console downloads (`{"web": {...}}`). Never in git.
//! - `HARNESS_PUBLIC_URL`: origin Google redirects back to, e.g.
//!   `https://chat.example.com`; the callback is `<origin>/oauth/google/login/callback`.
//! - `HARNESS_OIDC_ISSUER`: defaults to `https://accounts.google.com` (tests use a mock).

use std::{
    path::Path,
    sync::Mutex,
    time::{Duration, Instant},
};

use anyhow::{Context, anyhow, bail};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::Utc;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, jwk::JwkSet};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    accounts::{self, USER_COLS, User, hash_token, random_token},
    db::new_id,
    settings::AuthSettings,
};

pub const CALLBACK_PATH: &str = "/oauth/google/login/callback";
pub const IOS_REDIRECT: &str = "harness://oauth/callback";
const FLOW_MINUTES: i64 = 10;
const CODE_SECONDS: i64 = 120;

#[derive(Deserialize)]
struct ClientFile {
    client_id: Option<String>,
    client_secret: Option<String>,
    web: Option<Box<ClientFile>>,
}

#[derive(Deserialize, Clone)]
struct Discovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
}

pub struct Google {
    pub client_id: String,
    client_secret: String,
    pub issuer: String,
    pub redirect_uri: String,
    http: reqwest::Client,
    discovery: tokio::sync::OnceCell<Discovery>,
    jwks: Mutex<Option<(JwkSet, Instant)>>,
}

/// What Google says about the person, after verification.
#[derive(Debug, Clone, Deserialize)]
pub struct Identity {
    pub sub: String,
    pub email: String,
    #[serde(default)]
    pub email_verified: bool,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub picture: Option<String>,
    #[serde(default)]
    pub nonce: Option<String>,
}

impl Google {
    pub fn from_env(http: reqwest::Client) -> anyhow::Result<Option<Self>> {
        let Some(file) = std::env::var("HARNESS_GOOGLE_CLIENT_FILE").ok().filter(|v| !v.trim().is_empty()) else {
            return Ok(None);
        };
        let public = std::env::var("HARNESS_PUBLIC_URL")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .context("HARNESS_PUBLIC_URL is required with HARNESS_GOOGLE_CLIENT_FILE (e.g. https://chat.example.com)")?;
        let issuer = std::env::var("HARNESS_OIDC_ISSUER").ok().filter(|v| !v.is_empty()).unwrap_or("https://accounts.google.com".into());
        Self::new(Path::new(&file), &public, &issuer, http).map(Some)
    }

    pub fn new(file: &Path, public_url: &str, issuer: &str, http: reqwest::Client) -> anyhow::Result<Self> {
        let raw = std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
        let mut c: ClientFile = serde_json::from_str(&raw).context("Google client file is not JSON")?;
        if let Some(w) = c.web.take() {
            c = *w;
        }
        let (Some(client_id), Some(client_secret)) = (c.client_id, c.client_secret) else {
            bail!("Google client file needs client_id and client_secret");
        };
        Ok(Self {
            client_id,
            client_secret,
            issuer: issuer.trim_end_matches('/').to_string(),
            redirect_uri: format!("{}{CALLBACK_PATH}", public_url.trim_end_matches('/')),
            http,
            discovery: Default::default(),
            jwks: Mutex::new(None),
        })
    }

    async fn discovery(&self) -> anyhow::Result<&Discovery> {
        self.discovery
            .get_or_try_init(|| async {
                let url = format!("{}/.well-known/openid-configuration", self.issuer);
                let d: Discovery = self.http.get(&url).send().await?.error_for_status()?.json().await.context("OIDC discovery")?;
                Ok::<_, anyhow::Error>(d)
            })
            .await
    }

    pub async fn authorize_url(&self, state: &str, nonce: &str, verifier: &str) -> anyhow::Result<String> {
        let d = self.discovery().await?;
        let challenge = s256(verifier);
        let url = reqwest::Url::parse_with_params(
            &d.authorization_endpoint,
            &[
                ("client_id", self.client_id.as_str()),
                ("redirect_uri", self.redirect_uri.as_str()),
                ("response_type", "code"),
                ("scope", "openid email profile"),
                ("state", state),
                ("nonce", nonce),
                ("code_challenge", challenge.as_str()),
                ("code_challenge_method", "S256"),
                ("prompt", "select_account"),
            ],
        )?;
        Ok(url.to_string())
    }

    /// Exchange Google's code and verify the ID token (signature, issuer, audience, expiry, nonce).
    pub async fn exchange(&self, code: &str, verifier: &str, nonce: &str) -> anyhow::Result<Identity> {
        let d = self.discovery().await?.clone();
        let resp = self
            .http
            .post(&d.token_endpoint)
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("client_id", &self.client_id),
                ("client_secret", &self.client_secret),
                ("redirect_uri", &self.redirect_uri),
                ("code_verifier", verifier),
            ])
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body: String = resp.text().await.unwrap_or_default().chars().take(300).collect();
            bail!("token endpoint returned {status}: {body}");
        }
        #[derive(Deserialize)]
        struct Tokens {
            id_token: String,
        }
        let t: Tokens = resp.json().await.context("token response")?;
        let id = self.verify_id_token(&t.id_token, &d).await?;
        if id.nonce.as_deref() != Some(nonce) {
            bail!("ID token nonce mismatch");
        }
        Ok(id)
    }

    async fn jwks(&self, d: &Discovery, refresh: bool) -> anyhow::Result<JwkSet> {
        {
            let cached = self.jwks.lock().unwrap();
            if let Some((set, at)) = cached.as_ref() {
                // Refresh on an unknown kid, but at most once a minute; otherwise keep for an hour.
                let max_age = if refresh { Duration::from_secs(60) } else { Duration::from_secs(3600) };
                if at.elapsed() < max_age {
                    return Ok(set.clone());
                }
            }
        }
        let set: JwkSet = self.http.get(&d.jwks_uri).send().await?.error_for_status()?.json().await.context("JWKS")?;
        *self.jwks.lock().unwrap() = Some((set.clone(), Instant::now()));
        Ok(set)
    }

    async fn verify_id_token(&self, token: &str, d: &Discovery) -> anyhow::Result<Identity> {
        let header = jsonwebtoken::decode_header(token)?;
        if !matches!(header.alg, Algorithm::RS256 | Algorithm::ES256) {
            bail!("unexpected ID token algorithm {:?}", header.alg);
        }
        let kid = header.kid.clone().ok_or_else(|| anyhow!("ID token has no kid"))?;
        let mut set = self.jwks(d, false).await?;
        if set.find(&kid).is_none() {
            set = self.jwks(d, true).await?;
        }
        let jwk = set.find(&kid).ok_or_else(|| anyhow!("no JWKS key {kid}"))?;
        let key = DecodingKey::from_jwk(jwk)?;
        let mut v = Validation::new(header.alg);
        v.set_audience(&[&self.client_id]);
        // Google uses both spellings of its issuer.
        let mut issuers = vec![d.issuer.clone()];
        if d.issuer == "https://accounts.google.com" {
            issuers.push("accounts.google.com".into());
        }
        v.set_issuer(&issuers);
        v.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        v.leeway = 60;
        let data = jsonwebtoken::decode::<Identity>(token, &key, &v)?;
        let mut id = data.claims;
        id.email = id.email.trim().to_lowercase();
        Ok(id)
    }
}

pub fn s256(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn valid_pkce(s: &str) -> bool {
    (43..=128).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
}

/// Validate a first-party client's redirect: the web UI may only return to its
/// own origin (a path), the app only to its custom scheme.
pub fn valid_client(client_id: &str, redirect_uri: &str) -> bool {
    match client_id {
        "web" => {
            redirect_uri.starts_with('/')
                && !redirect_uri.starts_with("//")
                && !redirect_uri.contains('\\')
                && redirect_uri.len() <= 200
                && !redirect_uri.chars().any(char::is_control)
        }
        "ios" => redirect_uri == IOS_REDIRECT,
        _ => false,
    }
}

pub struct FlowRequest<'a> {
    pub client_id: &'a str,
    pub redirect_uri: &'a str,
    pub client_state: &'a str,
    pub code_challenge: &'a str,
    pub invite: Option<&'a str>,
    pub device_name: &'a str,
}

pub fn check_request(r: &FlowRequest<'_>) -> Result<(), &'static str> {
    if !valid_client(r.client_id, r.redirect_uri) {
        return Err("unknown client_id or redirect_uri");
    }
    if r.client_state.is_empty() || r.client_state.len() > 200 {
        return Err("state is required");
    }
    if !valid_pkce(r.code_challenge) {
        return Err("code_challenge must be an S256 PKCE challenge");
    }
    Ok(())
}

/// Store a flow and return the Google authorization URL.
pub async fn begin(db: &PgPool, g: &Google, r: &FlowRequest<'_>) -> anyhow::Result<String> {
    let state = random_token("");
    let nonce = random_token("");
    let verifier = random_token("");
    sqlx::query("DELETE FROM oauth_flows WHERE expires_at < now()").execute(db).await?;
    sqlx::query(
        "INSERT INTO oauth_flows (state_hash, provider, client_id, redirect_uri, client_state, client_challenge, nonce,
                                  pkce_verifier, invite, device_name, expires_at)
         VALUES ($1, 'google', $2, $3, $4, $5, $6, $7, $8, $9, $10)",
    )
    .bind(hash_token(&state))
    .bind(r.client_id)
    .bind(r.redirect_uri)
    .bind(r.client_state)
    .bind(r.code_challenge)
    .bind(&nonce)
    .bind(&verifier)
    .bind(r.invite.filter(|i| !i.is_empty()))
    .bind(r.device_name.chars().take(80).collect::<String>())
    .bind(Utc::now() + chrono::Duration::minutes(FLOW_MINUTES))
    .execute(db)
    .await?;
    g.authorize_url(&state, &nonce, &verifier).await
}

pub struct Flow {
    pub client_id: String,
    pub redirect_uri: String,
    pub client_state: String,
    pub client_challenge: String,
    pub nonce: String,
    pub pkce_verifier: String,
    pub invite: Option<String>,
    pub device_name: String,
}

/// Take (and delete) the flow for Google's `state`.
pub async fn take_flow(db: &PgPool, state: &str) -> sqlx::Result<Option<Flow>> {
    let row: Option<(String, String, String, String, String, String, Option<String>, String)> = sqlx::query_as(
        "DELETE FROM oauth_flows WHERE state_hash = $1 AND expires_at > now()
         RETURNING client_id, redirect_uri, client_state, client_challenge, nonce, pkce_verifier, invite, device_name",
    )
    .bind(hash_token(state))
    .fetch_optional(db)
    .await?;
    Ok(row.map(|(client_id, redirect_uri, client_state, client_challenge, nonce, pkce_verifier, invite, device_name)| Flow {
        client_id,
        redirect_uri,
        client_state,
        client_challenge,
        nonce,
        pkce_verifier,
        invite,
        device_name,
    }))
}

/// Why a verified Google identity does not get a session (the `error` sent back to the app).
#[derive(Debug, PartialEq)]
pub enum Refusal {
    AccessDenied(&'static str),
    InviteRequired,
    AccountDisabled,
    PendingApproval,
}

impl Refusal {
    pub fn code(&self) -> &'static str {
        match self {
            Refusal::AccessDenied(_) => "access_denied",
            Refusal::InviteRequired => "invite_required",
            Refusal::AccountDisabled => "account_disabled",
            Refusal::PendingApproval => "pending_approval",
        }
    }
    pub fn description(&self) -> &'static str {
        match self {
            Refusal::AccessDenied(why) => why,
            Refusal::InviteRequired => "no Harness account for this sign-in yet; an invite is needed",
            Refusal::AccountDisabled => "this account is disabled",
            Refusal::PendingApproval => "this account is waiting for an admin to approve it",
        }
    }
}

/// Which outside identity provider vouched for the person.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Provider {
    Google,
    Apple,
}

impl Provider {
    fn column(self) -> &'static str {
        match self {
            Provider::Google => "google_sub",
            Provider::Apple => "apple_sub",
        }
    }
}

/// Find, link, claim or create the Harness account for a verified Google identity.
pub async fn resolve_user(
    db: &PgPool,
    id: &Identity,
    invite: Option<&str>,
    settings: &AuthSettings,
) -> anyhow::Result<Result<User, Refusal>> {
    resolve_user_for(db, Provider::Google, id, invite, settings).await
}

/// Find, link, claim or create the Harness account for a verified identity.
pub async fn resolve_user_for(
    db: &PgPool,
    provider: Provider,
    id: &Identity,
    invite: Option<&str>,
    settings: &AuthSettings,
) -> anyhow::Result<Result<User, Refusal>> {
    let col = provider.column();
    if !id.email_verified {
        return Ok(Err(Refusal::AccessDenied("this account's email is not verified")));
    }
    if !settings.allows(&id.email) {
        return Ok(Err(Refusal::AccessDenied("this account is not on the allowed list")));
    }
    let mut tx = db.begin().await?;
    let by_sub: Option<(Uuid, bool, String)> =
        sqlx::query_as(&format!("SELECT id, disabled, role FROM users WHERE {col} = $1 FOR UPDATE"))
            .bind(&id.sub)
            .fetch_optional(&mut *tx)
            .await?;
    let user_id = match by_sub {
        Some((uid, _, _)) => Some(uid),
        None => {
            let by_email: Option<(Uuid, Option<String>)> =
                sqlx::query_as(&format!("SELECT id, {col} FROM users WHERE email = $1 FOR UPDATE"))
                    .bind(&id.email)
                    .fetch_optional(&mut *tx)
                    .await?;
            match by_email {
                Some((_, Some(_))) => {
                    return Ok(Err(Refusal::AccessDenied("this email belongs to an account linked to a different sign-in")));
                }
                // Link Google to the existing account (password or importer placeholder).
                Some((uid, None)) => {
                    sqlx::query(&format!("UPDATE users SET {col} = $2 WHERE id = $1")).bind(uid).bind(&id.sub).execute(&mut *tx).await?;
                    Some(uid)
                }
                None => None,
            }
        }
    };

    let user_id = match user_id {
        Some(u) => u,
        None => {
            // A new account: an invite, or an admin setting that allows open sign-up.
            let mut role = None;
            if let Some(code) = invite.filter(|c| !c.is_empty()) {
                let inv: Option<(Uuid, String, Option<String>)> = sqlx::query_as(
                    "SELECT id, role, email FROM invites WHERE code_hash = $1 AND used_at IS NULL AND expires_at > now() FOR UPDATE",
                )
                .bind(hash_token(code))
                .fetch_optional(&mut *tx)
                .await?;
                match inv {
                    Some((_, _, Some(e))) if e != id.email => {
                        return Ok(Err(Refusal::AccessDenied("this invite is for a different email")));
                    }
                    Some((inv_id, r, _)) => role = Some((r, Some(inv_id))),
                    None => return Ok(Err(Refusal::AccessDenied("the invite is invalid, used or expired"))),
                }
            } else if settings.google_signup != "invite" {
                role = Some((settings.google_signup.clone(), None));
            }
            let Some((role, inv_id)) = role else { return Ok(Err(Refusal::InviteRequired)) };
            let name = id.name.clone().filter(|n| !n.trim().is_empty()).unwrap_or_else(|| id.email.split('@').next().unwrap_or("user").to_string());
            let uid = new_id();
            sqlx::query(&format!("INSERT INTO users (id, email, name, role, {col}) VALUES ($1, $2, $3, $4, $5)"))
                .bind(uid)
                .bind(&id.email)
                .bind(name.chars().take(100).collect::<String>())
                .bind(&role)
                .bind(&id.sub)
                .execute(&mut *tx)
                .await?;
            if let Some(inv_id) = inv_id {
                sqlx::query("UPDATE invites SET used_at = now(), used_by = $2 WHERE id = $1").bind(inv_id).bind(uid).execute(&mut *tx).await?;
            }
            uid
        }
    };

    let user: User = sqlx::query_as(&format!(
        "UPDATE users SET placeholder = FALSE, last_login_at = now(),
           avatar_url = COALESCE($2, avatar_url)
         WHERE id = $1 RETURNING {USER_COLS}"
    ))
    .bind(user_id)
    .bind(id.picture.as_deref().filter(|p| p.starts_with("https://")))
    .fetch_one(&mut *tx)
    .await?;
    if user.disabled {
        // Roll back: a disabled account is not claimed or touched.
        return Ok(Err(Refusal::AccountDisabled));
    }
    tx.commit().await?;
    if user.role == "pending" {
        return Ok(Err(Refusal::PendingApproval));
    }
    Ok(Ok(user))
}

/// One-time code for the app, bound to its PKCE challenge and redirect.
pub async fn issue_code(db: &PgPool, user: Uuid, flow: &Flow) -> sqlx::Result<String> {
    let code = random_token("hc_");
    sqlx::query("DELETE FROM oauth_codes WHERE expires_at < now() - interval '1 day'").execute(db).await?;
    sqlx::query(
        "INSERT INTO oauth_codes (code_hash, user_id, client_id, redirect_uri, client_challenge, device_name, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(hash_token(&code))
    .bind(user)
    .bind(&flow.client_id)
    .bind(&flow.redirect_uri)
    .bind(&flow.client_challenge)
    .bind(&flow.device_name)
    .bind(Utc::now() + chrono::Duration::seconds(CODE_SECONDS))
    .execute(db)
    .await?;
    Ok(code)
}

/// Redeem an app code with its PKCE verifier: returns (user, device name).
pub async fn redeem_code(db: &PgPool, code: &str, verifier: &str, redirect_uri: &str) -> anyhow::Result<Option<(User, String)>> {
    let mut tx = db.begin().await?;
    let row: Option<(Uuid, String, String, String)> = sqlx::query_as(
        "UPDATE oauth_codes SET used_at = now()
         WHERE code_hash = $1 AND used_at IS NULL AND expires_at > now()
         RETURNING user_id, redirect_uri, client_challenge, device_name",
    )
    .bind(hash_token(code))
    .fetch_optional(&mut *tx)
    .await?;
    // The code is spent even when the verifier is wrong (no retries against one code).
    tx.commit().await?;
    let Some((uid, redirect, challenge, device)) = row else { return Ok(None) };
    if redirect != redirect_uri || !valid_pkce(verifier) || s256(verifier) != challenge {
        return Ok(None);
    }
    let user = accounts::get_user(db, uid).await?;
    if user.disabled || user.role == "pending" {
        return Ok(None);
    }
    Ok(Some((user, device)))
}

/// `uri` plus query parameters (the web redirect is a path, the app's a custom scheme).
pub fn with_query(uri: &str, params: &[(&str, &str)]) -> String {
    let mut out = uri.to_string();
    let mut sep = if uri.contains('?') { '&' } else { '?' };
    for (k, v) in params {
        out.push(sep);
        out.push_str(k);
        out.push('=');
        out.push_str(&pct(v));
        sep = '&';
    }
    out
}

fn pct(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clients_and_pkce() {
        assert!(valid_client("web", "/"));
        assert!(valid_client("web", "/?x=1"));
        assert!(!valid_client("web", "//evil.example"));
        assert!(!valid_client("web", "https://evil.example/"));
        assert!(!valid_client("web", "/\\evil"));
        assert!(valid_client("ios", IOS_REDIRECT));
        assert!(!valid_client("ios", "harness://other"));
        assert!(!valid_client("cli", "/"));
        // RFC 7636 appendix B
        assert_eq!(s256("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        assert!(valid_pkce("E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"));
        assert!(!valid_pkce("short"));
        assert_eq!(with_query("harness://oauth/callback", &[("code", "a b"), ("state", "x&y")]), "harness://oauth/callback?code=a%20b&state=x%26y");
        assert_eq!(with_query("/?a=1", &[("code", "c")]), "/?a=1&code=c");
    }
}
