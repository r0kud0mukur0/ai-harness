//! Request authentication: `Authorization: Bearer hs_…` device-session tokens.

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use axum::{extract::FromRequestParts, http::request::Parts};
use uuid::Uuid;

use crate::{
    AppState,
    accounts::{self, User},
    error::ApiError,
};

pub struct AuthUser {
    pub user: User,
    pub session_id: Uuid,
}

pub struct AdminUser(pub AuthUser);

fn bearer(parts: &Parts) -> Option<&str> {
    parts
        .headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::trim)
        .filter(|t| !t.is_empty())
}

impl FromRequestParts<AppState> for AuthUser {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        let token = bearer(parts).ok_or(ApiError::Unauthorized)?;
        let (user, session_id) =
            accounts::resolve_session(&st.db, token, st.cfg.session_days).await?.ok_or(ApiError::Unauthorized)?;
        if user.role == "pending" {
            return Err(ApiError::Forbidden("your account is waiting for an admin to approve it".into()));
        }
        let password_path_allowed = matches!(
            (parts.method.as_str(), parts.uri.path()),
            ("GET", "/v1/me")
                | ("POST", "/v1/me/password")
                | ("POST", "/v1/auth/logout")
                | ("GET", "/v1/auth/sessions")
        );
        if user.must_change_password && !password_path_allowed {
            return Err(ApiError::PasswordChangeRequired);
        }
        Ok(AuthUser { user, session_id })
    }
}

impl FromRequestParts<AppState> for AdminUser {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        let u = AuthUser::from_request_parts(parts, st).await?;
        if !u.user.is_admin() {
            return Err(ApiError::Forbidden("admin only".into()));
        }
        Ok(AdminUser(u))
    }
}

/// Failed-login throttle: at most 10 failures per key per 15 minutes.
#[derive(Default)]
pub struct LoginThrottle {
    failures: Mutex<HashMap<String, (u32, Instant)>>,
}

const WINDOW: Duration = Duration::from_secs(15 * 60);
const MAX_FAILURES: u32 = 10;

impl LoginThrottle {
    pub fn blocked(&self, key: &str) -> bool {
        let map = self.failures.lock().unwrap();
        map.get(key).is_some_and(|(n, t)| *n >= MAX_FAILURES && t.elapsed() < WINDOW)
    }
    pub fn fail(&self, key: &str) {
        let mut map = self.failures.lock().unwrap();
        if map.len() > 10_000 {
            map.retain(|_, (_, t)| t.elapsed() < WINDOW);
        }
        let e = map.entry(key.to_string()).or_insert((0, Instant::now()));
        if e.1.elapsed() >= WINDOW {
            *e = (0, Instant::now());
        }
        e.0 += 1;
    }
    pub fn clear(&self, key: &str) {
        self.failures.lock().unwrap().remove(key);
    }
}
