use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    AppState,
    accounts::{self, RedeemError},
    auth::{AdminUser, AuthUser},
    error::{ApiError, ApiResult},
};

#[derive(Deserialize)]
pub struct Login {
    email: String,
    password: String,
    #[serde(default)]
    device_name: String,
}

pub async fn login(State(st): State<AppState>, Json(b): Json<Login>) -> ApiResult<Json<Value>> {
    let email = accounts::normalize_email(&b.email).map_err(ApiError::BadRequest)?;
    if st.login_throttle.blocked(&email) {
        return Err(ApiError::TooManyRequests);
    }
    let Some(user) = accounts::authenticate(&st.db, &email, &b.password).await? else {
        st.login_throttle.fail(&email);
        return Err(ApiError::Unauthorized);
    };
    st.login_throttle.clear(&email);
    if user.role == "pending" {
        return Err(ApiError::Forbidden("your account is waiting for an admin to approve it".into()));
    }
    let label = if b.device_name.trim().is_empty() { "device" } else { b.device_name.trim() };
    let (token, session_id) = accounts::create_session(&st.db, user.id, label, st.cfg.session_days).await?;
    Ok(Json(json!({ "token": token, "session_id": session_id, "user": user })))
}

#[derive(Deserialize)]
pub struct Register {
    invite: String,
    email: String,
    name: String,
    password: String,
    #[serde(default)]
    device_name: String,
}

/// Create an account from an admin-issued invite code.
pub async fn register(State(st): State<AppState>, Json(b): Json<Register>) -> ApiResult<(StatusCode, Json<Value>)> {
    let email = accounts::normalize_email(&b.email).map_err(ApiError::BadRequest)?;
    accounts::validate_password(&b.password).map_err(ApiError::BadRequest)?;
    let name = b.name.trim();
    if name.is_empty() {
        return Err(ApiError::BadRequest("name is required".into()));
    }
    let hash = accounts::hash_password(b.password).await?;
    let user = accounts::redeem_invite(&st.db, b.invite.trim(), &email, name, &hash).await.map_err(|e| match e {
        RedeemError::Invalid => ApiError::BadRequest("invite is invalid, used or expired".into()),
        RedeemError::EmailMismatch => ApiError::BadRequest("this invite is for a different email".into()),
        RedeemError::EmailTaken => ApiError::Conflict("an account with this email exists".into()),
        RedeemError::Db(e) => e.into(),
    })?;
    let label = if b.device_name.trim().is_empty() { "device" } else { b.device_name.trim() };
    let (token, session_id) = accounts::create_session(&st.db, user.id, label, st.cfg.session_days).await?;
    Ok((StatusCode::CREATED, Json(json!({ "token": token, "session_id": session_id, "user": user }))))
}

pub async fn logout(State(st): State<AppState>, u: AuthUser) -> ApiResult<StatusCode> {
    accounts::revoke_session(&st.db, u.user.id, u.session_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn me(u: AuthUser) -> Json<Value> {
    Json(json!({ "user": u.user, "session_id": u.session_id }))
}

pub async fn list_sessions(State(st): State<AppState>, u: AuthUser) -> ApiResult<Json<Value>> {
    let s = accounts::list_sessions(&st.db, u.user.id).await?;
    Ok(Json(json!({ "data": s, "current": u.session_id })))
}

pub async fn revoke_session(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    if accounts::revoke_session(&st.db, u.user.id, id).await? { Ok(StatusCode::NO_CONTENT) } else { Err(ApiError::NotFound) }
}

#[derive(Deserialize)]
pub struct ChangePassword {
    current: String,
    new: String,
}

pub async fn change_password(State(st): State<AppState>, u: AuthUser, Json(b): Json<ChangePassword>) -> ApiResult<StatusCode> {
    accounts::validate_password(&b.new).map_err(ApiError::BadRequest)?;
    if accounts::authenticate(&st.db, &u.user.email, &b.current).await?.is_none() {
        return Err(ApiError::Forbidden("current password is wrong".into()));
    }
    let hash = accounts::hash_password(b.new).await?;
    accounts::set_password(&st.db, u.user.id, &hash).await?;
    // Sign out every other device.
    for s in accounts::list_sessions(&st.db, u.user.id).await? {
        if s.id != u.session_id {
            accounts::revoke_session(&st.db, u.user.id, s.id).await?;
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct DeleteAccount {
    password: String,
}

/// Delete the caller's account and everything it owns (chats, devices, sandbox).
/// Required for App Store review (guideline 5.1.1(v)). The last admin cannot
/// delete themselves while other users remain.
pub async fn delete_account(State(st): State<AppState>, u: AuthUser, Json(b): Json<DeleteAccount>) -> ApiResult<StatusCode> {
    if accounts::authenticate(&st.db, &u.user.email, &b.password).await?.is_none() {
        return Err(ApiError::Forbidden("password is wrong".into()));
    }
    if u.user.is_admin() {
        let (admins, users): (i64, i64) = sqlx::query_as(
            "SELECT count(*) FILTER (WHERE role = 'admin' AND NOT disabled), count(*) FROM users",
        )
        .fetch_one(&st.db)
        .await?;
        if admins <= 1 && users > 1 {
            return Err(ApiError::Conflict("make another user an admin before deleting the last admin".into()));
        }
    }
    st.runs.cancel_all(u.user.id);
    if let Some(sb) = &st.sandboxes {
        sb.destroy_for(u.user.id).await.map_err(|e| ApiError::Internal(e.context("deleting sandbox")))?;
    }
    // Sessions, conversations, messages, runs and sandbox rows cascade.
    sqlx::query("DELETE FROM users WHERE id = $1").bind(u.user.id).execute(&st.db).await?;
    tracing::info!(user = %u.user.id, "account deleted");
    Ok(StatusCode::NO_CONTENT)
}

// ---------- admin ----------

pub async fn admin_list_users(State(st): State<AppState>, _a: AdminUser) -> ApiResult<Json<Value>> {
    Ok(Json(json!({ "data": accounts::list_users(&st.db).await? })))
}

#[derive(Deserialize)]
pub struct UpdateUser {
    role: Option<String>,
    disabled: Option<bool>,
    name: Option<String>,
}

pub async fn admin_update_user(
    State(st): State<AppState>,
    AdminUser(a): AdminUser,
    Path(id): Path<Uuid>,
    Json(b): Json<UpdateUser>,
) -> ApiResult<Json<Value>> {
    if let Some(r) = &b.role {
        if !["admin", "user", "pending"].contains(&r.as_str()) {
            return Err(ApiError::BadRequest("role must be admin, user or pending".into()));
        }
    }
    if id == a.user.id && (b.disabled == Some(true) || b.role.as_deref().is_some_and(|r| r != "admin")) {
        return Err(ApiError::BadRequest("you cannot demote or disable yourself".into()));
    }
    let u = accounts::update_user(&st.db, id, b.role.as_deref(), b.disabled, b.name.as_deref()).await?;
    Ok(Json(json!(u)))
}

#[derive(Deserialize)]
pub struct CreateInvite {
    #[serde(default = "default_role")]
    role: String,
    email: Option<String>,
    #[serde(default = "default_days")]
    days: i64,
}
fn default_role() -> String {
    "user".into()
}
fn default_days() -> i64 {
    7
}

pub async fn admin_create_invite(
    State(st): State<AppState>,
    AdminUser(a): AdminUser,
    Json(b): Json<CreateInvite>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    if !["admin", "user"].contains(&b.role.as_str()) {
        return Err(ApiError::BadRequest("role must be admin or user".into()));
    }
    let email = b.email.as_deref().map(accounts::normalize_email).transpose().map_err(ApiError::BadRequest)?;
    let (code, inv) = accounts::create_invite(&st.db, Some(a.user.id), &b.role, email.as_deref(), b.days.clamp(1, 30)).await?;
    Ok((StatusCode::CREATED, Json(json!({ "code": code, "invite": inv }))))
}

pub async fn admin_list_invites(State(st): State<AppState>, _a: AdminUser) -> ApiResult<Json<Value>> {
    Ok(Json(json!({ "data": accounts::list_invites(&st.db).await? })))
}
