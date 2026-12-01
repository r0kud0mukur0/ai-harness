//! Share links, groups and grants.

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    AppState,
    auth::{AdminUser, AuthUser},
    db,
    error::{ApiError, ApiResult},
    sharing::{self, Share},
    workspace,
};

/// Absolute link when the request says which host it came in on.
fn share_json(s: &Share, headers: &HeaderMap) -> Value {
    let path = format!("/s/{}", s.token);
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|h| h.to_str().ok())
        .unwrap_or(if host.is_some_and(|h| h.starts_with("localhost") || h.starts_with("127.")) { "http" } else { "https" });
    let url = host.map(|h| format!("{proto}://{h}{path}")).unwrap_or(path);
    let mut v = json!(s);
    v["url"] = json!(url);
    v
}

pub async fn get_share(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let s = sharing::get_share(&st.db, u.user.id, id).await?.ok_or(ApiError::NotFound)?;
    Ok(Json(json!({ "share": share_json(&s, &headers) })))
}

pub async fn create_share(
    State(st): State<AppState>,
    u: AuthUser,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    crate::project_sharing::conversation_owner(&mut tx,id,u.user.id).await?;
    let (s, created) = sharing::upsert_share(&mut tx, u.user.id, id).await?;
    tx.commit().await?;
    let code = if created { StatusCode::CREATED } else { StatusCode::OK };
    Ok((code, Json(json!({ "share": share_json(&s, &headers) }))))
}

pub async fn delete_share(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    if sharing::revoke_share(&st.db, u.user.id, id).await? { Ok(StatusCode::NO_CONTENT) } else { Err(ApiError::NotFound) }
}

pub async fn list_shares(State(st): State<AppState>, u: AuthUser, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let data: Vec<Value> = sharing::list_shares(&st.db, u.user.id).await?.iter().map(|s| share_json(s, &headers)).collect();
    Ok(Json(json!({ "data": data })))
}

/// No Harness sign-in: the link is the credential (Cloudflare Access still gates the site).
pub async fn read_shared(State(st): State<AppState>, Path(token): Path<String>) -> ApiResult<Response> {
    if !token.starts_with("hsh_") || token.len() > 100 {
        return Err(ApiError::NotFound);
    }
    let v = sharing::read_shared(&st.db, &token).await?.ok_or(ApiError::NotFound)?;
    Ok(([(header::CACHE_CONTROL, "no-store"), (header::REFERRER_POLICY, "no-referrer")], Json(v)).into_response())
}

/// The read-only page; `share.js` reads the token from the path.
pub async fn share_page(State(st): State<AppState>, Path(_token): Path<String>) -> ApiResult<Response> {
    let dir = st.cfg.web_dir.clone().ok_or(ApiError::NotFound)?;
    let html = tokio::fs::read_to_string(dir.join("share.html")).await.map_err(|_| ApiError::NotFound)?;
    Ok((
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CONTENT_SECURITY_POLICY, super::WEB_CSP),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        html,
    )
        .into_response())
}

// ---------- groups ----------

pub async fn list_groups(State(st): State<AppState>, u: AuthUser) -> ApiResult<Json<Value>> {
    Ok(Json(json!({ "data": sharing::groups_for(&st.db, u.user.id).await? })))
}

pub async fn admin_list_groups(State(st): State<AppState>, _a: AdminUser) -> ApiResult<Json<Value>> {
    Ok(Json(json!({ "data": sharing::list_groups(&st.db).await? })))
}

#[derive(Deserialize)]
pub struct GroupBody {
    name: Option<String>,
    description: Option<String>,
}

fn group_conflict(e: sqlx::Error) -> ApiError {
    match &e {
        sqlx::Error::Database(d) if d.is_unique_violation() => ApiError::Conflict("a group with this name exists".into()),
        _ => e.into(),
    }
}

pub async fn admin_create_group(
    State(st): State<AppState>,
    AdminUser(a): AdminUser,
    Json(b): Json<GroupBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let name = workspace::clean_name(b.name.as_deref().unwrap_or_default()).map_err(ApiError::BadRequest)?;
    let g = sharing::create_group(&st.db, a.user.id, &name, b.description.as_deref().unwrap_or_default().trim())
        .await
        .map_err(group_conflict)?;
    Ok((StatusCode::CREATED, Json(json!(g))))
}

pub async fn admin_patch_group(
    State(st): State<AppState>,
    _a: AdminUser,
    Path(id): Path<Uuid>,
    Json(b): Json<GroupBody>,
) -> ApiResult<Json<Value>> {
    let name = b.name.as_deref().map(workspace::clean_name).transpose().map_err(ApiError::BadRequest)?;
    let g = sharing::update_group(&st.db, id, name.as_deref(), b.description.as_deref().map(str::trim))
        .await
        .map_err(group_conflict)?;
    Ok(Json(json!(g)))
}

pub async fn admin_delete_group(State(st): State<AppState>, _a: AdminUser, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    if sharing::delete_group(&st.db, id).await? { Ok(StatusCode::NO_CONTENT) } else { Err(ApiError::NotFound) }
}

#[derive(Deserialize)]
pub struct Members {
    user_ids: Vec<Uuid>,
}

pub async fn admin_set_members(
    State(st): State<AppState>,
    _a: AdminUser,
    Path(id): Path<Uuid>,
    Json(b): Json<Members>,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!(sharing::set_members(&st.db, id, &b.user_ids).await?)))
}

// ---------- grants ----------

const RESOURCE_TYPES: &[&str] = &["preset", "prompt", "kb"];

/// Owners manage their resources; admins may manage any existing resource.
async fn may_manage(st: &AppState, u: &AuthUser, rtype: &str, rid: Uuid) -> ApiResult<()> {
    if !RESOURCE_TYPES.contains(&rtype) {
        return Err(ApiError::BadRequest("resource_type must be preset, prompt or kb".into()));
    }
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    if u.user.is_admin() {
        sqlx::query("SELECT set_config('harness.grants_admin', 'on', true)").execute(&mut *tx).await?;
    }
    let owner = sharing::resource_owner(&mut tx, rtype, rid).await?;
    tx.commit().await?;
    match owner {
        Some(o) if o == u.user.id || u.user.is_admin() => Ok(()),
        Some(_) => Err(ApiError::Forbidden("only the owner can share this".into())),
        None => Err(ApiError::NotFound),
    }
}

#[derive(Deserialize)]
pub struct GrantQuery {
    resource_type: String,
    resource_id: Uuid,
}

pub async fn list_grants(State(st): State<AppState>, u: AuthUser, Query(q): Query<GrantQuery>) -> ApiResult<Json<Value>> {
    may_manage(&st, &u, &q.resource_type, q.resource_id).await?;
    Ok(Json(json!({ "data": sharing::list_grants(&st.db, &q.resource_type, q.resource_id).await? })))
}

#[derive(Deserialize)]
pub struct CreateGrant {
    resource_type: String,
    resource_id: Uuid,
    principal_type: String,
    principal_id: Uuid,
    #[serde(default = "read")]
    permission: String,
}
fn read() -> String {
    "read".into()
}

pub async fn create_grant(State(st): State<AppState>, u: AuthUser, Json(b): Json<CreateGrant>) -> ApiResult<(StatusCode, Json<Value>)> {
    may_manage(&st, &u, &b.resource_type, b.resource_id).await?;
    if !["group", "user"].contains(&b.principal_type.as_str()) {
        return Err(ApiError::BadRequest("principal_type must be group or user".into()));
    }
    if !["read", "write"].contains(&b.permission.as_str()) {
        return Err(ApiError::BadRequest("permission must be read or write".into()));
    }
    if b.resource_type == "kb" && b.permission != "read" {
        return Err(ApiError::BadRequest("knowledge base grants are read-only".into()));
    }
    let table = if b.principal_type == "group" { "groups" } else { "users" };
    let exists: bool = sqlx::query_scalar(&format!("SELECT EXISTS (SELECT 1 FROM {table} WHERE id = $1)"))
        .bind(b.principal_id)
        .fetch_one(&st.db)
        .await?;
    if !exists {
        return Err(ApiError::BadRequest(format!("no such {}", b.principal_type)));
    }
    let g = sharing::create_grant(&st.db, u.user.id, &b.resource_type, b.resource_id, &b.principal_type, b.principal_id, &b.permission)
        .await?;
    Ok((StatusCode::CREATED, Json(json!(g))))
}

pub async fn delete_grant(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    let g = sharing::get_grant(&st.db, id).await?;
    if g.principal_type != "user" || g.principal_id != u.user.id {
        may_manage(&st, &u, &g.resource_type, g.resource_id).await?;
    }
    sharing::delete_grant(&st.db, id).await?;
    Ok(StatusCode::NO_CONTENT)
}
