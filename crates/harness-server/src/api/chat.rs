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
    AppState, agent,
    auth::AuthUser,
    db::{self, Tx, new_id},
    engine::ChatMessage,
    error::{ApiError, ApiResult},
    runs::{self, RunEvent, RunSpec},
    rag::{self, Attachment},
    store::{self, ConversationPatch, Message},
};

/// Whether this user's replies may use a Proxmox sandbox (HARNESS_SANDBOX_USERS
/// plus the per-user switch admins set with PUT /v1/admin/users/{id}/sandbox).
async fn sandbox_allowed(st: &AppState, user: &crate::accounts::User) -> bool {
    crate::sandbox_cfg::sandbox_allowed(st, user).await
}

/// Validate attachments and store them on a just-inserted user message.
async fn attach(st: &AppState, tx: &mut Tx, msg: &mut Message, atts: &[Attachment]) -> ApiResult<()> {
    if atts.is_empty() {
        return Ok(());
    }
    if st.rag.is_none() {
        return Err(ApiError::BadRequest("file attachments are turned off on this server".into()));
    }
    let resolved = rag::resolve_attachments(tx, atts).await.map_err(ApiError::BadRequest)?;
    let v = json!(resolved);
    sqlx::query("UPDATE messages SET attachments = $2 WHERE id = $1").bind(msg.id).bind(&v).execute(&mut **tx).await?;
    msg.attachments = Some(v);
    Ok(())
}

/// Everything attached anywhere on this branch stays readable for later turns.
fn branch_scope(st: &AppState, branch: &[Message]) -> Option<rag::Scope> {
    st.rag.as_ref()?;
    let atts: Vec<Attachment> = branch
        .iter()
        .filter_map(|m| m.attachments.clone())
        .filter_map(|v| serde_json::from_value::<Vec<Attachment>>(v).ok())
        .flatten()
        .collect();
    Some(rag::Scope::from_attachments(&atts))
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
    /// A folder id, or `none` for chats outside any folder.
    folder_id: Option<String>,
    tag: Option<String>,
    project_id: Option<String>,
}

pub async fn list_conversations(
    State(st): State<AppState>,
    u: AuthUser,
    Query(q): Query<ListQuery>,
) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let search = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let folder = match q.folder_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some("none") => Some(None),
        Some(f) => Some(Some(f.parse::<Uuid>().map_err(|_| ApiError::BadRequest("folder_id must be a uuid or none".into()))?)),
    };
    let project=match q.project_id.as_deref() {
        None=>None,Some("none")=>Some(None),Some(id)=>{let id=id.parse::<Uuid>().map_err(|_|ApiError::BadRequest("project_id must be a UUID or none".into()))?;crate::projects::get(&mut tx,id).await?;Some(Some(id))}
    };
    let filter = store::ListFilter { folder, project, tag: q.tag.as_deref().map(|t| t.trim().to_lowercase()).filter(|t| !t.is_empty()) };
    let data = store::list_conversations(&mut tx, q.before, limit, search, q.archived, &filter).await?;
    tx.commit().await?;
    let next = (data.len() as i64 == limit).then(|| data.last().map(|c| c.updated_at)).flatten();
    Ok(Json(json!({ "data": data, "next_before": next })))
}

#[derive(Deserialize)]
pub struct CreateConversation {
    title: Option<String>,
    model: Option<String>,
    system_prompt: Option<String>,
    folder_id: Option<Uuid>,
    /// Copies the preset's model and system prompt; its params apply to every reply.
    preset_id: Option<Uuid>,
    project_id: Option<Uuid>,
}

pub async fn create_conversation(
    State(st): State<AppState>,
    u: AuthUser,
    Json(b): Json<CreateConversation>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let preset = match b.preset_id {
        Some(p) => Some(crate::workspace::get_preset(&mut tx, p).await?),
        None => None,
    };
    tx.commit().await?;
    let model = match b.model.clone().filter(|m| !m.is_empty()).or(preset.as_ref().map(|p| p.base_model.clone())) {
        Some(m) => m,
        None => st.engine.default_model().await.map_err(|e| ApiError::Upstream(e.to_string()))?,
    };
    let system_prompt = b.system_prompt.clone().or_else(|| preset.as_ref().and_then(|p| p.system_prompt.clone()));
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    if let Some(id)=b.project_id { crate::projects::execution::lock(&mut tx,id,true).await?;crate::projects::active(&crate::projects::get(&mut tx,id).await?)?; }
    let mut c = store::create_conversation(&mut tx, u.user.id, b.title.as_deref(), &model, system_prompt.as_deref()).await?;
    if let Some(id)=b.project_id {
        sqlx::query("UPDATE conversations SET project_id=$2 WHERE id=$1").bind(c.id).bind(id).execute(&mut *tx).await?;
        c=store::get_conversation(&mut tx,c.id).await?;
    }
    if b.folder_id.is_some() || preset.is_some() {
        c = crate::workspace::attach_new_conversation(&mut tx, c.id, b.folder_id, preset.as_ref()).await?;
    }
    tx.commit().await?;
    st.events.publish(u.user.id, "conversation.updated", json!({ "conversation_id": c.id }));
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
    let remote = match c.project_id {
        Some(id)=>{let p=crate::projects::get(&mut tx,id).await?;crate::projects::execution::source(&mut tx,&crate::projects::execution::Context::from(&p)).await.ok().flatten()},
        None=>agent::by_conversation(&mut tx,id).await?,
    };
    tx.commit().await?;
    let messages = store::branch_to(&all, c.active_leaf);
    let remote = remote.map(|s| {let mut v=agent::session_json(&st,u.user.id,&s,c.title.as_deref());v["conversation_id"]=json!(id);v["active_run_id"]=json!(st.runs.active_in(u.user.id,id));v});
    Ok(Json(json!({ "conversation": c, "messages": messages, "active_run_id": active_run, "remote": remote })))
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
    /// `null` moves the chat out of its folder.
    #[serde(default, deserialize_with = "crate::workspace::double_option")]
    folder_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "crate::workspace::double_option")]
    preset_id: Option<Option<Uuid>>,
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
            folder_id: b.folder_id,
            preset_id: b.preset_id,
        },
    )
    .await?;
    // Selecting a preset also adopts its params (model/system prompt stay as set).
    let c = match b.preset_id {
        Some(p) => crate::workspace::set_conversation_params(&mut tx, c.id, p).await?,
        None => c,
    };
    tx.commit().await?;
    st.events.publish(u.user.id, "conversation.updated", json!({ "conversation_id": id }));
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
    if gone {
        st.events.publish(u.user.id, "conversation.updated", json!({ "conversation_id": id, "deleted": true }));
    }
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
    /// Files and knowledge bases: `[{"type": "file"|"knowledge", "id": …}]`.
    #[serde(default)]
    attachments: Vec<Attachment>,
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
    // Remote-control conversation: tools run on the user's computer.
    let project=match conv.project_id {Some(id)=>{crate::projects::execution::lock(&mut tx,id,true).await?;Some(crate::projects::execution::resolve(&mut tx,id).await?)},None=>None};
    let agent_session=match &project {Some(ctx)=>crate::projects::execution::source(&mut tx,ctx).await?,None=>agent::by_conversation(&mut tx,conversation_id).await?};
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
            history: match &agent_session {
                Some(s) => {
                    let mut sys = agent::system_prompt(s);
                    if let Some(extra) = conv.system_prompt.as_deref().filter(|p| !p.trim().is_empty()) {
                        sys = format!("{sys}\n\n{extra}");
                    }
                    agent::history(sys, &branch)
                }
                None => history(conv.system_prompt.as_deref(), &branch),
            },
            branch_ids: crate::compact::branch_ids(&branch),
            needs_title: conv.title.is_none(),
            tools: st.cfg.tools_enabled || agent_session.is_some(),
            sandbox: st.cfg.tools_enabled && sandbox && agent_session.is_none(),
            remote: agent_session.as_ref().map(|s| agent::RemoteCtx { session_id: s.id, host: s.host.clone() }),
            project,
            rag_scope: branch_scope(st, &branch),
            model,
            created,
            autonomy: Default::default(),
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

/// Serialize admission across clients/processes. The committed queued run is
/// visible before its in-memory worker starts. Replay must be checked again
/// after waiting for this lock, before rejecting an already active conversation.
async fn admit(st: &AppState, u: &AuthUser, tx: &mut Tx, conversation: Uuid, key: Option<&str>, stream: bool) -> ApiResult<Option<Response>> {
    sqlx::query_scalar::<_, Uuid>("SELECT id FROM conversations WHERE id=$1 AND deleted_at IS NULL FOR UPDATE")
        .bind(conversation).fetch_one(&mut **tx).await?;
    if let Some(key) = key {
        if let Some(response) = replay(st, u, tx, key, stream).await? { return Ok(Some(response)); }
    }
    let active: Option<Uuid> = sqlx::query_scalar("SELECT id FROM runs WHERE conversation_id=$1 AND status IN ('queued','running') LIMIT 1")
        .bind(conversation).fetch_optional(&mut **tx).await?;
    if let Some(run) = active {
        return Err(ApiError::Conflict(format!("this conversation is still working (run {run}); stop it or wait")));
    }
    Ok(None)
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
    if let Some(response) = admit(&st, &u, &mut tx, conversation_id, idem.as_deref(), b.stream).await? { return Ok(response); }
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
    let mut user_msg = store::insert_user_message(&mut tx, u.user.id, conversation_id, parent, &b.content).await?;
    attach(&st, &mut tx, &mut user_msg, &b.attachments).await?;
    let created = json!({ "user_message": user_msg });
    let run = start_reply(&st, tx, u.user.id, conversation_id, &user_msg, b.model.as_deref(), idem.as_deref(), created, sandbox_allowed(&st, &u.user).await).await?;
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
    if let Some(response) = admit(&st, &u, &mut tx, m.conversation_id, idem.as_deref(), b.stream).await? { return Ok(response); }
    let parent_id = m.parent_id.ok_or_else(|| ApiError::BadRequest("reply has no prompt".into()))?;
    let parent = store::get_message(&mut tx, parent_id).await?;
    let created = json!({ "regenerated_from": id });
    let run = start_reply(&st, tx, u.user.id, m.conversation_id, &parent, b.model.as_deref(), idem.as_deref(), created, sandbox_allowed(&st, &u.user).await).await?;
    let first = run_created(&run);
    Ok(respond(run, first, b.stream))
}

#[derive(Deserialize)]
pub struct Edit {
    content: String,
    model: Option<String>,
    /// Replace the attachments; omitted keeps the original message's.
    attachments: Option<Vec<Attachment>>,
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
    if let Some(response) = admit(&st, &u, &mut tx, m.conversation_id, idem.as_deref(), b.stream).await? { return Ok(response); }
    let mut user_msg = store::insert_user_message(&mut tx, u.user.id, m.conversation_id, m.parent_id, &b.content).await?;
    let atts = match b.attachments {
        Some(a) => a,
        None => m.attachments.clone().and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default(),
    };
    attach(&st, &mut tx, &mut user_msg, &atts).await?;
    let created = json!({ "user_message": user_msg, "edited_from": id });
    let run = start_reply(&st, tx, u.user.id, m.conversation_id, &user_msg, b.model.as_deref(), idem.as_deref(), created, sandbox_allowed(&st, &u.user).await).await?;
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
        crate::mcp::elicitation::cancel_run(&st, u.user.id, id).await;
        return Ok(StatusCode::ACCEPTED);
    }
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let row = store::get_run(&mut tx, id).await?;
    tx.commit().await?;
    Err(ApiError::Conflict(format!("run already {}", row.status)))
}
