//! Hermes-style memory and learning loop (Phase 3).
//!
//! * [`memory`]   per-user memory entries with provenance and taint.
//! * [`skills`]   markdown skills with an append-only, content-addressed ledger.
//! * [`changes`]  every learned change becomes a card: applied (undoable) or pending.
//! * [`tools`]    the agent's `memory`, `skills_list`, `skill_view`, `skill_manage` tools.
//! * [`review`]   background review after a run, on the engine's lowest priority.
//! * [`curator`]  deterministic clean-up: dedupe, size caps, stale pruning.
//! * [`hermes`]   import of Hermes Agent memories and skills.
//!
//! Safety model (from the plan): a run is *tainted* once untrusted content
//! (web pages, search results, sandbox output, any tool not known to be clean)
//! enters its context. Learned writes from tainted contexts, scanner hits and
//! unattended edits wait for the user's approval; everything else applies at
//! once and shows a "Learned" card with Undo.
//!
//! Prompts and rules ported from Hermes Agent (MIT, Copyright (c) 2025 Nous Research).

pub mod changes;
pub mod contrast;
pub mod curator;
pub mod hermes;
pub mod memory;
pub mod privacy;
pub mod review;
pub mod scan;
pub mod skills;
pub mod tools;

#[cfg(test)]
mod tests;

use std::{
    collections::{HashMap, HashSet},
    sync::Mutex,
};

use serde::Serialize;
use serde_json::Value;
use sqlx::FromRow;
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::{db::Tx, engine::ChatMessage};

/// Settings read from the environment once.
#[derive(Debug, Clone)]
pub struct LearnConfig {
    pub enabled: bool,
    pub memory_budget_tokens: usize,
    pub skills_budget_tokens: usize,
    /// Review after this many user turns since the last review (0 = never by turns).
    pub review_every_turns: i32,
    /// …or after this many tool steps since the last review (skill-worthy work).
    pub review_every_tool_steps: i32,
    pub review_model: String,
    /// Run the curator for a user when it last ran this many days ago.
    pub curator_every_days: i64,
}

fn env_num<T: std::str::FromStr>(k: &str, d: T) -> T {
    std::env::var(k).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(d)
}

impl LearnConfig {
    pub fn from_env() -> Self {
        Self {
            enabled: std::env::var("HARNESS_LEARNING").map(|v| v != "0").unwrap_or(true),
            memory_budget_tokens: env_num("HARNESS_MEMORY_BUDGET_TOKENS", 700),
            skills_budget_tokens: env_num("HARNESS_SKILLS_BUDGET_TOKENS", 1500),
            review_every_turns: env_num("HARNESS_REVIEW_EVERY_TURNS", 4),
            review_every_tool_steps: env_num("HARNESS_REVIEW_EVERY_TOOL_STEPS", 6),
            review_model: std::env::var("HARNESS_REVIEW_MODEL").ok().filter(|v| !v.trim().is_empty()).unwrap_or_default(),
            curator_every_days: env_num("HARNESS_CURATOR_EVERY_DAYS", 7),
        }
    }
}

/// Live channel of learned cards per user (`GET /v1/learning/events`).
pub struct Hub {
    pub cfg: LearnConfig,
    chans: Mutex<HashMap<Uuid, broadcast::Sender<Value>>>,
    /// Conversations with a review in flight (one at a time each).
    reviewing: Mutex<HashSet<Uuid>>,
}

impl Default for Hub {
    fn default() -> Self {
        Self { cfg: LearnConfig::from_env(), chans: Mutex::new(HashMap::new()), reviewing: Mutex::new(HashSet::new()) }
    }
}

impl Hub {
    pub fn publish(&self, owner: Uuid, event: &str, data: Value) {
        let chans = self.chans.lock().unwrap();
        if let Some(tx) = chans.get(&owner) {
            let _ = tx.send(serde_json::json!({ "event": event, "data": data }));
        }
    }

    pub fn subscribe(&self, owner: Uuid) -> broadcast::Receiver<Value> {
        let mut chans = self.chans.lock().unwrap();
        chans.retain(|_, tx| tx.receiver_count() > 0);
        chans.entry(owner).or_insert_with(|| broadcast::channel(64).0).subscribe()
    }

    /// Claim the review slot for a conversation; false if one is already running.
    fn begin_review(&self, conversation: Uuid) -> bool {
        self.reviewing.lock().unwrap().insert(conversation)
    }

    fn end_review(&self, conversation: Uuid) {
        self.reviewing.lock().unwrap().remove(&conversation);
    }
}

// ---------- per-user settings ----------

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct Settings {
    pub memory_enabled: bool,
    pub review_enabled: bool,
    pub auto_apply: bool,
    pub last_curated_at: Option<chrono::DateTime<chrono::Utc>>,
    pub last_curator_report: Option<Value>,
}

impl Default for Settings {
    fn default() -> Self {
        Self { memory_enabled: true, review_enabled: true, auto_apply: true, last_curated_at: None, last_curator_report: None }
    }
}

pub async fn settings(tx: &mut Tx) -> sqlx::Result<Settings> {
    Ok(sqlx::query_as(
        "SELECT memory_enabled, review_enabled, auto_apply, last_curated_at, last_curator_report FROM learning_settings",
    )
    .fetch_optional(&mut **tx)
    .await?
    .unwrap_or_default())
}

pub async fn update_settings(
    tx: &mut Tx,
    owner: Uuid,
    memory_enabled: Option<bool>,
    review_enabled: Option<bool>,
    auto_apply: Option<bool>,
) -> sqlx::Result<Settings> {
    sqlx::query_as(
        "INSERT INTO learning_settings (owner_id, memory_enabled, review_enabled, auto_apply)
         VALUES ($1, coalesce($2, TRUE), coalesce($3, TRUE), coalesce($4, TRUE))
         ON CONFLICT (owner_id) DO UPDATE SET
            memory_enabled = coalesce($2, learning_settings.memory_enabled),
            review_enabled = coalesce($3, learning_settings.review_enabled),
            auto_apply = coalesce($4, learning_settings.auto_apply)
         RETURNING memory_enabled, review_enabled, auto_apply, last_curated_at, last_curator_report",
    )
    .bind(owner)
    .bind(memory_enabled)
    .bind(review_enabled)
    .bind(auto_apply)
    .fetch_one(&mut **tx)
    .await
}

// ---------- taint ----------

/// Tools whose output is the platform's own data, not outside content.
pub fn is_clean_tool(name: &str) -> bool {
    matches!(name, "memory" | "skills_list" | "skill_view" | "skill_manage" | "write_file")
}

/// Reasons the stored conversation is already tainted (tools used in earlier turns).
pub async fn conversation_taint(tx: &mut Tx, conversation_id: Uuid) -> sqlx::Result<Vec<String>> {
    let rows: Vec<Value> = sqlx::query_scalar(
        "SELECT tool_calls FROM messages WHERE conversation_id = $1 AND tool_calls IS NOT NULL",
    )
    .bind(conversation_id)
    .fetch_all(&mut **tx)
    .await?;
    let stored: Option<Value> = sqlx::query_scalar("SELECT learning_context_taint FROM conversations WHERE id = $1")
        .bind(conversation_id).fetch_optional(&mut **tx).await?;
    let mut reasons: Vec<String> = stored.and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default();
    for v in rows {
        for c in v.as_array().into_iter().flatten() {
            if let Some(n) = c["name"].as_str() {
                if !is_clean_tool(n) {
                    let r = format!("{n} in this conversation");
                    if !reasons.contains(&r) {
                        reasons.push(r);
                    }
                }
            }
        }
    }
    Ok(reasons)
}

pub async fn private_context(tx: &mut Tx, conversation: Uuid) -> sqlx::Result<bool> {
    Ok(sqlx::query_scalar("SELECT learning_private_context FROM conversations WHERE id = $1")
        .bind(conversation).fetch_optional(&mut **tx).await?.unwrap_or(false))
}

pub async fn record_context(tx: &mut Tx, conversation: Uuid, reasons: &[String], private: bool) -> sqlx::Result<()> {
    sqlx::query("UPDATE conversations SET learning_context_taint = (SELECT coalesce(jsonb_agg(DISTINCT reason), '[]') FROM jsonb_array_elements(learning_context_taint || $2::jsonb) reason), learning_private_context = learning_private_context OR $3 WHERE id = $1")
        .bind(conversation).bind(serde_json::json!(reasons)).bind(private).execute(&mut **tx).await?;
    Ok(())
}

// ---------- per-run context ----------

/// What the learning loop knows about one run while it executes.
#[derive(Debug, Clone, Default)]
pub struct RunLearning {
    pub enabled: bool,
    pub owner: Uuid,
    pub conversation_id: Uuid,
    pub run_id: Uuid,
    pub tainted: bool,
    pub taint_reasons: Vec<String>,
    /// Private-boundary context is never sent to unattended background review.
    pub private_context: bool,
    /// Skills the agent has read this run (read-before-write guard).
    pub viewed_skills: HashSet<String>,
    /// Skills whose body was loaded into the prompt.
    pub loaded_skills: Vec<String>,
    pub tool_steps: i32,
    /// This is the background review, not a live chat (unattended).
    pub review: bool,
    /// This is a scheduled job or one of its children, not an interactive chat.
    pub unattended: bool,
    /// The user wants review writes approved by hand.
    pub require_approval: bool,
}

impl RunLearning {
    /// Record that a tool ran; anything not known to be clean taints the run.
    pub fn observe_tool(&mut self, name: &str) {
        self.tool_steps += 1;
        if !is_clean_tool(name) {
            self.tainted = true;
            let r = format!("{name} output");
            if !self.taint_reasons.contains(&r) {
                self.taint_reasons.push(r);
            }
        }
    }
}

/// Build the learning part of the system prompt (memory + skills) and the run context.
/// Called once at the start of a run; the prompt stays frozen for the whole run.
pub async fn prepare(
    db: &sqlx::PgPool,
    hub: &Hub,
    owner: Uuid,
    conversation_id: Uuid,
    run_id: Uuid,
    history: &mut Vec<ChatMessage>,
) -> RunLearning {
    let mut rl = RunLearning { owner, conversation_id, run_id, ..Default::default() };
    if !hub.cfg.enabled {
        return rl;
    }
    let res: anyhow::Result<()> = async {
        let mut tx = crate::db::tenant_tx(db, owner).await?;
        let st = settings(&mut tx).await?;
        if !st.memory_enabled {
            tx.commit().await?;
            return Ok(());
        }
        rl.enabled = true;
        rl.taint_reasons = conversation_taint(&mut tx, conversation_id).await?;
        rl.private_context = private_context(&mut tx, conversation_id).await?
            || history.iter().any(|message| privacy::has_private_boundary(&message.content));
        if rl.private_context && !rl.taint_reasons.iter().any(|reason| reason == "private-boundary context") {
            rl.taint_reasons.push("private-boundary context".into());
        }
        rl.tainted = !rl.taint_reasons.is_empty();

        // Relevance query: the latest user message, plus a little of the one before.
        let mut users = history.iter().rev().filter(|m| m.role == "user");
        let mut query = users.next().map(|m| m.content.clone()).unwrap_or_default();
        if let Some(prev) = users.next() {
            query.push(' ');
            query.extend(prev.content.chars().take(300));
        }

        let entries = memory::ranked(&mut tx, &query).await?;
        let (mem_text, used) = memory::render(&entries, hub.cfg.memory_budget_tokens);
        if entries.iter().any(|entry| used.contains(&entry.id) && (entry.tainted || entry.source_capture_id.is_some())) {
            rl.taint_reasons.push("untrusted saved memory in context".into());
        }
        rl.private_context |= privacy::has_private_boundary(&mem_text);
        rl.tainted = rl.private_context || !rl.taint_reasons.is_empty();
        record_context(&mut tx, conversation_id, &rl.taint_reasons, rl.private_context).await?;
        memory::mark_used(&mut tx, &used).await?;

        let (skill_text, loaded, loaded_ids) = skills_section(&mut tx, &query, hub.cfg.skills_budget_tokens, conversation_id).await?;
        skills::mark_used(&mut tx, &loaded_ids).await?;
        rl.loaded_skills = loaded.clone();
        rl.viewed_skills.extend(loaded);
        tx.commit().await?;

        let mut section = String::new();
        for part in [mem_text, skill_text] {
            if !part.is_empty() {
                if !section.is_empty() {
                    section.push('\n');
                }
                section.push_str(&part);
            }
        }
        if !section.is_empty() {
            match history.first_mut().filter(|m| m.role == "system") {
                Some(sys) => {
                    sys.content.push_str("\n\n");
                    sys.content.push_str(&section);
                }
                None => history.insert(0, ChatMessage::new("system", section)),
            }
        }
        Ok(())
    }
    .await;
    if let Err(e) = res {
        tracing::warn!(error = format!("{e:#}"), "learning context unavailable for this run");
        rl.enabled = false;
    }
    rl
}

/// Skill index (most relevant first) plus the full text of the skills that match best.
async fn skills_section(tx: &mut Tx, query: &str, budget_tokens: usize, conversation_id: Uuid) -> sqlx::Result<(String, Vec<String>, Vec<Uuid>)> {
    let ranked = skills::ranked(tx, query, 25, conversation_id).await?;
    if ranked.is_empty() {
        return Ok((String::new(), vec![], vec![]));
    }
    let budget = budget_tokens * 4;
    let mut s = String::from(
        "# Skills\nSaved procedures. Before a task one of these covers, read it with `skill_view` and follow it. \
         After finishing a non-trivial task, use `skill_manage` to save or improve the procedure.\n",
    );
    // Full text for the best matches: a trigger phrase hit, or a clearly relevant rank.
    let mut loaded = Vec::new();
    let mut loaded_ids = Vec::new();
    let mut bodies = String::new();
    for (sk, rank) in ranked.iter().take(3) {
        if !(skills::trigger_hit(sk, query) || *rank >= 0.3) {
            continue;
        }
        let block = format!("\n## Skill: {}\n{}\n", sk.name, sk.body.trim());
        if s.len() + bodies.len() + block.len() > budget {
            continue;
        }
        bodies.push_str(&block);
        loaded.push(sk.name.clone());
        loaded_ids.push(sk.id);
    }
    s.push_str("\nAvailable skills:\n");
    for (sk, _) in &ranked {
        let line = format!("- {}: {}\n", sk.name, sk.description.chars().take(200).collect::<String>());
        if s.len() + bodies.len() + line.len() > budget {
            break;
        }
        s.push_str(&line);
    }
    if !bodies.is_empty() {
        s.push_str("\nLoaded because they match this request:\n");
        s.push_str(&bodies);
    }
    Ok((s, loaded, loaded_ids))
}

/// Run end hook: count the turn, and start a background review when due.
pub fn after_run(state: crate::AppState, rl: RunLearning, status: &str) {
    if !rl.enabled || rl.private_context || status != "done" {
        return;
    }
    tokio::spawn(async move {
        if let Err(e) = review::maybe_review(&state, &rl).await {
            tracing::warn!(error = format!("{e:#}"), conversation = %rl.conversation_id, "background review failed");
        }
    });
}

/// Start the curator loop (checks hourly; curates each user every `curator_every_days`).
pub fn spawn_curator(state: crate::AppState) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(3600));
        loop {
            tick.tick().await;
            if let Err(e) = curator::run_due(&state).await {
                tracing::warn!(error = format!("{e:#}"), "curator sweep failed");
            }
        }
    });
}
