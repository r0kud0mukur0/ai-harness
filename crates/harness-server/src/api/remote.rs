//! Remote control: the per-user event channel, approvals and CLI agent sessions.

use std::convert::Infallible;

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use futures::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    AppState, agent,
    approvals::{AnswerError, Decision},
    auth::AuthUser,
    db,
    error::{ApiError, ApiResult},
    events::UserEvent,
    store,
};

fn keep_alive() -> KeepAlive {
    KeepAlive::new().interval(std::time::Duration::from_secs(15))
}

// ---------- GET /v1/events ----------

pub async fn events(State(st): State<AppState>, u: AuthUser) -> ApiResult<Response> {
    let owner = u.user.id;
    let runs: Vec<Value> =
        st.runs.active_for(owner).into_iter().map(|(r, c)| json!({ "run_id": r, "conversation_id": c })).collect();
    let mut tx = db::tenant_tx(&st.db, owner).await?;
    let sessions = agent::list(&mut tx).await?;
    tx.commit().await?;
    let online: Vec<Uuid> = sessions.iter().filter(|s| st.agents.online(s.id)).map(|s| s.id).collect();
    let hello = UserEvent {
        kind: "hello",
        data: json!({ "active_runs": runs, "approvals": st.approvals.pending_for(owner), "agents_online": online }),
    };
    let shared_state=st.clone();
    let shared=async_stream::stream! {
        let mut timer=tokio::time::interval(std::time::Duration::from_secs(5));
        let mut had_sharing=false;
        let mut previous=std::collections::HashMap::new();
        loop {
            timer.tick().await;
            let mut tx=match db::tenant_tx(&shared_state.db,owner).await {Ok(tx)=>tx,Err(_)=>continue};
            let has_sharing=sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT 1 FROM project_members)").fetch_one(&mut *tx).await.unwrap_or(false);
            let rows=sqlx::query_as::<_,(Uuid,chrono::DateTime<chrono::Utc>,Option<Uuid>)>("SELECT c.id,c.updated_at,(SELECT r.id FROM runs r WHERE r.conversation_id=c.id AND r.status IN ('queued','running') ORDER BY r.started_at DESC LIMIT 1) FROM conversations c WHERE c.deleted_at IS NULL AND EXISTS(SELECT 1 FROM project_members m WHERE m.project_id=c.project_id) ORDER BY c.updated_at DESC LIMIT 200").fetch_all(&mut *tx).await.unwrap_or_default();
            let _=tx.commit().await;
            let mut current=std::collections::HashMap::new();
            for (conversation,updated,run) in rows {
                if previous.get(&conversation)!=Some(&(updated,run)) {
                    yield UserEvent{kind:"conversation.updated",data:json!({"conversation_id":conversation})};
                    if let Some(run)=run {yield UserEvent{kind:"run.started",data:json!({"conversation_id":conversation,"run_id":run})};}
                }
                current.insert(conversation,(updated,run));
            }
            previous=current;
            if has_sharing || had_sharing {yield UserEvent{kind:"resync",data:json!({})};}
            had_sharing=has_sharing;
        }
    };
    let s = futures::stream::select(st.events.stream(owner, hello),shared).map(|e| Ok::<_, Infallible>(Event::default().event(e.kind).data(e.data.to_string())));
    Ok(Sse::new(s).keep_alive(keep_alive()).into_response())
}

/// Active runs for the signed-in account, so any client can see and control
/// work started elsewhere. Finished runs are not listed.
pub async fn list_runs(State(st): State<AppState>, u: AuthUser) -> ApiResult<Json<Value>> {
    let owner = u.user.id;
    let mut tx = db::tenant_tx(&st.db, owner).await?;
    let rows:Vec<(Uuid,Uuid,Option<String>)>=sqlx::query_as("SELECT r.id,r.conversation_id,c.title FROM runs r JOIN conversations c ON c.id=r.conversation_id WHERE r.status IN ('queued','running') AND c.deleted_at IS NULL ORDER BY r.started_at DESC LIMIT 200").fetch_all(&mut *tx).await?;
    let data:Vec<Value>=rows.into_iter().map(|(run_id,conversation_id,title)|json!({"run_id":run_id,"conversation_id":conversation_id,"title":title})).collect();
    tx.commit().await?;
    Ok(Json(json!({ "data": data })))
}

// ---------- approvals ----------

pub async fn list_approvals(State(st): State<AppState>, u: AuthUser) -> Json<Value> {
    Json(json!({ "data": st.approvals.pending_for(u.user.id) }))
}

#[derive(Deserialize)]
pub struct Answer {
    /// "approve" or "deny"
    decision: String,
    /// One of the question's `always_options[].scope` (approve only).
    always: Option<String>,
    reason: Option<String>,
}

async fn device_label(st: &AppState, session_id: Uuid) -> Option<String> {
    sqlx::query_scalar::<_, String>("SELECT label FROM sessions WHERE id = $1")
        .bind(session_id)
        .fetch_optional(&st.db)
        .await
        .ok()
        .flatten()
        .filter(|l| !l.is_empty())
}

pub async fn answer_approval(
    State(st): State<AppState>,
    u: AuthUser,
    Path((run_id, approval_id)): Path<(Uuid, Uuid)>,
    Json(b): Json<Answer>,
) -> ApiResult<StatusCode> {
    let approved = match b.decision.as_str() {
        "approve" | "approved" | "allow" => true,
        "deny" | "denied" => false,
        _ => return Err(ApiError::BadRequest("decision must be \"approve\" or \"deny\"".into())),
    };
    let by = device_label(&st, u.session_id).await.or_else(|| Some(u.user.name.clone()));
    let d = Decision {
        approved,
        always: if approved { b.always.filter(|s| !s.is_empty() && s != "once") } else { None },
        outcome: if approved { "approved" } else { "denied" },
        by,
        reason: b.reason.map(|r| r.chars().take(500).collect()).filter(|r: &String| !r.trim().is_empty()),
    };
    match st.approvals.answer(u.user.id, run_id, approval_id, d) {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(AnswerError::NotFound) => Err(ApiError::Conflict("this approval was already answered, or it expired".into())),
        Err(AnswerError::BadScope) => Err(ApiError::BadRequest("always must be one of the offered always_options scopes".into())),
    }
}

// ---------- agent sessions ----------

#[derive(Deserialize)]
pub struct CreateSession {
    host: String,
    cwd: String,
    #[serde(default)]
    os: String,
    #[serde(default)]
    shell: String,
    mode: Option<String>,
    /// Resume this conversation (an existing agent session) instead of starting a new one.
    conversation_id: Option<Uuid>,
    title: Option<String>,
    model: Option<String>,
}

fn clean(s: &str, max: usize) -> String {
    s.trim().chars().filter(|c| !c.is_control()).take(max).collect()
}

pub async fn create_session(
    State(st): State<AppState>,
    u: AuthUser,
    Json(b): Json<CreateSession>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let (host, cwd) = (clean(&b.host, 100), clean(&b.cwd, 1000));
    if host.is_empty() || cwd.is_empty() {
        return Err(ApiError::BadRequest("host and cwd are required".into()));
    }
    if let Some(m) = &b.mode {
        if !agent::is_valid_mode(m) {
            return Err(ApiError::BadRequest("mode must be ask, edits or yolo".into()));
        }
    }
    let new_model = if b.conversation_id.is_none() {
        Some(match b.model.as_deref().filter(|m| !m.is_empty()) {
            Some(model) => model.to_string(),
            None => st.engine.default_model().await.map_err(|e| ApiError::Upstream(e.to_string()))?,
        })
    } else { None };
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let conv = match b.conversation_id {
        Some(id) => {
            let c = store::get_conversation(&mut tx, id).await?;
            if agent::by_conversation(&mut tx, id).await?.is_none() {
                return Err(ApiError::BadRequest("that conversation is not an agent session".into()));
            }
            c
        }
        None => {
            let title = b.title.as_deref().map(|t| clean(t, 80)).filter(|t| !t.is_empty());
            store::create_conversation(&mut tx, u.user.id, title.as_deref(), new_model.as_deref().unwrap(), None).await?
        }
    };
    let s = agent::upsert(&mut tx, u.user.id, conv.id, &host, &cwd, &clean(&b.os, 60), &clean(&b.shell, 60), b.mode.as_deref()).await?;
    tx.commit().await?;
    st.events.publish(u.user.id, "conversation.updated", json!({ "conversation_id": conv.id }));
    st.events.publish(u.user.id, "agent.updated", json!({ "session_id": s.id, "conversation_id": conv.id }));
    let session = agent::session_json(&st, u.user.id, &s, conv.title.as_deref());
    Ok((StatusCode::CREATED, Json(json!({ "session": session, "conversation": conv }))))
}

pub async fn list_sessions(State(st): State<AppState>, u: AuthUser) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let sessions = agent::list(&mut tx).await?;
    let mut data = Vec::with_capacity(sessions.len());
    for s in &sessions {
        let title: Option<String> = sqlx::query_scalar("SELECT title FROM conversations WHERE id = $1")
            .bind(s.conversation_id)
            .fetch_optional(&mut *tx)
            .await?
            .flatten();
        data.push(agent::session_json(&st, u.user.id, s, title.as_deref()));
    }
    tx.commit().await?;
    // Online first, then most recently seen.
    data.sort_by_key(|v| std::cmp::Reverse(v["online"] == json!(true)));
    Ok(Json(json!({ "data": data })))
}

pub async fn get_session(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let s = agent::get(&mut tx, id).await?;
    let c = store::get_conversation(&mut tx, s.conversation_id).await?;
    tx.commit().await?;
    Ok(Json(agent::session_json(&st, u.user.id, &s, c.title.as_deref())))
}

#[derive(Deserialize)]
pub struct PatchSession {
    mode: Option<String>,
    /// Forget every "always allow" answer.
    #[serde(default)]
    clear_rules: bool,
}

pub async fn patch_session(
    State(st): State<AppState>,
    u: AuthUser,
    Path(id): Path<Uuid>,
    Json(b): Json<PatchSession>,
) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let s = agent::get(&mut tx, id).await?;
    if let Some(m) = &b.mode {
        if !agent::is_valid_mode(m) {
            return Err(ApiError::BadRequest("mode must be ask, edits or yolo".into()));
        }
        agent::set_mode(&mut tx, id, m).await?;
    }
    if b.clear_rules {
        agent::clear_rules(&mut tx, id).await?;
    }
    let s2 = agent::get(&mut tx, id).await?;
    let c = store::get_conversation(&mut tx, s.conversation_id).await?;
    tx.commit().await?;
    let v = agent::session_json(&st, u.user.id, &s2, c.title.as_deref());
    st.events.publish(u.user.id, "agent.updated", json!({ "session_id": id, "conversation_id": s.conversation_id, "mode": s2.mode }));
    Ok(Json(v))
}

/// Forget the session; the conversation stays as a normal chat.
pub async fn delete_session(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let s = agent::get(&mut tx, id).await?;
    agent::delete(&mut tx, id).await?;
    tx.commit().await?;
    st.events.publish(u.user.id, "agent.updated", json!({ "session_id": id, "conversation_id": s.conversation_id, "deleted": true }));
    Ok(StatusCode::NO_CONTENT)
}

/// The CLI's long-lived stream. While it is open the session is online.
pub async fn connect(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Response> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let s = agent::get(&mut tx, id).await?;
    sqlx::query("UPDATE agent_sessions SET last_seen_at = now() WHERE id = $1").bind(id).execute(&mut *tx).await?;
    tx.commit().await?;
    let stream = agent::connect(st.clone(), u.user.id, s)
        .map(|(kind, data)| Ok::<_, Infallible>(Event::default().event(kind).data(data.to_string())));
    Ok(Sse::new(stream).keep_alive(keep_alive()).into_response())
}

#[derive(Deserialize)]
pub struct ToolResult {
    request_id: Uuid,
    ok: bool,
    #[serde(default)]
    output: String,
}

pub async fn tool_result(State(st): State<AppState>, u: AuthUser, Json(b): Json<ToolResult>) -> ApiResult<StatusCode> {
    if st.agents.complete(u.user.id, b.request_id, b.ok, b.output) {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::Conflict("no tool call is waiting for that request_id".into()))
    }
}

#[derive(Deserialize)]
pub struct ToolOutputChunk {
    request_id: Uuid,
    text: String,
}

pub async fn tool_output(State(st): State<AppState>, u: AuthUser, Json(b): Json<ToolOutputChunk>) -> ApiResult<StatusCode> {
    let text: String = b.text.chars().take(16_000).collect();
    if st.agents.output(u.user.id, b.request_id, &text) {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::Conflict("no tool call is waiting for that request_id".into()))
    }
}
