//! Cloudflare Access JWT verification (`Cf-Access-Jwt-Assertion`).
//!
//! Mandatory in production: other containers on the VM's Docker network could
//! otherwise reach harness without passing through the tunnel.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use axum::{
    extract::{Request, State},
    middleware::Next,
    response::{IntoResponse, Response},
};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use serde::Deserialize;
use tokio::sync::RwLock;

use crate::{AppState, config::AccessConfig, error::ApiError};

#[derive(Debug, Clone, Deserialize)]
pub struct AccessClaims {
    #[serde(default)]
    pub email: Option<String>,
    /// Set for service-token requests (the token's Client ID).
    #[serde(default)]
    pub common_name: Option<String>,
    #[serde(default)]
    pub sub: String,
}

#[derive(Deserialize)]
struct Jwks {
    keys: Vec<Jwk>,
}
#[derive(Deserialize)]
struct Jwk {
    kid: String,
    n: String,
    e: String,
}

pub struct AccessVerifier {
    cfg: AccessConfig,
    http: reqwest::Client,
    keys: RwLock<(HashMap<String, DecodingKey>, Option<Instant>)>,
}

const REFRESH: Duration = Duration::from_secs(3600);

impl AccessVerifier {
    pub fn new(cfg: AccessConfig, http: reqwest::Client) -> Self {
        Self { cfg, http, keys: RwLock::new((HashMap::new(), None)) }
    }

    async fn refresh(&self) -> anyhow::Result<()> {
        let jwks: Jwks = self
            .http
            .get(format!("{}/cdn-cgi/access/certs", self.cfg.team_domain))
            .timeout(Duration::from_secs(10))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let mut map = HashMap::new();
        for k in jwks.keys {
            map.insert(k.kid, DecodingKey::from_rsa_components(&k.n, &k.e)?);
        }
        *self.keys.write().await = (map, Some(Instant::now()));
        Ok(())
    }

    async fn key(&self, kid: &str) -> Option<DecodingKey> {
        {
            let g = self.keys.read().await;
            let fresh = g.1.is_some_and(|t| t.elapsed() < REFRESH);
            if let Some(k) = g.0.get(kid).filter(|_| fresh) {
                return Some(k.clone());
            }
        }
        // Unknown kid or stale set: refetch (Cloudflare rotates keys).
        if let Err(e) = self.refresh().await {
            tracing::warn!(error = %e, "fetching Access certs failed");
        }
        self.keys.read().await.0.get(kid).cloned()
    }

    pub async fn verify(&self, token: &str) -> Option<AccessClaims> {
        let header = decode_header(token).ok()?;
        let kid = header.kid?;
        let key = self.key(&kid).await?;
        let mut v = Validation::new(Algorithm::RS256);
        v.set_audience(&[&self.cfg.audience]);
        v.set_issuer(&[&self.cfg.team_domain]);
        decode::<AccessClaims>(token, &key, &v).ok().map(|d| d.claims)
    }
}

/// Middleware: reject requests without a valid Access JWT (except `/healthz` and `/v1/info`).
pub async fn require_access(State(st): State<AppState>, mut req: Request, next: Next) -> Response {
    let Some(verifier) = st.access.as_ref() else { return next.run(req).await };
    // The Tailscale gate already accepted this request.
    if req.extensions().get::<crate::tailscale::TailscaleUser>().is_some() {
        return next.run(req).await;
    }
    if req.uri().path() == "/healthz" {
        return next.run(req).await;
    }
    let token = req.headers().get("cf-access-jwt-assertion").and_then(|v| v.to_str().ok());
    if req.uri().path() == "/v1/info" {
        if let Some(t) = token {
            if let Some(claims) = verifier.verify(t).await {
                req.extensions_mut().insert(claims);
            }
        }
        return next.run(req).await;
    }
    match token {
        Some(t) => match verifier.verify(t).await {
            Some(claims) => {
                req.extensions_mut().insert(claims);
                next.run(req).await
            }
            None => ApiError::Unauthorized.into_response(),
        },
        None => ApiError::Unauthorized.into_response(),
    }
}
