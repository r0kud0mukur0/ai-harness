//! The per-user inbox: job results and notices. Each new item is also pushed
//! to the user's iPhones when APNs is configured.

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::json;
use sqlx::FromRow;
use uuid::Uuid;

use super::apns::{self, Delivery};
use crate::{
    AppState,
    db::{self, Tx, new_id},
};

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct InboxItem {
    pub id: Uuid,
    pub kind: String,
    pub title: String,
    pub body: String,
    pub conversation_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
    pub schedule_id: Option<Uuid>,
    pub read_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

const COLS: &str = "id, kind, title, body, conversation_id, run_id, schedule_id, read_at, created_at";

pub struct NewItem<'a> {
    pub kind: &'a str,
    pub title: &'a str,
    pub body: &'a str,
    pub conversation_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
    pub schedule_id: Option<Uuid>,
}

pub async fn insert(tx: &mut Tx, owner: Uuid, n: &NewItem<'_>) -> sqlx::Result<InboxItem> {
    sqlx::query_as(&format!(
        "INSERT INTO inbox_items (id, owner_id, kind, title, body, conversation_id, run_id, schedule_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING {COLS}"
    ))
    .bind(new_id())
    .bind(owner)
    .bind(n.kind)
    .bind(n.title)
    .bind(n.body)
    .bind(n.conversation_id)
    .bind(n.run_id)
    .bind(n.schedule_id)
    .fetch_one(&mut **tx)
    .await
}

pub async fn list(tx: &mut Tx, unread_only: bool, before: Option<DateTime<Utc>>, limit: i64) -> sqlx::Result<Vec<InboxItem>> {
    sqlx::query_as(&format!(
        "SELECT {COLS} FROM inbox_items
         WHERE ($1 = false OR read_at IS NULL) AND ($2::timestamptz IS NULL OR created_at < $2)
         ORDER BY created_at DESC LIMIT $3"
    ))
    .bind(unread_only)
    .bind(before)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await
}

pub async fn get(tx: &mut Tx, id: Uuid) -> sqlx::Result<InboxItem> {
    sqlx::query_as(&format!("SELECT {COLS} FROM inbox_items WHERE id = $1")).bind(id).fetch_one(&mut **tx).await
}

pub async fn unread_count(tx: &mut Tx) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT count(*) FROM inbox_items WHERE read_at IS NULL").fetch_one(&mut **tx).await
}

pub async fn mark_read(tx: &mut Tx, id: Uuid, read: bool) -> sqlx::Result<bool> {
    let r = sqlx::query("UPDATE inbox_items SET read_at = CASE WHEN $2 THEN coalesce(read_at, now()) END WHERE id = $1")
        .bind(id)
        .bind(read)
        .execute(&mut **tx)
        .await?;
    Ok(r.rows_affected() > 0)
}

pub async fn mark_all_read(tx: &mut Tx) -> sqlx::Result<u64> {
    Ok(sqlx::query("UPDATE inbox_items SET read_at = now() WHERE read_at IS NULL").execute(&mut **tx).await?.rows_affected())
}

pub async fn delete(tx: &mut Tx, id: Uuid) -> sqlx::Result<bool> {
    Ok(sqlx::query("DELETE FROM inbox_items WHERE id = $1").bind(id).execute(&mut **tx).await?.rows_affected() > 0)
}

/// Store an item and push it to the user's devices (when `push`).
pub async fn deliver(state: &AppState, owner: Uuid, n: NewItem<'_>, push: bool) -> anyhow::Result<InboxItem> {
    let mut tx = db::tenant_tx(&state.db, owner).await?;
    let item = insert(&mut tx, owner, &n).await?;
    let unread = unread_count(&mut tx).await?;
    tx.commit().await?;
    if push {
        let st = state.clone();
        let it = item.clone();
        tokio::spawn(async move {
            let r = push_item(&st, owner, &it, Some(unread)).await;
            if let Err(e) = r {
                tracing::warn!(error = format!("{e:#}"), "inbox push failed");
            }
        });
    }
    Ok(item)
}

/// Push one item to every active device of `owner`. Returns (sent, failed).
pub async fn push_item(state: &AppState, owner: Uuid, item: &InboxItem, badge: Option<i64>) -> anyhow::Result<(usize, Vec<String>)> {
    let Some(apns) = state.autonomy.apns.as_ref() else { return Ok((0, vec!["push is not configured on this server".into()])) };
    let mut tx = db::tenant_tx(&state.db, owner).await?;
    let devices = super::store::active_devices(&mut tx).await?;
    tx.commit().await?;
    let payload = apns::alert(
        &item.title,
        &item.body,
        badge,
        json!({ "inbox_id": item.id, "conversation_id": item.conversation_id, "kind": item.kind }),
    );
    let (mut sent, mut failed) = (0, Vec::new());
    for d in devices {
        if d.bundle_id != apns.topic() {
            continue;
        }
        let res = apns.send(&d.token, d.environment == "sandbox", &payload, Some(&item.id.simple().to_string()[..32])).await;
        let mut tx = db::tenant_tx(&state.db, owner).await?;
        match &res {
            Delivery::Sent => {
                sent += 1;
                super::store::device_error(&mut tx, d.id, None).await?;
            }
            Delivery::BadToken(r) => {
                failed.push(format!("{}: {r} (device disabled)", d.label));
                super::store::disable_device(&mut tx, d.id, r).await?;
            }
            Delivery::Failed(r) => {
                failed.push(format!("{}: {r}", d.label));
                super::store::device_error(&mut tx, d.id, Some(r)).await?;
            }
        }
        tx.commit().await?;
    }
    Ok((sent, failed))
}
