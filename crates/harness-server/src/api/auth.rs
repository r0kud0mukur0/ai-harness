use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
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

pub async fn me(State(st): State<AppState>, u: AuthUser) -> ApiResult<Json<Value>> {
    let has_password = has_password(&st, u.user.id).await?;
    Ok(Json(json!({ "user": u.user, "session_id": u.session_id, "has_password": has_password })))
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
    /// Not needed when the account has no password yet (Google-only).
    #[serde(default)]
    current: String,
    new: String,
}

async fn has_password(st: &AppState, id: Uuid) -> ApiResult<bool> {
    Ok(sqlx::query_scalar("SELECT password_hash IS NOT NULL FROM users WHERE id = $1").bind(id).fetch_one(&st.db).await?)
}

pub async fn change_password(State(st): State<AppState>, u: AuthUser, Json(b): Json<ChangePassword>) -> ApiResult<StatusCode> {
    accounts::validate_password(&b.new).map_err(ApiError::BadRequest)?;
    if has_password(&st, u.user.id).await? && accounts::authenticate(&st.db, &u.user.email, &b.current).await?.is_none() {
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
    #[serde(default)]
    password: String,
    /// Google-only accounts (no password) confirm with their email instead.
    #[serde(default)]
    confirm_email: String,
}

/// Delete the caller's account and everything it owns (chats, devices, sandbox).
/// Required for App Store review (guideline 5.1.1(v)). The last admin cannot
/// delete themselves while other users remain.
pub async fn delete_account(State(st): State<AppState>, u: AuthUser, Json(b): Json<DeleteAccount>) -> ApiResult<StatusCode> {
    if has_password(&st, u.user.id).await? {
        if accounts::authenticate(&st.db, &u.user.email, &b.password).await?.is_none() {
            return Err(ApiError::Forbidden("password is wrong".into()));
        }
    } else if b.confirm_email.trim().to_lowercase() != u.user.email {
        return Err(ApiError::Forbidden("type your email to confirm".into()));
    }
    let mut tx = account_mutation(&st, None).await?;
    let target = mutation_target(&mut tx, u.user.id).await?;
    if target.is_admin() {
        let (admins, users): (i64, i64) = sqlx::query_as(
            "SELECT count(*) FILTER (WHERE role = 'admin' AND NOT disabled), count(*) FROM users",
        )
        .fetch_one(&mut *tx)
        .await?;
        if admins <= 1 && users > 1 {
            return Err(ApiError::Conflict("make another user an admin before deleting the last admin".into()));
        }
    }
    st.runs.cancel_all(u.user.id);
    st.sbx.mcp.stop_calls_owner(u.user.id);
    crate::mcp::tasks::stop_owner(&st, u.user.id).await;
    st.agents.drop_owner(u.user.id);
    if let Some(sb) = &st.sandboxes {
        sb.destroy_for(u.user.id).await.map_err(|e| ApiError::Internal(e.context("deleting sandbox")))?;
    }
    crate::apple::revoke_for(&st, u.user.id).await;
    // Sessions, conversations, messages, runs and sandbox rows cascade.
    sqlx::query("DELETE FROM users WHERE id = $1").bind(u.user.id).execute(&mut *tx).await?;
    tx.commit().await?;
    if let Some(rag) = &st.rag {
        let _ = tokio::fs::remove_dir_all(rag.user_dir(u.user.id)).await;
    }
    tracing::info!(user = %u.user.id, "account deleted");
    Ok(StatusCode::NO_CONTENT)
}

// ---------- admin ----------

#[derive(Deserialize)]
pub struct ListUsersQuery {
    q: Option<String>,
}

pub async fn admin_list_users(
    State(st): State<AppState>,
    _a: AdminUser,
    Query(q): Query<ListUsersQuery>,
) -> ApiResult<Json<Value>> {
    let q = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty());
    Ok(Json(json!({ "data": accounts::list_users_admin(&st.db, q).await? })))
}

fn check_role(role: &str, allowed: &[&str]) -> ApiResult<()> {
    if allowed.contains(&role) {
        Ok(())
    } else {
        Err(ApiError::BadRequest(format!("role must be one of {}", allowed.join(", "))))
    }
}

/// A typed password is validated; none (or empty) means generate one, which
/// the response returns exactly once.
fn chosen_password(p: Option<String>) -> ApiResult<(String, bool)> {
    match p.filter(|p| !p.is_empty()) {
        Some(p) => {
            accounts::validate_password(&p).map_err(ApiError::BadRequest)?;
            Ok((p, false))
        }
        None => Ok((accounts::random_token("").chars().take(20).collect(), true)),
    }
}

fn map_update_err(e: accounts::UpdateUserError) -> ApiError {
    match e {
        accounts::UpdateUserError::InvalidEmail(m) => ApiError::BadRequest(m),
        accounts::UpdateUserError::EmailTaken => ApiError::Conflict("email already in use".into()),
        accounts::UpdateUserError::Db(sqlx::Error::RowNotFound) => ApiError::NotFound,
        accounts::UpdateUserError::Db(e) => e.into(),
    }
}

#[derive(Deserialize)]
pub struct CreateUser {
    email: String,
    name: String,
    #[serde(default = "default_role")]
    role: String,
    password: Option<String>,
    #[serde(default = "yes")]
    must_change_password: bool,
}
fn yes() -> bool {
    true
}

pub async fn admin_create_user(
    State(st): State<AppState>,
    AdminUser(a): AdminUser,
    Json(b): Json<CreateUser>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    check_role(&b.role, &["admin", "user"])?;
    let email = accounts::normalize_email(&b.email).map_err(ApiError::BadRequest)?;
    let name = b.name.trim();
    if name.is_empty() {
        return Err(ApiError::BadRequest("name is required".into()));
    }
    let (password, generated) = chosen_password(b.password)?;
    let hash = accounts::hash_password(password.clone()).await?;

    // An OpenWebUI placeholder with this email is claimed instead of duplicated.
    let placeholder: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM users WHERE email = $1 AND placeholder").bind(&email).fetch_optional(&st.db).await?;
    let (user, claimed) = if let Some(id) = placeholder {
        let u: accounts::User = sqlx::query_as(&format!(
            "UPDATE users SET name = $2, role = $3, password_hash = $4, must_change_password = $5, placeholder = false
             WHERE id = $1 RETURNING {}",
            accounts::USER_COLS
        ))
        .bind(id)
        .bind(name)
        .bind(&b.role)
        .bind(&hash)
        .bind(b.must_change_password)
        .fetch_one(&st.db)
        .await?;
        (u, true)
    } else {
        let u = accounts::create_user(&st.db, &email, name, &b.role, Some(&hash)).await.map_err(|e| match &e {
            sqlx::Error::Database(d) if d.is_unique_violation() => ApiError::Conflict("email already in use".into()),
            _ => e.into(),
        })?;
        if b.must_change_password {
            sqlx::query("UPDATE users SET must_change_password = true WHERE id = $1").bind(u.id).execute(&st.db).await?;
        }
        (accounts::get_user(&st.db, u.id).await?, false)
    };
    accounts::audit(
        &st.db,
        a.user.id,
        "user.create",
        Some(user.id),
        Some(&user.email),
        json!({ "role": user.role, "must_change_password": user.must_change_password, "claimed_placeholder": claimed, "generated_password": generated }),
    )
    .await?;
    let mut out = json!({ "user": user });
    if generated {
        out["password"] = json!(password);
    }
    Ok((StatusCode::CREATED, Json(out)))
}

#[derive(Deserialize)]
pub struct UpdateUser {
    role: Option<String>,
    disabled: Option<bool>,
    name: Option<String>,
    email: Option<String>,
    must_change_password: Option<bool>,
}

/// Refuses a change that would leave no active admin.
async fn keep_an_admin(tx: &mut crate::db::Tx, target: &accounts::User, losing_admin: bool) -> ApiResult<()> {
    if losing_admin && target.is_admin() && !target.disabled && accounts::active_admin_count(tx).await? <= 1 {
        return Err(ApiError::BadRequest("the last admin cannot be demoted, disabled or deleted".into()));
    }
    Ok(())
}

/// Serialize last-admin decisions, including self-deletion, across server instances.
async fn account_mutation(st: &AppState, actor: Option<Uuid>) -> ApiResult<crate::db::Tx> {
    let mut tx = st.db.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(1212240453, 1)").execute(&mut *tx).await?;
    if let Some(actor) = actor {
        let allowed: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users WHERE id = $1 AND role = 'admin' AND NOT disabled)")
            .bind(actor).fetch_one(&mut *tx).await?;
        if !allowed { return Err(ApiError::Forbidden("admin only".into())); }
    }
    Ok(tx)
}

async fn mutation_target(tx: &mut crate::db::Tx, id: Uuid) -> ApiResult<accounts::User> {
    Ok(sqlx::query_as(&format!("SELECT {} FROM users WHERE id = $1 FOR UPDATE", accounts::USER_COLS))
        .bind(id).fetch_one(&mut **tx).await?)
}

pub async fn admin_update_user(
    State(st): State<AppState>,
    AdminUser(a): AdminUser,
    Path(id): Path<Uuid>,
    Json(b): Json<UpdateUser>,
) -> ApiResult<Json<Value>> {
    if let Some(r) = &b.role {
        check_role(r, &["admin", "user", "pending"])?;
    }
    if id == a.user.id && (b.disabled == Some(true) || b.role.as_deref().is_some_and(|r| r != "admin")) {
        return Err(ApiError::BadRequest("you cannot demote or disable yourself".into()));
    }
    let mut tx = account_mutation(&st, Some(a.user.id)).await?;
    let before = mutation_target(&mut tx, id).await?;
    let losing = b.disabled == Some(true) || b.role.as_deref().is_some_and(|r| r != "admin");
    keep_an_admin(&mut tx, &before, losing).await?;
    let name = b.name.as_deref().map(str::trim).filter(|n| !n.is_empty());
    let u = accounts::update_user(&mut tx, id, b.role.as_deref(), b.disabled, name, b.email.as_deref(), b.must_change_password)
        .await
        .map_err(map_update_err)?;

    let action = match (before.disabled, u.disabled) {
        (false, true) => "user.disable",
        (true, false) => "user.enable",
        _ if before.role != u.role => "user.role",
        _ => "user.update",
    };
    let mut changes = serde_json::Map::new();
    if before.name != u.name {
        changes.insert("name".into(), json!([before.name, u.name]));
    }
    if before.email != u.email {
        changes.insert("email".into(), json!([before.email, u.email]));
    }
    if before.role != u.role {
        changes.insert("role".into(), json!([before.role, u.role]));
    }
    if before.disabled != u.disabled {
        changes.insert("disabled".into(), json!([before.disabled, u.disabled]));
    }
    if before.must_change_password != u.must_change_password {
        changes.insert("must_change_password".into(), json!([before.must_change_password, u.must_change_password]));
    }
    accounts::audit(&mut *tx, a.user.id, action, Some(u.id), Some(&u.email), Value::Object(changes)).await?;
    tx.commit().await?;
    if u.disabled || u.role == "pending" {
        st.runs.cancel_all(id);
        st.agents.drop_owner(id);
        st.sbx.mcp.stop_calls_owner(id);
        crate::mcp::tasks::stop_owner(&st, id).await;
    }
    Ok(Json(json!(u)))
}

#[derive(Deserialize)]
pub struct ResetPassword {
    password: Option<String>,
    #[serde(default = "yes")]
    must_change_password: bool,
}

pub async fn admin_reset_password(
    State(st): State<AppState>,
    AdminUser(a): AdminUser,
    Path(id): Path<Uuid>,
    Json(b): Json<ResetPassword>,
) -> ApiResult<Response> {
    let target = accounts::get_user(&st.db, id).await.map_err(|e| match e {
        sqlx::Error::RowNotFound => ApiError::NotFound,
        e => e.into(),
    })?;
    let (password, generated) = chosen_password(b.password)?;
    let hash = accounts::hash_password(password.clone()).await?;
    // Resetting your own password this way would sign you out too; still allowed.
    accounts::admin_set_password(&st.db, id, &hash, b.must_change_password).await?;
    accounts::audit(
        &st.db,
        a.user.id,
        "user.password_reset",
        Some(id),
        Some(&target.email),
        json!({ "must_change_password": b.must_change_password, "generated_password": generated }),
    )
    .await?;
    Ok(if generated {
        Json(json!({ "password": password })).into_response()
    } else {
        StatusCode::NO_CONTENT.into_response()
    })
}

pub async fn admin_delete_user(
    State(st): State<AppState>,
    AdminUser(a): AdminUser,
    Path(id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    if id == a.user.id {
        return Err(ApiError::BadRequest("use DELETE /v1/me to delete your own account".into()));
    }
    let mut tx = account_mutation(&st, Some(a.user.id)).await?;
    let target = mutation_target(&mut tx, id).await?;
    keep_an_admin(&mut tx, &target, true).await?;
    st.runs.cancel_all(id);
    st.sbx.mcp.stop_calls_owner(id);
    crate::mcp::tasks::stop_owner(&st, id).await;
    st.agents.drop_owner(id);
    if let Some(sb) = &st.sandboxes {
        sb.destroy_for(id).await.map_err(|e| ApiError::Internal(e.context("deleting sandbox")))?;
    }
    sqlx::query("DELETE FROM users WHERE id = $1").bind(id).execute(&mut *tx).await?;
    accounts::audit(&mut *tx, a.user.id, "user.delete", Some(id), Some(&target.email), json!({ "role": target.role })).await?;
    tx.commit().await?;
    if let Some(rag) = &st.rag {
        let _ = tokio::fs::remove_dir_all(rag.user_dir(id)).await;
    }
    tracing::info!(user = %id, by = %a.user.id, "account deleted by admin");
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct AuditQuery {
    limit: Option<i64>,
}

pub async fn admin_list_audit(
    State(st): State<AppState>,
    _a: AdminUser,
    Query(q): Query<AuditQuery>,
) -> ApiResult<Json<Value>> {
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    Ok(Json(json!({ "data": accounts::list_audit(&st.db, limit).await? })))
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
