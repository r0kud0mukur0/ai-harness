//! Chat persistence. Every function takes a tenant transaction from
//! [`crate::db::tenant_tx`]; row-level security confines it to one user.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::FromRow;
use uuid::Uuid;

use crate::db::{Tx, new_id};

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct Conversation {
    pub id: Uuid,
    pub owner_id: Uuid,
    pub title: Option<String>,
    pub model: String,
    pub system_prompt: Option<String>,
    pub pinned: bool,
    pub archived: bool,
    pub active_leaf: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub folder_id: Option<Uuid>,
    pub preset_id: Option<Uuid>,
    pub params: Option<Value>,
    pub tags: Vec<String>,
    pub project_id: Option<Uuid>,
}

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct Message {
    pub id: Uuid,
    pub owner_id: Uuid,
    pub conversation_id: Uuid,
    pub parent_id: Option<Uuid>,
    pub role: String,
    pub content: String,
    pub thinking: Option<String>,
    pub model: Option<String>,
    pub tool_calls: Option<Value>,
    pub sources: Option<Value>,
    pub usage: Option<Value>,
    pub status: String,
    pub created_at: DateTime<Utc>,
    /// Files and knowledge bases sent with a user message (RAG).
    pub attachments: Option<Value>,
    /// Ids of all messages sharing this one's parent (including itself), oldest first.
    #[sqlx(skip)]
    pub sibling_ids: Vec<Uuid>,
}

// `tags` is a subquery: conversation_tags has no `id`, so `id` is the outer row.
pub(crate) const CONV_COLS: &str = "id, owner_id, title, model, system_prompt, pinned, archived, active_leaf, created_at, updated_at,      folder_id, preset_id, params, project_id, ARRAY(SELECT t.tag FROM conversation_tags t WHERE t.conversation_id = id ORDER BY t.tag) AS tags";
const MSG_COLS: &str =
    "id, owner_id, conversation_id, parent_id, role, content, thinking, model, tool_calls, sources, usage, status, created_at, attachments";

pub async fn create_conversation(
    tx: &mut Tx,
    owner: Uuid,
    title: Option<&str>,
    model: &str,
    system_prompt: Option<&str>,
) -> sqlx::Result<Conversation> {
    sqlx::query_as(&format!(
        "INSERT INTO conversations (id, owner_id, title, model, system_prompt) VALUES ($1, $2, $3, $4, $5)
         RETURNING {CONV_COLS}"
    ))
    .bind(new_id())
    .bind(owner)
    .bind(title)
    .bind(model)
    .bind(system_prompt)
    .fetch_one(&mut **tx)
    .await
}

pub async fn get_conversation(tx: &mut Tx, id: Uuid) -> sqlx::Result<Conversation> {
    sqlx::query_as(&format!("SELECT {CONV_COLS} FROM conversations WHERE id = $1 AND deleted_at IS NULL"))
        .bind(id)
        .fetch_one(&mut **tx)
        .await
}

pub async fn list_conversations(
    tx: &mut Tx,
    before: Option<DateTime<Utc>>,
    limit: i64,
    q: Option<&str>,
    archived: bool,
    filter: &ListFilter,
) -> sqlx::Result<Vec<Conversation>> {
    // Search matches titles or any message content.
    sqlx::query_as(&format!(
        "SELECT {CONV_COLS} FROM conversations c
         WHERE deleted_at IS NULL AND archived = $4 AND c.origin = 'chat'
           AND ($1::timestamptz IS NULL OR updated_at < $1)
           AND ($2::text IS NULL
                OR c.search @@ plainto_tsquery('simple', $2)
                OR c.title ILIKE '%' || $2 || '%'
                OR EXISTS (SELECT 1 FROM messages m WHERE m.conversation_id = c.id
                           AND m.search @@ plainto_tsquery('simple', $2)))
           AND (NOT $5 OR folder_id IS NOT DISTINCT FROM $6)
           AND ($7::text IS NULL OR EXISTS (SELECT 1 FROM conversation_tags t WHERE t.conversation_id = c.id AND t.tag = $7))
           AND (NOT $8 OR project_id IS NOT DISTINCT FROM $9)
           AND (NOT $10 OR EXISTS (SELECT 1 FROM runs r WHERE r.conversation_id = c.id AND r.status IN ('queued', 'running')))
         ORDER BY pinned DESC, updated_at DESC LIMIT $3"
    ))
    .bind(before)
    .bind(q)
    .bind(limit)
    .bind(archived)
    .bind(filter.folder.is_some())
    .bind(filter.folder.flatten())
    .bind(filter.tag.as_deref())
    .bind(filter.project.is_some())
    .bind(filter.project.flatten())
    .bind(filter.active)
    .fetch_all(&mut **tx)
    .await
}

/// Extra list filters. `folder`: None = any, Some(None) = no folder, Some(Some(id)) = that folder.
#[derive(Default)]
pub struct ListFilter {
    pub folder: Option<Option<Uuid>>,
    pub tag: Option<String>,
    pub project: Option<Option<Uuid>>,
    /// Only chats with a reply queued or running.
    pub active: bool,
}

#[derive(Default)]
pub struct ConversationPatch<'a> {
    pub title: Option<&'a str>,
    pub pinned: Option<bool>,
    pub archived: Option<bool>,
    pub model: Option<&'a str>,
    pub system_prompt: Option<&'a str>,
    pub active_leaf: Option<Uuid>,
    /// Some(None) clears the folder / preset.
    pub folder_id: Option<Option<Uuid>>,
    pub preset_id: Option<Option<Uuid>>,
}

pub async fn update_conversation(tx: &mut Tx, id: Uuid, p: ConversationPatch<'_>) -> sqlx::Result<Conversation> {
    sqlx::query_as(&format!(
        "UPDATE conversations SET
           title = COALESCE($2, title), pinned = COALESCE($3, pinned), archived = COALESCE($4, archived),
           model = COALESCE($5, model), system_prompt = COALESCE($6, system_prompt),
           active_leaf = COALESCE($7, active_leaf),
           folder_id = CASE WHEN $8 THEN $9 ELSE folder_id END,
           preset_id = CASE WHEN $10 THEN $11 ELSE preset_id END,
           updated_at = now()
         WHERE id = $1 AND deleted_at IS NULL RETURNING {CONV_COLS}"
    ))
    .bind(id)
    .bind(p.title)
    .bind(p.pinned)
    .bind(p.archived)
    .bind(p.model)
    .bind(p.system_prompt)
    .bind(p.active_leaf)
    .bind(p.folder_id.is_some())
    .bind(p.folder_id.flatten())
    .bind(p.preset_id.is_some())
    .bind(p.preset_id.flatten())
    .fetch_one(&mut **tx)
    .await
}

pub async fn delete_conversation(tx: &mut Tx, id: Uuid) -> sqlx::Result<bool> {
    let r = sqlx::query("UPDATE conversations SET deleted_at = now() WHERE id = $1 AND deleted_at IS NULL")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(r.rows_affected() > 0)
}

pub async fn set_title_if_empty(tx: &mut Tx, id: Uuid, title: &str) -> sqlx::Result<bool> {
    let result = sqlx::query("UPDATE conversations SET title = $2 WHERE id = $1 AND title IS NULL")
        .bind(id)
        .bind(title)
        .execute(&mut **tx)
        .await?;
    Ok(result.rows_affected() > 0)
}

pub async fn all_messages(tx: &mut Tx, conversation_id: Uuid) -> sqlx::Result<Vec<Message>> {
    sqlx::query_as(&format!("SELECT {MSG_COLS} FROM messages WHERE conversation_id = $1 ORDER BY created_at, id"))
        .bind(conversation_id)
        .fetch_all(&mut **tx)
        .await
}

pub async fn get_message(tx: &mut Tx, id: Uuid) -> sqlx::Result<Message> {
    sqlx::query_as(&format!("SELECT {MSG_COLS} FROM messages WHERE id = $1")).bind(id).fetch_one(&mut **tx).await
}

/// Path root → `leaf`, with sibling ids filled in for branch navigation.
pub fn branch_to(all: &[Message], leaf: Option<Uuid>) -> Vec<Message> {
    let by_id: HashMap<Uuid, &Message> = all.iter().map(|m| (m.id, m)).collect();
    let mut children: HashMap<Option<Uuid>, Vec<Uuid>> = HashMap::new();
    for m in all {
        children.entry(m.parent_id).or_default().push(m.id);
    }
    let mut out = Vec::new();
    let mut cur = leaf;
    while let Some(id) = cur {
        let Some(m) = by_id.get(&id) else { break };
        let mut m = (*m).clone();
        m.sibling_ids = children.get(&m.parent_id).cloned().unwrap_or_default();
        cur = m.parent_id;
        out.push(m);
    }
    out.reverse();
    out
}

/// The newest leaf below `id` (follows the most recent child at each step).
pub fn latest_leaf_from(all: &[Message], id: Uuid) -> Uuid {
    let mut cur = id;
    loop {
        match all.iter().filter(|m| m.parent_id == Some(cur)).max_by_key(|m| (m.created_at, m.id)) {
            Some(child) => cur = child.id,
            None => return cur,
        }
    }
}

pub async fn insert_user_message(
    tx: &mut Tx,
    owner: Uuid,
    conversation_id: Uuid,
    parent_id: Option<Uuid>,
    content: &str,
) -> sqlx::Result<Message> {
    sqlx::query_as(&format!(
        "INSERT INTO messages (id, owner_id, conversation_id, parent_id, role, content, status)
         VALUES ($1, $2, $3, $4, 'user', $5, 'done') RETURNING {MSG_COLS}"
    ))
    .bind(new_id())
    .bind(owner)
    .bind(conversation_id)
    .bind(parent_id)
    .bind(content)
    .fetch_one(&mut **tx)
    .await
}

/// Insert an empty streaming assistant reply under `parent_id`, move the leaf, and register a run.
pub async fn begin_assistant(
    tx: &mut Tx,
    owner: Uuid,
    conversation_id: Uuid,
    parent_id: Uuid,
    model: &str,
    run_id: Uuid,
    idempotency_key: Option<&str>,
) -> sqlx::Result<Uuid> {
    let asst = new_id();
    sqlx::query(
        "INSERT INTO messages (id, owner_id, conversation_id, parent_id, role, model, status)
         VALUES ($1, $2, $3, $4, 'assistant', $5, 'streaming')",
    )
    .bind(asst)
    .bind(owner)
    .bind(conversation_id)
    .bind(parent_id)
    .bind(model)
    .execute(&mut **tx)
    .await?;
    sqlx::query("UPDATE conversations SET active_leaf = $2, model = CASE WHEN owner_id=nullif(current_setting('harness.user_id',true),'')::uuid THEN $3 ELSE model END, updated_at = now() WHERE id = $1")
        .bind(conversation_id)
        .bind(asst)
        .bind(model)
        .execute(&mut **tx)
        .await?;
    sqlx::query(
        "INSERT INTO runs (id, owner_id, conversation_id, assistant_message_id, status, idempotency_key)
         VALUES ($1, $2, $3, $4, 'running', $5)",
    )
    .bind(run_id)
    .bind(owner)
    .bind(conversation_id)
    .bind(asst)
    .bind(idempotency_key)
    .execute(&mut **tx)
    .await?;
    Ok(asst)
}

pub async fn run_by_idempotency_key(tx: &mut Tx, key: &str) -> sqlx::Result<Option<(Uuid, Uuid)>> {
    sqlx::query_as("SELECT id, assistant_message_id FROM runs WHERE idempotency_key = $1 AND owner_id=nullif(current_setting('harness.user_id',true),'')::uuid")
        .bind(key)
        .fetch_optional(&mut **tx)
        .await
}

#[derive(Debug, FromRow)]
pub struct RunRow {
    pub id: Uuid,
    pub conversation_id: Uuid,
    pub assistant_message_id: Uuid,
    pub status: String,
    pub error: Option<String>,
}

pub async fn get_run(tx: &mut Tx, id: Uuid) -> sqlx::Result<RunRow> {
    sqlx::query_as("SELECT id, conversation_id, assistant_message_id, status, error FROM runs WHERE id = $1")
        .bind(id)
        .fetch_one(&mut **tx)
        .await
}

pub async fn save_partial(tx: &mut Tx, message_id: Uuid, content: &str, thinking: &str) -> sqlx::Result<()> {
    sqlx::query("UPDATE messages SET content = $2, thinking = NULLIF($3, '') WHERE id = $1")
        .bind(message_id)
        .bind(content)
        .bind(thinking)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn finish_run(
    tx: &mut Tx,
    run_id: Uuid,
    message_id: Uuid,
    content: &str,
    thinking: &str,
    usage: Option<&Value>,
    status: &str,
    error: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query("UPDATE messages SET content = $2, thinking = NULLIF($3, ''), usage = $4, status = $5 WHERE id = $1")
        .bind(message_id)
        .bind(content)
        .bind(thinking)
        .bind(usage)
        .bind(status)
        .execute(&mut **tx)
        .await?;
    sqlx::query("UPDATE runs SET status = $2, error = $3, ended_at = now() WHERE id = $1")
        .bind(run_id)
        .bind(status)
        .bind(error)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn save_tool_use(tx: &mut Tx, message_id: Uuid, calls: &Value, sources: &Value) -> sqlx::Result<()> {
    sqlx::query("UPDATE messages SET tool_calls = NULLIF($2, 'null'::jsonb), sources = $3 WHERE id = $1")
        .bind(message_id)
        .bind(calls)
        .bind(sources)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Startup recovery (system transaction): runs cannot survive a restart yet.
pub async fn fail_orphaned_runs(tx: &mut Tx) -> sqlx::Result<u64> {
    sqlx::query("UPDATE messages SET status = 'failed' WHERE status = 'streaming'").execute(&mut **tx).await?;
    let r = sqlx::query(
        "UPDATE runs SET status = 'failed', error = 'server restarted', ended_at = now()
         WHERE status IN ('queued', 'running')",
    )
    .execute(&mut **tx)
    .await?;
    Ok(r.rows_affected())
}
