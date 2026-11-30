//! Read-only share links, groups and access grants.
//!
//! `conversation_shares`, `groups`, `group_members` and `grants` carry no RLS:
//! they are server-internal and every query here filters by owner or is
//! reached through an admin-only route.

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

use crate::{
    accounts::random_token,
    db::{Tx, new_id},
    store,
};

// ---------- share links ----------

#[derive(Debug, Serialize, FromRow)]
pub struct Share {
    pub id: Uuid,
    pub conversation_id: Uuid,
    pub token: String,
    pub title: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const SHARE_COLS: &str = "id, conversation_id, token, title, created_at, updated_at";

/// The snapshot is the conversation's active branch, without thinking or tool internals.
pub async fn snapshot(tx: &mut Tx, conversation: Uuid) -> sqlx::Result<(Option<String>, Value)> {
    let c = store::get_conversation(tx, conversation).await?;
    let all = store::all_messages(tx, conversation).await?;
    let msgs: Vec<Value> = store::branch_to(&all, c.active_leaf)
        .into_iter()
        .filter(|m| (m.role == "user" || m.role == "assistant") && !m.content.is_empty())
        .map(|m| json!({ "role": m.role, "content": m.content, "model": m.model, "created_at": m.created_at }))
        .collect();
    Ok((c.title, json!({ "messages": msgs })))
}

/// Create the conversation's share link, or refresh the snapshot of the existing one.
pub async fn upsert_share(tx: &mut Tx, owner: Uuid, conversation: Uuid) -> sqlx::Result<(Share, bool)> {
    let (title, snap) = snapshot(tx, conversation).await?;
    let existing: Option<Share> = sqlx::query_as(&format!(
        "UPDATE conversation_shares SET snapshot = $3, title = $4, updated_at = now()
         WHERE conversation_id = $1 AND owner_id = $2 AND revoked_at IS NULL RETURNING {SHARE_COLS}"
    ))
    .bind(conversation)
    .bind(owner)
    .bind(&snap)
    .bind(&title)
    .fetch_optional(&mut **tx)
    .await?;
    if let Some(s) = existing {
        return Ok((s, false));
    }
    // A revoked row would block the UNIQUE (conversation_id); drop it first.
    sqlx::query("DELETE FROM conversation_shares WHERE conversation_id = $1 AND owner_id = $2")
        .bind(conversation)
        .bind(owner)
        .execute(&mut **tx)
        .await?;
    let s = sqlx::query_as(&format!(
        "INSERT INTO conversation_shares (id, owner_id, conversation_id, token, title, snapshot)
         VALUES ($1, $2, $3, $4, $5, $6) RETURNING {SHARE_COLS}"
    ))
    .bind(new_id())
    .bind(owner)
    .bind(conversation)
    .bind(random_token("hsh_"))
    .bind(&title)
    .bind(&snap)
    .fetch_one(&mut **tx)
    .await?;
    Ok((s, true))
}

pub async fn get_share(db: &PgPool, owner: Uuid, conversation: Uuid) -> sqlx::Result<Option<Share>> {
    sqlx::query_as(&format!(
        "SELECT {SHARE_COLS} FROM conversation_shares WHERE conversation_id = $1 AND owner_id = $2 AND revoked_at IS NULL"
    ))
    .bind(conversation)
    .bind(owner)
    .fetch_optional(db)
    .await
}

pub async fn list_shares(db: &PgPool, owner: Uuid) -> sqlx::Result<Vec<Share>> {
    sqlx::query_as(&format!(
        "SELECT {SHARE_COLS} FROM conversation_shares WHERE owner_id = $1 AND revoked_at IS NULL ORDER BY updated_at DESC"
    ))
    .bind(owner)
    .fetch_all(db)
    .await
}

pub async fn revoke_share(db: &PgPool, owner: Uuid, conversation: Uuid) -> sqlx::Result<bool> {
    let r = sqlx::query(
        "UPDATE conversation_shares SET revoked_at = now() WHERE conversation_id = $1 AND owner_id = $2 AND revoked_at IS NULL",
    )
    .bind(conversation)
    .bind(owner)
    .execute(db)
    .await?;
    Ok(r.rows_affected() > 0)
}

/// Public read of a share by token. The owner's conversation must still exist
/// (soft-deleting a chat hides its link) and the owner must not be disabled.
pub async fn read_shared(db: &PgPool, token: &str) -> sqlx::Result<Option<Value>> {
    let row: Option<(Option<String>, Value, DateTime<Utc>, String)> = sqlx::query_as(
        "SELECT s.title, s.snapshot, s.updated_at, u.name FROM conversation_shares s
         JOIN users u ON u.id = s.owner_id
         WHERE s.token = $1 AND s.revoked_at IS NULL AND NOT u.disabled",
    )
    .bind(token)
    .fetch_optional(db)
    .await?;
    let Some((title, snap, at, owner_name)) = row else { return Ok(None) };
    // conversations has RLS: check liveness as the owner would see it.
    let owner: Uuid = sqlx::query_scalar("SELECT owner_id FROM conversation_shares WHERE token = $1")
        .bind(token)
        .fetch_one(db)
        .await?;
    let mut tx = crate::db::tenant_tx(db, owner).await?;
    let alive: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM conversations c JOIN conversation_shares s ON s.conversation_id = c.id
                        WHERE s.token = $1 AND c.deleted_at IS NULL)",
    )
    .bind(token)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    if !alive {
        return Ok(None);
    }
    Ok(Some(json!({
        "title": title,
        "owner_name": owner_name,
        "shared_at": at,
        "messages": snap.get("messages").cloned().unwrap_or_else(|| json!([])),
    })))
}

// ---------- groups ----------

#[derive(Debug, Serialize, FromRow)]
pub struct Group {
    pub id: Uuid,
    pub name: String,
    pub description: String,
    pub members: Vec<Uuid>,
    pub created_at: DateTime<Utc>,
}

const GROUP_COLS: &str = "g.id, g.name, g.description, \
     ARRAY(SELECT m.user_id FROM group_members m WHERE m.group_id = g.id ORDER BY m.created_at) AS members, g.created_at";

pub async fn list_groups(db: &PgPool) -> sqlx::Result<Vec<Group>> {
    sqlx::query_as(&format!("SELECT {GROUP_COLS} FROM groups g ORDER BY lower(g.name)")).fetch_all(db).await
}

pub async fn get_group(db: &PgPool, id: Uuid) -> sqlx::Result<Group> {
    sqlx::query_as(&format!("SELECT {GROUP_COLS} FROM groups g WHERE g.id = $1")).bind(id).fetch_one(db).await
}

pub async fn create_group(db: &PgPool, by: Uuid, name: &str, description: &str) -> sqlx::Result<Group> {
    let id = new_id();
    sqlx::query("INSERT INTO groups (id, name, description, created_by) VALUES ($1, $2, $3, $4)")
        .bind(id)
        .bind(name)
        .bind(description)
        .bind(by)
        .execute(db)
        .await?;
    get_group(db, id).await
}

pub async fn update_group(db: &PgPool, id: Uuid, name: Option<&str>, description: Option<&str>) -> sqlx::Result<Group> {
    let r = sqlx::query("UPDATE groups SET name = COALESCE($2, name), description = COALESCE($3, description) WHERE id = $1")
        .bind(id)
        .bind(name)
        .bind(description)
        .execute(db)
        .await?;
    if r.rows_affected() == 0 {
        return Err(sqlx::Error::RowNotFound);
    }
    get_group(db, id).await
}

pub async fn delete_group(db: &PgPool, id: Uuid) -> sqlx::Result<bool> {
    let mut tx = db.begin().await?;
    sqlx::query("DELETE FROM grants WHERE principal_type = 'group' AND principal_id = $1").bind(id).execute(&mut *tx).await?;
    let r = sqlx::query("DELETE FROM groups WHERE id = $1").bind(id).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(r.rows_affected() > 0)
}

pub async fn set_members(db: &PgPool, id: Uuid, users: &[Uuid]) -> sqlx::Result<Group> {
    let mut tx = db.begin().await?;
    sqlx::query("SELECT 1 FROM groups WHERE id = $1 FOR UPDATE").bind(id).fetch_one(&mut *tx).await?;
    sqlx::query("DELETE FROM group_members WHERE group_id = $1 AND NOT (user_id = ANY($2))")
        .bind(id)
        .bind(users)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO group_members (group_id, user_id) SELECT $1, u.id FROM users u WHERE u.id = ANY($2)
         ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .bind(users)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    get_group(db, id).await
}

/// Groups visible to any signed-in user (to pick share targets), with their own membership.
pub async fn groups_for(db: &PgPool, user: Uuid) -> sqlx::Result<Vec<Value>> {
    let rows: Vec<(Uuid, String, String, bool)> = sqlx::query_as(
        "SELECT g.id, g.name, g.description,
                EXISTS (SELECT 1 FROM group_members m WHERE m.group_id = g.id AND m.user_id = $1)
         FROM groups g ORDER BY lower(g.name)",
    )
    .bind(user)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(|(id, name, description, member)| json!({ "id": id, "name": name, "description": description, "member": member })).collect())
}

// ---------- grants ----------

#[derive(Debug, Serialize, FromRow)]
pub struct Grant {
    pub id: Uuid,
    pub resource_type: String,
    pub resource_id: Uuid,
    pub principal_type: String,
    pub principal_id: Uuid,
    pub principal_name: Option<String>,
    pub permission: String,
    pub created_at: DateTime<Utc>,
}

const GRANT_COLS: &str = "g.id, g.resource_type, g.resource_id, g.principal_type, g.principal_id, \
     CASE g.principal_type WHEN 'group' THEN (SELECT name FROM groups WHERE id = g.principal_id) \
       ELSE (SELECT name FROM users WHERE id = g.principal_id) END AS principal_name, g.permission, g.created_at";

/// Owner of a visible preset, prompt or knowledge base.
pub async fn resource_owner(tx: &mut Tx, rtype: &str, id: Uuid) -> sqlx::Result<Option<Uuid>> {
    let table = match rtype {
        "preset" => "model_presets",
        "prompt" => "prompts",
        "kb" => "knowledge_bases",
        _ => return Ok(None),
    };
    sqlx::query_scalar(&format!("SELECT owner_id FROM {table} WHERE id = $1")).bind(id).fetch_optional(&mut **tx).await
}

pub async fn list_grants(db: &PgPool, rtype: &str, id: Uuid) -> sqlx::Result<Vec<Grant>> {
    sqlx::query_as(&format!(
        "SELECT {GRANT_COLS} FROM grants g WHERE g.resource_type = $1 AND g.resource_id = $2 ORDER BY g.created_at"
    ))
    .bind(rtype)
    .bind(id)
    .fetch_all(db)
    .await
}

pub async fn get_grant(db: &PgPool, id: Uuid) -> sqlx::Result<Grant> {
    sqlx::query_as(&format!("SELECT {GRANT_COLS} FROM grants g WHERE g.id = $1")).bind(id).fetch_one(db).await
}

pub async fn create_grant(
    db: &PgPool,
    by: Uuid,
    rtype: &str,
    rid: Uuid,
    ptype: &str,
    pid: Uuid,
    permission: &str,
) -> sqlx::Result<Grant> {
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO grants (id, resource_type, resource_id, principal_type, principal_id, permission, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT (resource_type, resource_id, principal_type, principal_id) DO UPDATE SET permission = EXCLUDED.permission
         RETURNING id",
    )
    .bind(new_id())
    .bind(rtype)
    .bind(rid)
    .bind(ptype)
    .bind(pid)
    .bind(permission)
    .bind(by)
    .fetch_one(db)
    .await?;
    get_grant(db, id).await
}

pub async fn delete_grant(db: &PgPool, id: Uuid) -> sqlx::Result<bool> {
    Ok(sqlx::query("DELETE FROM grants WHERE id = $1").bind(id).execute(db).await?.rows_affected() > 0)
}

/// For other workstreams (knowledge bases): may `user` read resource `(rtype, id)` through a grant?
#[allow(dead_code)]
pub async fn granted(db: &PgPool, user: Uuid, rtype: &str, id: Uuid) -> sqlx::Result<bool> {
    let mut tx = crate::db::tenant_tx(db, user).await?;
    let ok: bool = sqlx::query_scalar("SELECT harness_granted($1, $2)").bind(rtype).bind(id).fetch_one(&mut *tx).await?;
    tx.commit().await?;
    Ok(ok)
}
