//! Sandbox settings API: egress rules and log, secrets, MCP servers, per-user sandbox switch.

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use harness_egress::{Action, policy::normalize_pattern};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    AppState,
    auth::{AdminUser, AuthUser},
    db::{self, new_id},
    error::{ApiError, ApiResult},
    mcp::{self, SERVER_COLS, ServerRow},
    sandbox_cfg::sandbox_allowed,
    secrets,
};

// ---------- overview ----------

pub async fn overview(State(st): State<AppState>, u: AuthUser) -> ApiResult<Json<Value>> {
    let s = &st.sbx.settings;
    Ok(Json(json!({
        "available": st.sandboxes.is_some(),
        "allowed": sandbox_allowed(&st, &u.user).await,
        "egress": {
            "enabled": st.sbx.egress.is_some(),
            "mode": s.egress_mode.as_str(),
            "ports": s.egress_ports,
            "user_rules": s.egress_user_rules || u.user.is_admin(),
        },
        "secrets": st.sbx.sealer.is_some(),
        "mcp": s.mcp_enabled,
    })))
}

#[derive(Deserialize)]
pub struct SandboxSwitch {
    /// true / false, or null to fall back to HARNESS_SANDBOX_USERS.
    enabled: Option<bool>,
}

/// Admin: switch the sandbox on or off for one user.
pub async fn admin_set_user_sandbox(
    State(st): State<AppState>,
    AdminUser(_a): AdminUser,
    Path(id): Path<Uuid>,
    Json(b): Json<SandboxSwitch>,
) -> ApiResult<Json<Value>> {
    let q = match b.enabled {
        Some(v) => sqlx::query("UPDATE users SET settings = jsonb_set(settings, '{sandbox}', to_jsonb($2::boolean)) WHERE id = $1").bind(id).bind(v),
        None => sqlx::query("UPDATE users SET settings = settings - 'sandbox' WHERE id = $1").bind(id),
    };
    if q.execute(&st.db).await?.rows_affected() == 0 {
        return Err(ApiError::NotFound);
    }
    let user = crate::accounts::get_user(&st.db, id).await?;
    if !sandbox_allowed(&st, &user).await {
        let mut tx = db::tenant_tx(&st.db, id).await?;
        let servers: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM mcp_servers WHERE transport = 'stdio'")
            .fetch_all(&mut *tx).await?;
        tx.commit().await?;
        st.sbx.mcp.stop_calls_sandbox(id, &servers);
        crate::mcp::tasks::stop_sandbox(&st, id).await;
    }
    Ok(Json(json!({ "id": id, "sandbox": b.enabled, "allowed": sandbox_allowed(&st, &user).await })))
}

// ---------- egress rules ----------

#[derive(sqlx::FromRow)]
struct RuleRow {
    id: Uuid,
    owner_id: Option<Uuid>,
    pattern: String,
    action: String,
    created_at: chrono::DateTime<chrono::Utc>,
}

fn rule_json(r: &RuleRow) -> Value {
    json!({ "id": r.id, "pattern": r.pattern, "action": r.action, "scope": if r.owner_id.is_none() { "global" } else { "mine" }, "created_at": r.created_at })
}

pub async fn list_rules(State(st): State<AppState>, u: AuthUser) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let rows: Vec<RuleRow> =
        sqlx::query_as("SELECT id, owner_id, pattern, action, created_at FROM egress_rules ORDER BY pattern").fetch_all(&mut *tx).await?;
    tx.commit().await?;
    let (global, mine): (Vec<&RuleRow>, Vec<&RuleRow>) = rows.iter().partition(|r| r.owner_id.is_none());
    Ok(Json(json!({
        "mode": st.sbx.settings.egress_mode.as_str(),
        "global": global.into_iter().map(rule_json).collect::<Vec<_>>(),
        "mine": mine.into_iter().map(rule_json).collect::<Vec<_>>(),
    })))
}

#[derive(Deserialize)]
pub struct NewRule {
    pattern: String,
    action: String,
    #[serde(default)]
    scope: Option<String>,
}

pub async fn create_rule(State(st): State<AppState>, u: AuthUser, Json(b): Json<NewRule>) -> ApiResult<(StatusCode, Json<Value>)> {
    let pattern = normalize_pattern(&b.pattern).map_err(ApiError::BadRequest)?;
    let action = Action::parse(&b.action).ok_or_else(|| ApiError::BadRequest("action must be allow or deny".into()))?;
    let global = match b.scope.as_deref().unwrap_or("mine") {
        "mine" => false,
        "global" if u.user.is_admin() => true,
        "global" => return Err(ApiError::Forbidden("only admins set rules for everyone".into())),
        _ => return Err(ApiError::BadRequest("scope must be mine or global".into())),
    };
    if !global && action == Action::Allow && !st.sbx.settings.egress_user_rules && !u.user.is_admin() {
        return Err(ApiError::Forbidden("an administrator manages the allow list on this server".into()));
    }
    let mut tx = if global { db::system_tx(&st.db).await? } else { db::tenant_tx(&st.db, u.user.id).await? };
    let row: Option<RuleRow> = sqlx::query_as(
        "INSERT INTO egress_rules (id, owner_id, pattern, action, created_by) VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT DO NOTHING RETURNING id, owner_id, pattern, action, created_at",
    )
    .bind(new_id())
    .bind((!global).then_some(u.user.id))
    .bind(&pattern)
    .bind(action.as_str())
    .bind(u.user.id)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    let row = row.ok_or_else(|| ApiError::Conflict("that rule already exists".into()))?;
    st.sbx.invalidate_egress();
    Ok((StatusCode::CREATED, Json(rule_json(&row))))
}

pub async fn delete_rule(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    // Own rules under RLS; admins may also delete global ones.
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let mut n = sqlx::query("DELETE FROM egress_rules WHERE id = $1").bind(id).execute(&mut *tx).await?.rows_affected();
    tx.commit().await?;
    if n == 0 && u.user.is_admin() {
        let mut tx = db::system_tx(&st.db).await?;
        n = sqlx::query("DELETE FROM egress_rules WHERE id = $1 AND owner_id IS NULL").bind(id).execute(&mut *tx).await?.rows_affected();
        tx.commit().await?;
    }
    if n == 0 {
        return Err(ApiError::NotFound);
    }
    st.sbx.invalidate_egress();
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct LogQuery {
    limit: Option<i64>,
}

pub async fn egress_log(State(st): State<AppState>, u: AuthUser, Query(q): Query<LogQuery>) -> ApiResult<Json<Value>> {
    let limit = q.limit.unwrap_or(100).clamp(1, 1000);
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    #[allow(clippy::type_complexity)]
    let rows: Vec<(chrono::DateTime<chrono::Utc>, String, String, i32, String, String, i64, i64, i64, Vec<String>)> = sqlx::query_as(
        "SELECT at, method, host, port, decision, reason, bytes_up, bytes_down, duration_ms, secrets FROM egress_log ORDER BY at DESC LIMIT $1",
    )
    .bind(limit)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let entries: Vec<Value> = rows
        .into_iter()
        .map(|(at, method, host, port, decision, reason, up, down, ms, secrets)| {
            json!({ "at": at, "method": method, "host": host, "port": port, "decision": decision, "reason": reason,
                    "bytes_up": up, "bytes_down": down, "ms": ms, "secrets": secrets })
        })
        .collect();
    Ok(Json(json!({ "entries": entries })))
}

// ---------- secrets ----------

fn sealer(st: &AppState) -> ApiResult<&secrets::Sealer> {
    st.sbx.sealer.as_deref().ok_or_else(|| ApiError::BadRequest("secrets are not enabled on this server (HARNESS_SECRETS_KEY_FILE)".into()))
}

pub async fn list_secrets(State(st): State<AppState>, u: AuthUser) -> ApiResult<Json<Value>> {
    sealer(&st)?;
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let list = secrets::list(&mut tx).await?;
    tx.commit().await?;
    Ok(Json(json!({ "secrets": list })))
}

#[derive(Deserialize)]
pub struct PutSecret {
    value: String,
    hosts: Vec<String>,
}

pub async fn put_secret(State(st): State<AppState>, u: AuthUser, Path(name): Path<String>, Json(b): Json<PutSecret>) -> ApiResult<Json<Value>> {
    let s = sealer(&st)?;
    if !secrets::valid_name(&name) {
        return Err(ApiError::BadRequest("names use letters, digits and _ (at most 64)".into()));
    }
    if b.value.is_empty() || b.value.len() > 16 * 1024 || b.value.contains(['\r', '\n']) {
        return Err(ApiError::BadRequest("the value must be 1 to 16384 characters on one line".into()));
    }
    let hosts = b
        .hosts
        .iter()
        .map(|h| normalize_pattern(h))
        .collect::<Result<Vec<_>, _>>()
        .map_err(ApiError::BadRequest)?;
    if hosts.is_empty() || hosts.len() > 32 {
        return Err(ApiError::BadRequest("list 1 to 32 hosts the secret may be sent to".into()));
    }
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let info = secrets::put(&mut tx, s, u.user.id, &name, &b.value, &hosts).await?;
    tx.commit().await?;
    st.sbx.invalidate_egress();
    Ok(Json(json!(info)))
}

pub async fn delete_secret(State(st): State<AppState>, u: AuthUser, Path(name): Path<String>) -> ApiResult<StatusCode> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let gone = secrets::delete(&mut tx, &name).await?;
    tx.commit().await?;
    if !gone {
        return Err(ApiError::NotFound);
    }
    st.sbx.invalidate_egress();
    Ok(StatusCode::NO_CONTENT)
}

// ---------- MCP servers ----------

pub async fn list_mcp(State(st): State<AppState>, u: AuthUser) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let rows: Vec<ServerRow> =
        sqlx::query_as(&format!("SELECT {SERVER_COLS} FROM mcp_servers ORDER BY owner_id NULLS FIRST, name")).fetch_all(&mut *tx).await?;
    tx.commit().await?;
    let accounts = crate::mcp_oauth::status(&st, u.user.id).await?;
    let servers: Vec<Value> = rows
        .iter()
        .map(|row| {
            let mut v = row.view(u.user.id, u.user.is_admin());
            v["account"] = accounts.get(&row.id).cloned().unwrap_or(Value::Null);
            v
        })
        .collect();
    Ok(Json(json!({ "servers": servers, "signin_available": crate::mcp_oauth::redirect_uri().is_some() && st.sbx.sealer.is_some() })))
}

/// Connectors people commonly add, with how each one signs in.
pub async fn mcp_catalog(_u: AuthUser) -> Json<Value> {
    Json(json!({ "data": crate::mcp_oauth::catalog() }))
}

/// Start account sign-in for one of your connectors. Returns the page to open.
#[derive(Deserialize)]
pub struct SigninQuery {
    #[serde(default)]
    client: Option<String>,
}

pub async fn start_mcp_signin(
    State(st): State<AppState>,
    u: AuthUser,
    Path(id): Path<Uuid>,
    axum::extract::Query(q): axum::extract::Query<SigninQuery>,
) -> ApiResult<Json<Value>> {
    let s = load_server(&st, &u, id, true).await?;
    if s.owner_id != Some(u.user.id) {
        return Err(ApiError::BadRequest("only your own connectors can be signed in to; add your own copy".into()));
    }
    let url = crate::mcp_oauth::start(&st, &u.user, &s, q.client.as_deref() == Some("app")).await.map_err(|e| ApiError::BadRequest(format!("{e:#}")))?;
    Ok(Json(json!({ "url": url })))
}

pub async fn delete_mcp_signin(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    let s = load_server(&st, &u, id, true).await?;
    if s.owner_id != Some(u.user.id) || !crate::mcp_oauth::sign_out(&st, u.user.id, &s).await.map_err(ApiError::Internal)? {
        return Err(ApiError::NotFound);
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct OauthCallback {
    state: Option<String>,
    code: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

/// The provider sends the browser here. No Harness session is needed: the
/// single-use state value identifies the sign-in.
pub async fn mcp_oauth_callback(State(st): State<AppState>, axum::extract::Query(q): axum::extract::Query<OauthCallback>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let mut connected = None;
    let (title, body) = match (q.state.as_deref(), q.code.as_deref(), q.error.as_deref()) {
        (_, _, Some(e)) => ("Sign-in cancelled".to_string(), q.error_description.clone().unwrap_or_else(|| e.to_string())),
        (Some(state), Some(code), None) => match crate::mcp_oauth::finish(&st, state, code).await {
            Ok(name) => {
                connected = Some(name.clone());
                (format!("Connected {name}"), "You can close this page and go back to Harness.".to_string())
            }
            Err(e) => ("Sign-in failed".to_string(), format!("{e:#}")),
        },
        _ => ("Sign-in failed".to_string(), "The link is missing its sign-in code.".to_string()),
    };
    if q.state.as_deref().is_some_and(|s| s.ends_with(crate::mcp_oauth::APP_SUFFIX)) {
        // Hand back to the app's sign-in sheet, which closes on this address.
        let mut back = url::Url::parse("harness://connector").expect("static URL");
        match &connected {
            Some(name) => back.query_pairs_mut().append_pair("connected", name),
            None => back.query_pairs_mut().append_pair("error", &body),
        };
        return axum::response::Redirect::to(back.as_str()).into_response();
    }
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
    axum::response::Html(format!(
        "<!doctype html><meta charset=utf-8><meta name=viewport content=\"width=device-width,initial-scale=1\"><title>{t}</title>         <body style=\"font:17px -apple-system,system-ui,sans-serif;background:#013e37;color:#ffefb3;display:grid;place-items:center;min-height:90vh;margin:0;text-align:center;padding:24px\">         <div><h1 style=\"font-size:24px\">{t}</h1><p style=\"color:#e8dfc4\">{b}</p></div>",
        t = esc(&title),
        b = esc(&body)
    ))
    .into_response()
}

#[derive(Deserialize)]
pub struct NewServer {
    name: String,
    transport: String,
    url: Option<String>,
    command: Option<String>,
    #[serde(default)]
    headers: serde_json::Map<String, Value>,
    #[serde(default)]
    scope: Option<String>,
    /// Admins only: output of a trusted server does not taint the run.
    #[serde(default)]
    trusted: bool,
}

pub async fn create_mcp(State(st): State<AppState>, u: AuthUser, Json(b): Json<NewServer>) -> ApiResult<(StatusCode, Json<Value>)> {
    if !st.sbx.settings.mcp_enabled {
        return Err(ApiError::BadRequest("MCP servers are turned off on this server".into()));
    }
    let name = b.name.trim().to_string();
    if name.is_empty() || name.len() > 32 || !name.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_') {
        return Err(ApiError::BadRequest("names use lowercase letters, digits and _ (at most 32)".into()));
    }
    let global = match b.scope.as_deref().unwrap_or("mine") {
        "mine" => false,
        "global" if u.user.is_admin() => true,
        "global" => return Err(ApiError::Forbidden("only admins add servers for everyone".into())),
        _ => return Err(ApiError::BadRequest("scope must be mine or global".into())),
    };
    let (url, command) = match b.transport.as_str() {
        "http" => {
            let raw = b.url.as_deref().map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| ApiError::BadRequest("url is required".into()))?;
            let parsed = url::Url::parse(raw).map_err(|_| ApiError::BadRequest("not a valid URL".into()))?;
            if parsed.scheme() != "https" && !(parsed.scheme() == "http" && u.user.is_admin()) {
                return Err(ApiError::BadRequest("MCP URLs must use https".into()));
            }
            if !parsed.username().is_empty() || parsed.password().is_some() {
                return Err(ApiError::BadRequest("URL credentials are unsupported; use a host-bound {{secret:NAME}} header reference".into()));
            }
            (Some(parsed.to_string()), None)
        }
        "stdio" => {
            let c = b.command.as_deref().map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| ApiError::BadRequest("command is required".into()))?;
            if c.len() > 2000 || c.contains(['\n', '\r', '\0']) {
                return Err(ApiError::BadRequest("the command must be one line".into()));
            }
            if !global && !sandbox_allowed(&st, &u.user).await {
                return Err(ApiError::Forbidden("command servers run in your sandbox, which is not enabled for you".into()));
            }
            (None, Some(c.to_string()))
        }
        _ => return Err(ApiError::BadRequest("transport must be http or stdio".into())),
    };
    for (k, v) in &b.headers {
        let ok = axum::http::HeaderName::from_bytes(k.as_bytes()).is_ok() && v.as_str().is_some_and(|s| !s.contains(['\r', '\n']));
        if !ok {
            return Err(ApiError::BadRequest(format!("bad header {k:?}")));
        }
    }
    let mut tx = if global { db::system_tx(&st.db).await? } else { db::tenant_tx(&st.db, u.user.id).await? };
    let row: Option<ServerRow> = sqlx::query_as(&format!(
        "INSERT INTO mcp_servers (id, owner_id, name, transport, url, command, headers, trusted, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) ON CONFLICT DO NOTHING RETURNING {SERVER_COLS}"
    ))
    .bind(new_id())
    .bind((!global).then_some(u.user.id))
    .bind(&name)
    .bind(&b.transport)
    .bind(url)
    .bind(command)
    .bind(Value::Object(b.headers))
    .bind(b.trusted && u.user.is_admin())
    .bind(u.user.id)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    let row = row.ok_or_else(|| ApiError::Conflict(format!("a server named {name:?} already exists")))?;
    // Connect once now so the user sees the tools (or the error) straight away.
    let row = mcp::refresh(&st, u.user.id, &row).await.map_err(ApiError::Internal)?;
    Ok((StatusCode::CREATED, Json(row.view(u.user.id, u.user.is_admin()))))
}

async fn load_server(st: &AppState, u: &AuthUser, id: Uuid, write: bool) -> ApiResult<ServerRow> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let row: Option<ServerRow> =
        sqlx::query_as(&format!("SELECT {SERVER_COLS} FROM mcp_servers WHERE id = $1")).bind(id).fetch_optional(&mut *tx).await?;
    tx.commit().await?;
    let row = row.ok_or(ApiError::NotFound)?;
    if write && row.owner_id.is_none() && !u.user.is_admin() {
        return Err(ApiError::Forbidden("only admins change servers shared with everyone".into()));
    }
    Ok(row)
}

#[derive(Deserialize)]
pub struct PatchServer {
    enabled: Option<bool>,
}

pub async fn patch_mcp(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>, Json(b): Json<PatchServer>) -> ApiResult<Json<Value>> {
    let s = load_server(&st, &u, id, true).await?;
    let mut tx = if s.owner_id.is_none() { db::system_tx(&st.db).await? } else { db::tenant_tx(&st.db, u.user.id).await? };
    let row: ServerRow = sqlx::query_as(&format!("UPDATE mcp_servers SET enabled = COALESCE($2, enabled) WHERE id = $1 RETURNING {SERVER_COLS}"))
        .bind(id)
        .bind(b.enabled)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    st.sbx.mcp.forget_server(id);
    if !row.enabled {
        st.sbx.mcp.stop_calls_server(id);
        mcp::tasks::stop_server(&st, &s).await;
    }
    Ok(Json(row.view(u.user.id, u.user.is_admin())))
}

pub async fn refresh_mcp(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    // Refreshing only re-reads the server's tool list, so any user who can see it may do it.
    let s = load_server(&st, &u, id, false).await?;
    let row = mcp::refresh(&st, u.user.id, &s).await.map_err(ApiError::Internal)?;
    Ok(Json(row.view(u.user.id, u.user.is_admin())))
}

pub async fn delete_mcp(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    let s = load_server(&st, &u, id, true).await?;
    let mut tx = if s.owner_id.is_none() { db::system_tx(&st.db).await? } else { db::tenant_tx(&st.db, u.user.id).await? };
    sqlx::query("DELETE FROM mcp_servers WHERE id = $1").bind(id).execute(&mut *tx).await?;
    tx.commit().await?;
    st.sbx.mcp.forget_server(id);
    st.sbx.mcp.stop_calls_server(id);
    mcp::tasks::stop_server(&st, &s).await;
    Ok(StatusCode::NO_CONTENT)
}
