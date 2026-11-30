//! Tailscale gate: requests must arrive through `tailscale serve` on loopback
//! and carry the identity header it adds.

use std::net::{IpAddr, SocketAddr};

use axum::{
    extract::{ConnectInfo, Request, State},
    middleware::Next,
    response::{IntoResponse, Response},
};

use crate::{AppState, error::ApiError};

#[derive(Clone, Debug)]
pub struct TailscaleConfig {
    /// Tailnet logins allowed; empty = any tailnet user.
    pub users: Vec<String>,
}

impl TailscaleConfig {
    /// `None` unless `HARNESS_TAILSCALE=1`.
    pub fn from_env() -> Option<Self> {
        if std::env::var("HARNESS_TAILSCALE").ok().as_deref() != Some("1") {
            return None;
        }
        let users = std::env::var("HARNESS_TAILSCALE_USERS")
            .ok()
            .map(|v| v.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect())
            .unwrap_or_default();
        Some(Self { users })
    }
}

/// Marker inserted for requests that passed the Tailscale gate.
#[derive(Clone, Debug)]
pub struct TailscaleUser;

fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    }
}

/// Check one request against the gate. `ip` is the peer address on the main
/// listener; `login` is the `Tailscale-User-Login` header.
pub fn authorize(cfg: &TailscaleConfig, ip: Option<IpAddr>, login: Option<&str>) -> Result<TailscaleUser, ApiError> {
    let Some(ip) = ip else {
        return Err(ApiError::TailscaleRequired(
            "this server only accepts requests through Tailscale (tailscale serve)".into(),
        ));
    };
    if !canonical(ip).is_loopback() {
        return Err(ApiError::TailscaleRequired(
            "this server only accepts requests through Tailscale (tailscale serve)".into(),
        ));
    }
    let Some(login) = login.map(str::trim).filter(|s| !s.is_empty()) else {
        return Err(ApiError::TailscaleRequired(
            "this server only accepts Tailscale connections; use its .ts.net address with Tailscale on".into(),
        ));
    };
    if !cfg.users.is_empty() && !cfg.users.iter().any(|u| u.as_str() == login) {
        return Err(ApiError::TailscaleRequired(format!("Tailscale user {login} is not allowed on this server")));
    }
    Ok(TailscaleUser)
}

/// Middleware: when Tailscale is configured, accept only loopback requests
/// that carry the identity header. `/healthz` and `/v1/info` stay exempt.
/// If Access is also configured, a failed Tailscale check falls through to it.
pub async fn require_tailscale(State(st): State<AppState>, mut req: Request, next: Next) -> Response {
    let Some(cfg) = st.tailscale.as_ref() else { return next.run(req).await };
    let ip = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip());
    let login = req.headers().get("tailscale-user-login").and_then(|v| v.to_str().ok());
    let result = authorize(cfg, ip, login);
    let exempt = matches!(req.uri().path(), "/healthz" | "/v1/info");
    match result {
        Ok(user) => {
            req.extensions_mut().insert(user);
            next.run(req).await
        }
        Err(_) if exempt || st.access.is_some() => next.run(req).await,
        Err(e) => e.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use axum::http::StatusCode;

    use super::*;

    fn cfg(users: &[&str]) -> TailscaleConfig {
        TailscaleConfig { users: users.iter().map(|u| u.to_string()).collect() }
    }

    #[test]
    fn loopback_with_header_ok() {
        let c = cfg(&[]);
        assert!(authorize(&c, Some(IpAddr::V4(Ipv4Addr::LOCALHOST)), Some("a@b")).is_ok());
        assert!(authorize(&c, Some("::1".parse().unwrap()), Some("a@b")).is_ok());
        let mapped: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        assert!(authorize(&c, Some(mapped), Some("a@b")).is_ok());
    }

    #[test]
    fn missing_header_is_403() {
        let c = cfg(&[]);
        let e = authorize(&c, Some(IpAddr::V4(Ipv4Addr::LOCALHOST)), None).unwrap_err();
        assert!(matches!(e, ApiError::TailscaleRequired(_)));
        assert_eq!(e.into_response().status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn missing_peer_or_empty_identity_is_refused() {
        let c = cfg(&[]);
        assert!(authorize(&c, None, Some("a@b")).is_err());
        assert!(authorize(&c, Some(IpAddr::V4(Ipv4Addr::LOCALHOST)), Some("  ")).is_err());
    }

    #[test]
    fn non_loopback_is_403() {
        let c = cfg(&[]);
        let e = authorize(&c, Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 2))), Some("a@b")).unwrap_err();
        assert!(matches!(e, ApiError::TailscaleRequired(_)));
        assert_eq!(e.into_response().status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn user_allowlist() {
        let c = cfg(&["a@b"]);
        assert!(authorize(&c, Some(IpAddr::V4(Ipv4Addr::LOCALHOST)), Some("a@b")).is_ok());
        let e = authorize(&c, Some(IpAddr::V4(Ipv4Addr::LOCALHOST)), Some("c@d")).unwrap_err();
        assert!(matches!(e, ApiError::TailscaleRequired(_)));
    }
}
