//! Autonomy persistence. Functions taking a [`Tx`] expect a tenant transaction
//! unless the name says `system`.

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::FromRow;
use uuid::Uuid;

use super::when::{Kind, When};
use crate::db::{Tx, new_id};

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct Schedule {
    pub id: Uuid,
    #[serde(skip)]
    pub owner_id: Uuid,
    pub name: String,
    pub kind: String,
    pub expr: String,
    pub tz: String,
    pub prompt: String,
    pub model: Option<String>,
    pub enabled: bool,
    pub notify: bool,
    pub max_steps: Option<i32>,
    pub max_tokens: Option<i32>,
    pub max_seconds: Option<i32>,
    pub next_run_at: Option<DateTime<Utc>>,
    pub last_run_at: Option<DateTime<Utc>>,
    pub last_status: Option<String>,
    pub running_run_id: Option<Uuid>,
    pub failure_streak: i32,
    pub created_via: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Schedule {
    pub fn when(&self) -> anyhow::Result<When> {
        When::new(self.kind.parse()?, &self.expr, &self.tz, self.created_at)
    }
}

const SCHED_COLS: &str = "id, owner_id, name, kind, expr, tz, prompt, model, enabled, notify, max_steps, max_tokens, \
    max_seconds, next_run_at, last_run_at, last_status, running_run_id, failure_streak, created_via, created_at, updated_at";

pub struct NewSchedule<'a> {
    pub name: &'a str,
    pub when: &'a When,
    pub prompt: &'a str,
    pub model: Option<&'a str>,
    pub notify: bool,
    pub max_steps: Option<i32>,
    pub max_tokens: Option<i32>,
    pub max_seconds: Option<i32>,
    pub created_via: &'a str,
}

pub async fn create_schedule(tx: &mut Tx, owner: Uuid, n: NewSchedule<'_>) -> sqlx::Result<Schedule> {
    let next = n.when.next_after(Utc::now());
    sqlx::query_as(&format!(
        "INSERT INTO schedules (id, owner_id, name, kind, expr, tz, prompt, model, notify, max_steps, max_tokens, max_seconds,
                                next_run_at, created_via, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15) RETURNING {SCHED_COLS}"
    ))
    .bind(new_id())
    .bind(owner)
    .bind(n.name)
    .bind(n.when.kind.as_str())
    .bind(&n.when.expr)
    .bind(n.when.tz.name())
    .bind(n.prompt)
    .bind(n.model)
    .bind(n.notify)
    .bind(n.max_steps)
    .bind(n.max_tokens)
    .bind(n.max_seconds)
    .bind(next)
    .bind(n.created_via)
    .bind(n.when.anchor)
    .fetch_one(&mut **tx)
    .await
}

pub async fn list_schedules(tx: &mut Tx) -> sqlx::Result<Vec<Schedule>> {
    sqlx::query_as(&format!("SELECT {SCHED_COLS} FROM schedules ORDER BY created_at"))
        .fetch_all(&mut **tx)
        .await
}

pub async fn count_schedules(tx: &mut Tx) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT count(*) FROM schedules").fetch_one(&mut **tx).await
}

pub async fn get_schedule(tx: &mut Tx, id: Uuid) -> sqlx::Result<Schedule> {
    sqlx::query_as(&format!("SELECT {SCHED_COLS} FROM schedules WHERE id = $1"))
        .bind(id)
        .fetch_one(&mut **tx)
        .await
}

/// Write back every editable field (after the caller validated them) and recompute `next_run_at`.
pub async fn save_schedule(tx: &mut Tx, s: &Schedule) -> sqlx::Result<Schedule> {
    let next = if s.enabled {
        s.when().ok().and_then(|w| w.next_after(Utc::now()))
    } else {
        None
    };
    sqlx::query_as(&format!(
        "UPDATE schedules SET name = $2, kind = $3, expr = $4, tz = $5, prompt = $6, model = $7, enabled = $8, notify = $9,
           max_steps = $10, max_tokens = $11, max_seconds = $12, next_run_at = $13, failure_streak = $14, updated_at = now()
         WHERE id = $1 RETURNING {SCHED_COLS}"
    ))
    .bind(s.id)
    .bind(&s.name)
    .bind(&s.kind)
    .bind(&s.expr)
    .bind(&s.tz)
    .bind(&s.prompt)
    .bind(&s.model)
    .bind(s.enabled)
    .bind(s.notify)
    .bind(s.max_steps)
    .bind(s.max_tokens)
    .bind(s.max_seconds)
    .bind(next)
    .bind(s.failure_streak)
    .fetch_one(&mut **tx)
    .await
}

pub async fn delete_schedule(tx: &mut Tx, id: Uuid) -> sqlx::Result<bool> {
    Ok(sqlx::query("DELETE FROM schedules WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?
        .rows_affected()
        > 0)
}

/// Scheduler (system transaction): lock due jobs, advance their next time, and return them.
/// A job whose previous run is still going skips this occurrence.
pub async fn system_claim_due(tx: &mut Tx, limit: i64) -> sqlx::Result<Vec<Schedule>> {
    let due: Vec<Schedule> = sqlx::query_as(&format!(
        "SELECT {SCHED_COLS} FROM schedules
         WHERE enabled AND next_run_at IS NOT NULL AND next_run_at <= now()
         ORDER BY next_run_at LIMIT $1 FOR UPDATE SKIP LOCKED"
    ))
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    let now = Utc::now();
    let mut claimed = Vec::new();
    for s in due {
        let next = s.when().ok().and_then(|w| w.next_after(now));
        let once = s.kind == Kind::Once.as_str();
        sqlx::query("UPDATE schedules SET next_run_at = $2, enabled = enabled AND NOT $3 WHERE id = $1")
            .bind(s.id)
            .bind(next)
            .bind(once || next.is_none())
            .execute(&mut **tx)
            .await?;
        claimed.push(s);
    }
    Ok(claimed)
}

/// Startup (system transaction): runs cannot survive a restart, so no job is running.
pub async fn system_clear_running(tx: &mut Tx) -> sqlx::Result<()> {
    sqlx::query("UPDATE schedules SET running_run_id = NULL WHERE running_run_id IS NOT NULL")
        .execute(&mut **tx)
        .await?;
    sqlx::query("UPDATE schedule_runs SET status = 'failed', error = 'server restarted', ended_at = now() WHERE status = 'running'")
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Mark the job running; false if another run of it still is.
pub async fn mark_running(tx: &mut Tx, schedule_id: Uuid, run_id: Uuid) -> sqlx::Result<bool> {
    let r = sqlx::query("UPDATE schedules SET running_run_id = $2, last_run_at = now() WHERE id = $1 AND running_run_id IS NULL")
        .bind(schedule_id)
        .bind(run_id)
        .execute(&mut **tx)
        .await?;
    Ok(r.rows_affected() > 0)
}

pub async fn insert_schedule_run(
    tx: &mut Tx,
    owner: Uuid,
    schedule_id: Uuid,
    run_id: Option<Uuid>,
    conversation_id: Option<Uuid>,
    trigger: &str,
    status: &str,
    error: Option<&str>,
) -> sqlx::Result<Uuid> {
    let id = new_id();
    sqlx::query(
        "INSERT INTO schedule_runs (id, owner_id, schedule_id, run_id, conversation_id, trigger, status, error, ended_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, CASE WHEN $7 = 'running' THEN NULL ELSE now() END)",
    )
    .bind(id)
    .bind(owner)
    .bind(schedule_id)
    .bind(run_id)
    .bind(conversation_id)
    .bind(trigger)
    .bind(status)
    .bind(error)
    .execute(&mut **tx)
    .await?;
    Ok(id)
}

/// Record the end of a job run; returns the new failure streak.
#[allow(clippy::too_many_arguments)]
pub async fn finish_schedule_run(
    tx: &mut Tx,
    schedule_run_id: Uuid,
    schedule_id: Uuid,
    status: &str,
    error: Option<&str>,
    tokens: u64,
    estimated: bool,
    steps: usize,
    seconds: f64,
) -> sqlx::Result<i32> {
    sqlx::query(
        "UPDATE schedule_runs SET status = $2, error = $3, tokens = $4, steps = $5, seconds = $6, estimated = $7, ended_at = now() WHERE id = $1",
    )
    .bind(schedule_run_id)
    .bind(status)
    .bind(error)
    .bind(super::reservations::sql_u64(tokens))
    .bind(super::reservations::sql_steps(steps))
    .bind(seconds)
    .bind(estimated)
    .execute(&mut **tx)
    .await?;
    let streak: Option<i32> = sqlx::query_scalar(
        "UPDATE schedules SET running_run_id = NULL, last_status = $2,
           failure_streak = CASE WHEN $2 = 'done' THEN 0 ELSE failure_streak + 1 END
         WHERE id = $1 RETURNING failure_streak",
    )
    .bind(schedule_id)
    .bind(status)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(streak.unwrap_or(0))
}

/// Failure nudges are sent at most once per 6 hours per job.
pub async fn take_nudge(tx: &mut Tx, schedule_id: Uuid) -> sqlx::Result<bool> {
    let r = sqlx::query(
        "UPDATE schedules SET last_nudge_at = now()
         WHERE id = $1 AND (last_nudge_at IS NULL OR last_nudge_at < now() - interval '6 hours')",
    )
    .bind(schedule_id)
    .execute(&mut **tx)
    .await?;
    Ok(r.rows_affected() > 0)
}

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct ScheduleRun {
    pub id: Uuid,
    pub schedule_id: Uuid,
    pub run_id: Option<Uuid>,
    pub conversation_id: Option<Uuid>,
    pub trigger: String,
    pub status: String,
    pub error: Option<String>,
    pub tokens: i64,
    pub estimated: Option<bool>,
    pub steps: i32,
    pub seconds: f64,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
}

pub async fn list_schedule_runs(tx: &mut Tx, schedule_id: Uuid, limit: i64) -> sqlx::Result<Vec<ScheduleRun>> {
    sqlx::query_as(
        "SELECT id, schedule_id, run_id, conversation_id, trigger, status, error, tokens, estimated, steps, seconds, started_at, ended_at
         FROM schedule_runs WHERE schedule_id = $1 ORDER BY started_at DESC LIMIT $2",
    )
    .bind(schedule_id)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await
}

// ---------- conversations for jobs and subagents ----------

/// A conversation that does not appear in the chat list (`origin` job or subagent).
pub async fn create_side_conversation(
    tx: &mut Tx,
    owner: Uuid,
    origin: &str,
    title: &str,
    model: &str,
    system_prompt: Option<&str>,
    parent: Option<Uuid>,
) -> sqlx::Result<Uuid> {
    let id = new_id();
    sqlx::query(
        "INSERT INTO conversations (id, owner_id, title, model, system_prompt, origin, parent_conversation_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(id)
    .bind(owner)
    .bind(title)
    .bind(model)
    .bind(system_prompt)
    .bind(origin)
    .bind(parent)
    .execute(&mut **tx)
    .await?;
    Ok(id)
}

pub async fn tag_run(tx: &mut Tx, run_id: Uuid, kind: &str, parent: Option<Uuid>) -> sqlx::Result<()> {
    sqlx::query("UPDATE runs SET kind = $2, parent_run_id = $3 WHERE id = $1")
        .bind(run_id)
        .bind(kind)
        .bind(parent)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct ChildRun {
    pub id: Uuid,
    pub conversation_id: Uuid,
    pub assistant_message_id: Uuid,
    pub status: String,
    pub error: Option<String>,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub title: Option<String>,
    pub content: String,
}

/// Subagent runs spawned by `run_id`, oldest first.
pub async fn child_runs(tx: &mut Tx, run_id: Uuid) -> sqlx::Result<Vec<ChildRun>> {
    sqlx::query_as(
        "SELECT r.id, r.conversation_id, r.assistant_message_id, r.status, r.error, r.started_at, r.ended_at, c.title, m.content
         FROM runs r JOIN conversations c ON c.id = r.conversation_id JOIN messages m ON m.id = r.assistant_message_id
         WHERE r.parent_run_id = $1 ORDER BY r.started_at",
    )
    .bind(run_id)
    .fetch_all(&mut **tx)
    .await
}

// ---------- devices ----------

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct Device {
    pub id: Uuid,
    pub platform: String,
    /// Only the first 8 hex digits leave the server.
    #[serde(serialize_with = "short_token")]
    pub token: String,
    pub environment: String,
    pub bundle_id: String,
    pub label: String,
    pub created_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
    pub disabled_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
}

fn short_token<S: serde::Serializer>(t: &str, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&format!("{}…", &t[..t.len().min(8)]))
}

const DEV_COLS: &str = "id, owner_id, platform, token, environment, bundle_id, label, created_at, last_seen_at, disabled_at, last_error";

/// System transaction: a token moves to whichever account registers it last.
pub async fn system_release_token(tx: &mut Tx, token: &str, owner: Uuid) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM devices WHERE token = $1 AND owner_id <> $2")
        .bind(token)
        .bind(owner)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn upsert_device(tx: &mut Tx, owner: Uuid, token: &str, environment: &str, bundle_id: &str, label: &str) -> sqlx::Result<Device> {
    sqlx::query_as(&format!(
        "INSERT INTO devices (id, owner_id, token, environment, bundle_id, label) VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (token) DO UPDATE SET environment = EXCLUDED.environment, bundle_id = EXCLUDED.bundle_id,
           label = EXCLUDED.label, last_seen_at = now(), disabled_at = NULL, last_error = NULL
         RETURNING {DEV_COLS}"
    ))
    .bind(new_id())
    .bind(owner)
    .bind(token)
    .bind(environment)
    .bind(bundle_id)
    .bind(label)
    .fetch_one(&mut **tx)
    .await
}

pub async fn list_devices(tx: &mut Tx) -> sqlx::Result<Vec<Device>> {
    sqlx::query_as(&format!("SELECT {DEV_COLS} FROM devices ORDER BY last_seen_at DESC"))
        .fetch_all(&mut **tx)
        .await
}

pub async fn active_devices(tx: &mut Tx) -> sqlx::Result<Vec<Device>> {
    sqlx::query_as(&format!("SELECT {DEV_COLS} FROM devices WHERE disabled_at IS NULL"))
        .fetch_all(&mut **tx)
        .await
}

pub async fn delete_device(tx: &mut Tx, id_or_token: &str) -> sqlx::Result<bool> {
    let r = sqlx::query("DELETE FROM devices WHERE id::text = $1 OR token = $1")
        .bind(id_or_token)
        .execute(&mut **tx)
        .await?;
    Ok(r.rows_affected() > 0)
}

pub async fn disable_device(tx: &mut Tx, id: Uuid, error: &str) -> sqlx::Result<()> {
    sqlx::query("UPDATE devices SET disabled_at = now(), last_error = $2 WHERE id = $1")
        .bind(id)
        .bind(error)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn device_error(tx: &mut Tx, id: Uuid, error: Option<&str>) -> sqlx::Result<()> {
    sqlx::query("UPDATE devices SET last_error = $2 WHERE id = $1")
        .bind(id)
        .bind(error)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

// ---------- autonomy settings ----------

pub async fn set_paused(tx: &mut Tx, owner: Uuid, paused: bool) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO autonomy_settings (owner_id, paused, paused_at) VALUES ($1, $2, CASE WHEN $2 THEN now() END)
         ON CONFLICT (owner_id) DO UPDATE SET paused = $2, paused_at = CASE WHEN $2 THEN now() END, updated_at = now()",
    )
    .bind(owner)
    .bind(paused)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Admin (system transaction): set a user's limits; `None` leaves a field, `Some(None)` resets it to the default.
pub async fn system_set_limits(
    tx: &mut Tx,
    owner: Uuid,
    daily_tokens: Option<Option<i64>>,
    daily_runs: Option<Option<i32>>,
    max_schedules: Option<Option<i32>>,
) -> sqlx::Result<()> {
    sqlx::query("INSERT INTO autonomy_settings (owner_id) VALUES ($1) ON CONFLICT DO NOTHING")
        .bind(owner)
        .execute(&mut **tx)
        .await?;
    sqlx::query(
        "UPDATE autonomy_settings SET
           daily_tokens = CASE WHEN $2 THEN $3 ELSE daily_tokens END,
           daily_runs = CASE WHEN $4 THEN $5 ELSE daily_runs END,
           max_schedules = CASE WHEN $6 THEN $7 ELSE max_schedules END,
           updated_at = now()
         WHERE owner_id = $1",
    )
    .bind(owner)
    .bind(daily_tokens.is_some())
    .bind(daily_tokens.flatten())
    .bind(daily_runs.is_some())
    .bind(daily_runs.flatten())
    .bind(max_schedules.is_some())
    .bind(max_schedules.flatten())
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Admin (system transaction): pause or resume a user.
pub async fn system_set_paused(tx: &mut Tx, owner: Uuid, paused: bool) -> sqlx::Result<()> {
    set_paused(tx, owner, paused).await
}
