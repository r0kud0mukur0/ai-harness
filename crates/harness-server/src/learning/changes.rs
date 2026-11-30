//! Learned changes and their cards.
//!
//! Every write the learning loop makes (the agent's `memory`/`skill_manage`
//! tools, the background review, the Hermes import) goes through
//! [`apply_or_stage`]. It either applies the change at once and records an
//! `applied` card with enough information to undo it, or stores it as a
//! `pending` card for the user to approve. Tainted sources, scanner hits and
//! unattended edits/removals are always staged.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::FromRow;
use uuid::Uuid;

use super::{memory, scan, skills};
use crate::db::{Tx, new_id};

/// One proposed change, stored verbatim as a card's `proposal`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Change {
    MemoryAdd { store: String, content: String },
    MemoryReplace { id: Uuid, store: String, old: String, new: String },
    MemoryRemove { id: Uuid, store: String, content: String },
    /// Create or update a skill so it matches `snapshot`. `action` is the ledger verb.
    SkillUpsert { action: String, snapshot: skills::Snapshot, #[serde(default)] files: Vec<(String, String)> },
    SkillDelete { name: String },
}

impl Change {
    pub fn kind(&self) -> &'static str {
        match self {
            Change::MemoryAdd { .. } | Change::MemoryReplace { .. } | Change::MemoryRemove { .. } => "memory",
            _ => "skill",
        }
    }

    pub fn action(&self) -> String {
        match self {
            Change::MemoryAdd { .. } => "add".into(),
            Change::MemoryReplace { .. } => "replace".into(),
            Change::MemoryRemove { .. } => "remove".into(),
            Change::SkillUpsert { action, .. } => action.clone(),
            Change::SkillDelete { .. } => "delete".into(),
        }
    }

    pub fn summary(&self) -> String {
        let clip = |s: &str| {
            let c: String = s.chars().take(140).collect();
            if c.len() < s.len() { format!("{c}…") } else { c }
        };
        match self {
            Change::MemoryAdd { store, content } => {
                format!("{}: {}", if store == "user" { "About you" } else { "Remembered" }, clip(content))
            }
            Change::MemoryReplace { new, .. } => format!("Updated memory: {}", clip(new)),
            Change::MemoryRemove { content, .. } => format!("Removed (undoable): {}", clip(content)),
            Change::SkillUpsert { action, snapshot, .. } => match action.as_str() {
                "create" => format!("New skill “{}”: {}", snapshot.name, clip(&snapshot.description)),
                _ => format!("Improved skill “{}”", snapshot.name),
            },
            Change::SkillDelete { name } => format!("Deleted skill “{name}”"),
        }
    }

    /// Text the threat scanner should look at.
    fn scan_text(&self) -> String {
        match self {
            Change::MemoryAdd { content, .. } => content.clone(),
            Change::MemoryReplace { new, .. } => new.clone(),
            Change::MemoryRemove { .. } | Change::SkillDelete { .. } => String::new(),
            Change::SkillUpsert { snapshot, files, .. } => {
                let mut t = format!("{}\n{}\n{}", snapshot.description, snapshot.triggers.join(" "), snapshot.body);
                for (_, c) in files {
                    t.push('\n');
                    t.push_str(c);
                }
                t
            }
        }
    }

    fn skill_name(&self) -> Option<String> {
        match self {
            Change::SkillUpsert { snapshot, .. } => Some(snapshot.name.clone()),
            Change::SkillDelete { name } => Some(name.clone()),
            _ => None,
        }
    }

    /// What an unattended fork may never apply on its own (Hermes: memory patch/remove,
    /// skill deletes). Skill patches from a clean review do apply, ledgered and undoable.
    fn is_destructive(&self) -> bool {
        matches!(self, Change::MemoryReplace { .. } | Change::MemoryRemove { .. } | Change::SkillDelete { .. })
            || matches!(self, Change::SkillUpsert { action, .. } if action == "remove_file")
    }
}

/// Where a change comes from.
#[derive(Debug, Clone, Default)]
pub struct Source {
    /// agent | review | curator | import
    pub origin: &'static str,
    pub conversation_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
    pub capture_id: Option<Uuid>,
    pub feedback_id: Option<Uuid>,
    pub tainted: bool,
    pub taint_reasons: Vec<String>,
    /// The user is not watching (background review): edits and removals wait for approval.
    pub unattended: bool,
    /// The user's settings say review writes always need approval.
    pub require_approval: bool,
    /// The user approved this change themselves (agent-only guards do not apply).
    pub by_user: bool,
}

/// `origin` strings as `&'static str`, for cards read back from the database.
pub fn static_origin(o: &str) -> &'static str {
    match o {
        "review" => "review",
        "curator" => "curator",
        "import" => "import",
        "user" => "user",
        _ => "agent",
    }
}

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct Card {
    pub id: Uuid,
    pub kind: String,
    pub action: String,
    pub status: String,
    pub origin: String,
    pub summary: String,
    pub proposal: Value,
    pub memory_id: Option<Uuid>,
    pub skill_name: Option<String>,
    pub ledger_id: Option<Uuid>,
    pub conversation_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
    pub source_capture_id: Option<Uuid>,
    pub source_feedback_id: Option<Uuid>,
    pub tainted: bool,
    pub taint_reasons: Value,
    pub created_at: DateTime<Utc>,
    pub decided_at: Option<DateTime<Utc>>,
}

pub const COLS: &str = "id, kind, action, status, origin, summary, proposal, memory_id, skill_name, ledger_id, \
                    conversation_id, run_id, source_capture_id, source_feedback_id, tainted, taint_reasons, created_at, decided_at";

pub async fn get(tx: &mut Tx, id: Uuid) -> sqlx::Result<Card> {
    sqlx::query_as(&format!("SELECT {COLS} FROM learning_events WHERE id = $1")).bind(id).fetch_one(&mut **tx).await
}

/// After a ledger rollback of `skill_name` to before `since`: the applied cards
/// for that change and every later one no longer describe what is there, so
/// they are marked undone (they could not be undone on their own any more).
pub async fn supersede_skill_cards(tx: &mut Tx, skill_name: &str, since: DateTime<Utc>) -> sqlx::Result<Vec<Card>> {
    sqlx::query_as(&format!(
        "UPDATE learning_events SET status = 'undone', decided_at = now()
         WHERE status = 'applied' AND kind = 'skill'
           AND ledger_id IN (SELECT id FROM skill_ledger WHERE skill_name = $1 AND created_at >= $2)
         RETURNING {COLS}"
    ))
    .bind(skill_name)
    .bind(since)
    .fetch_all(&mut **tx)
    .await
}

pub async fn list(tx: &mut Tx, status: Option<&str>, conversation_id: Option<Uuid>, limit: i64) -> sqlx::Result<Vec<Card>> {
    sqlx::query_as(&format!(
        "SELECT {COLS} FROM learning_events
         WHERE ($1::text IS NULL OR status = $1) AND ($2::uuid IS NULL OR conversation_id = $2)
         ORDER BY created_at DESC LIMIT $3"
    ))
    .bind(status)
    .bind(conversation_id)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await
}

/// Outcome of executing a change.
struct Applied {
    undo: Value,
    memory_id: Option<Uuid>,
    ledger_id: Option<Uuid>,
}

fn skill_actor(src: &Source, card_id: Uuid) -> skills::Actor {
    skills::Actor {
        kind: match src.origin {
            "review" => "review",
            "curator" => "curator",
            "import" => "import",
            "user" => "user",
            _ => "agent",
        },
        evidence: json!({ "card_id": card_id, "conversation_id": src.conversation_id, "run_id": src.run_id,
                          "tainted": src.tainted, "taint_reasons": src.taint_reasons }),
    }
}

/// Refuse what the guards forbid, whoever approves it.
pub async fn check_guards(tx: &mut Tx, change: &Change, src: &Source) -> anyhow::Result<()> {
    let reference = match change {
        Change::MemoryReplace { id, store, old, .. } => Some((id, store, old)),
        Change::MemoryRemove { id, store, content } => Some((id, store, content)),
        _ => None,
    };
    if let Some((id, store, content)) = reference {
        let entry = memory::get(tx, *id).await?;
        if entry.status != "active" || entry.store != *store || entry.content != *content {
            anyhow::bail!("memory changed since this proposal; review the current entry first");
        }
    }
    if let Some(name) = change.skill_name() {
        if let Some(s) = skills::get_by_name(tx, &name).await? {
            let by_user = src.by_user || src.origin == "user";
            if s.locked && !by_user {
                anyhow::bail!("skill “{name}” is locked; only the user can change it");
            }
            if s.pinned && !by_user && matches!(change, Change::SkillDelete { .. }) {
                anyhow::bail!("skill “{name}” is pinned and cannot be deleted");
            }
        } else if matches!(change, Change::SkillDelete { .. }) {
            anyhow::bail!("there is no skill named “{name}”");
        }
    }
    Ok(())
}

async fn execute(tx: &mut Tx, owner: Uuid, change: &Change, src: &Source, card_id: Uuid) -> anyhow::Result<Applied> {
    check_guards(tx, change, src).await?;
    let prov = memory::Provenance {
        origin: match src.origin {
            "review" => "review",
            "import" => "import",
            "curator" => "curator",
            "user" => "user",
            _ => "agent",
        },
        conversation_id: src.conversation_id,
        run_id: src.run_id,
        capture_id: src.capture_id,
        feedback_id: src.feedback_id,
        tainted: src.tainted,
        taint_reasons: src.taint_reasons.clone(),
    };
    Ok(match change {
        Change::MemoryAdd { store, content } => {
            if !memory::valid_store(store) {
                anyhow::bail!("store must be \"memory\" or \"user\"");
            }
            let content = memory::clean(content).map_err(anyhow::Error::msg)?;
            if let Some(d) = memory::find_duplicate(tx, store, &content).await? {
                anyhow::bail!("already remembered: {}", d.content);
            }
            let e = memory::insert(tx, owner, store, &content, &prov).await?;
            if let Some(capture_id) = src.capture_id {
                let capture = crate::lifeos::capture::get(tx, capture_id).await?;
                memory::set_validity(tx, e.id, capture.valid_from, capture.valid_until).await?;
            }
            Applied { undo: json!({ "op": "set_status", "id": e.id, "status": "removed" }), memory_id: Some(e.id), ledger_id: None }
        }
        Change::MemoryReplace { id, new, .. } => {
            let e = memory::get(tx, *id).await?;
            if e.status != "active" {
                anyhow::bail!("that memory entry is no longer active");
            }
            let new = memory::clean(new).map_err(anyhow::Error::msg)?;
            memory::set_content(tx, *id, &new).await?;
            Applied { undo: json!({ "op": "set_content", "id": id, "content": e.content }), memory_id: Some(*id), ledger_id: None }
        }
        Change::MemoryRemove { id, .. } => {
            let e = memory::get(tx, *id).await?;
            memory::set_status(tx, *id, "removed").await?;
            Applied { undo: json!({ "op": "set_status", "id": id, "status": e.status }), memory_id: Some(*id), ledger_id: None }
        }
        Change::SkillUpsert { action, snapshot, files } => {
            let mut snap = snapshot.clone();
            for (path, content) in files {
                let h = skills::put_blob(tx, owner, content).await?;
                snap.files.insert(path.clone(), h);
            }
            let (_, lid) = skills::apply_snapshot(
                tx,
                owner,
                &snap,
                &skill_actor(src, card_id),
                action,
                src.origin_for_skill(),
                src.tainted,
                src.conversation_id,
            )
            .await?;
            Applied { undo: json!({ "op": "rollback", "ledger_id": lid }), memory_id: None, ledger_id: Some(lid) }
        }
        Change::SkillDelete { name } => {
            let s = skills::get_by_name(tx, name).await?.ok_or_else(|| anyhow::anyhow!("no skill named {name}"))?;
            let lid = skills::delete(tx, owner, &s, &skill_actor(src, card_id)).await?;
            Applied { undo: json!({ "op": "rollback", "ledger_id": lid }), memory_id: None, ledger_id: Some(lid) }
        }
    })
}

impl Source {
    fn origin_for_skill(&self) -> &'static str {
        match self.origin {
            "review" => "review",
            "import" => "import",
            "user" => "user",
            _ => "agent",
        }
    }
}

/// Result for the caller: the card, and whether it went live.
pub struct Outcome {
    pub card: Card,
    pub applied: bool,
    pub flags: Vec<String>,
}

/// Apply `change` now, or stage it for approval, and record its card.
/// Errors (bad input, guard refusals, duplicates) leave nothing behind.
pub async fn apply_or_stage(tx: &mut Tx, owner: Uuid, change: Change, src: &Source) -> anyhow::Result<Outcome> {
    memory::lock_changes(tx).await?;
    check_guards(tx, &change, src).await?;
    let flags = scan::scan(&change.scan_text());
    let mut reasons = src.taint_reasons.clone();
    reasons.extend(flags.iter().map(|f| format!("scanner: {f}")));
    let stage = src.tainted || !flags.is_empty() || src.require_approval || (src.unattended && change.is_destructive());
    let id = new_id();
    let (status, applied) = if stage {
        // Validate the change now so the user is not asked to approve something impossible.
        if let Change::MemoryAdd { store, content } = &change {
            if !memory::valid_store(store) {
                anyhow::bail!("store must be \"memory\" or \"user\"");
            }
            let c = memory::clean(content).map_err(anyhow::Error::msg)?;
            if memory::find_duplicate(tx, store, &c).await?.is_some() {
                anyhow::bail!("already remembered");
            }
        }
        ("pending", None)
    } else {
        // A savepoint keeps a failed apply from poisoning the caller's transaction.
        sqlx::query("SAVEPOINT learn_apply").execute(&mut **tx).await?;
        match execute(tx, owner, &change, src, id).await {
            Ok(a) => {
                sqlx::query("RELEASE SAVEPOINT learn_apply").execute(&mut **tx).await?;
                ("applied", Some(a))
            }
            Err(e) => {
                sqlx::query("ROLLBACK TO SAVEPOINT learn_apply").execute(&mut **tx).await?;
                return Err(e);
            }
        }
    };
    let memory_id = match (&applied, &change) {
        (Some(a), _) => a.memory_id,
        (None, Change::MemoryReplace { id, .. } | Change::MemoryRemove { id, .. }) => Some(*id),
        _ => None,
    };
    let card: Card = sqlx::query_as(&format!(
        "INSERT INTO learning_events (id, owner_id, kind, action, status, origin, summary, proposal, undo, memory_id,
                                      skill_name, ledger_id, conversation_id, run_id, source_capture_id, source_feedback_id,
                                      tainted, taint_reasons, decided_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18,
                 CASE WHEN $5 = 'applied' THEN now() END)
         RETURNING {COLS}"
    ))
    .bind(id)
    .bind(owner)
    .bind(change.kind())
    .bind(change.action())
    .bind(status)
    .bind(match src.origin {
        "review" => "review",
        "curator" => "curator",
        "import" => "import",
        _ => "agent",
    })
    .bind(change.summary())
    .bind(serde_json::to_value(&change)?)
    .bind(applied.as_ref().map(|a| a.undo.clone()).unwrap_or(json!({})))
    .bind(memory_id)
    .bind(change.skill_name())
    .bind(applied.as_ref().and_then(|a| a.ledger_id))
    .bind(src.conversation_id)
    .bind(src.run_id)
    .bind(src.capture_id)
    .bind(src.feedback_id)
    .bind(src.tainted || !flags.is_empty())
    .bind(json!(reasons))
    .fetch_one(&mut **tx)
    .await?;
    Ok(Outcome { card, applied: applied.is_some(), flags })
}

/// The user approves a pending card: run it now. Guards that protect against
/// the agent (locked, pinned) do not apply, since the user decided.
pub async fn approve(tx: &mut Tx, owner: Uuid, id: Uuid) -> anyhow::Result<Card> {
    memory::lock_changes(tx).await?;
    let card = get(tx, id).await?;
    if card.status != "pending" {
        anyhow::bail!("this card is already {}", card.status);
    }
    let change: Change = serde_json::from_value(card.proposal.clone())?;
    let src = Source {
        origin: static_origin(&card.origin),
        by_user: true,
        conversation_id: card.conversation_id,
        run_id: card.run_id,
        capture_id: card.source_capture_id,
        feedback_id: card.source_feedback_id,
        tainted: card.tainted,
        taint_reasons: serde_json::from_value(card.taint_reasons.clone()).unwrap_or_default(),
        ..Default::default()
    };
    let a = execute(tx, owner, &change, &src, id).await?;
    Ok(sqlx::query_as(&format!(
        "UPDATE learning_events SET status = 'applied', undo = $2, memory_id = coalesce($3, memory_id), ledger_id = $4,
                decided_at = now() WHERE id = $1 RETURNING {COLS}"
    ))
    .bind(id)
    .bind(a.undo)
    .bind(a.memory_id)
    .bind(a.ledger_id)
    .fetch_one(&mut **tx)
    .await?)
}

pub async fn reject(tx: &mut Tx, id: Uuid) -> anyhow::Result<Card> {
    let card = get(tx, id).await?;
    if card.status != "pending" {
        anyhow::bail!("this card is already {}", card.status);
    }
    Ok(set_status(tx, id, "rejected").await?)
}

async fn set_status(tx: &mut Tx, id: Uuid, status: &str) -> sqlx::Result<Card> {
    sqlx::query_as(&format!("UPDATE learning_events SET status = $2, decided_at = now() WHERE id = $1 RETURNING {COLS}"))
        .bind(id)
        .bind(status)
        .fetch_one(&mut **tx)
        .await
}

/// Reverse an applied card.
pub async fn undo(tx: &mut Tx, owner: Uuid, id: Uuid) -> anyhow::Result<Card> {
    memory::lock_changes(tx).await?;
    let undo: (String, Value) = sqlx::query_as("SELECT status, undo FROM learning_events WHERE id = $1").bind(id).fetch_one(&mut **tx).await?;
    if undo.0 != "applied" {
        anyhow::bail!("only applied changes can be undone (this one is {})", undo.0);
    }
    let u = undo.1;
    let uid = |k: &str| u[k].as_str().and_then(|s| s.parse::<Uuid>().ok()).ok_or_else(|| anyhow::anyhow!("bad undo record"));
    match u["op"].as_str().unwrap_or("") {
        "set_status" => {
            memory::set_status(tx, uid("id")?, u["status"].as_str().unwrap_or("active")).await?;
        }
        "set_content" => {
            memory::set_content(tx, uid("id")?, u["content"].as_str().unwrap_or("")).await?;
        }
        "rollback" => {
            skills::rollback(tx, owner, uid("ledger_id")?, &skills::Actor { kind: "user", evidence: json!({ "undo_card": id }) }).await?;
        }
        other => anyhow::bail!("cannot undo {other:?}"),
    }
    Ok(set_status(tx, id, "undone").await?)
}

/// Pending cards older than `days` expire (curator).
pub async fn expire_pending(tx: &mut Tx, days: i32) -> sqlx::Result<u64> {
    Ok(sqlx::query(
        "UPDATE learning_events SET status = 'expired', decided_at = now()
         WHERE status = 'pending' AND created_at < now() - make_interval(days => $1)",
    )
    .bind(days)
    .execute(&mut **tx)
    .await?
    .rows_affected())
}
