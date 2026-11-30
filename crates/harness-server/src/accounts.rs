//! Users, device sessions and invites. Harness is the identity authority.

use argon2::{
    Argon2, PasswordHash, PasswordHasher, PasswordVerifier,
    password_hash::{SaltString, rand_core::OsRng},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Duration, Utc};
use rand::RngCore;
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

use crate::db::new_id;

#[derive(Clone, Debug, Serialize, FromRow)]
pub struct User {
    pub id: Uuid,
    pub email: String,
    pub name: String,
    pub role: String,
    pub disabled: bool,
    pub must_change_password: bool,
    pub created_at: DateTime<Utc>,
    pub last_login_at: Option<DateTime<Utc>>,
    /// Created by the OpenWebUI importer and not signed in yet.
    pub placeholder: bool,
    pub google_linked: bool,
    pub avatar_url: Option<String>,
}

impl User {
    pub fn is_admin(&self) -> bool {
        self.role == "admin"
    }
}

pub(crate) const USER_COLS: &str =
    "id, email, name, role, disabled, must_change_password, created_at, last_login_at, placeholder, google_sub IS NOT NULL AS google_linked, avatar_url";

pub fn hash_token(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

pub(crate) fn random_token(prefix: &str) -> String {
    let mut b = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut b);
    format!("{prefix}{}", URL_SAFE_NO_PAD.encode(b))
}

pub async fn hash_password(password: String) -> anyhow::Result<String> {
    tokio::task::spawn_blocking(move || {
        let salt = SaltString::generate(&mut OsRng);
        Argon2::default()
            .hash_password(password.as_bytes(), &salt)
            .map(|h| h.to_string())
            .map_err(|e| anyhow::anyhow!("hashing failed: {e}"))
    })
    .await?
}

async fn verify_password(password: String, hash: String) -> bool {
    tokio::task::spawn_blocking(move || {
        PasswordHash::new(&hash).is_ok_and(|h| Argon2::default().verify_password(password.as_bytes(), &h).is_ok())
    })
    .await
    .unwrap_or(false)
}

pub fn validate_password(p: &str) -> Result<(), String> {
    if p.chars().count() < 10 {
        return Err("password must be at least 10 characters".into());
    }
    Ok(())
}

pub fn normalize_email(e: &str) -> Result<String, String> {
    let e = e.trim().to_lowercase();
    if e.len() < 3 || !e.contains('@') || e.contains(char::is_whitespace) {
        return Err("invalid email".into());
    }
    Ok(e)
}

pub async fn create_user(
    db: &PgPool,
    email: &str,
    name: &str,
    role: &str,
    password_hash: Option<&str>,
) -> sqlx::Result<User> {
    sqlx::query_as(&format!(
        "INSERT INTO users (id, email, name, role, password_hash) VALUES ($1, $2, $3, $4, $5) RETURNING {USER_COLS}"
    ))
    .bind(new_id())
    .bind(email)
    .bind(name)
    .bind(role)
    .bind(password_hash)
    .fetch_one(db)
    .await
}

pub async fn count_users(db: &PgPool) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT count(*) FROM users").fetch_one(db).await
}

/// Check email + password. A constant-cost dummy verify runs for unknown users.
pub async fn authenticate(db: &PgPool, email: &str, password: &str) -> sqlx::Result<Option<User>> {
    let row: Option<(Uuid, Option<String>)> =
        sqlx::query_as("SELECT id, password_hash FROM users WHERE email = $1 AND NOT disabled")
            .bind(email)
            .fetch_optional(db)
            .await?;
    const DUMMY: &str = "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHRzb21lc2FsdA$7tWrN3Jg5bJ6Fv6l3w2m0c0Bf6m1s7d2YQ3o1zL0d3w";
    let (id, hash) = match row {
        Some((id, Some(h))) => (Some(id), h),
        _ => (None, DUMMY.to_string()),
    };
    let ok = verify_password(password.to_string(), hash).await;
    match (id, ok) {
        (Some(id), true) => {
            sqlx::query("UPDATE users SET last_login_at = now() WHERE id = $1").bind(id).execute(db).await?;
            get_user(db, id).await.map(Some)
        }
        _ => Ok(None),
    }
}

pub async fn get_user(db: &PgPool, id: Uuid) -> sqlx::Result<User> {
    sqlx::query_as(&format!("SELECT {USER_COLS} FROM users WHERE id = $1")).bind(id).fetch_one(db).await
}

#[derive(Debug, Serialize, FromRow)]
pub struct AdminUserInfo {
    #[serde(flatten)]
    #[sqlx(flatten)]
    pub user: User,
    pub messages_30d: i64,
    pub tokens_30d: i64,
    pub conversations: i64,
}

pub async fn list_users_admin(db: &PgPool, q: Option<&str>) -> sqlx::Result<Vec<AdminUserInfo>> {
    let mut tx = db.begin().await?;
    sqlx::query("SELECT set_config('harness.stats', 'on', true)").execute(&mut *tx).await?;
    let users = sqlx::query_as(&format!(
        "SELECT {USER_COLS},
                (SELECT count(*) FROM messages m WHERE m.owner_id = users.id AND m.created_at > now() - interval '30 days') AS messages_30d,
                (SELECT COALESCE(sum(COALESCE((m.usage->>'prompt_tokens')::bigint, 0) + COALESCE((m.usage->>'completion_tokens')::bigint, 0)), 0)::bigint
                 FROM messages m WHERE m.owner_id = users.id AND m.created_at > now() - interval '30 days') AS tokens_30d,
                (SELECT count(*) FROM conversations c WHERE c.owner_id = users.id AND c.deleted_at IS NULL) AS conversations
         FROM users
         WHERE $1::text IS NULL OR email ILIKE '%' || $1 || '%' OR name ILIKE '%' || $1 || '%'
         ORDER BY created_at"
    ))
    .bind(q)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(users)
}

#[derive(Debug)]
pub enum UpdateUserError {
    InvalidEmail(String),
    EmailTaken,
    Db(sqlx::Error),
}

pub async fn update_user(
    tx: &mut crate::db::Tx,
    id: Uuid,
    role: Option<&str>,
    disabled: Option<bool>,
    name: Option<&str>,
    email: Option<&str>,
    must_change_password: Option<bool>,
) -> Result<User, UpdateUserError> {
    let email = email.map(normalize_email).transpose().map_err(UpdateUserError::InvalidEmail)?;
    let u: User = sqlx::query_as(&format!(
        "UPDATE users SET role = COALESCE($2, role), disabled = COALESCE($3, disabled), name = COALESCE($4, name),
                         email = COALESCE($5, email), must_change_password = COALESCE($6, must_change_password)
         WHERE id = $1 RETURNING {USER_COLS}"
    ))
    .bind(id)
    .bind(role)
    .bind(disabled)
    .bind(name)
    .bind(email)
    .bind(must_change_password)
    .fetch_one(&mut **tx)
    .await
    .map_err(|e| match &e {
        sqlx::Error::Database(d) if d.is_unique_violation() => UpdateUserError::EmailTaken,
        _ => UpdateUserError::Db(e),
    })?;
    if u.disabled || u.role == "pending" {
        sqlx::query("UPDATE sessions SET revoked_at = now() WHERE user_id = $1 AND revoked_at IS NULL")
            .bind(id).execute(&mut **tx).await.map_err(UpdateUserError::Db)?;
    }
    Ok(u)
}

pub async fn set_password(db: &PgPool, id: Uuid, hash: &str) -> sqlx::Result<()> {
    sqlx::query("UPDATE users SET password_hash = $2, must_change_password = false WHERE id = $1").bind(id).bind(hash).execute(db).await?;
    Ok(())
}

pub async fn admin_set_password(db: &PgPool, id: Uuid, hash: &str, must_change: bool) -> sqlx::Result<()> {
    sqlx::query("UPDATE users SET password_hash = $2, must_change_password = $3 WHERE id = $1")
        .bind(id)
        .bind(hash)
        .bind(must_change)
        .execute(db)
        .await?;
    revoke_all_sessions(db, id).await
}

pub async fn active_admin_count(tx: &mut crate::db::Tx) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT count(*) FROM users WHERE role = 'admin' AND NOT disabled").fetch_one(&mut **tx).await
}

pub async fn audit<'e, E>(
    db: E,
    actor: Uuid,
    action: &str,
    target_id: Option<Uuid>,
    target_email: Option<&str>,
    detail: serde_json::Value,
) -> sqlx::Result<()>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    sqlx::query("INSERT INTO admin_audit (id, actor_id, action, target_user_id, target_email, detail) VALUES ($1, $2, $3, $4, $5, $6)")
        .bind(new_id())
        .bind(actor)
        .bind(action)
        .bind(target_id)
        .bind(target_email)
        .bind(detail)
        .execute(db)
        .await?;
    Ok(())
}

#[derive(Debug, Serialize, FromRow)]
pub struct AuditEntry {
    pub id: Uuid,
    pub actor_id: Option<Uuid>,
    pub actor_email: Option<String>,
    pub action: String,
    pub target_user_id: Option<Uuid>,
    pub target_email: Option<String>,
    pub detail: serde_json::Value,
    pub created_at: DateTime<Utc>,
}

pub async fn list_audit(db: &PgPool, limit: i64) -> sqlx::Result<Vec<AuditEntry>> {
    sqlx::query_as(
        "SELECT a.id, a.actor_id, u.email AS actor_email, a.action, a.target_user_id, a.target_email, a.detail, a.created_at
         FROM admin_audit a LEFT JOIN users u ON u.id = a.actor_id ORDER BY a.created_at DESC LIMIT $1",
    )
    .bind(limit)
    .fetch_all(db)
    .await
}

// ---------- sessions ----------

#[derive(Debug, Serialize, FromRow)]
pub struct SessionInfo {
    pub id: Uuid,
    pub label: String,
    pub created_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

/// Create a device session; returns the bearer token (shown once) and its id.
pub async fn create_session(db: &PgPool, user_id: Uuid, label: &str, days: i64) -> sqlx::Result<(String, Uuid)> {
    let token = random_token("hs_");
    let id = new_id();
    sqlx::query("INSERT INTO sessions (id, user_id, token_hash, label, expires_at) VALUES ($1, $2, $3, $4, $5)")
        .bind(id)
        .bind(user_id)
        .bind(hash_token(&token))
        .bind(label.chars().take(80).collect::<String>())
        .bind(Utc::now() + Duration::days(days))
        .execute(db)
        .await?;
    Ok((token, id))
}

/// Resolve a bearer token to (user, session id). Slides expiry and last_seen at most every 5 minutes.
pub async fn resolve_session(db: &PgPool, token: &str, days: i64) -> sqlx::Result<Option<(User, Uuid)>> {
    let row: Option<(Uuid, Uuid, DateTime<Utc>)> = sqlx::query_as(
        "SELECT s.id, s.user_id, s.last_seen_at FROM sessions s JOIN users u ON u.id = s.user_id
         WHERE s.token_hash = $1 AND s.revoked_at IS NULL AND s.expires_at > now() AND NOT u.disabled",
    )
    .bind(hash_token(token))
    .fetch_optional(db)
    .await?;
    let Some((sid, uid, seen)) = row else { return Ok(None) };
    if Utc::now() - seen > Duration::minutes(5) {
        sqlx::query("UPDATE sessions SET last_seen_at = now(), expires_at = $2 WHERE id = $1")
            .bind(sid)
            .bind(Utc::now() + Duration::days(days))
            .execute(db)
            .await?;
    }
    Ok(Some((get_user(db, uid).await?, sid)))
}

pub async fn list_sessions(db: &PgPool, user_id: Uuid) -> sqlx::Result<Vec<SessionInfo>> {
    sqlx::query_as(
        "SELECT id, label, created_at, last_seen_at, expires_at FROM sessions
         WHERE user_id = $1 AND revoked_at IS NULL AND expires_at > now() ORDER BY last_seen_at DESC",
    )
    .bind(user_id)
    .fetch_all(db)
    .await
}

pub async fn revoke_session(db: &PgPool, user_id: Uuid, session_id: Uuid) -> sqlx::Result<bool> {
    let r = sqlx::query("UPDATE sessions SET revoked_at = now() WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL")
        .bind(session_id)
        .bind(user_id)
        .execute(db)
        .await?;
    Ok(r.rows_affected() > 0)
}

pub async fn revoke_all_sessions(db: &PgPool, user_id: Uuid) -> sqlx::Result<()> {
    sqlx::query("UPDATE sessions SET revoked_at = now() WHERE user_id = $1 AND revoked_at IS NULL")
        .bind(user_id)
        .execute(db)
        .await?;
    Ok(())
}

// ---------- invites ----------

#[derive(Debug, Serialize, FromRow)]
pub struct Invite {
    pub id: Uuid,
    pub role: String,
    pub email: Option<String>,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub used_at: Option<DateTime<Utc>>,
}

pub async fn create_invite(db: &PgPool, by: Option<Uuid>, role: &str, email: Option<&str>, days: i64) -> sqlx::Result<(String, Invite)> {
    let code = random_token("hi_");
    let inv = sqlx::query_as(
        "INSERT INTO invites (id, code_hash, role, email, created_by, expires_at) VALUES ($1, $2, $3, $4, $5, $6)
         RETURNING id, role, email, created_at, expires_at, used_at",
    )
    .bind(new_id())
    .bind(hash_token(&code))
    .bind(role)
    .bind(email)
    .bind(by)
    .bind(Utc::now() + Duration::days(days))
    .fetch_one(db)
    .await?;
    Ok((code, inv))
}

pub async fn list_invites(db: &PgPool) -> sqlx::Result<Vec<Invite>> {
    sqlx::query_as("SELECT id, role, email, created_at, expires_at, used_at FROM invites ORDER BY created_at DESC")
        .fetch_all(db)
        .await
}

pub enum RedeemError {
    Invalid,
    EmailMismatch,
    EmailTaken,
    Db(sqlx::Error),
}

/// Consume an invite and create the account atomically.
pub async fn redeem_invite(db: &PgPool, code: &str, email: &str, name: &str, password_hash: &str) -> Result<User, RedeemError> {
    let mut tx = db.begin().await.map_err(RedeemError::Db)?;
    let inv: Option<(Uuid, String, Option<String>)> = sqlx::query_as(
        "SELECT id, role, email FROM invites WHERE code_hash = $1 AND used_at IS NULL AND expires_at > now() FOR UPDATE",
    )
    .bind(hash_token(code))
    .fetch_optional(&mut *tx)
    .await
    .map_err(RedeemError::Db)?;
    let Some((inv_id, role, inv_email)) = inv else { return Err(RedeemError::Invalid) };
    if inv_email.as_deref().is_some_and(|e| e != email) {
        return Err(RedeemError::EmailMismatch);
    }
    // An importer placeholder with this email is claimed (its chats are kept)
    // instead of creating a second account.
    let claimed: Option<User> = sqlx::query_as(&format!(
        "UPDATE users SET placeholder = FALSE, password_hash = $2, name = $3, role = $4
         WHERE email = $1 AND placeholder RETURNING {USER_COLS}"
    ))
    .bind(email)
    .bind(password_hash)
    .bind(name)
    .bind(&role)
    .fetch_optional(&mut *tx)
    .await
    .map_err(RedeemError::Db)?;
    let user: User = match claimed {
        Some(u) => u,
        None => sqlx::query_as(&format!(
            "INSERT INTO users (id, email, name, role, password_hash) VALUES ($1, $2, $3, $4, $5) RETURNING {USER_COLS}"
        ))
        .bind(new_id())
        .bind(email)
        .bind(name)
        .bind(&role)
        .bind(password_hash)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| match &e {
            sqlx::Error::Database(d) if d.is_unique_violation() => RedeemError::EmailTaken,
            _ => RedeemError::Db(e),
        })?,
    };
    sqlx::query("UPDATE invites SET used_at = now(), used_by = $2 WHERE id = $1")
        .bind(inv_id)
        .bind(user.id)
        .execute(&mut *tx)
        .await
        .map_err(RedeemError::Db)?;
    tx.commit().await.map_err(RedeemError::Db)?;
    Ok(user)
}
