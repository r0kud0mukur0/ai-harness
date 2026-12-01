//! Sign in with Apple for the native app.
//!
//! The iOS app runs Apple's own sign-in sheet and sends the resulting identity
//! token here. The server checks the token against Apple's published keys, the
//! app's bundle ID (audience) and the nonce the app generated, then finds or
//! creates the Harness account exactly like Google sign-in does.
//!
//! When a Sign in with Apple key is configured, the server also trades the
//! one-time authorization code for a refresh token and keeps it sealed, so that
//! deleting the account can revoke Apple's link (App Review guideline 5.1.1(v)).
//!
//! Environment:
//! - `HARNESS_APPLE_AUDIENCES`: comma-separated bundle IDs (turns the feature on).
//! - `HARNESS_APPLE_TEAM_ID`, `HARNESS_APPLE_KEY_ID`, `HARNESS_APPLE_KEY_FILE`:
//!   the Sign in with Apple private key (.p8) used for token exchange and revocation.

use std::{
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, anyhow, bail};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, jwk::JwkSet};
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{AppState, oidc::Identity};

pub const ISSUER: &str = "https://appleid.apple.com";
const KEYS_URL: &str = "https://appleid.apple.com/auth/keys";
const TOKEN_URL: &str = "https://appleid.apple.com/auth/token";
const REVOKE_URL: &str = "https://appleid.apple.com/auth/revoke";
const SEAL_NAME: &str = "APPLE_REFRESH_TOKEN";

struct ClientKey {
    team_id: String,
    key_id: String,
    key: EncodingKey,
}

pub struct Apple {
    audiences: Vec<String>,
    http: reqwest::Client,
    jwks: Mutex<Option<(JwkSet, Instant)>>,
    client: Option<ClientKey>,
}

#[derive(Debug, Deserialize)]
struct Claims {
    sub: String,
    aud: String,
    #[serde(default)]
    email: Option<String>,
    #[serde(default, deserialize_with = "loose_bool")]
    email_verified: bool,
    #[serde(default)]
    nonce: Option<String>,
}

/// Apple sends some booleans as the strings "true" / "false".
fn loose_bool<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum B {
        B(bool),
        S(String),
    }
    Ok(match Option::<B>::deserialize(d)? {
        Some(B::B(b)) => b,
        Some(B::S(s)) => s.eq_ignore_ascii_case("true"),
        None => false,
    })
}

/// What the app hands over after Apple's sheet; checked before anything is trusted.
pub struct Verified {
    pub sub: String,
    pub email: Option<String>,
    pub email_verified: bool,
    /// The bundle ID the token was issued to; used as the client ID with Apple.
    pub audience: String,
}

pub fn nonce_hash(raw: &str) -> String {
    hex::encode(Sha256::digest(raw.as_bytes()))
}

impl Apple {
    pub fn from_env(http: reqwest::Client) -> anyhow::Result<Option<Self>> {
        let var = |k: &str| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let Some(auds) = var("HARNESS_APPLE_AUDIENCES") else { return Ok(None) };
        let audiences: Vec<String> = auds.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        if audiences.is_empty() {
            return Ok(None);
        }
        let client = match (var("HARNESS_APPLE_TEAM_ID"), var("HARNESS_APPLE_KEY_ID"), var("HARNESS_APPLE_KEY_FILE")) {
            (Some(team_id), Some(key_id), Some(file)) => {
                let pem = std::fs::read(&file).with_context(|| format!("reading Apple key {file}"))?;
                let key = EncodingKey::from_ec_pem(&pem).context("Apple key must be the .p8 (EC P-256) file")?;
                Some(ClientKey { team_id, key_id, key })
            }
            (None, None, None) => None,
            _ => bail!("set all of HARNESS_APPLE_TEAM_ID, HARNESS_APPLE_KEY_ID and HARNESS_APPLE_KEY_FILE, or none"),
        };
        Ok(Some(Self { audiences, http, jwks: Mutex::new(None), client }))
    }

    pub fn can_revoke(&self) -> bool {
        self.client.is_some()
    }

    async fn keys(&self, refresh: bool) -> anyhow::Result<JwkSet> {
        if !refresh {
            if let Some((set, at)) = self.jwks.lock().unwrap().as_ref() {
                if at.elapsed() < Duration::from_secs(3600) {
                    return Ok(set.clone());
                }
            }
        }
        let set: JwkSet = self.http.get(KEYS_URL).send().await?.error_for_status()?.json().await.context("Apple keys")?;
        *self.jwks.lock().unwrap() = Some((set.clone(), Instant::now()));
        Ok(set)
    }

    /// Check the identity token's signature, issuer, audience, expiry and nonce.
    pub async fn verify(&self, token: &str, raw_nonce: &str) -> anyhow::Result<Verified> {
        let header = jsonwebtoken::decode_header(token)?;
        if header.alg != Algorithm::RS256 {
            bail!("unexpected Apple token algorithm {:?}", header.alg);
        }
        let kid = header.kid.ok_or_else(|| anyhow!("Apple token has no kid"))?;
        let mut set = self.keys(false).await?;
        if set.find(&kid).is_none() {
            set = self.keys(true).await?;
        }
        let jwk = set.find(&kid).ok_or_else(|| anyhow!("no Apple key {kid}"))?;
        let key = DecodingKey::from_jwk(jwk)?;
        let mut v = Validation::new(Algorithm::RS256);
        v.set_audience(&self.audiences);
        v.set_issuer(&[ISSUER]);
        v.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        v.leeway = 60;
        let claims = jsonwebtoken::decode::<Claims>(token, &key, &v)?.claims;
        check_nonce(claims.nonce.as_deref(), raw_nonce)?;
        Ok(Verified {
            sub: claims.sub,
            email: claims.email.map(|e| e.trim().to_lowercase()).filter(|e| !e.is_empty()),
            email_verified: claims.email_verified,
            audience: claims.aud,
        })
    }

    fn client_secret(&self, client_id: &str) -> anyhow::Result<String> {
        let c = self.client.as_ref().ok_or_else(|| anyhow!("no Sign in with Apple key configured"))?;
        #[derive(Serialize)]
        struct S<'a> {
            iss: &'a str,
            iat: u64,
            exp: u64,
            aud: &'a str,
            sub: &'a str,
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let mut h = Header::new(Algorithm::ES256);
        h.kid = Some(c.key_id.clone());
        Ok(jsonwebtoken::encode(&h, &S { iss: &c.team_id, iat: now, exp: now + 300, aud: ISSUER, sub: client_id }, &c.key)?)
    }

    /// Trade the one-time authorization code for a refresh token (kept only for revocation).
    pub async fn exchange(&self, client_id: &str, code: &str) -> anyhow::Result<Option<String>> {
        #[derive(Deserialize)]
        struct T {
            refresh_token: Option<String>,
        }
        let secret = self.client_secret(client_id)?;
        let form = [("client_id", client_id), ("client_secret", secret.as_str()), ("code", code), ("grant_type", "authorization_code")];
        let t: T = self.http.post(TOKEN_URL).form(&form).send().await?.error_for_status()?.json().await?;
        Ok(t.refresh_token)
    }

    pub async fn revoke(&self, client_id: &str, refresh_token: &str) -> anyhow::Result<()> {
        let secret = self.client_secret(client_id)?;
        let form = [
            ("client_id", client_id),
            ("client_secret", secret.as_str()),
            ("token", refresh_token),
            ("token_type_hint", "refresh_token"),
        ];
        self.http.post(REVOKE_URL).form(&form).send().await?.error_for_status()?;
        Ok(())
    }
}

fn check_nonce(claim: Option<&str>, raw: &str) -> anyhow::Result<()> {
    let raw = raw.trim();
    if raw.len() < 16 {
        bail!("nonce is missing or too short");
    }
    match claim {
        Some(n) if n == nonce_hash(raw) => Ok(()),
        _ => bail!("nonce does not match"),
    }
}

/// The identity used by the shared account logic. Apple only sends a name on the
/// first sign-in, so the app passes it along.
pub fn identity(v: &Verified, name: Option<&str>) -> Option<Identity> {
    let email = v.email.clone()?;
    Some(Identity {
        sub: v.sub.clone(),
        email,
        email_verified: v.email_verified,
        name: name.map(str::trim).filter(|n| !n.is_empty()).map(str::to_string),
        picture: None,
        nonce: None,
    })
}

/// Keep the refresh token sealed on the account so deletion can revoke it.
pub async fn store_refresh(st: &AppState, user: Uuid, client_id: &str, token: &str) -> anyhow::Result<()> {
    let Some(sealer) = st.sbx.sealer.as_deref() else { return Ok(()) };
    let (nonce, ct) = sealer.seal(user, SEAL_NAME, token)?;
    sqlx::query("UPDATE users SET apple_client_id = $2, apple_refresh_nonce = $3, apple_refresh_ct = $4 WHERE id = $1")
        .bind(user)
        .bind(client_id)
        .bind(nonce)
        .bind(ct)
        .execute(&st.db)
        .await?;
    Ok(())
}

/// Best effort: tell Apple the account is gone. Called before the user row is deleted.
pub async fn revoke_for(st: &AppState, user: Uuid) {
    let (Some(apple), Some(sealer)) = (st.apple.as_deref(), st.sbx.sealer.as_deref()) else { return };
    let row: Result<Option<(Option<String>, Option<Vec<u8>>, Option<Vec<u8>>)>, _> =
        sqlx::query_as("SELECT apple_client_id, apple_refresh_nonce, apple_refresh_ct FROM users WHERE id = $1")
            .bind(user)
            .fetch_optional(&st.db)
            .await;
    let Ok(Some((Some(client_id), Some(nonce), Some(ct)))) = row else { return };
    let result = async {
        let token = sealer.open(user, SEAL_NAME, &nonce, &ct)?;
        apple.revoke(&client_id, &token).await
    }
    .await;
    match result {
        Ok(()) => tracing::info!(%user, "Apple sign-in revoked"),
        Err(e) => tracing::warn!(%user, error = format!("{e:#}"), "Apple sign-in revocation failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nonce_must_match_the_hash_of_the_raw_value() {
        let raw = "0123456789abcdef-raw-nonce";
        assert!(check_nonce(Some(&nonce_hash(raw)), raw).is_ok());
        assert!(check_nonce(Some(raw), raw).is_err());
        assert!(check_nonce(None, raw).is_err());
        assert!(check_nonce(Some(&nonce_hash("short")), "short").is_err());
    }

    #[test]
    fn email_verified_accepts_strings_and_bools() {
        let c: Claims = serde_json::from_str(r#"{"sub":"a","aud":"b","email_verified":"true"}"#).unwrap();
        assert!(c.email_verified);
        let c: Claims = serde_json::from_str(r#"{"sub":"a","aud":"b","email_verified":false}"#).unwrap();
        assert!(!c.email_verified);
        let c: Claims = serde_json::from_str(r#"{"sub":"a","aud":"b"}"#).unwrap();
        assert!(!c.email_verified);
    }

    #[test]
    fn identity_needs_an_email() {
        let v = Verified { sub: "s".into(), email: None, email_verified: true, audience: "x".into() };
        assert!(identity(&v, Some("N")).is_none());
        let v = Verified { email: Some("a@privaterelay.appleid.com".into()), ..v };
        assert_eq!(identity(&v, Some(" Alex ")).unwrap().name.as_deref(), Some("Alex"));
    }
}
