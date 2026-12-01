//! Google sign-in endpoints and the auth admin settings. See `oidc.rs`.

use axum::{
    Json,
    extract::{Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Redirect, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    AppState, accounts,
    auth::{AdminUser, AuthUser},
    error::{ApiError, ApiResult},
    oidc::{self, FlowRequest},
    settings::{self, AuthSettings},
};

pub async fn providers(State(st): State<AppState>) -> Json<Value> {
    Json(json!({ "password": true, "google": st.google.is_some(), "apple": st.apple.is_some() }))
}

#[derive(Deserialize)]
pub struct AuthorizeQuery {
    #[serde(default = "google")]
    provider: String,
    client_id: String,
    redirect_uri: String,
    state: String,
    code_challenge: String,
    #[serde(default = "s256")]
    code_challenge_method: String,
    invite: Option<String>,
    #[serde(default)]
    device_name: String,
}
fn google() -> String {
    "google".into()
}
fn s256() -> String {
    "S256".into()
}

fn bad_request_page(msg: &str) -> Response {
    (StatusCode::BAD_REQUEST, [(header::CONTENT_TYPE, "text/plain; charset=utf-8")], format!("Sign-in request rejected: {msg}\n"))
        .into_response()
}

fn no_store(r: impl IntoResponse) -> Response {
    let mut r = r.into_response();
    r.headers_mut().insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
    r.headers_mut().insert(header::REFERRER_POLICY, header::HeaderValue::from_static("no-referrer"));
    r
}

/// Step 1: validate the app's request, remember it, and send the browser to Google.
pub async fn authorize(State(st): State<AppState>, Query(q): Query<AuthorizeQuery>) -> Response {
    let Some(g) = st.google.as_deref() else { return bad_request_page("Google sign-in is not configured on this server") };
    if q.provider != "google" {
        return bad_request_page("unknown provider");
    }
    if q.code_challenge_method != "S256" {
        return bad_request_page("code_challenge_method must be S256");
    }
    let req = FlowRequest {
        client_id: &q.client_id,
        redirect_uri: &q.redirect_uri,
        client_state: &q.state,
        code_challenge: &q.code_challenge,
        invite: q.invite.as_deref().map(str::trim),
        device_name: q.device_name.trim(),
    };
    if let Err(msg) = oidc::check_request(&req) {
        return bad_request_page(msg);
    }
    match oidc::begin(&st.db, g, &req).await {
        Ok(url) => no_store(Redirect::to(&url)),
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "starting Google sign-in");
            (StatusCode::BAD_GATEWAY, "Google sign-in is unavailable right now. Try again later.\n").into_response()
        }
    }
}

#[derive(Deserialize)]
pub struct CallbackQuery {
    state: Option<String>,
    code: Option<String>,
    error: Option<String>,
}

/// Step 2: Google returns here. Verify, resolve the account, hand the app a one-time code.
pub async fn google_callback(State(st): State<AppState>, Query(q): Query<CallbackQuery>) -> Response {
    let Some(g) = st.google.as_deref() else { return bad_request_page("Google sign-in is not configured") };
    let Some(state) = q.state.as_deref().filter(|s| !s.is_empty()) else { return bad_request_page("missing state") };
    let flow = match oidc::take_flow(&st.db, state).await {
        Ok(Some(f)) => f,
        Ok(None) => return bad_request_page("this sign-in link expired or was already used; start again"),
        Err(e) => {
            tracing::error!(error = %e, "reading OAuth flow");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error\n").into_response();
        }
    };
    let back = |params: &[(&str, &str)]| {
        let mut p = params.to_vec();
        p.push(("state", flow.client_state.as_str()));
        no_store(Redirect::to(&oidc::with_query(&flow.redirect_uri, &p)))
    };
    if let Some(err) = q.error.as_deref() {
        let code = if err == "access_denied" { "access_denied" } else { "server_error" };
        return back(&[("error", code), ("error_description", "Google sign-in was cancelled or failed")]);
    }
    let Some(code) = q.code.as_deref() else { return back(&[("error", "server_error"), ("error_description", "no code from Google")]) };

    let identity = match g.exchange(code, &flow.pkce_verifier, &flow.nonce).await {
        Ok(i) => i,
        Err(e) => {
            tracing::warn!(error = format!("{e:#}"), "Google code exchange failed");
            return back(&[("error", "server_error"), ("error_description", "could not verify the Google sign-in")]);
        }
    };
    let settings = match settings::auth(&st.db).await {
        Ok(s) => s,
        Err(e) => {
            tracing::error!(error = %e, "reading auth settings");
            return back(&[("error", "server_error"), ("error_description", "internal error")]);
        }
    };
    let user = match oidc::resolve_user(&st.db, &identity, flow.invite.as_deref(), &settings).await {
        Ok(Ok(u)) => u,
        Ok(Err(refusal)) => {
            tracing::info!(email = %identity.email, reason = refusal.code(), "Google sign-in refused");
            return back(&[("error", refusal.code()), ("error_description", refusal.description())]);
        }
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "resolving Google account");
            return back(&[("error", "server_error"), ("error_description", "internal error")]);
        }
    };
    match oidc::issue_code(&st.db, user.id, &flow).await {
        Ok(c) => {
            tracing::info!(user = %user.id, client = %flow.client_id, "Google sign-in");
            back(&[("code", c.as_str())])
        }
        Err(e) => {
            tracing::error!(error = %e, "issuing app code");
            back(&[("error", "server_error"), ("error_description", "internal error")])
        }
    }
}

#[derive(Deserialize)]
pub struct TokenBody {
    grant_type: String,
    code: String,
    code_verifier: String,
    redirect_uri: String,
}

/// Step 3: the app trades its code + PKCE verifier for a device session.
pub async fn token(State(st): State<AppState>, Json(b): Json<TokenBody>) -> ApiResult<Json<Value>> {
    if b.grant_type != "authorization_code" {
        return Err(ApiError::BadRequest("grant_type must be authorization_code".into()));
    }
    let Some((user, device)) = oidc::redeem_code(&st.db, b.code.trim(), b.code_verifier.trim(), &b.redirect_uri).await? else {
        return Err(ApiError::Unauthorized);
    };
    let label = if device.trim().is_empty() { "device" } else { device.trim() };
    let (token, session_id) = accounts::create_session(&st.db, user.id, label, st.cfg.session_days).await?;
    Ok(Json(json!({ "token": token, "session_id": session_id, "user": user })))
}

#[derive(Deserialize)]
pub struct AppleSignIn {
    identity_token: String,
    /// The raw nonce; the token carries its SHA-256.
    nonce: String,
    #[serde(default)]
    authorization_code: Option<String>,
    /// Apple sends the name only on the first sign-in.
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    invite: Option<String>,
    #[serde(default)]
    device_name: String,
}

/// Native Sign in with Apple: verify Apple's identity token and open a device session.
pub async fn apple_sign_in(State(st): State<AppState>, Json(b): Json<AppleSignIn>) -> ApiResult<Json<Value>> {
    let Some(apple) = st.apple.as_deref() else {
        return Err(ApiError::BadRequest("Sign in with Apple is not set up on this server".into()));
    };
    let mut verified = apple.verify(b.identity_token.trim(), &b.nonce).await.map_err(|e| {
        tracing::warn!(error = format!("{e:#}"), "Apple identity token rejected");
        ApiError::Unauthorized
    })?;
    if verified.email.is_none() {
        // Returning users: Apple may leave the email out; use the linked account's.
        verified.email = sqlx::query_scalar("SELECT email FROM users WHERE apple_sub = $1")
            .bind(&verified.sub)
            .fetch_optional(&st.db)
            .await?;
        verified.email_verified = verified.email.is_some();
    }
    let Some(identity) = crate::apple::identity(&verified, b.name.as_deref()) else {
        return Err(ApiError::BadRequest(
            "Apple didn't share an email for this account. Remove Harness under Settings › Apple Account › Sign in with Apple, then try again.".into(),
        ));
    };
    let settings = settings::auth(&st.db).await?;
    let user = match oidc::resolve_user_for(&st.db, oidc::Provider::Apple, &identity, b.invite.as_deref(), &settings)
        .await
        .map_err(ApiError::Internal)?
    {
        Ok(u) => u,
        Err(refusal) => {
            tracing::info!(email = %identity.email, reason = refusal.code(), "Apple sign-in refused");
            return Err(match refusal {
                oidc::Refusal::InviteRequired => ApiError::Forbidden(
                    "There's no Harness account for this Apple ID yet. Ask your server's admin to create one for you.".into(),
                ),
                other => ApiError::Forbidden(other.description().into()),
            });
        }
    };
    if let Some(code) = b.authorization_code.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
        if apple.can_revoke() {
            match apple.exchange(&verified.audience, code).await {
                Ok(Some(refresh)) => {
                    if let Err(e) = crate::apple::store_refresh(&st, user.id, &verified.audience, &refresh).await {
                        tracing::warn!(error = format!("{e:#}"), "storing Apple refresh token");
                    }
                }
                Ok(None) => {}
                Err(e) => tracing::warn!(error = format!("{e:#}"), "Apple code exchange failed"),
            }
        }
    }
    let label = if b.device_name.trim().is_empty() { "device" } else { b.device_name.trim() };
    let (token, session_id) = accounts::create_session(&st.db, user.id, label, st.cfg.session_days).await?;
    tracing::info!(user = %user.id, "Apple sign-in");
    Ok(Json(json!({ "token": token, "session_id": session_id, "user": user })))
}

/// Remove the Google link (only when a password remains to sign in with).
pub async fn unlink_google(State(st): State<AppState>, u: AuthUser) -> ApiResult<StatusCode> {
    let has_password: bool = sqlx::query_scalar("SELECT password_hash IS NOT NULL FROM users WHERE id = $1")
        .bind(u.user.id)
        .fetch_one(&st.db)
        .await?;
    if !has_password {
        return Err(ApiError::Conflict("set a password first, or you could not sign in again".into()));
    }
    sqlx::query("UPDATE users SET google_sub = NULL WHERE id = $1").bind(u.user.id).execute(&st.db).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn get_auth_settings(State(st): State<AppState>, _a: AdminUser) -> ApiResult<Json<Value>> {
    let s = settings::auth(&st.db).await?;
    let mut v = json!(s);
    v["google_configured"] = json!(st.google.is_some());
    v["google_redirect_uri"] = json!(st.google.as_ref().map(|g| g.redirect_uri.clone()));
    Ok(Json(v))
}

pub async fn put_auth_settings(State(st): State<AppState>, AdminUser(a): AdminUser, Json(b): Json<AuthSettings>) -> ApiResult<Json<Value>> {
    let s = b.normalized().map_err(ApiError::BadRequest)?;
    settings::set_auth(&st.db, a.user.id, &s).await?;
    Ok(Json(json!(s)))
}
