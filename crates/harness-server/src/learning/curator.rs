//! Deterministic curator (no LLM): keeps each user's memory and skills tidy.
//!
//! Skills follow Hermes's lifecycle (MIT, (c) 2025 Nous Research): only
//! skills the learning loop created (origin agent/review) are curated; pinned
//! and locked ones are skipped; no activity for 14 days marks a skill stale,
//! 30 days archives it, and any use reactivates it. Every transition is ledgered.
//!
//! Memory gets what Hermes does on load plus caps, since entries here are
//! selected by relevance rather than dumped whole into the prompt:
//! exact and contained duplicates are archived, each store is held under a
//! character cap (least recently used agent-written entries go first),
//! soft-removed entries are purged after 30 days and pending cards expire
//! after 14 days.

use chrono::{Duration, Utc};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{changes, memory, skills};
use crate::{AppState, db};

pub const STALE_AFTER_DAYS: i64 = 14;
pub const ARCHIVE_AFTER_DAYS: i64 = 30;
pub const PURGE_REMOVED_AFTER_DAYS: i32 = 30;
pub const EXPIRE_PENDING_AFTER_DAYS: i32 = 14;
/// Character caps per store (the injected slice is budgeted separately).
pub const USER_CAP_CHARS: usize = 6_000;
pub const MEMORY_CAP_CHARS: usize = 24_000;

/// Curate every user whose last run is older than the configured interval.
pub async fn run_due(state: &AppState) -> anyhow::Result<()> {
    let mut tx = db::system_tx(&state.db).await?;
    let owners: Vec<Uuid> = sqlx::query_scalar(
        "SELECT owner_id FROM memory_entries UNION SELECT owner_id FROM skills UNION SELECT owner_id FROM learning_settings",
    )
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let every = Duration::days(state.learning.cfg.curator_every_days.max(1));
    for owner in owners {
        let mut tx = db::tenant_tx(&state.db, owner).await?;
        let last: Option<chrono::DateTime<Utc>> =
            sqlx::query_scalar("SELECT last_curated_at FROM learning_settings").fetch_optional(&mut *tx).await?.flatten();
        tx.commit().await?;
        match last {
            Some(t) if Utc::now() - t < every => continue,
            // First sighting: start the clock instead of curating straight away (as Hermes does).
            None => {
                let mut tx = db::tenant_tx(&state.db, owner).await?;
                sqlx::query(
                    "INSERT INTO learning_settings (owner_id, last_curated_at) VALUES ($1, now())
                     ON CONFLICT (owner_id) DO UPDATE SET last_curated_at = coalesce(learning_settings.last_curated_at, now())",
                )
                .bind(owner)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                continue;
            }
            _ => {}
        }
        if let Err(e) = curate_user(&state.db, owner).await {
            tracing::warn!(%owner, error = format!("{e:#}"), "curator failed for user");
        }
    }
    Ok(())
}

/// One curator pass for one user, in one transaction. Returns the report.
pub async fn curate_user(db: &sqlx::PgPool, owner: Uuid) -> anyhow::Result<Value> {
    let mut tx = db::tenant_tx(db, owner).await?;
    let now = Utc::now();
    let actor = skills::Actor { kind: "curator", evidence: json!({ "run_at": now }) };

    // ---- skills
    let (mut marked_stale, mut archived, mut reactivated, mut checked) = (Vec::new(), Vec::new(), Vec::new(), 0);
    for s in skills::list(&mut tx, false).await? {
        if s.pinned || s.locked || !(s.origin == "agent" || s.origin == "review") {
            continue;
        }
        checked += 1;
        let anchor = s.last_used_at.unwrap_or(s.created_at).max(s.updated_at);
        let age = now - anchor;
        if age >= Duration::days(ARCHIVE_AFTER_DAYS) {
            skills::set_flag(&mut tx, owner, &s, &actor, "archive").await?;
            archived.push(s.name.clone());
        } else if age >= Duration::days(STALE_AFTER_DAYS) && s.state == "active" {
            skills::set_flag(&mut tx, owner, &s, &actor, "stale").await?;
            marked_stale.push(s.name.clone());
        } else if age < Duration::days(STALE_AFTER_DAYS) && s.state == "stale" {
            skills::set_flag(&mut tx, owner, &s, &actor, "restore").await?;
            reactivated.push(s.name.clone());
        }
    }
    let oversized: Vec<String> = skills::list(&mut tx, false)
        .await?
        .into_iter()
        .filter(|s| s.body.chars().count() > 24_000)
        .map(|s| s.name)
        .collect();

    // ---- memory: duplicates
    let mut deduped = Vec::new();
    for store in ["user", "memory"] {
        let mut entries = memory::active_valid(&mut tx, Some(store), None).await?;
        // Keep the most used / oldest of each group.
        entries.sort_by(|a, b| b.use_count.cmp(&a.use_count).then(a.created_at.cmp(&b.created_at)));
        let mut kept: Vec<(String, Uuid)> = Vec::new();
        for e in entries {
            let n = memory::norm(&e.content);
            let dup = kept.iter().find(|(k, _)| {
                memory::similar(k, &n) || (n.len() >= 16 && k.contains(n.as_str())) || (k.len() >= 16 && n.contains(k.as_str()) && k.len() * 10 >= n.len() * 9)
            });
            match dup {
                Some((_, keep)) => {
                    memory::set_status(&mut tx, e.id, "archived").await?;
                    deduped.push(json!({ "archived": e.id, "content": e.content, "kept": keep }));
                }
                None => kept.push((n, e.id)),
            }
        }
    }

    // ---- memory: size caps (agent-written, least recently used first; the user's own entries last)
    let mut capped = Vec::new();
    for (store, cap) in [("user", USER_CAP_CHARS), ("memory", MEMORY_CAP_CHARS)] {
        let mut entries = memory::active_valid(&mut tx, Some(store), None).await?;
        let mut total: usize = entries.iter().map(|e| e.content.chars().count()).sum();
        if total <= cap {
            continue;
        }
        entries.sort_by_key(|e| (e.origin == "user", e.last_used_at.unwrap_or(e.created_at)));
        for e in entries {
            if total <= cap {
                break;
            }
            total -= e.content.chars().count();
            memory::set_status(&mut tx, e.id, "archived").await?;
            capped.push(json!({ "archived": e.id, "store": store, "content": e.content }));
        }
    }

    // ---- purge and expire
    let purged = sqlx::query(
        "DELETE FROM memory_entries WHERE status = 'removed' AND updated_at < now() - make_interval(days => $1)",
    )
    .bind(PURGE_REMOVED_AFTER_DAYS)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let expired = changes::expire_pending(&mut tx, EXPIRE_PENDING_AFTER_DAYS).await?;

    let report = json!({
        "ran_at": now,
        "skills": { "checked": checked, "marked_stale": marked_stale, "archived": archived, "reactivated": reactivated, "oversized": oversized },
        "memory": { "deduplicated": deduped, "capped": capped, "purged_removed": purged },
        "cards": { "expired_pending": expired },
    });
    sqlx::query(
        "INSERT INTO learning_settings (owner_id, last_curated_at, last_curator_report) VALUES ($1, now(), $2)
         ON CONFLICT (owner_id) DO UPDATE SET last_curated_at = now(), last_curator_report = $2",
    )
    .bind(owner)
    .bind(&report)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(report)
}
