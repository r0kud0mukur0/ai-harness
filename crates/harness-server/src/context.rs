//! Chat- and project-level context: knowledge pinned to a chat or project, the
//! user's global custom instructions and a project's custom instructions.
//! Everything is owner-private (RLS on owner_id).

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::FromRow;
use uuid::Uuid;

use crate::{
    AppState,
    auth::AuthUser,
    db::{self, Tx},
    error::{ApiError, ApiResult},
    rag,
};

pub const MAX_INSTRUCTIONS: usize = 8000;

/// Trimmed instructions, refused above the limit.
pub fn instructions_text(text: &str) -> ApiResult<String> {
    let text = text.trim();
    if text.chars().count() > MAX_INSTRUCTIONS {
        return Err(ApiError::BadRequest(format!("instructions are limited to {MAX_INSTRUCTIONS} characters")));
    }
    Ok(text.to_string())
}

// ---------- instructions ----------

pub async fn user_instructions(tx: &mut Tx, owner: Uuid) -> sqlx::Result<String> {
    Ok(sqlx::query_scalar("SELECT instructions FROM user_instructions WHERE owner_id = $1")
        .bind(owner)
        .fetch_optional(&mut **tx)
        .await?
        .unwrap_or_default())
}

/// The system text for a reply: the user's global instructions, then the
/// project's instructions. `None` when both are empty.
pub async fn instructions_for(tx: &mut Tx, owner: Uuid, project: Option<Uuid>) -> sqlx::Result<Option<String>> {
    let global = user_instructions(tx, owner).await?;
    let project_text: String = match project {
        Some(id) => sqlx::query_scalar("SELECT instructions FROM projects WHERE id = $1")
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?
            .unwrap_or_default(),
        None => String::new(),
    };
    let mut parts = Vec::new();
    if !global.trim().is_empty() {
        parts.push(format!("# The user's custom instructions (apply to every chat)\n{}", global.trim()));
    }
    if !project_text.trim().is_empty() {
        parts.push(format!("# Project instructions (apply to every chat in this project)\n{}", project_text.trim()));
    }
    Ok((!parts.is_empty()).then(|| parts.join("\n\n")))
}

#[derive(Deserialize)]
pub struct PutInstructions {
    instructions: String,
}

pub async fn get_instructions(State(st): State<AppState>, u: AuthUser) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let text = user_instructions(&mut tx, u.user.id).await?;
    tx.commit().await?;
    Ok(Json(json!({ "instructions": text, "max_chars": MAX_INSTRUCTIONS })))
}

pub async fn put_instructions(
    State(st): State<AppState>,
    u: AuthUser,
    Json(body): Json<PutInstructions>,
) -> ApiResult<Json<Value>> {
    let text = instructions_text(&body.instructions)?;
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    sqlx::query(
        "INSERT INTO user_instructions (owner_id, instructions) VALUES ($1, $2)
         ON CONFLICT (owner_id) DO UPDATE SET instructions = EXCLUDED.instructions, updated_at = now()",
    )
    .bind(u.user.id)
    .bind(&text)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(json!({ "instructions": text, "max_chars": MAX_INSTRUCTIONS })))
}

// ---------- pinned knowledge ----------

#[derive(Debug, serde::Serialize, FromRow)]
pub struct Pin {
    pub id: Uuid,
    #[serde(rename = "type")]
    pub kind: String,
    pub ref_id: Uuid,
    pub name: Option<String>,
    pub status: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Clone, Copy)]
pub enum Owner {
    Conversation(Uuid),
    Project(Uuid),
}

impl Owner {
    fn column(self) -> &'static str {
        match self {
            Owner::Conversation(_) => "conversation_id",
            Owner::Project(_) => "project_id",
        }
    }
    fn id(self) -> Uuid {
        match self {
            Owner::Conversation(id) | Owner::Project(id) => id,
        }
    }
}

pub async fn list_pins(tx: &mut Tx, at: Owner) -> sqlx::Result<Vec<Pin>> {
    let sql = format!(
        "SELECT c.id,
                CASE WHEN c.kb_id IS NULL THEN 'file' ELSE 'knowledge' END AS kind,
                coalesce(c.file_id, c.kb_id) AS ref_id,
                coalesce(f.name, k.name) AS name,
                f.status,
                c.created_at
         FROM context_knowledge c
         LEFT JOIN files f ON f.id = c.file_id
         LEFT JOIN knowledge_bases k ON k.id = c.kb_id
         WHERE c.{} = $1
         ORDER BY c.created_at",
        at.column()
    );
    sqlx::query_as(&sql).bind(at.id()).fetch_all(&mut **tx).await
}

/// Files and knowledge bases pinned to this chat or to its project.
pub async fn pinned_scope(tx: &mut Tx, conversation: Uuid, project: Option<Uuid>) -> sqlx::Result<(Vec<Uuid>, Vec<Uuid>)> {
    let rows: Vec<(Option<Uuid>, Option<Uuid>)> = sqlx::query_as(
        "SELECT file_id, kb_id FROM context_knowledge
         WHERE conversation_id = $1 OR ($2::uuid IS NOT NULL AND project_id = $2)",
    )
    .bind(conversation)
    .bind(project)
    .fetch_all(&mut **tx)
    .await?;
    let mut files = Vec::new();
    let mut kbs = Vec::new();
    for (f, k) in rows {
        if let Some(f) = f {
            if !files.contains(&f) {
                files.push(f);
            }
        }
        if let Some(k) = k {
            if !kbs.contains(&k) {
                kbs.push(k);
            }
        }
    }
    Ok((files, kbs))
}

/// Merge pinned knowledge into a run's scope.
pub fn merge_scope(scope: Option<rag::Scope>, files: Vec<Uuid>, kbs: Vec<Uuid>) -> Option<rag::Scope> {
    let scope = scope?;
    if files.is_empty() && kbs.is_empty() {
        return Some(scope);
    }
    let mut all_files = scope.files.clone();
    let mut all_kbs = scope.knowledge.clone();
    for f in files {
        if !all_files.contains(&f) {
            all_files.push(f);
        }
    }
    for k in kbs {
        if !all_kbs.contains(&k) {
            all_kbs.push(k);
        }
    }
    Some(rag::Scope::new(all_files, all_kbs))
}

#[derive(Deserialize)]
pub struct AddPin {
    #[serde(rename = "type")]
    kind: String,
    id: Uuid,
}

async fn check_owner(tx: &mut Tx, owner: Uuid, at: Owner) -> ApiResult<()> {
    let table = match at {
        Owner::Conversation(_) => "conversations",
        Owner::Project(_) => "projects",
    };
    let mine: bool = sqlx::query_scalar(&format!("SELECT EXISTS (SELECT 1 FROM {table} WHERE id = $1 AND owner_id = $2)"))
        .bind(at.id())
        .bind(owner)
        .fetch_one(&mut **tx)
        .await?;
    if mine { Ok(()) } else { Err(ApiError::NotFound) }
}

async fn list_handler(st: &AppState, u: &AuthUser, at: Owner) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    check_owner(&mut tx, u.user.id, at).await?;
    let pins = list_pins(&mut tx, at).await?;
    tx.commit().await?;
    Ok(Json(json!({ "data": pins })))
}

async fn add_handler(st: &AppState, u: &AuthUser, at: Owner, body: AddPin) -> ApiResult<(StatusCode, Json<Value>)> {
    if st.rag.is_none() {
        return Err(ApiError::BadRequest("files and knowledge are turned off on this server".into()));
    }
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    check_owner(&mut tx, u.user.id, at).await?;
    // Readable means owned or shared with this user (RLS).
    let (file, kb) = match body.kind.as_str() {
        "file" => {
            let ok: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM files WHERE id = $1 AND kind = 'document')")
                .bind(body.id).fetch_one(&mut *tx).await?;
            if !ok { return Err(ApiError::BadRequest("file not found".into())); }
            (Some(body.id), None)
        }
        "knowledge" => {
            let ok: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM knowledge_bases WHERE id = $1)")
                .bind(body.id).fetch_one(&mut *tx).await?;
            if !ok { return Err(ApiError::BadRequest("knowledge base not found".into())); }
            (None, Some(body.id))
        }
        _ => return Err(ApiError::BadRequest("type must be file or knowledge".into())),
    };
    let (conversation, project) = match at {
        Owner::Conversation(id) => (Some(id), None),
        Owner::Project(id) => (None, Some(id)),
    };
    sqlx::query(
        "INSERT INTO context_knowledge (id, owner_id, conversation_id, project_id, file_id, kb_id)
         VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING",
    )
    .bind(crate::db::new_id())
    .bind(u.user.id)
    .bind(conversation)
    .bind(project)
    .bind(file)
    .bind(kb)
    .execute(&mut *tx)
    .await?;
    let pins = list_pins(&mut tx, at).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(json!({ "data": pins }))))
}

async fn remove_handler(st: &AppState, u: &AuthUser, at: Owner, pin: Uuid) -> ApiResult<StatusCode> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    check_owner(&mut tx, u.user.id, at).await?;
    let sql = format!("DELETE FROM context_knowledge WHERE id = $1 AND {} = $2", at.column());
    let done = sqlx::query(&sql).bind(pin).bind(at.id()).execute(&mut *tx).await?;
    tx.commit().await?;
    if done.rows_affected() == 0 { Err(ApiError::NotFound) } else { Ok(StatusCode::NO_CONTENT) }
}

pub async fn chat_knowledge(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    list_handler(&st, &u, Owner::Conversation(id)).await
}
pub async fn add_chat_knowledge(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>, Json(b): Json<AddPin>) -> ApiResult<(StatusCode, Json<Value>)> {
    add_handler(&st, &u, Owner::Conversation(id), b).await
}
pub async fn remove_chat_knowledge(State(st): State<AppState>, u: AuthUser, Path((id, pin)): Path<(Uuid, Uuid)>) -> ApiResult<StatusCode> {
    remove_handler(&st, &u, Owner::Conversation(id), pin).await
}
pub async fn project_knowledge(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    list_handler(&st, &u, Owner::Project(id)).await
}
pub async fn add_project_knowledge(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>, Json(b): Json<AddPin>) -> ApiResult<(StatusCode, Json<Value>)> {
    add_handler(&st, &u, Owner::Project(id), b).await
}
pub async fn remove_project_knowledge(State(st): State<AppState>, u: AuthUser, Path((id, pin)): Path<(Uuid, Uuid)>) -> ApiResult<StatusCode> {
    remove_handler(&st, &u, Owner::Project(id), pin).await
}
