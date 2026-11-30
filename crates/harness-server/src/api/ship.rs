//! /ship API: prepare a PR from a connected workspace, publish it explicitly,
//! and monitor the published PR for at most seven days.

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    AppState, agent,
    auth::AuthUser,
    db,
    error::{ApiError, ApiResult},
    ship,
};

fn with_session(row: &ship::ShipRequest, s: Option<&agent::AgentSession>, online: bool) -> Value {
    let mut v = json!(row);
    v["session"] = match s {
        Some(s) => json!({ "host": s.host, "cwd": s.cwd, "online": online }),
        None => Value::Null,
    };
    v
}

pub async fn list(State(st): State<AppState>, u: AuthUser) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let rows = ship::list(&mut tx, 100).await?;
    let sessions = agent::list(&mut tx).await?;
    tx.commit().await?;
    let data: Vec<Value> = rows
        .iter()
        .map(|r| with_session(r, sessions.iter().find(|s| s.id == r.session_id), st.agents.online(r.session_id)))
        .collect();
    Ok(Json(json!({ "data": data })))
}

#[derive(Deserialize)]
pub struct Create {
    session_id: Uuid,
    base_branch: Option<String>,
    checks: Option<String>,
}

pub async fn create(State(st): State<AppState>, u: AuthUser, Json(b): Json<Create>) -> ApiResult<(StatusCode, Json<Value>)> {
    let base = b.base_branch.as_deref().unwrap_or("").trim();
    if !base.is_empty() && !ship::valid_branch(base) {
        return Err(ApiError::BadRequest("the base branch name is not valid (letters, digits, . _ / -)".into()));
    }
    let checks = b.checks.as_deref().unwrap_or("").trim();
    if checks.chars().count() > 2000 {
        return Err(ApiError::BadRequest("the checks command is too long (max 2000 characters)".into()));
    }
    let row = {
        let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
        agent::get(&mut tx, b.session_id).await?; // 404 when the session is not theirs
        if ship::session_busy(&mut tx, b.session_id).await? {
            return Err(ApiError::Conflict("this workspace already has a ship request in flight".into()));
        }
        let row = ship::create(&mut tx, u.user.id, b.session_id, base, checks).await?;
        tx.commit().await?;
        row
    };
    st.events.publish(u.user.id, "ship.updated", json!({ "id": row.id, "status": row.status }));
    tokio::spawn(ship::prepare(st, u.user.id, row.id));
    Ok((StatusCode::ACCEPTED, Json(json!(row))))
}

pub async fn get(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let row = ship::get(&mut tx, id).await?;
    let session = agent::get(&mut tx, row.session_id).await.ok();
    tx.commit().await?;
    let v = with_session(&row, session.as_ref(), st.agents.online(row.session_id));
    Ok(Json(v))
}

#[derive(Deserialize)]
pub struct Patch {
    title: Option<String>,
    body: Option<String>,
    base_branch: Option<String>,
}

pub async fn patch(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>, Json(b): Json<Patch>) -> ApiResult<Json<Value>> {
    if let Some(t) = &b.title {
        ship::shell_safe_title(t).map_err(ApiError::BadRequest)?;
        if t.contains('\n') || t.contains('\r') {
            return Err(ApiError::BadRequest("the title must be a single line".into()));
        }
    }
    if let Some(body) = &b.body {
        if body.chars().count() > ship::MAX_BODY_CHARS {
            return Err(ApiError::BadRequest(format!("the body is too long (max {} characters)", ship::MAX_BODY_CHARS)));
        }
    }
    if let Some(base) = &b.base_branch {
        if !ship::valid_branch(base.trim()) {
            return Err(ApiError::BadRequest("the base branch name is not valid (letters, digits, . _ / -)".into()));
        }
    }
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let row = ship::get_for_update(&mut tx, id).await?;
    if !matches!(row.status.as_str(), "ready" | "failed" | "uncertain") {
        return Err(ApiError::Conflict(format!("a {} request cannot be edited", row.status)));
    }
    sqlx::query(
        "UPDATE ship_requests SET
           title = COALESCE($2, title),
           body = COALESCE($3, body),
           base_branch = COALESCE($4, base_branch),
           updated_at = now()
         WHERE id = $1",
    )
    .bind(id)
    .bind(b.title.as_deref().map(str::trim))
    .bind(b.body.as_deref())
    .bind(b.base_branch.as_deref().map(str::trim))
    .execute(&mut *tx)
    .await?;
    let row = ship::get(&mut tx, id).await?;
    tx.commit().await?;
    st.events.publish(u.user.id, "ship.updated", json!({ "id": id, "status": row.status }));
    Ok(Json(json!(row)))
}

pub async fn delete(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let row = ship::get(&mut tx, id).await?;
    let run_id = row.run_id;
    if !ship::delete(&mut tx, id).await? {
        return Err(ApiError::NotFound);
    }
    tx.commit().await?;
    if let Some(run_id) = run_id {
        st.runs.cancel(run_id, u.user.id);
    }
    st.events.publish(u.user.id, "ship.updated", json!({ "id": id, "status": "deleted" }));
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct Publish {
    expected_head: String,
    expected_title: Option<String>,
    expected_body: Option<String>,
    expected_base_branch: Option<String>,
}

/// The explicit publish action: bound to the reviewed revision and text, atomic claim,
/// never replayed automatically. Idempotent: an already-published request
/// returns its stored PR instead of creating anything.
pub async fn publish(
    State(st): State<AppState>,
    u: AuthUser,
    Path(id): Path<Uuid>,
    Json(b): Json<Publish>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let row = ship::get_for_update(&mut tx, id).await?;
    if row.status == "published" {
        // Idempotent: return the stored PR, create nothing.
        tx.commit().await?;
        return Ok((StatusCode::OK, Json(json!(row))));
    }
    let (Some(title), Some(body), Some(base)) = (&b.expected_title, &b.expected_body, &b.expected_base_branch) else {
        return Err(ApiError::BadRequest(
            "expected_title, expected_body and expected_base_branch are required; refresh and review the saved PR text before publishing".into(),
        ));
    };
    if title != &row.title || body != &row.body || base != &row.base_branch {
        return Err(ApiError::Conflict(
            "the PR title, body or base branch changed; refresh and review the current saved text before publishing".into(),
        ));
    }
    if row.head_revision.is_empty() || b.expected_head.trim() != row.head_revision {
        return Err(ApiError::Conflict(
            "the reviewed revision does not match; prepare again and review the current state first".into(),
        ));
    }
    let was_uncertain = row.status == "uncertain";
    if !ship::claim_for_publish(&mut tx, id).await? {
        let again = ship::get(&mut tx, id).await?;
        return Err(ApiError::Conflict(match again.status.as_str() {
            "publishing" => "a publish is already in flight".into(),
            "preparing" => "the request is still being prepared".into(),
            s => format!("a {s} request cannot be published; prepare again first"),
        }));
    }
    let row = ship::get(&mut tx, id).await?;
    tx.commit().await?;
    st.events.publish(u.user.id, "ship.updated", json!({ "id": id, "status": "publishing" }));
    tokio::spawn(ship::publish(st.clone(), u.user.id, id, b.expected_head.trim().to_string(), was_uncertain));
    Ok((StatusCode::ACCEPTED, Json(json!(row))))
}

/// Re-run preparation for a request that is not mid-flight and not published.
pub async fn prepare_again(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<(StatusCode, Json<Value>)> {
    let row = {
        let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
        if !ship::reset_for_prepare(&mut tx, id).await? {
            let row = ship::get(&mut tx, id).await?;
            return Err(ApiError::Conflict(match row.status.as_str() {
                "published" => "this request is already published; create a new ship request for new work".into(),
                s => format!("a {s} request cannot be prepared again right now"),
            }));
        }
        let row = ship::get(&mut tx, id).await?;
        tx.commit().await?;
        row
    };
    st.events.publish(u.user.id, "ship.updated", json!({ "id": id, "status": "preparing" }));
    tokio::spawn(ship::prepare(st, u.user.id, id));
    Ok((StatusCode::ACCEPTED, Json(json!(row))))
}

#[derive(Deserialize)]
pub struct MonitorAction {
    action: String,
}

/// Start or stop the bounded PR monitor. Start requires a published request
/// whose seven-day window has not ended.
pub async fn monitor(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>, Json(b): Json<MonitorAction>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let row = ship::get(&mut tx, id).await?;
    match b.action.as_str() {
        "start" => {
            if row.status != "published" {
                return Err(ApiError::Conflict("only a published request can be monitored".into()));
            }
            let Some(published_at) = row.published_at else {
                return Err(ApiError::Conflict("this request has no publish timestamp".into()));
            };
            let expires = published_at + ship::MONITOR_MAX_AGE;
            let now = chrono::Utc::now();
            if now >= expires {
                return Err(ApiError::Conflict("the seven-day monitoring window has ended".into()));
            }
            let m = ship::monitor_json(true, expires, now, row.monitor.as_ref().map(|m| m["last_seen"].clone()), None);
            ship::set_monitor(&mut tx, id, Some(&m)).await?;
        }
        "stop" => {
            let mut m = row.monitor.clone().unwrap_or_else(|| json!({}));
            m["enabled"] = json!(false);
            ship::set_monitor(&mut tx, id, Some(&m)).await?;
        }
        other => return Err(ApiError::BadRequest(format!("unknown monitor action {other:?}; use start or stop"))),
    }
    let row = ship::get(&mut tx, id).await?;
    tx.commit().await?;
    st.events.publish(u.user.id, "ship.updated", json!({ "id": id, "status": row.status }));
    Ok(Json(json!(row)))
}
