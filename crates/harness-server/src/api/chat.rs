use std::convert::Infallible;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use chrono::{DateTime, Utc};
use futures::{Stream, StreamExt, stream};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    AppState,
    auth::AuthUser,
    db::{self, Tx, new_id},
    engine::ChatMessage,
    error::{ApiError, ApiResult},
    runs::{self, RunEvent, RunSpec},
    store::{self, ConversationPatch, Message},
};

/// Whether this user's replies may use a Proxmox sandbox (HARNESS_SANDBOX_USERS).
fn sandbox_allowed(st: &AppState, user: &crate::accounts::User) -> bool {
    st.sandboxes.is_some()
        && match st.cfg.sandbox_users.as_str() {
            "all" => true,
            "admins" => user.is_admin(),
            _ => false,
        }
}

pub async fn models(State(st): State<AppState>, _u: AuthUser) -> ApiResult<Json<Value>> {
    let mut v = st.engine.models().await.map_err(|e| ApiError::Upstream(e.to_string()))?;
    // Tell clients which model new chats use.
    if let (Some(o), Ok(d)) = (v.as_object_mut(), st.engine.default_model().await) {
        o.insert("default".into(), json!(d));
    }
    Ok(Json(v))
}

// ---------- conversations ----------

#[derive(Deserialize)]
pub struct ListQuery {
    before: Option<DateTime<Utc>>,
    limit: Option<i64>,
    q: Option<String>,
    #[serde(default)]
    archived: bool,
}

pub async fn list_conversations(
    State(st): State<AppState>,
    u: AuthUser,
    Query(q): Query<ListQuery>,
) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let search = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let data = store::list_conversations(&mut tx, q.before, limit, search, q.archived).await?;
    tx.commit().await?;
    let next = (data.len() as i64 == limit).then(|| data.last().map(|c| c.updated_at)).flatten();
    Ok(Json(json!({ "data": data, "next_before": next })))
}

#[derive(Deserialize)]
pub struct CreateConversation {
    title: Option<String>,
    model: Option<String>,
    system_prompt: Option<String>,
}

pub async fn create_conversation(
    State(st): State<AppState>,
    u: AuthUser,
    Json(b): Json<CreateConversation>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let model = match b.model.filter(|m| !m.is_empty()) {
        Some(m) => m,
        None => st.engine.default_model().await.map_err(|e| ApiError::Upstream(e.to_string()))?,
    };
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let c = store::create_conversation(&mut tx, u.user.id, b.title.as_deref(), &model, b.system_prompt.as_deref()).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(json!(c))))
}

pub async fn get_conversation(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let c = store::get_conversation(&mut tx, id).await?;
    let all = store::all_messages(&mut tx, id).await?;
    let active_run: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM runs WHERE conversation_id = $1 AND status IN ('queued', 'running')
         ORDER BY started_at DESC LIMIT 1",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    let messages = store::branch_to(&all, c.active_leaf);
    Ok(Json(json!({ "conversation": c, "messages": messages, "active_run_id": active_run })))
}

#[derive(Deserialize)]
pub struct PatchConversation {
    title: Option<String>,
    pinned: Option<bool>,
    archived: Option<bool>,
    model: Option<String>,
    system_prompt: Option<String>,
    /// Switch branches: show the newest path through this message.
    select_message: Option<Uuid>,
}

pub async fn patch_conversation(
    State(st): State<AppState>,
    u: AuthUser,
    Path(id): Path<Uuid>,
    Json(b): Json<PatchConversation>,
) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let mut active_leaf = None;
    let mut all = Vec::new();
    if let Some(mid) = b.select_message {
        all = store::all_messages(&mut tx, id).await?;
        if !all.iter().any(|m| m.id == mid) {
            return Err(ApiError::BadRequest("select_message is not in this conversation".into()));
        }
        active_leaf = Some(store::latest_leaf_from(&all, mid));
    }
    let c = store::update_conversation(
        &mut tx,
        id,
        ConversationPatch {
            title: b.title.as_deref(),
            pinned: b.pinned,
            archived: b.archived,
            model: b.model.as_deref(),
            system_prompt: b.system_prompt.as_deref(),
            active_leaf,
        },
    )
    .await?;
    tx.commit().await?;
    if active_leaf.is_some() {
        let messages = store::branch_to(&all, c.active_leaf);
        return Ok(Json(json!({ "conversation": c, "messages": messages })));
    }
    Ok(Json(json!({ "conversation": c })))
}

pub async fn delete_conversation(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let gone = store::delete_conversation(&mut tx, id).await?;
    tx.commit().await?;
    if gone { Ok(StatusCode::NO_CONTENT) } else { Err(ApiError::NotFound) }
}

// ---------- generation ----------

#[derive(Deserialize)]
pub struct SendMessage {
    content: String,
    /// Reply under this message instead of the conversation's current leaf.
    parent_id: Option<Uuid>,
    model: Option<String>,
    /// `false` returns 202 with the run id; follow it at `/v1/runs/{id}/events`.
    #[serde(default = "yes")]
    stream: bool,
}
fn yes() -> bool {
    true
}

fn idempotency_key(h: &HeaderMap) -> Option<String> {
    h.get("idempotency-key").and_then(|v| v.to_str().ok()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty() && s.len() <= 200)
}

/// Turn the branch ending at `leaf` into the engine prompt.
fn history(system_prompt: Option<&str>, branch: &[Message]) -> Vec<ChatMessage> {
    let mut h = Vec::with_capacity(branch.len() + 1);
    if let Some(sp) = system_prompt.filter(|s| !s.trim().is_empty()) {
        h.push(ChatMessage::new("system", sp));
    }
    for m in branch {
        if (m.role == "user" || m.role == "assistant") && !m.content.is_empty() {
            h.push(ChatMessage::new(&m.role, m.content.clone()));
        }
    }
    h
}

/// Insert an assistant reply under `parent` (a user message), commit, and start the run.
async fn start_reply(
    st: &AppState,
    mut tx: Tx,
    owner: Uuid,
    conversation_id: Uuid,
    parent: &Message,
    model: Option<&str>,
    idem: Option<&str>,
    created: Value,
    sandbox: bool,
) -> ApiResult<std::sync::Arc<runs::RunState>> {
    let conv = store::get_conversation(&mut tx, conversation_id).await?;
    let model = model.filter(|m| !m.is_empty()).unwrap_or(&conv.model).to_string();
    let all = store::all_messages(&mut tx, conversation_id).await?;
    let branch = store::branch_to(&all, Some(parent.id));
    let run_id = new_id();
    let asst = store::begin_assistant(&mut tx, owner, conversation_id, parent.id, &model, run_id, idem).await?;
    tx.commit().await?;

    let mut created = created;
    if let Value::Object(o) = &mut created {
        o.insert("run_id".into(), json!(run_id));
        o.insert("conversation_id".into(), json!(conversation_id));
        o.insert("assistant_message_id".into(), json!(asst));
        o.insert("model".into(), json!(model));
    }
    Ok(runs::spawn(
        st.clone(),
        RunSpec {
            run_id,
            owner,
            conversation_id,
            assistant_message_id: asst,
            history: history(conv.system_prompt.as_deref(), &branch),
            needs_title: conv.title.is_none(),
            tools: st.cfg.tools_enabled,
            sandbox: st.cfg.tools_enabled && sandbox,
            model,
            created,
        },
    ))
}

fn respond(run: std::sync::Arc<runs::RunState>, created: Value, stream: bool) -> Response {
    if stream {
        sse(run.subscribe(0)).into_response()
    } else {
        (StatusCode::ACCEPTED, Json(created)).into_response()
    }
}

/// Idempotent replay: the same key returns the original run instead of a new reply.
async fn replay(st: &AppState, u: &AuthUser, tx: &mut Tx, key: &str, stream: bool) -> ApiResult<Option<Response>> {
    let Some((run_id, asst)) = store::run_by_idempotency_key(tx, key).await? else { return Ok(None) };
    if !stream {
        return Ok(Some((StatusCode::ACCEPTED, Json(json!({ "run_id": run_id, "assistant_message_id": asst, "replayed": true }))).into_response()));
    }
    Ok(Some(events_response(st, u, run_id, 0).await?))
}

pub async fn send_message(
    State(st): State<AppState>,
    u: AuthUser,
    Path(conversation_id): Path<Uuid>,
    headers: HeaderMap,
    Json(b): Json<SendMessage>,
) -> ApiResult<Response> {
    if b.content.trim().is_empty() {
        return Err(ApiError::BadRequest("content is empty".into()));
    }
    let idem = idempotency_key(&headers);
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    if let Some(k) = &idem {
        if let Some(r) = replay(&st, &u, &mut tx, k, b.stream).await? {
            return Ok(r);
        }
    }
    let conv = store::get_conversation(&mut tx, conversation_id).await?;
    let parent = match b.parent_id {
        Some(p) => {
            let m = store::get_message(&mut tx, p).await?;
            if m.conversation_id != conversation_id {
                return Err(ApiError::BadRequest("parent_id is not in this conversation".into()));
            }
            Some(p)
        }
        None => conv.active_leaf,
    };
    let user_msg = store::insert_user_message(&mut tx, u.user.id, conversation_id, parent, &b.content).await?;
    let created = json!({ "user_message": user_msg });
    let run = start_reply(&st, tx, u.user.id, conversation_id, &user_msg, b.model.as_deref(), idem.as_deref(), created, sandbox_allowed(&st, &u.user)).await?;
    let first = run_created(&run);
    Ok(respond(run, first, b.stream))
}

fn run_created(run: &runs::RunState) -> Value {
    run.first_event().map(|e| e.data).unwrap_or_else(|| json!({}))
}

#[derive(Deserialize, Default)]
pub struct Regenerate {
    model: Option<String>,
    #[serde(default = "yes")]
    stream: bool,
}

/// New sibling reply to the same user message.
pub async fn regenerate(
    State(st): State<AppState>,
    u: AuthUser,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    body: Option<Json<Regenerate>>,
) -> ApiResult<Response> {
    let b = body.map(|Json(b)| b).unwrap_or(Regenerate { model: None, stream: true });
    let idem = idempotency_key(&headers);
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    if let Some(k) = &idem {
        if let Some(r) = replay(&st, &u, &mut tx, k, b.stream).await? {
            return Ok(r);
        }
    }
    let m = store::get_message(&mut tx, id).await?;
    if m.role != "assistant" {
        return Err(ApiError::BadRequest("only assistant replies can be regenerated".into()));
    }
    let parent_id = m.parent_id.ok_or_else(|| ApiError::BadRequest("reply has no prompt".into()))?;
    let parent = store::get_message(&mut tx, parent_id).await?;
    let created = json!({ "regenerated_from": id });
    let run = start_reply(&st, tx, u.user.id, m.conversation_id, &parent, b.model.as_deref(), idem.as_deref(), created, sandbox_allowed(&st, &u.user)).await?;
    let first = run_created(&run);
    Ok(respond(run, first, b.stream))
}

#[derive(Deserialize)]
pub struct Edit {
    content: String,
    model: Option<String>,
    #[serde(default = "yes")]
    stream: bool,
}

/// Edit a user message: a new sibling with the new text, then a fresh reply.
pub async fn edit(
    State(st): State<AppState>,
    u: AuthUser,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(b): Json<Edit>,
) -> ApiResult<Response> {
    if b.content.trim().is_empty() {
        return Err(ApiError::BadRequest("content is empty".into()));
    }
    let idem = idempotency_key(&headers);
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    if let Some(k) = &idem {
        if let Some(r) = replay(&st, &u, &mut tx, k, b.stream).await? {
            return Ok(r);
        }
    }
    let m = store::get_message(&mut tx, id).await?;
    if m.role != "user" {
        return Err(ApiError::BadRequest("only your own messages can be edited".into()));
    }
    let user_msg = store::insert_user_message(&mut tx, u.user.id, m.conversation_id, m.parent_id, &b.content).await?;
    let created = json!({ "user_message": user_msg, "edited_from": id });
    let run = start_reply(&st, tx, u.user.id, m.conversation_id, &user_msg, b.model.as_deref(), idem.as_deref(), created, sandbox_allowed(&st, &u.user)).await?;
    let first = run_created(&run);
    Ok(respond(run, first, b.stream))
}

// ---------- run events ----------

fn to_sse(ev: RunEvent) -> Result<Event, Infallible> {
    Ok(Event::default().id(ev.seq.to_string()).event(ev.kind).data(ev.data.to_string()))
}

fn sse(s: impl Stream<Item = RunEvent> + Send + 'static) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    Sse::new(s.map(to_sse)).keep_alive(KeepAlive::default())
}

#[derive(Deserialize)]
pub struct EventsQuery {
    after: Option<u64>,
}

pub async fn run_events(
    State(st): State<AppState>,
    u: AuthUser,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Query(q): Query<EventsQuery>,
) -> ApiResult<Response> {
    let after = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse().ok())
        .or(q.after)
        .unwrap_or(0);
    events_response(&st, &u, id, after).await
}

async fn events_response(st: &AppState, u: &AuthUser, id: Uuid, after: u64) -> ApiResult<Response> {
    if let Some(run) = st.runs.get(id, u.user.id) {
        return Ok(sse(run.subscribe(after)).into_response());
    }
    // Not in memory (finished long ago, or the server restarted): send the stored result.
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let row = store::get_run(&mut tx, id).await?;
    let msg = store::get_message(&mut tx, row.assistant_message_id).await?;
    tx.commit().await?;
    let status = if row.status == "queued" || row.status == "running" { "failed" } else { row.status.as_str() };
    let events = vec![
        RunEvent { seq: u64::MAX - 1, kind: "message.snapshot", data: json!({ "message": msg, "error": row.error }) },
        RunEvent { seq: u64::MAX, kind: "run.ended", data: json!({ "status": status, "conversation_id": row.conversation_id }) },
    ];
    Ok(sse(stream::iter(events)).into_response())
}

pub async fn cancel_run(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    if st.runs.cancel(id, u.user.id) {
        return Ok(StatusCode::ACCEPTED);
    }
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let row = store::get_run(&mut tx, id).await?;
    tx.commit().await?;
    Err(ApiError::Conflict(format!("run already {}", row.status)))
}
