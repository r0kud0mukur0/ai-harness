//! Agent tools for autonomy:
//!
//! * `schedule` — create, list, pause, resume and cancel the user's scheduled
//!   jobs from chat. Offered only in typed chat: scheduled runs and subagents
//!   cannot create jobs.
//! * `delegate_task` — run up to N subagents in parallel, each a child run in
//!   its own hidden conversation with its own budget, and return their final
//!   answers. Subagents are depth 1 (they cannot delegate again), share the
//!   parent's tools and sandbox, and are cancelled with the parent.

use std::sync::Arc;

use anyhow::{Context, anyhow, bail};
use chrono::Utc;
use futures::future::join_all;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use uuid::Uuid;

use super::{
    Budget, Priority, RunCtx, RunKind,
    store::{self as astore, NewSchedule},
    when::{Kind, When},
};
use crate::{
    AppState,
    db::{self, new_id},
    engine::ChatMessage,
    runs::{self, RunSpec, RunState},
    store,
    tools::ToolOutput,
};

pub fn handles(name: &str) -> bool {
    matches!(name, "schedule" | "delegate_task")
}

pub fn extend_definitions(state: &AppState, spec: &RunSpec, defs: &mut Value) {
    let s = &state.autonomy.settings;
    if !s.tools {
        return;
    }
    let Value::Array(list) = defs else { return };
    if spec.autonomy.may_schedule() {
        let tz = super::when::parse_tz(&s.default_tz).unwrap_or(chrono_tz::UTC);
        let now = Utc::now().with_timezone(&tz).format("%A %Y-%m-%d %H:%M %Z");
        list.push(json!({ "type": "function", "function": {
            "name": "schedule",
            "description": format!(
                "Manage the user's scheduled jobs. A job runs a prompt unattended at set times (as a new agent run with \
                 the same tools) and delivers the result to the user's inbox and phone. Only create a job when the user \
                 asks for something recurring or later. Actions: create (needs name, kind, expr, prompt), list, pause, \
                 resume, cancel (needs id). Kinds: cron = 5-field cron like \"0 7 * * *\"; interval = \"30m\", \"6h\", \"1d\"; \
                 once = ISO time like \"2026-12-01T09:00\"; rrule = RFC 5545 like \"FREQ=WEEKLY;BYDAY=MO;BYHOUR=8;BYMINUTE=0\". \
                 Times are in tz (default {}). Jobs run at most every 5 minutes. Now: {now}.", s.default_tz),
            "parameters": { "type": "object", "properties": {
                "action": { "type": "string", "enum": ["create", "list", "pause", "resume", "cancel"] },
                "name": { "type": "string", "description": "Short job name" },
                "kind": { "type": "string", "enum": ["cron", "interval", "once", "rrule"] },
                "expr": { "type": "string" },
                "tz": { "type": "string", "description": "IANA time zone, e.g. Europe/Berlin" },
                "prompt": { "type": "string", "description": "What the job should do each time, written as a complete instruction" },
                "id": { "type": "string", "description": "Job id (from list) for pause/resume/cancel" }
            }, "required": ["action"] } } }));
    }
    if spec.autonomy.may_delegate() {
        list.push(json!({ "type": "function", "function": {
            "name": "delegate_task",
            "description": format!(
                "Hand independent subtasks to subagents that work in parallel (up to {}), each with its own fresh context, \
                 the same tools (web search, fetch, sandbox) and a limited budget, and get back their final answers. Use it \
                 for substantial research or work that splits into separate parts; do simple things yourself. Each goal must \
                 be self-contained: the subagent sees only the goal and context you write, not this conversation.",
                s.subagent_parallel),
            "parameters": { "type": "object", "properties": {
                "tasks": { "type": "array", "items": { "type": "object", "properties": {
                    "goal": { "type": "string", "description": "What to do and what to report back" },
                    "context": { "type": "string", "description": "Facts the subagent needs" }
                }, "required": ["goal"] } }
            }, "required": ["tasks"] } } }));
    }
}

pub async fn run(
    state: &AppState,
    spec: &RunSpec,
    run: &Arc<RunState>,
    call_id: &str,
    name: &str,
    args: &str,
) -> anyhow::Result<ToolOutput> {
    run_scoped(state, spec, run, call_id, name, args, run.descendant_token()).await
}

pub async fn run_scoped(
    state: &AppState, spec: &RunSpec, run: &Arc<RunState>, call_id: &str, name: &str, args: &str,
    cancel: tokio_util::sync::CancellationToken,
) -> anyhow::Result<ToolOutput> {
    let args: Value = if args.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(args).context("tool arguments are not valid JSON")?
    };
    let text = match name {
        "schedule" if spec.autonomy.may_schedule() => schedule(state, spec.owner, &args).await?,
        "schedule" => bail!("scheduled jobs and subagents cannot manage schedules"),
        "delegate_task" if spec.autonomy.may_delegate() => delegate(state, spec, run, call_id, &args, cancel).await?,
        "delegate_task" => bail!("subagents cannot delegate further"),
        other => bail!("unknown tool {other:?}"),
    };
    Ok(ToolOutput { text, sources: vec![] })
}

// ---------- schedule ----------

fn local(t: Option<chrono::DateTime<Utc>>, tz: &str) -> String {
    let Some(t) = t else { return "never".into() };
    match super::when::parse_tz(tz) {
        Ok(z) => t.with_timezone(&z).format("%a %Y-%m-%d %H:%M %Z").to_string(),
        Err(_) => t.to_rfc3339(),
    }
}

async fn find(tx: &mut db::Tx, key: &str) -> anyhow::Result<astore::Schedule> {
    if let Ok(id) = key.parse::<Uuid>() {
        return Ok(astore::get_schedule(tx, id).await.map_err(|_| anyhow!("no job with id {key}"))?);
    }
    let all = astore::list_schedules(tx).await?;
    let hits: Vec<_> = all.into_iter().filter(|s| s.name.eq_ignore_ascii_case(key)).collect();
    match hits.len() {
        1 => Ok(hits.into_iter().next().unwrap()),
        0 => bail!("no job named {key:?}; use action list to see ids"),
        _ => bail!("several jobs are named {key:?}; use the id"),
    }
}

async fn schedule(state: &AppState, owner: Uuid, a: &Value) -> anyhow::Result<String> {
    let s = |k: &str| a[k].as_str().map(str::trim).filter(|v| !v.is_empty());
    let need = |k: &str| s(k).ok_or_else(|| anyhow!("missing argument {k:?}"));
    let action = need("action")?;
    let mut tx = db::tenant_tx(&state.db, owner).await?;
    let out = match action {
        "create" => {
            let ua = super::user_autonomy(&state.autonomy, &mut tx).await?;
            if astore::count_schedules(&mut tx).await? >= ua.max_schedules as i64 {
                bail!("the user already has the maximum of {} jobs", ua.max_schedules);
            }
            let kind: Kind = need("kind")?.parse()?;
            let tz = s("tz").unwrap_or(&state.autonomy.settings.default_tz);
            let when = When::new(kind, need("expr")?, tz, Utc::now())?;
            let name: String = need("name")?.chars().take(120).collect();
            let sc = astore::create_schedule(
                &mut tx,
                owner,
                NewSchedule {
                    name: &name,
                    when: &when,
                    prompt: need("prompt")?,
                    model: None,
                    notify: true,
                    max_steps: None,
                    max_tokens: None,
                    max_seconds: None,
                    created_via: "chat",
                },
            )
            .await?;
            if sc.next_run_at.is_none() {
                bail!("that schedule never fires in the future");
            }
            format!(
                "Created job \"{}\" (id {}). Next run: {}.",
                sc.name,
                sc.id,
                local(sc.next_run_at, &sc.tz)
            )
        }
        "list" => {
            let all = astore::list_schedules(&mut tx).await?;
            if all.is_empty() {
                "The user has no scheduled jobs.".to_string()
            } else {
                all.iter()
                    .map(|j| {
                        format!(
                            "- {} (id {}): {} {} [{}], {}; next {}; last {}",
                            j.name,
                            j.id,
                            j.kind,
                            j.expr,
                            j.tz,
                            if j.enabled { "enabled" } else { "paused" },
                            local(j.next_run_at, &j.tz),
                            j.last_status.as_deref().unwrap_or("never ran")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        }
        "pause" | "resume" => {
            let mut j = find(&mut tx, need("id").or_else(|_| need("name"))?).await?;
            j.enabled = action == "resume";
            let j = astore::save_schedule(&mut tx, &j).await?;
            format!(
                "Job \"{}\" is {}. Next run: {}.",
                j.name,
                if j.enabled { "enabled" } else { "paused" },
                local(j.next_run_at, &j.tz)
            )
        }
        "cancel" | "delete" => {
            let j = find(&mut tx, need("id").or_else(|_| need("name"))?).await?;
            astore::delete_schedule(&mut tx, j.id).await?;
            format!("Deleted job \"{}\".", j.name)
        }
        other => bail!("unknown action {other:?}"),
    };
    tx.commit().await?;
    Ok(out)
}

// ---------- delegate_task ----------

const SUBAGENT_PROMPT: &str = "You are a subagent of Burrow. Another agent gave you one task. Work on it with your tools, \
    then reply with a complete, self-contained report of what you found or did: the parent sees only your final answer. \
    Do not ask questions; if something blocks you, say what and stop.";

struct Done {
    goal: String,
}

struct Child {
    goal: String,
    run_id: Uuid,
    conversation_id: Uuid,
    rx: oneshot::Receiver<super::Outcome>,
}

async fn delegate(state: &AppState, spec: &RunSpec, parent: &Arc<RunState>, call_id: &str, a: &Value, cancel: tokio_util::sync::CancellationToken) -> anyhow::Result<String> {
    // Own admission through commit/spawn as well as completion. A parent stopping
    // during COMMIT must not strand committed run rows without workers.
    let owned = DelegateSpec {
        owner: spec.owner,
        run_id: spec.run_id,
        conversation_id: spec.conversation_id,
        model: spec.model.clone(),
        tools: spec.tools,
        sandbox: spec.sandbox,
        project: spec.project.clone(),
        remote: spec.remote.clone(),
        background: spec.autonomy.background,
    };
    let (state, parent, call_id, a) = (state.clone(), parent.clone(), call_id.to_string(), a.clone());
    let cancel = cancel.child_token();
    let _cancel_on_drop = cancel.clone().drop_guard();
    let cleanup = crate::approvals::TOOL_SCOPE.try_with(|scope| scope.cleanup.track()).ok();
    tokio::spawn(async move {
        let _cleanup = cleanup;
        delegate_inner(&state, &owned, &parent, &call_id, &a, cancel).await
    }).await?
}

struct DelegateSpec {
    owner: Uuid,
    run_id: Uuid,
    conversation_id: Uuid,
    model: String,
    tools: bool,
    sandbox: bool,
    project: Option<crate::projects::execution::Context>,
    remote: Option<crate::agent::RemoteCtx>,
    background: Option<Priority>,
}

async fn delegate_inner(state: &AppState, spec: &DelegateSpec, parent: &Arc<RunState>, call_id: &str, a: &Value, cancel: tokio_util::sync::CancellationToken) -> anyhow::Result<String> {
    let hub = &state.autonomy;
    let mut tasks: Vec<(String, String)> = Vec::new();
    let push = |t: &Value, out: &mut Vec<(String, String)>| {
        let g = t["goal"].as_str().map(str::trim).unwrap_or("");
        if !g.is_empty() {
            out.push((g.to_string(), t["context"].as_str().unwrap_or("").trim().to_string()));
        }
    };
    match &a["tasks"] {
        Value::Array(list) => list.iter().for_each(|t| push(t, &mut tasks)),
        _ => push(a, &mut tasks),
    }
    if tasks.is_empty() {
        bail!("give at least one task with a goal");
    }
    if tasks.len() > hub.settings.subagent_parallel {
        bail!("at most {} tasks at once", hub.settings.subagent_parallel);
    }

    let mut tx = db::tenant_tx(&state.db, spec.owner).await?;
    let ua = super::reservations::admission(&mut tx, hub, spec.owner).await?;
    anyhow::ensure!(
        !cancel.is_cancelled(),
        "parent run ended before delegation admission"
    );
    let d = hub.settings.subagent;
    let per_child = ua.batch_cap(tasks.len(), d.max_tokens).map_err(anyhow::Error::msg)?;
    let budget = Budget {
        max_steps: d.max_steps,
        max_tokens: Some(per_child),
        max_seconds: d.max_seconds,
    };
    // A chat's subagents keep chat priority (the user is waiting); a job's run in the background.
    let lane = spec.background.map(|_| Priority::Subagent);

    let mut children = Vec::new();
    let mut specs = Vec::new();
    for (goal, context) in &tasks {
        let title: String = goal.chars().take(80).collect();
        let conv = astore::create_side_conversation(
            &mut tx,
            spec.owner,
            "subagent",
            &title,
            &spec.model,
            Some(SUBAGENT_PROMPT),
            Some(spec.conversation_id),
        )
        .await?;
        if let Some(project) = &spec.project {
            crate::projects::execution::lock(&mut tx, project.id, true).await?;
            let current = crate::projects::execution::resolve(&mut tx, project.id).await?;
            anyhow::ensure!(&current == project, "project execution binding changed");
            sqlx::query("UPDATE conversations SET project_id=$2 WHERE id=$1")
                .bind(conv).bind(project.id).execute(&mut *tx).await?;
        }
        let prompt = if context.is_empty() {
            goal.clone()
        } else {
            format!("{goal}\n\nContext:\n{context}")
        };
        let user_msg = store::insert_user_message(&mut tx, spec.owner, conv, None, &prompt).await?;
        let run_id = new_id();
        let asst = store::begin_assistant(&mut tx, spec.owner, conv, user_msg.id, &spec.model, run_id, None).await?;
        astore::tag_run(&mut tx, run_id, RunKind::Subagent.as_str(), Some(spec.run_id)).await?;
        super::reservations::reserve(&mut tx, spec.owner, run_id, "subagent", per_child).await?;
        let (done_tx, rx) = oneshot::channel();
        specs.push(RunSpec {
            run_id,
            owner: spec.owner,
            conversation_id: conv,
            assistant_message_id: asst,
            model: spec.model.clone(),
            history: vec![ChatMessage::new("system", SUBAGENT_PROMPT), ChatMessage::new("user", prompt)],
            branch_ids: vec![user_msg.id],
            needs_title: false,
            tools: spec.tools,
            sandbox: spec.sandbox,
            created: json!({ "user_message": user_msg, "run_id": run_id, "conversation_id": conv, "assistant_message_id": asst,
                             "model": spec.model, "parent_run_id": spec.run_id }),
            remote: if spec.project.is_some() { spec.remote.clone() } else { None },
            project: spec.project.clone(),
            rag_scope: state.rag.as_ref().map(|_| Default::default()),
            autonomy: RunCtx {
                kind: RunKind::Subagent,
                background: lane,
                budget,
                parent_cancel: Some(cancel.clone()),
                done: Some(done_tx),
            },
        });
        children.push(Child {
            goal: goal.clone(),
            run_id,
            conversation_id: conv,
            rx,
        });
    }
    anyhow::ensure!(
        !cancel.is_cancelled(),
        "parent run ended before delegation commit"
    );
    tx.commit().await?;

    for (s, c) in specs.into_iter().zip(&children) {
        parent.emit_if_live(
            "subagent.started",
            json!({ "tool_call_id": call_id, "run_id": c.run_id, "conversation_id": c.conversation_id, "goal": c.goal }),
        );
        runs::spawn(state.clone(), s);
    }

    // Dropping the delegate future drops JoinHandles, not these bounded completion
    // tasks. Each receiver and ledger write survives its parent; join_all keeps order.
    let results = join_all(children.into_iter().map(
        |Child {
             goal,
             run_id,
             conversation_id,
             rx,
         }| {
            let state = state.clone();
            let owner = spec.owner;
            let parent = Arc::downgrade(parent);
            let call_id = call_id.to_string();
            tokio::spawn(async move {
                let o = rx.await.unwrap_or_else(|_| super::reservations::abandoned(per_child));
                super::reservations::complete_retry(&state.db, owner, run_id, &o).await;
                if let Some(parent) = parent.upgrade() {
                    parent.emit_if_live(
                        "subagent.completed",
                        json!({"tool_call_id":call_id,"run_id":run_id,"conversation_id":conversation_id,
                    "status":o.status,"error":o.error,"preview":o.content.chars().take(300).collect::<String>(),
                    "tokens":o.tokens,"estimated":o.estimated,"steps":o.steps,"seconds":o.seconds}),
                    );
                }
                (Done { goal }, o)
            })
        },
    ))
    .await;

    let mut report = Vec::new();
    for (i, result) in results.into_iter().enumerate() {
        let (c, o) = result?;
        let body: String = o.content.trim().chars().take(6000).collect();
        let status = match (o.status, &o.error) {
            ("done", _) => "done".to_string(),
            (s, Some(e)) => format!("{s}: {e}"),
            (s, None) => s.to_string(),
        };
        report.push(format!(
            "## Subagent {} ({status})\nTask: {}\n\n{}",
            i + 1,
            c.goal,
            if body.is_empty() { "(no answer)".to_string() } else { body }
        ));
    }
    Ok(report.join("\n\n"))
}
