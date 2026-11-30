//! Advisor: an opt-in, user-configured second opinion.
//!
//! The user picks one of the engine's discovered models as their advisor and
//! can then ask for a read-only review of a specific message. A review is a
//! single, bounded, non-streaming engine call (no tools, no run, no memory
//! writes) on the engine's lowest priority class, so foreground chat preempts
//! it. The answer is stored in `advisor_reviews` with the exact model id and
//! the exact message/run revision it looked at — it never edits the
//! conversation, never becomes a message itself, and can therefore never be
//! reviewed again (no recursive advisor loop). If the chosen model is missing
//! from the engine's model list the review fails clearly; there is no silent
//! fallback to another (possibly paid) model.

use std::{
    collections::HashSet,
    sync::Mutex,
    time::Duration,
};

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::FromRow;
use tokio::time::Instant;
use uuid::Uuid;

use crate::{
    AppState, db,
    db::Tx,
    engine::{ChatMessage, Engine},
    engine_sched::Priority,
};

/// Input clipping bounds for the review prompt (≈4 chars per token).
const QUESTION_CHARS: usize = 3_000;
const ANSWER_CHARS: usize = 8_000;
/// One review may occupy the (preemptible) engine lane at most this long.
const REVIEW_DEADLINE: Duration = Duration::from_secs(120);
/// After a preemption, let the foreground burst settle before retrying.
const PREEMPT_SETTLE: Duration = Duration::from_secs(1);

/// One in-flight review per user (a calls bound, on top of the daily cap).
#[derive(Default)]
pub struct Hub {
    reviewing: Mutex<HashSet<Uuid>>,
}

impl Hub {
    /// Claim the review slot for a user; false while one is already running.
    fn begin(&self, owner: Uuid) -> bool {
        self.reviewing.lock().unwrap().insert(owner)
    }

    fn end(&self, owner: Uuid) {
        self.reviewing.lock().unwrap().remove(&owner);
    }
}

/// Why a review could not start or finish. The API maps each to a clear answer.
#[derive(Debug, thiserror::Error)]
pub enum AdvisorError {
    #[error("the advisor is off; enable it and choose a model in Settings")]
    Off,
    #[error("no advisor model chosen yet; pick one of the discovered models in Settings")]
    NoModel,
    #[error("advisor model {0:?} is not in the engine's discovered models; choose another in Settings (no automatic fallback)")]
    Unavailable(String),
    #[error("an advisor review is already running; wait for it to finish")]
    Busy,
    #[error("daily advisor review limit reached ({0}); raise it in Settings or try again tomorrow")]
    DailyCap(u32),
    #[error("not found")]
    NotFound,
    #[error("{0}")]
    Engine(#[from] anyhow::Error),
}

impl From<sqlx::Error> for AdvisorError {
    fn from(e: sqlx::Error) -> Self {
        match e {
            sqlx::Error::RowNotFound => AdvisorError::NotFound,
            other => AdvisorError::Engine(other.into()),
        }
    }
}

// ---------- per-user settings ----------

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct Settings {
    pub enabled: bool,
    pub model: Option<String>,
    pub max_tokens: i32,
    pub max_reviews_per_day: i32,
    pub updated_at: Option<DateTime<Utc>>,
}

impl Default for Settings {
    fn default() -> Self {
        Self { enabled: false, model: None, max_tokens: 2048, max_reviews_per_day: 20, updated_at: None }
    }
}

pub async fn settings(tx: &mut Tx) -> sqlx::Result<Settings> {
    Ok(sqlx::query_as(
        "SELECT enabled, model, max_tokens, max_reviews_per_day, updated_at FROM advisor_settings",
    )
    .fetch_optional(&mut **tx)
    .await?
    .unwrap_or_default())
}

pub async fn update_settings(
    tx: &mut Tx,
    owner: Uuid,
    enabled: Option<bool>,
    model: Option<Option<&str>>,
    max_tokens: Option<i32>,
    max_reviews_per_day: Option<i32>,
) -> sqlx::Result<Settings> {
    sqlx::query_as(
        "INSERT INTO advisor_settings (owner_id, enabled, model, max_tokens, max_reviews_per_day)
         VALUES ($1, coalesce($2, FALSE), $3, coalesce($4, 2048), coalesce($5, 20))
         ON CONFLICT (owner_id) DO UPDATE SET
            enabled = coalesce($2, advisor_settings.enabled),
            model = CASE WHEN $6 THEN $3 ELSE advisor_settings.model END,
            max_tokens = coalesce($4, advisor_settings.max_tokens),
            max_reviews_per_day = coalesce($5, advisor_settings.max_reviews_per_day),
            updated_at = now()
         RETURNING enabled, model, max_tokens, max_reviews_per_day, updated_at",
    )
    .bind(owner)
    .bind(enabled)
    .bind(model.flatten())
    .bind(max_tokens)
    .bind(max_reviews_per_day)
    .bind(model.is_some())
    .fetch_one(&mut **tx)
    .await
}

// ---------- model discovery ----------

/// The engine's discovered model ids (provider-neutral: whatever the engine lists).
pub async fn discover_models(engine: &Engine) -> anyhow::Result<Vec<String>> {
    let v = engine.models().await?;
    Ok(v["data"]
        .as_array()
        .map(|a| a.iter().filter_map(|m| m["id"].as_str().map(str::to_string)).collect())
        .unwrap_or_default())
}

/// A configured advisor model must be one the engine actually lists right now.
pub fn validate_choice(available: &[String], model: &str) -> Result<(), AdvisorError> {
    if available.iter().any(|m| m == model) {
        Ok(())
    } else {
        Err(AdvisorError::Unavailable(model.to_string()))
    }
}

// ---------- reviews ----------

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct Review {
    pub id: Uuid,
    pub conversation_id: Uuid,
    pub message_id: Uuid,
    pub run_id: Option<Uuid>,
    /// The exact model that wrote this advice (attribution).
    pub model: String,
    pub status: String,
    pub advice: String,
    pub error: Option<String>,
    /// The exact message/run revision that was reviewed.
    pub reviewed: Value,
    /// The token/call limits the review ran under.
    pub bounds: Value,
    pub created_at: DateTime<Utc>,
}

const REVIEW_COLS: &str =
    "id, conversation_id, message_id, run_id, model, status, advice, error, reviewed, bounds, created_at";

pub async fn list_reviews(
    tx: &mut Tx,
    message_id: Option<Uuid>,
    conversation_id: Option<Uuid>,
    limit: i64,
) -> sqlx::Result<Vec<Review>> {
    sqlx::query_as(&format!(
        "SELECT {REVIEW_COLS} FROM advisor_reviews
         WHERE ($1::uuid IS NULL OR message_id = $1) AND ($2::uuid IS NULL OR conversation_id = $2)
         ORDER BY created_at DESC LIMIT $3"
    ))
    .bind(message_id)
    .bind(conversation_id)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await
}

pub async fn get_review(tx: &mut Tx, id: Uuid) -> sqlx::Result<Review> {
    sqlx::query_as(&format!("SELECT {REVIEW_COLS} FROM advisor_reviews WHERE id = $1"))
        .bind(id)
        .fetch_one(&mut **tx)
        .await
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}

const SYSTEM: &str = "You are the user's chosen advisor: a second, read-only opinion on one assistant reply. \
Review the reply against the user's request: say briefly what is sound, what is wrong or missing, and what you \
would change. Your words are shown to the user as a labeled opinion only — they are never executed, never \
applied, and never remembered. Do not write code meant to run unseen; suggest, don't instruct the user to obey. \
Plain text, at most a few short sections.";

/// Engine call on the learning class: waits for an idle engine and retries when
/// foreground work preempts it. Gives up after [`REVIEW_DEADLINE`].
async fn complete_preemptible(state: &AppState, model: &str, messages: &[ChatMessage], max_tokens: u32) -> anyhow::Result<String> {
    let expires = Instant::now() + REVIEW_DEADLINE;
    loop {
        let permit = tokio::select! {
            p = state.engine_slots.acquire(Priority::Learning) => p,
            _ = tokio::time::sleep_until(expires) => {
                anyhow::bail!("advice gave up: foreground work kept the engine busy")
            }
        };
        let preempted = permit.preempted();
        let res = tokio::select! {
            r = state.engine.complete(model, messages, max_tokens) => Some(r),
            _ = preempted.cancelled() => None,
            _ = tokio::time::sleep_until(expires) => {
                anyhow::bail!("advice timed out after {} s", REVIEW_DEADLINE.as_secs())
            }
        };
        drop(permit);
        match res {
            Some(r) => return r,
            None => {
                tracing::info!("advisor yielded the engine to foreground work");
                tokio::select! {
                    _ = tokio::time::sleep(PREEMPT_SETTLE) => {},
                    _ = tokio::time::sleep_until(expires) => {
                        anyhow::bail!("advice timed out after {} s", REVIEW_DEADLINE.as_secs())
                    }
                }
            }
        }
    }
}

/// Review one message with the user's configured advisor model.
pub async fn review(state: &AppState, owner: Uuid, message_id: Uuid) -> Result<Review, AdvisorError> {
    if !state.advisor.begin(owner) {
        return Err(AdvisorError::Busy);
    }
    let r = review_inner(state, owner, message_id).await;
    state.advisor.end(owner);
    r
}

async fn review_inner(state: &AppState, owner: Uuid, message_id: Uuid) -> Result<Review, AdvisorError> {
    // ---- gather context (short transaction; nothing is held during the engine call)
    let mut tx = db::tenant_tx(&state.db, owner).await?;
    let st = settings(&mut tx).await?;
    if !st.enabled {
        return Err(AdvisorError::Off);
    }
    let model = st.model.clone().filter(|m| !m.trim().is_empty()).ok_or(AdvisorError::NoModel)?;
    let msg = crate::store::get_message(&mut tx, message_id).await?;
    let parent = match msg.parent_id {
        Some(p) => crate::store::get_message(&mut tx, p).await.ok(),
        None => None,
    };
    let run: Option<(Uuid, String)> = sqlx::query_as(
        "SELECT id, status FROM runs WHERE assistant_message_id = $1 ORDER BY started_at DESC LIMIT 1",
    )
    .bind(message_id)
    .fetch_optional(&mut *tx)
    .await?;
    let used_today: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM advisor_reviews WHERE (created_at AT TIME ZONE 'UTC')::date = (now() AT TIME ZONE 'UTC')::date",
    )
    .fetch_one(&mut *tx)
    .await?;
    if used_today >= st.max_reviews_per_day as i64 {
        return Err(AdvisorError::DailyCap(st.max_reviews_per_day as u32));
    }
    tx.commit().await?;

    // ---- the chosen model must be available right now; no silent fallback
    let available = discover_models(&state.engine).await.map_err(AdvisorError::Engine)?;
    validate_choice(&available, &model)?;

    let mut context = String::new();
    if let Some(p) = parent.as_ref().filter(|p| p.role == "user") {
        context.push_str(&format!("## The user's request\n\n{}\n\n", clip(&p.content, QUESTION_CHARS)));
    }
    context.push_str(&format!(
        "## The reply under review (model: {})\n\n{}",
        msg.model.as_deref().unwrap_or("unknown"),
        clip(&msg.content, ANSWER_CHARS)
    ));
    let prompt = [ChatMessage::new("system", SYSTEM), ChatMessage::new("user", context)];

    let reviewed = json!({
        "message_id": msg.id,
        "message_created_at": msg.created_at,
        "message_status": msg.status,
        "message_model": msg.model,
        "conversation_id": msg.conversation_id,
        "run_id": run.as_ref().map(|(id, _)| *id),
        "run_status": run.as_ref().map(|(_, s)| s.clone()),
    });
    let bounds = json!({
        "max_output_tokens": st.max_tokens,
        "max_input_chars": QUESTION_CHARS + ANSWER_CHARS,
        "max_reviews_per_day": st.max_reviews_per_day,
        "engine_calls": 1,
    });

    // ---- one bounded engine call; failures are recorded, then surfaced
    let outcome = complete_preemptible(state, &model, &prompt, st.max_tokens as u32).await;
    let (status, advice, error) = match &outcome {
        Ok(text) => ("done", text.trim().to_string(), None),
        Err(e) => ("failed", String::new(), Some(format!("{e:#}"))),
    };
    let mut tx = db::tenant_tx(&state.db, owner).await?;
    let row: Review = sqlx::query_as(&format!(
        "INSERT INTO advisor_reviews (id, owner_id, conversation_id, message_id, run_id, model, status, advice, error, reviewed, bounds)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) RETURNING {REVIEW_COLS}"
    ))
    .bind(db::new_id())
    .bind(owner)
    .bind(msg.conversation_id)
    .bind(message_id)
    .bind(run.as_ref().map(|(id, _)| *id))
    .bind(&model)
    .bind(status)
    .bind(&advice)
    .bind(&error)
    .bind(&reviewed)
    .bind(&bounds)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    state.events.publish(
        owner,
        "advisor.reviewed",
        json!({ "review_id": row.id, "conversation_id": msg.conversation_id, "message_id": message_id, "status": status }),
    );
    match outcome {
        Ok(_) => Ok(row),
        Err(e) => Err(AdvisorError::Engine(e)),
    }
}

#[cfg(test)]
mod tests;
