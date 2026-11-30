//! Activity API: the unified owner-scoped work view and the monthly recap.
//! Read-only; nothing here mutates work.

use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    AppState, activity, auth::AuthUser, db,
    error::{ApiError, ApiResult},
};

#[derive(Deserialize)]
pub struct ActivityQuery {
    before: Option<DateTime<Utc>>,
    before_id: Option<Uuid>,
    limit: Option<i64>,
    source: Option<String>,
    status: Option<String>,
}

pub async fn list(State(st): State<AppState>, u: AuthUser, Query(q): Query<ActivityQuery>) -> ApiResult<Json<Value>> {
    let before = match (q.before, q.before_id) {
        (Some(sort_at), Some(id)) => Some(activity::Cursor { sort_at, id }),
        (None, None) => None,
        _ => return Err(ApiError::BadRequest("before and before_id must be given together".into())),
    };
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let page = activity::list_activity(&mut tx, before, q.limit.unwrap_or(50), q.source.as_deref(), q.status.as_deref()).await?;
    tx.commit().await?;
    let next = page.next.map(|c| json!({ "before": c.sort_at, "before_id": c.id }));
    Ok(Json(json!({ "data": page.items, "next": next })))
}

#[derive(Deserialize)]
pub struct RecapQuery {
    month: String,
    tz: Option<String>,
}

async fn recap_json(st: &AppState, user: Uuid, q: &RecapQuery) -> ApiResult<Value> {
    let (current, previous, tz) = activity::month_bounds(&q.month, q.tz.as_deref())?;
    let mut tx = db::tenant_tx(&st.db, user).await?;
    let now = activity::recap_period(&mut tx, &current).await?;
    let prev = activity::recap_period(&mut tx, &previous).await?;
    tx.commit().await?;
    Ok(json!({
        "month": current.label(),
        "tz": tz.name(),
        "generated_at": Utc::now(),
        "period": { "start": current.start, "end": current.end },
        "previous_period": { "month": previous.label(), "start": previous.start, "end": previous.end },
        "current": now,
        "previous": prev,
        "sources": {
            "runs": now.runs,
            "chat_runs": now.runs_by_source.get("chat").copied().unwrap_or(0),
            "remote_runs": now.runs_by_source.get("remote").copied().unwrap_or(0),
            "schedule_runs": now.runs_by_source.get("schedule").copied().unwrap_or(0),
            "subagent_runs": now.runs_by_source.get("subagent").copied().unwrap_or(0),
            "mcp_tasks": now.mcp_tasks,
            "captures": now.captures,
            "meetings": now.meetings,
            "messages": now.messages_user + now.messages_assistant,
        },
        "method": activity::RECAP_METHOD_NOTES,
    }))
}

pub async fn recap(State(st): State<AppState>, u: AuthUser, Query(q): Query<RecapQuery>) -> ApiResult<Json<Value>> {
    Ok(Json(recap_json(&st, u.user.id, &q).await?))
}

/// The recap plus every activity item in the period, as a downloadable file.
pub async fn export(State(st): State<AppState>, u: AuthUser, Query(q): Query<RecapQuery>) -> ApiResult<Response> {
    let recap = recap_json(&st, u.user.id, &q).await?;
    let (current, _, _) = activity::month_bounds(&q.month, q.tz.as_deref())?;
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    // Pages strictly continue at the cursor, so the export cannot repeat items.
    let mut items = Vec::new();
    let mut cursor = None;
    loop {
        let page = activity::list_activity(&mut tx, cursor, 200, None, None).await?;
        let done = page.next.is_none();
        items.extend(page.items.into_iter().filter(|i| i.sort_at >= current.start && i.sort_at < current.end));
        cursor = page.next;
        if done || cursor.is_some_and(|c| c.sort_at < current.start) || items.len() >= 2000 {
            break;
        }
    }
    tx.commit().await?;
    let body = json!({ "recap": recap, "items": items, "truncated": items.len() >= 2000 });
    let mut resp = (StatusCode::OK, Json(body)).into_response();
    let name = format!("harness-recap-{}.json", current.label());
    resp.headers_mut().insert(header::CONTENT_DISPOSITION, HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")).unwrap());
    Ok(resp)
}
