//! Phase 4: autonomy. Scheduled jobs, subagents, the inbox, APNs push,
//! budgets and the emergency stop.
//!
//! * [`when`] — cron / interval / once / RRULE evaluation.
//! * [`scheduler`] — claims due jobs (`FOR UPDATE SKIP LOCKED`) and runs them as normal agent runs.
//! * [`tools`] — the `schedule` and `delegate_task` agent tools.
//! * [`inbox`] — job results and notices, delivered with an APNs push.
//! * [`apns`] — token-based (.p8) HTTP/2 client for Apple Push.

pub mod apns;
pub mod inbox;
pub mod reservations;
pub mod scheduler;
pub mod store;
pub mod tools;
pub mod when;

#[cfg(test)]
pub(crate) mod tests;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::db;
pub use crate::engine_sched::Priority;

/// What started a run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RunKind {
    #[default]
    Chat,
    Job,
    Subagent,
}

impl RunKind {
    pub fn as_str(self) -> &'static str {
        match self {
            RunKind::Chat => "chat",
            RunKind::Job => "schedule",
            RunKind::Subagent => "subagent",
        }
    }
}

/// Hard limits for one run. Exceeding one ends the run as `failed` with code `budget_exceeded`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    /// Engine round trips (tool call, result, tool call, …).
    pub max_steps: usize,
    /// Prompt + completion tokens over all steps.
    pub max_tokens: Option<u64>,
    /// Wall time from start, including waiting for the engine.
    pub max_seconds: Option<u64>,
}

/// Interactive chat keeps its old limit and has no token or time cap.
pub const CHAT_MAX_STEPS: usize = 8;

impl Default for Budget {
    fn default() -> Self {
        Self {
            max_steps: CHAT_MAX_STEPS,
            max_tokens: None,
            max_seconds: None,
        }
    }
}

/// How a run ended, handed to whoever waits on it (scheduler, delegate_task).
#[derive(Debug, Clone)]
pub struct Outcome {
    pub status: &'static str,
    pub content: String,
    pub error: Option<String>,
    pub tokens: u64,
    /// True when any attempt lacks valid provider usage and was conservatively estimated.
    pub estimated: bool,
    pub measured_tokens: u64,
    pub estimated_tokens: u64,
    pub steps: usize,
    pub seconds: f64,
}

/// Autonomy fields of a [`crate::runs::RunSpec`]. `Default` is an ordinary chat turn.
#[derive(Debug, Default)]
pub struct RunCtx {
    pub kind: RunKind,
    /// `None` = interactive lane; `Some` = background at this priority.
    pub background: Option<Priority>,
    pub budget: Budget,
    /// Cancelling the parent cancels this run too.
    pub parent_cancel: Option<CancellationToken>,
    pub done: Option<oneshot::Sender<Outcome>>,
}

impl RunCtx {
    /// The agent may manage schedules only from a typed chat (cron runs cannot create cron jobs).
    pub fn may_schedule(&self) -> bool {
        self.kind == RunKind::Chat
    }
    /// Subagents are depth 1: a subagent cannot delegate again.
    pub fn may_delegate(&self) -> bool {
        self.kind != RunKind::Subagent
    }
}

fn env_num<T: std::str::FromStr>(key: &str, default: T) -> T {
    std::env::var(key).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default)
}

fn env_str(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| default.to_string())
}

/// Server-wide autonomy settings (env).
#[derive(Debug, Clone)]
pub struct Settings {
    pub scheduler: bool,
    pub tick: Duration,
    pub tools: bool,
    pub job: Budget,
    pub subagent: Budget,
    pub subagent_parallel: usize,
    pub job_model: String,
    pub default_tz: String,
    pub daily_tokens: u64,
    pub daily_runs: u32,
    pub max_schedules: u32,
}

impl Settings {
    pub fn from_env() -> Self {
        Self {
            scheduler: env_str("HARNESS_SCHEDULER", "1") != "0",
            tick: Duration::from_secs(env_num("HARNESS_SCHEDULER_TICK_SECS", 15u64).clamp(1, 300)),
            tools: env_str("HARNESS_AUTONOMY_TOOLS", "1") != "0",
            job: Budget {
                max_steps: env_num("HARNESS_JOB_MAX_STEPS", 12usize).clamp(1, 50),
                max_tokens: Some(env_num("HARNESS_JOB_MAX_TOKENS", 150_000u64)),
                max_seconds: Some(env_num("HARNESS_JOB_MAX_SECONDS", 1800u64)),
            },
            subagent: Budget {
                max_steps: env_num("HARNESS_SUBAGENT_MAX_STEPS", 8usize).clamp(1, 50),
                max_tokens: Some(env_num("HARNESS_SUBAGENT_MAX_TOKENS", 60_000u64)),
                max_seconds: Some(env_num("HARNESS_SUBAGENT_MAX_SECONDS", 900u64)),
            },
            subagent_parallel: env_num("HARNESS_SUBAGENT_MAX_PARALLEL", 3usize).clamp(1, 10),
            job_model: env_str("HARNESS_JOB_MODEL", ""),
            default_tz: env_str("HARNESS_DEFAULT_TZ", "UTC"),
            daily_tokens: env_num("HARNESS_USER_DAILY_TOKENS", 1_500_000u64),
            daily_runs: env_num("HARNESS_USER_DAILY_RUNS", 60u32),
            max_schedules: env_num("HARNESS_USER_MAX_SCHEDULES", 25u32),
        }
    }
}

/// Shared autonomy state (one per server).
pub struct Hub {
    pub settings: Settings,
    pub apns: Option<apns::Apns>,
    global_paused: AtomicBool,
}

impl Hub {
    pub async fn new(db: &PgPool) -> anyhow::Result<Arc<Self>> {
        let settings = Settings::from_env();
        let apns = match apns::ApnsConfig::from_env() {
            Ok(Some(c)) => match apns::Apns::new(c) {
                Ok(a) => Some(a),
                Err(e) => {
                    tracing::error!(error = format!("{e:#}"), "APNs disabled");
                    None
                }
            },
            Ok(None) => None,
            Err(e) => {
                tracing::error!(error = format!("{e:#}"), "APNs disabled");
                None
            }
        };
        let paused: Option<Value> = sqlx::query_scalar("SELECT value FROM system_state WHERE key = 'estop'")
            .fetch_optional(db)
            .await?;
        let paused = paused.is_some_and(|v| v["paused"].as_bool() == Some(true));
        if paused {
            tracing::warn!("global ESTOP is on: scheduled jobs and subagents are paused");
        }
        Ok(Arc::new(Self {
            settings,
            apns,
            global_paused: AtomicBool::new(paused),
        }))
    }

    pub fn globally_paused(&self) -> bool {
        self.global_paused.load(Ordering::SeqCst)
    }

    pub async fn set_global_pause(&self, db: &PgPool, paused: bool, by: Uuid) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO system_state (key, value, updated_at) VALUES ('estop', $1, now())
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = now()",
        )
        .bind(json!({ "paused": paused, "by": by }))
        .execute(db)
        .await?;
        self.global_paused.store(paused, Ordering::SeqCst);
        Ok(())
    }
}

/// Effective per-user limits and today's use.
#[derive(Debug, Clone, serde::Serialize)]
pub struct UserAutonomy {
    pub paused: bool,
    pub global_paused: bool,
    pub daily_tokens: u64,
    pub daily_runs: u32,
    pub max_schedules: u32,
    pub used_tokens_today: u64,
    pub runs_today: u32,
    pub reserved_tokens_today: u64,
    pub reserved_runs_today: u32,
    pub measured_tokens_today: u64,
    pub estimated_tokens_today: u64,
    pub unclassified_tokens_today: u64,
}

pub async fn user_autonomy(hub: &Hub, tx: &mut db::Tx) -> sqlx::Result<UserAutonomy> {
    let row: Option<(bool, Option<i64>, Option<i32>, Option<i32>)> =
        sqlx::query_as("SELECT paused, daily_tokens, daily_runs, max_schedules FROM autonomy_settings")
            .fetch_optional(&mut **tx)
            .await?;
    let (paused, dt, dr, ms) = row.unwrap_or((false, None, None, None));
    // One snapshot avoids double-counting a reservation while completion moves it into the ledger.
    let (tokens, runs, measured, estimated, reserved, active): (i64, i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT l.tokens,l.runs,l.measured,l.estimated,a.tokens,a.runs FROM
          (SELECT LEAST(coalesce(sum(tokens),0),9223372036854775807)::bigint tokens,
                  LEAST(coalesce(sum(runs),0),2147483647)::bigint runs,
                  LEAST(coalesce(sum(measured_tokens),0),9223372036854775807)::bigint measured,
                  LEAST(coalesce(sum(estimated_tokens),0),9223372036854775807)::bigint estimated
           FROM token_ledger WHERE day=(now() AT TIME ZONE 'UTC')::date) l CROSS JOIN
          (SELECT LEAST(coalesce(sum(reserved_tokens),0),9223372036854775807)::bigint tokens,
                  LEAST(count(*),2147483647)::bigint runs
           FROM autonomy_reservations WHERE admission_day=(now() AT TIME ZONE 'UTC')::date AND state='active') a",
    )
    .fetch_one(&mut **tx)
    .await?;
    let globally_paused: bool =
        sqlx::query_scalar("SELECT coalesce((value->>'paused')::boolean,false) FROM system_state WHERE key='estop'")
            .fetch_optional(&mut **tx)
            .await?
            .unwrap_or(false);
    let s = &hub.settings;
    Ok(UserAutonomy {
        paused,
        global_paused: globally_paused,
        daily_tokens: dt.map(|v| v as u64).unwrap_or(s.daily_tokens),
        daily_runs: dr.map(|v| v as u32).unwrap_or(s.daily_runs),
        max_schedules: ms.map(|v| v as u32).unwrap_or(s.max_schedules),
        used_tokens_today: tokens.max(0) as u64,
        runs_today: runs.max(0) as u32,
        reserved_tokens_today: reserved.max(0) as u64,
        reserved_runs_today: active.max(0) as u32,
        measured_tokens_today: measured.max(0) as u64,
        estimated_tokens_today: estimated.max(0) as u64,
        unclassified_tokens_today: (tokens.max(0) as u64)
            .saturating_sub(measured.max(0) as u64)
            .saturating_sub(estimated.max(0) as u64),
    })
}

impl UserAutonomy {
    /// Why unattended work may not start now, if it may not.
    pub fn blocked(&self) -> Option<String> {
        if self.global_paused {
            return Some("autonomy is paused server-wide (ESTOP)".into());
        }
        if self.paused {
            return Some("your autonomy is paused (ESTOP)".into());
        }
        if self.used_tokens_today.saturating_add(self.reserved_tokens_today) >= self.daily_tokens {
            return Some(format!(
                "daily token budget used up ({} of {})",
                self.used_tokens_today, self.daily_tokens
            ));
        }
        if self.runs_today.saturating_add(self.reserved_runs_today) >= self.daily_runs {
            return Some(format!("daily run limit reached ({} runs)", self.daily_runs));
        }
        None
    }

    /// Tokens left today, for capping a run's budget.
    pub fn tokens_left(&self) -> u64 {
        self.daily_tokens
            .saturating_sub(self.used_tokens_today)
            .saturating_sub(self.reserved_tokens_today)
    }
    /// Atomically admit the entire batch or reject it; each child gets a finite cap.
    pub fn batch_cap(&self, count: usize, requested: Option<u64>) -> Result<u64, String> {
        if let Some(why) = self.blocked() {
            return Err(why);
        }
        if count == 0
            || count as u64
                > self
                    .daily_runs
                    .saturating_sub(self.runs_today)
                    .saturating_sub(self.reserved_runs_today) as u64
        {
            return Err(format!("daily run limit cannot admit all {count} runs"));
        }
        let cap = (self.tokens_left() / count as u64)
            .min(requested.unwrap_or(i64::MAX as u64))
            .min(i64::MAX as u64);
        if cap == 0 {
            return Err(format!("daily token budget cannot admit all {count} runs"));
        }
        Ok(cap)
    }
}
