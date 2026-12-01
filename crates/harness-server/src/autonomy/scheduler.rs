//! The job scheduler. Every tick it claims due schedules in a system
//! transaction (`FOR UPDATE SKIP LOCKED` prevents duplicate claims), advances
//! their next fire time, and starts each as
//! an ordinary agent run in a new conversation, at background priority.
//! When the run ends the result lands in the inbox and is pushed. Startup recovery
//! assumes a single active server instance; this is not multi-process run recovery.

use chrono::Utc;
use serde_json::json;
use tokio::sync::oneshot;
use uuid::Uuid;

use super::{
    Budget, Priority, RunCtx, RunKind,
    inbox::{self, NewItem},
    store::{self as astore, Schedule},
};
use crate::{
    AppState,
    db::{self, new_id},
    engine::ChatMessage,
    runs::{self, RunSpec},
    store,
};

pub fn start(state: AppState) {
    if !state.autonomy.settings.scheduler {
        tracing::info!("scheduler disabled (HARNESS_SCHEDULER=0)");
        return;
    }
    // A remote PR poll can wait minutes for its workspace. Keep one bounded
    // monitor worker separate from schedule admission; never spawn per tick.
    let monitors = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(monitors.autonomy.settings.tick);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if let Err(e) = crate::ship::poll_due(&monitors, Utc::now()).await {
                tracing::warn!(error = format!("{e:#}"), "ship monitor polling failed");
            }
        }
    });
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(state.autonomy.settings.tick);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if let Err(e) = tick_once(&state).await {
                tracing::warn!(error = format!("{e:#}"), "scheduler tick failed");
            }
        }
    });
}

/// Startup recovery: no job run survives a restart.
pub async fn recover(db: &sqlx::PgPool) -> sqlx::Result<()> {
    super::reservations::recover(db).await?;
    let mut tx = db::system_tx(db).await?;
    sqlx::query(
        "UPDATE schedule_runs s SET tokens=a.tokens, estimated=a.estimated, steps=coalesce(a.steps,0), seconds=coalesce(a.seconds,0)
        FROM autonomy_reservations a WHERE s.run_id=a.run_id AND s.status='running' AND a.state<>'active'",
    )
    .execute(&mut *tx)
    .await?;
    astore::system_clear_running(&mut tx).await?;
    tx.commit().await
}

pub async fn tick_once(state: &AppState) -> anyhow::Result<usize> {
    let mut tx = db::system_tx(&state.db).await?;
    let due = astore::system_claim_due(&mut tx, 20).await?;
    tx.commit().await?;
    let n = due.len();
    for s in due {
        let id = s.id;
        if let Err(e) = launch(state, s, "schedule").await {
            tracing::warn!(schedule_id = %id, error = format!("{e:#}"), "starting a scheduled job failed");
        }
    }
    Ok(n)
}

/// What a launch did.
#[derive(Debug, serde::Serialize)]
pub struct Launch {
    pub status: &'static str,
    pub reason: Option<String>,
    pub run_id: Option<Uuid>,
    pub conversation_id: Option<Uuid>,
}

impl Launch {
    fn skipped(reason: String) -> Self {
        Self {
            status: "skipped",
            reason: Some(reason),
            run_id: None,
            conversation_id: None,
        }
    }
}

/// Whether the user's account may run anything at all, and whether it gets sandbox tools.
pub(super) async fn account(state: &AppState, owner: Uuid) -> sqlx::Result<Option<bool>> {
    let user = match crate::accounts::get_user(&state.db, owner).await {
        Ok(user) => user,
        Err(sqlx::Error::RowNotFound) => return Ok(None),
        Err(e) => return Err(e),
    };
    if user.disabled || user.role == "pending" {
        return Ok(None);
    }
    Ok(Some(crate::sandbox_cfg::sandbox_allowed(state, &user).await))
}

fn job_system_prompt(s: &Schedule, now_local: &str) -> String {
    format!(
        "You are Harness, running the user's scheduled job \"{}\" unattended. Nobody is watching this run, so do not ask \
         questions or wait for confirmation: do the task with the tools you have and finish with the result the user \
         should read later (it is delivered to their inbox and phone). Keep it concise. If something cannot be done, say \
         what and why. Current time: {now_local}.",
        s.name
    )
}

/// Start one run of `s` (trigger "schedule" or "manual").
pub async fn launch(state: &AppState, s: Schedule, trigger: &str) -> anyhow::Result<Launch> {
    let (state, trigger) = (state.clone(), trigger.to_string());
    // An HTTP disconnect must not drop COMMIT and strand a durable reservation.
    tokio::spawn(async move { launch_owned(&state, s, &trigger).await }).await?
}

async fn launch_owned(state: &AppState, s: Schedule, trigger: &str) -> anyhow::Result<Launch> {
    let owner = s.owner_id;
    let Some(sandbox) = account(state, owner).await? else {
        return Ok(Launch::skipped("account is disabled".into()));
    };
    let hub = &state.autonomy;
    // No tenant transaction or schedule lock spans engine discovery.
    let model = match s.model.clone().filter(|m| !m.is_empty()) {
        Some(model) => model,
        None if !hub.settings.job_model.trim().is_empty() => hub.settings.job_model.clone(),
        None => tokio::time::timeout(std::time::Duration::from_secs(10), state.engine.title_model()).await??,
    };
    let mut tx = db::tenant_tx(&state.db, owner).await?;
    let ua = super::reservations::admission(&mut tx, hub, owner).await?;
    let d = hub.settings.job;
    let cap = match ua.batch_cap(1, s.max_tokens.map(|v| v as u64).or(d.max_tokens)) {
        Ok(cap) => cap,
        Err(why) => {
            astore::insert_schedule_run(&mut tx, owner, s.id, None, None, trigger, "skipped", Some(&why)).await?;
            let budget_hit = !ua.paused && !ua.global_paused;
            let nudge = budget_hit && astore::take_nudge(&mut tx, s.id).await?;
            tx.commit().await?;
            if nudge {
                inbox::deliver(
                    state,
                    owner,
                    NewItem {
                        kind: "notice",
                        title: &format!("Skipped: {}", s.name),
                        body: &why,
                        conversation_id: None,
                        run_id: None,
                        schedule_id: Some(s.id),
                    },
                    true,
                )
                .await?;
            }
            return Ok(Launch::skipped(why));
        }
    };

    let run_id = new_id();
    if !astore::mark_running(&mut tx, s.id, run_id).await? {
        let why = "the previous run is still going".to_string();
        astore::insert_schedule_run(&mut tx, owner, s.id, None, None, trigger, "skipped", Some(&why)).await?;
        tx.commit().await?;
        return Ok(Launch::skipped(why));
    }

    let tz = super::when::parse_tz(&s.tz).unwrap_or(chrono_tz::UTC);
    let now_local = Utc::now().with_timezone(&tz);
    let title = format!("{} · {}", s.name, now_local.format("%-d %b %H:%M"));
    let mut system = job_system_prompt(&s, &now_local.format("%A %-d %B %Y, %H:%M %Z").to_string());
    if let Some(custom) = crate::context::instructions_for(&mut tx, owner, None).await? {
        system.push_str("

");
        system.push_str(&custom);
    }
    let conv = astore::create_side_conversation(&mut tx, owner, "job", &title, &model, Some(&system), None).await?;
    let user_msg = store::insert_user_message(&mut tx, owner, conv, None, &s.prompt).await?;
    let asst = store::begin_assistant(&mut tx, owner, conv, user_msg.id, &model, run_id, None).await?;
    astore::tag_run(&mut tx, run_id, RunKind::Job.as_str(), None).await?;
    super::reservations::reserve(&mut tx, owner, run_id, "schedule", cap).await?;
    let srun = astore::insert_schedule_run(&mut tx, owner, s.id, Some(run_id), Some(conv), trigger, "running", None).await?;
    tx.commit().await?;

    let budget = Budget {
        max_steps: s.max_steps.map(|v| v as usize).unwrap_or(d.max_steps),
        max_tokens: Some(cap),
        max_seconds: s.max_seconds.map(|v| v as u64).or(d.max_seconds),
    };
    let (done_tx, done_rx) = oneshot::channel();
    runs::spawn(
        state.clone(),
        RunSpec {
            run_id,
            owner,
            conversation_id: conv,
            assistant_message_id: asst,
            model: model.clone(),
            history: vec![ChatMessage::new("system", system), ChatMessage::new("user", s.prompt.clone())],
            branch_ids: vec![user_msg.id],
            needs_title: false,
            tools: state.cfg.tools_enabled,
            sandbox: state.cfg.tools_enabled && sandbox,
            created: json!({ "user_message": user_msg, "run_id": run_id, "conversation_id": conv,
                             "assistant_message_id": asst, "model": model, "schedule_id": s.id }),
            remote: None, project: None,
            rag_scope: state.rag.as_ref().map(|_| Default::default()),
            autonomy: RunCtx {
                kind: RunKind::Job,
                background: Some(Priority::Scheduled),
                budget,
                parent_cancel: None,
                done: Some(done_tx),
            },
        },
    );
    tracing::info!(schedule_id = %s.id, %run_id, %owner, trigger, "scheduled job started");

    let st = state.clone();
    tokio::spawn(async move {
        let o = done_rx.await.unwrap_or_else(|_| super::reservations::abandoned(cap));
        if let Err(e) = after_run(&st, &s, srun, run_id, conv, &o).await {
            tracing::warn!(schedule_id = %s.id, error = format!("{e:#}"), "recording job result failed");
        }
    });
    Ok(Launch {
        status: "started",
        reason: None,
        run_id: Some(run_id),
        conversation_id: Some(conv),
    })
}

async fn after_run(state: &AppState, s: &Schedule, srun: Uuid, run_id: Uuid, conv: Uuid, o: &super::Outcome) -> anyhow::Result<()> {
    let owner = s.owner_id;
    super::reservations::complete_retry(&state.db, owner, run_id, o).await;
    let mut tx = db::tenant_tx(&state.db, owner).await?;
    let streak = astore::finish_schedule_run(
        &mut tx,
        srun,
        s.id,
        o.status,
        o.error.as_deref(),
        o.tokens,
        o.estimated,
        o.steps,
        o.seconds,
    )
    .await?;
    let nudge = streak >= 3 && astore::take_nudge(&mut tx, s.id).await?;
    tx.commit().await?;
    tracing::info!(schedule_id = %s.id, %run_id, status = o.status, tokens = o.tokens, steps = o.steps, "scheduled job ended");

    let body = |t: &str| t.trim().chars().take(600).collect::<String>();
    let (kind, title, text) = match o.status {
        "done" => ("job_result", s.name.clone(), body(&o.content)),
        "cancelled" => ("job_failed", format!("Stopped: {}", s.name), "The run was cancelled.".to_string()),
        _ => {
            let err = o.error.clone().unwrap_or_else(|| "unknown error".into());
            let partial = body(&o.content);
            (
                "job_failed",
                format!("Failed: {}", s.name),
                if partial.is_empty() { err } else { format!("{err}\n\n{partial}") },
            )
        }
    };
    if s.notify || kind == "job_failed" {
        inbox::deliver(
            state,
            owner,
            NewItem {
                kind,
                title: &title,
                body: &text,
                conversation_id: Some(conv),
                run_id: Some(run_id),
                schedule_id: Some(s.id),
            },
            s.notify,
        )
        .await?;
    }
    if nudge {
        inbox::deliver(
            state,
            owner,
            NewItem {
                kind: "notice",
                title: &format!("{} keeps failing", s.name),
                body: &format!("The last {streak} runs failed. Check the job's prompt or budget, or pause it."),
                conversation_id: Some(conv),
                run_id: None,
                schedule_id: Some(s.id),
            },
            true,
        )
        .await?;
    }
    Ok(())
}
