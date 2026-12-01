//! Generation runs: one tokio task per assistant reply, independent of any HTTP request.
//!
//! Every event is appended to the run's in-memory log and broadcast. Clients
//! subscribe from any sequence number (`Last-Event-ID`) and get the backlog then
//! live events, so a phone that was backgrounded picks up where it left off.
//! Partial text is flushed to Postgres every 2 s; finished runs stay in memory
//! for 10 minutes, after which a resume gets a `message.snapshot` from the DB.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use futures::{Stream, StreamExt};
use serde_json::{Value, json};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[path = "run_usage.rs"]
mod accounting;

use crate::{
    AppState, agent,
    autonomy::{self, Outcome, RunCtx, RunKind},
    compact, db,
    engine::{ChatMessage, Chunk},
    engine_sched::Priority,
    mcp, store, tools, tool_dispatch,
};

#[derive(Debug, Clone)]
pub struct RunEvent {
    pub seq: u64,
    pub kind: &'static str,
    pub data: Value,
}

impl RunEvent {
    pub fn is_end(&self) -> bool {
        self.kind == "run.ended"
    }
}

pub struct RunState {
    pub owner: Uuid,
    pub conversation_id: Uuid,
    log: Mutex<Vec<RunEvent>>,
    tx: broadcast::Sender<RunEvent>,
    finished: AtomicBool,
    finished_at: Mutex<Option<Instant>>,
    cancel: CancellationToken,
    descendants: CancellationToken,
}

impl RunState {
    pub(crate) fn emit(&self, kind: &'static str, data: Value) {
        let mut log = self.log.lock().unwrap();
        let ev = RunEvent {
            seq: log.len() as u64 + 1,
            kind,
            data,
        };
        log.push(ev.clone());
        if ev.is_end() {
            self.finished.store(true, Ordering::SeqCst);
            *self.finished_at.lock().unwrap() = Some(Instant::now());
        }
        let _ = self.tx.send(ev);
    }

    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }
    pub fn descendant_token(&self) -> CancellationToken {
        self.descendants.clone()
    }
    pub(crate) fn emit_if_live(&self, kind: &'static str, data: Value) {
        let mut log = self.log.lock().unwrap();
        if self.finished.load(Ordering::SeqCst) || self.cancel.is_cancelled() || self.descendants.is_cancelled() {
            return;
        }
        let ev = RunEvent {
            seq: log.len() as u64 + 1,
            kind,
            data,
        };
        log.push(ev.clone());
        let _ = self.tx.send(ev);
    }

    pub fn first_event(&self) -> Option<RunEvent> {
        self.log.lock().unwrap().first().cloned()
    }

    /// Events with `seq > after`, then live events, ending after `run.ended`.
    pub fn subscribe(self: &Arc<Self>, after: u64) -> impl Stream<Item = RunEvent> + Send + 'static {
        let this = self.clone();
        async_stream::stream! {
            let mut last = after;
            loop {
                // Take the backlog and subscribe under the same lock so nothing slips between.
                let (backlog, mut rx) = {
                    let log = this.log.lock().unwrap();
                    (log.iter().filter(|e| e.seq > last).cloned().collect::<Vec<_>>(), this.tx.subscribe())
                };
                for ev in backlog {
                    last = ev.seq;
                    let end = ev.is_end();
                    yield ev;
                    if end { return; }
                }
                loop {
                    match rx.recv().await {
                        Ok(ev) if ev.seq <= last => continue,
                        Ok(ev) => {
                            last = ev.seq;
                            let end = ev.is_end();
                            yield ev;
                            if end { return; }
                        }
                        // Fell behind the broadcast buffer: resync from the log.
                        Err(broadcast::error::RecvError::Lagged(_)) => break,
                        Err(broadcast::error::RecvError::Closed) => return,
                    }
                }
            }
        }
    }
}

#[derive(Default)]
pub struct Registry {
    runs: Mutex<HashMap<Uuid, Arc<RunState>>>,
}

impl Registry {
    pub fn get(&self, id: Uuid, owner: Uuid) -> Option<Arc<RunState>> {
        self.runs.lock().unwrap().get(&id).filter(|r| r.owner == owner).cloned()
    }

    pub fn cancel(&self, id: Uuid, owner: Uuid) -> bool {
        match self.get(id, owner) {
            Some(r) if !r.finished.load(Ordering::SeqCst) => {
                r.cancel.cancel();
                true
            }
            _ => false,
        }
    }

    /// The unfinished run of a conversation, if any.
    pub fn active_in(&self, owner: Uuid, conversation_id: Uuid) -> Option<Uuid> {
        self.runs
            .lock()
            .unwrap()
            .iter()
            .find(|(_, r)| r.owner == owner && r.conversation_id == conversation_id && !r.finished.load(Ordering::SeqCst))
            .map(|(id, _)| *id)
    }

    /// Unfinished runs of one user: (run id, conversation id).
    pub fn active_for(&self, owner: Uuid) -> Vec<(Uuid, Uuid)> {
        self.runs
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, r)| r.owner == owner && !r.finished.load(Ordering::SeqCst))
            .map(|(id, r)| (*id, r.conversation_id))
            .collect()
    }

    /// Cancel every unfinished run of one user (account deletion).
    pub fn cancel_all(&self, owner: Uuid) {
        for r in self.runs.lock().unwrap().values() {
            if r.owner == owner && !r.finished.load(Ordering::SeqCst) {
                r.cancel.cancel();
            }
        }
    }

    /// Cancel every unfinished run on the server (global ESTOP kill). Returns how many.
    pub fn cancel_everything(&self) -> usize {
        let mut n = 0;
        for r in self.runs.lock().unwrap().values() {
            if !r.finished.load(Ordering::SeqCst) {
                r.cancel.cancel();
                n += 1;
            }
        }
        n
    }

    /// Unfinished runs of one user.
    pub fn active_count(&self, owner: Uuid) -> usize {
        self.runs
            .lock()
            .unwrap()
            .values()
            .filter(|r| r.owner == owner && !r.finished.load(Ordering::SeqCst))
            .count()
    }

    fn insert(&self, id: Uuid, owner: Uuid, conversation_id: Uuid, parent: Option<&CancellationToken>) -> Arc<RunState> {
        let (tx, _) = broadcast::channel(1024);
        let cancel = parent.map(CancellationToken::child_token).unwrap_or_default();
        let st = Arc::new(RunState {
            owner,
            conversation_id,
            log: Mutex::new(Vec::new()),
            tx,
            finished: AtomicBool::new(false),
            finished_at: Mutex::new(None),
            descendants: cancel.child_token(),
            cancel,
        });
        self.runs.lock().unwrap().insert(id, st.clone());
        st
    }

    #[cfg(test)]
    pub(crate) fn insert_test_run(&self,id:Uuid,owner:Uuid,conversation:Uuid)->Arc<RunState> {
        self.insert(id,owner,conversation,None)
    }

    /// A server-driven run with no model behind it (ship prepare/publish, PR
    /// monitor polls). Registering it makes tool dispatch, approvals, cancel
    /// (`/v1/runs/{id}/cancel`) and live event streams work like any other run.
    pub(crate) fn insert_detached(&self, id: Uuid, owner: Uuid, conversation_id: Uuid) -> Arc<RunState> {
        self.insert(id, owner, conversation_id, None)
    }

    /// Drop finished runs older than 10 minutes.
    pub fn sweep(&self) {
        self.runs
            .lock()
            .unwrap()
            .retain(|_, r| r.finished_at.lock().unwrap().is_none_or(|t| t.elapsed() < Duration::from_secs(600)));
    }
}

struct ToolUse {
    calls: Value,
    sources: Value,
}

pub struct RunSpec {
    pub run_id: Uuid,
    pub owner: Uuid,
    pub conversation_id: Uuid,
    pub assistant_message_id: Uuid,
    pub model: String,
    pub history: Vec<ChatMessage>,
    /// Message ids of the non-system entries of `history`, in order (for compaction checkpoints).
    pub branch_ids: Vec<Uuid>,
    pub needs_title: bool,
    /// Offer the built-in tools (web search, fetch URL).
    pub tools: bool,
    /// Also offer the sandbox tools (shell and files in the user's own container).
    pub sandbox: bool,
    /// First event of the stream (e.g. the created user message), if any.
    pub created: Value,
    /// Tools run on the user's computer through `harness-cli agent` (remote control).
    pub remote: Option<agent::RemoteCtx>,
    pub project: Option<crate::projects::execution::Context>,
    /// Attachments from this branch; an empty scope still permits owned/shared KB search.
    pub rag_scope: Option<crate::rag::Scope>,
    /// Lane, budget and parent of the run (default: an interactive chat turn).
    pub autonomy: RunCtx,
}

pub fn spawn(state: AppState, spec: RunSpec) -> Arc<RunState> {
    let run = state
        .runs
        .insert(spec.run_id, spec.owner, spec.conversation_id, spec.autonomy.parent_cancel.as_ref());
    run.emit("message.created", spec.created.clone());
    state.events.publish(
        spec.owner,
        "run.started",
        json!({ "run_id": spec.run_id, "conversation_id": spec.conversation_id, "assistant_message_id": spec.assistant_message_id,
                "remote": spec.remote.as_ref().map(|r| json!({ "session_id": r.session_id, "host": r.host })) }),
    );
    let r = run.clone();
    tokio::spawn(async move { drive(state, spec, r).await });
    run
}

pub(crate) async fn sleep_until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

fn time_over(budget: &autonomy::Budget) -> String {
    format!("time ({} s)", budget.max_seconds.unwrap_or(0))
}

async fn drive(state: AppState, mut spec: RunSpec, run: Arc<RunState>) {
    let _descendants = run.descendants.clone().drop_guard();
    let done = spec.autonomy.done.take();
    // While this guard lives, background work yields the engine to us.
    let _interactive = spec.autonomy.background.is_none().then(|| state.engine_slots.interactive());
    let budget = spec.autonomy.budget;
    let lane = spec.autonomy.background.unwrap_or(Priority::Interactive);
    let max_steps = if spec.autonomy.kind == RunKind::Chat && spec.remote.is_some() {
        agent::MAX_STEPS
    } else {
        budget.max_steps
    };
    let deadline = budget.max_seconds.map(|s| tokio::time::Instant::now() + Duration::from_secs(s));

    let started = Instant::now();
    let mut first_content: Option<f64> = None;
    let (mut content, mut thinking) = (String::new(), String::new());
    let mut accounting = accounting::Accounting::default();
    let mut finish_reason: Option<String> = None;
    let mut cancelled = false;
    let mut over_budget: Option<String> = None;
    let mut announced = false;
    let mut steps_used: usize = 0;
    let mut last_flush = Instant::now();
    let mut history = spec.history.clone();
    // Memory, skills and selected plan context freeze during cancellable setup.
    let mut learn = crate::learning::RunLearning {
        owner: spec.owner,
        conversation_id: spec.conversation_id,
        run_id: spec.run_id,
        ..Default::default()
    };
    let mut tool_log: Vec<Value> = Vec::new();
    let mut sources: Vec<Value> = Vec::new();
    // MCP servers' tools join the built-in ones.
    let mut mcp_tools = mcp::RunTools::default();
    let mut tool_defs = None;
    let mut setup_error = None;
    let mut params = None;
    let setup = async {
        let mut privacy_tx=db::tenant_tx(&state.db,spec.owner).await?;
        let shared=crate::project_sharing::is_shared(&mut privacy_tx,spec.conversation_id).await?;
        privacy_tx.commit().await?;
        let planning = {
            let mut tx=db::tenant_tx(&state.db,spec.owner).await?;
            let value=crate::chat_mode::planning(&mut tx,spec.conversation_id).await?;
            tx.commit().await?; value
        };
        if let Some(ctx)=&spec.project {
            let mut tx=db::tenant_tx(&state.db,spec.owner).await?;
            let current=crate::projects::execution::resolve(&mut tx,ctx.id).await?;
            anyhow::ensure!(&current==ctx,"project binding changed");
            let context=crate::projects::execution::instructions(ctx,crate::projects::map(&mut tx,ctx.id).await?);
            let private=crate::learning::privacy::has_private_boundary(&context);
            crate::learning::record_context(&mut tx,spec.conversation_id,&["project map context".into()],private).await?;
            tx.commit().await?;
            history.insert(0,ChatMessage::new("system",context));
        }
        params = crate::workspace::conversation_params(&state.db, spec.owner, spec.conversation_id).await;
        let mut offer_rag = false;
        if let (Some(rag), Some(scope)) = (state.rag.as_ref(), spec.rag_scope.as_ref()) {
            if !scope.is_empty() {
                let augmented = rag.augment(spec.owner, scope, &mut history, |kind, data| run.emit(kind, data)).await;
                if augmented.injected {
                    let mut tx = db::tenant_tx(&state.db, spec.owner).await?;
                    crate::learning::record_context(&mut tx, spec.conversation_id, &["attached document context".into()], augmented.private).await?;
                    tx.commit().await?;
                }
                sources = augmented.sources;
            }
            offer_rag = spec.tools && (!scope.is_empty() || rag.has_knowledge(spec.owner).await);
        }
        if !shared {
        learn = crate::learning::prepare(
            &state.db,
            &state.learning,
            spec.owner,
            spec.conversation_id,
            spec.run_id,
            &mut history,
        )
        .await;
        learn.unattended = spec.autonomy.background.is_some();
        if crate::lifeos::prepare(&state.db, spec.owner, spec.project.as_ref().map(|p|p.id), &mut history).await {
            learn.private_context = true;
            learn.tainted = true;
            if !learn.taint_reasons.iter().any(|reason| reason == "private-boundary plan context") {
                learn.taint_reasons.push("private-boundary plan context".into());
            }
            let saved: anyhow::Result<()> = async {
                let mut tx = db::tenant_tx(&state.db, spec.owner).await?;
                crate::learning::record_context(&mut tx, spec.conversation_id, &learn.taint_reasons, true).await?;
                tx.commit().await?;
                Ok(())
            }
            .await;
            if saved.is_err() {
                learn.enabled = false;
            }
        }
        }
        mcp_tools = if spec.tools {
            mcp::run_tools(&state, spec.owner, spec.sandbox, spec.conversation_id).await
        } else {
            Default::default()
        };
        tool_defs = spec.tools.then(|| {
            let mut d = tools::definitions(&state.cfg, spec.sandbox);
            if let Value::Array(a) = &mut d {
                a.extend(mcp_tools.defs.iter().cloned());
                if offer_rag { a.extend(crate::rag::Rag::tool_definitions()); }
            }
            autonomy::tools::extend_definitions(&state, &spec, &mut d);
            if spec.sandbox && spec.remote.is_none() && spec.autonomy.may_delegate() {
                if let Some(defs)=d.as_array_mut() {defs.push(crate::provider_bridge::definition());}
            }
            if state.cfg.tools_enabled {
                if let Value::Array(defs) = &mut d { defs.push(tool_dispatch::definition()); }
            }
            d
        });
        if let Some(rc) = &spec.remote {
            if let Ok(mut tx) = db::tenant_tx(&state.db, spec.owner).await {
                if let Ok(s) = agent::get(&mut tx, rc.session_id).await {
                    let agent_defs = agent::definitions(&s);
                    match &mut tool_defs {
                        Some(Value::Array(a)) => a.extend(agent_defs),
                        _ => {
                            let mut defs = tools::definitions(&state.cfg, false).as_array().cloned().unwrap_or_default();
                            defs.extend(agent_defs);
                            tool_defs = Some(Value::Array(defs));
                        }
                    }
                }
                let _ = tx.commit().await;
            }
        }
        if learn.enabled {
            let defs = tool_defs.get_or_insert_with(|| Value::Array(vec![]));
            if let Value::Array(a) = defs {
                a.extend(crate::learning::tools::definitions());
            }
        }
        let defs = tool_defs.get_or_insert_with(|| Value::Array(vec![]));
        if let Value::Array(defs) = defs {
            defs.extend(crate::lifeos::definitions().as_array().cloned().unwrap_or_default());
            if spec.project.is_some() { defs.push(crate::projects::tool_definition()); }
        }
        if let Some(ev) = compact::prepare(
            &state,
            spec.owner,
            spec.conversation_id,
            &mut history,
            &spec.branch_ids,
            lane,
            &run.cancel,
            deadline,
        )
        .await
        {
            run.emit("context.compacted", ev);
        }
        if planning {
            spec.tools=false;
            spec.remote=None;
            tool_defs=None;
            mcp_tools=Default::default();
            learn.enabled=false;
            history.insert(0,ChatMessage::new("system",crate::chat_mode::INSTRUCTION));
        }
        anyhow::Ok(())
    };
    tokio::select! {
        biased;
        _ = run.cancel.cancelled() => { cancelled = true; }
        _ = sleep_until(deadline) => { over_budget = Some(time_over(&budget)); }
        result = setup => { setup_error = result.err(); }
    }

    let spec = Arc::new(spec);
    let dispatcher = tool_dispatch::Dispatch::new(state.clone(), spec.clone(), run.clone(), mcp_tools, tool_defs.as_ref(), deadline, learn);

    let result: anyhow::Result<()> = async {
        if let Some(error) = setup_error { return Err(error); }
        if cancelled || over_budget.is_some() {
            return Ok(());
        }
        for step in 0..max_steps {
            // Last step offers no tools, so the model must answer with what it has.
            let defs = if step + 1 < max_steps { tool_defs.as_ref() } else { None };
            if let Some(ev) = compact::trim_for_step(&state, &mut history) {
                run.emit("context.compacted", ev);
            }
            let mut calls: Vec<(String, String, String)>; // id, name, args
            let step_text: String;
            // One engine call; retried when chat preempts this background run.
            loop {
                if let Some(max) = budget.max_tokens.filter(|m| accounting.total() > *m) {
                    over_budget = Some(format!("tokens ({max})"));
                    return Ok(());
                }
                if !announced && state.engine_slots.available_permits() == 0 {
                    run.emit("run.queued", json!({}));
                }
                let permit = tokio::select! {
                    p = state.engine_slots.acquire(lane) => p,
                    _ = run.cancel.cancelled() => { cancelled = true; return Ok(()); }
                    _ = sleep_until(deadline) => { over_budget = Some(time_over(&budget)); return Ok(()); }
                };
                if !announced {
                    announced = true;
                    run.emit(
                        "run.started",
                        json!({
                            "run_id": spec.run_id, "conversation_id": spec.conversation_id,
                            "assistant_message_id": spec.assistant_message_id, "model": spec.model,
                        }),
                    );
                }
                let preempt = permit.preempted();
                let (c0, t0) = (content.len(), thinking.len());
                let mut step_calls: Vec<(String, String, String)> = Vec::new();
                let mut text = String::new();
                let mut preempted = false;
                let mut stream = tokio::select! {
                    biased;
                    _ = run.cancel.cancelled() => { cancelled = true; return Ok(()); }
                    _ = sleep_until(deadline) => { over_budget = Some(time_over(&budget)); return Ok(()); }
                    _ = preempt.cancelled() => {
                        accounting.reconcile();
                        drop(permit);
                        run.emit("run.preempted", json!({ "content": content, "thinking": thinking }));
                        continue;
                    }
                    s = async {
                        accounting.start(&spec.model, &history, defs)?;
                        state.engine.stream_chat_with(&spec.model, &history, defs, params.as_ref()).await
                    } => s?,
                };
                loop {
                    tokio::select! {
                        _ = run.cancel.cancelled() => { cancelled = true; break; }
                        _ = preempt.cancelled() => { preempted = true; break; }
                        _ = sleep_until(deadline) => { over_budget = Some(time_over(&budget)); break; }
                        item = stream.next() => match item {
                            None => break,
                            Some(Err(e)) => return Err(e),
                            Some(Ok(Chunk::Thinking(t))) => {
                                accounting.output(t.len());
                                thinking.push_str(&t);
                                run.emit("thinking.delta", json!({ "text": t }));
                            }
                            Some(Ok(Chunk::Content(t))) => {
                                accounting.output(t.len());
                                first_content.get_or_insert(started.elapsed().as_secs_f64());
                                content.push_str(&t);
                                text.push_str(&t);
                                run.emit("message.delta", json!({ "text": t }));
                            }
                            Some(Ok(Chunk::ToolCall { index, id, name, args })) => {
                                accounting.output(args.len());
                                accounting.output(name.as_ref().map_or(0, String::len));
                                accounting.output(id.as_ref().map_or(0, String::len));
                                anyhow::ensure!(index < 64, "engine returned too many tool calls (maximum 64)");
                                if step_calls.len() <= index {
                                    step_calls.resize(index + 1, Default::default());
                                }
                                let c = &mut step_calls[index];
                                if let Some(id) = id { c.0 = id; }
                                if let Some(n) = name { c.1 = n; }
                                c.2.push_str(&args);
                            }
                            Some(Ok(Chunk::Usage(u))) => { accounting.usage(&u); run.emit("usage", accounting.snapshot()); }
                            Some(Ok(Chunk::Finish(f))) => finish_reason = Some(f),
                        }
                    }
                    // Include previous attempts, the current prompt/schemas, and every emitted delta.
                    if let Some(max) = budget.max_tokens {
                        if accounting.total() > max {
                            over_budget = Some(format!("tokens ({max})"));
                            break;
                        }
                    }
                    if last_flush.elapsed() > Duration::from_secs(2) {
                        last_flush = Instant::now();
                        if let Ok(mut tx) = db::tenant_tx(&state.db, spec.owner).await {
                            let _ = store::save_partial(&mut tx, spec.assistant_message_id, &content, &thinking).await;
                            let _ = tx.commit().await;
                        }
                    }
                }
                drop(stream);
                drop(permit);
                accounting.reconcile();
                if let Some(max) = budget.max_tokens.filter(|m| accounting.total() > *m) {
                    over_budget.get_or_insert(format!("tokens ({max})"));
                }
                if cancelled || over_budget.is_some() {
                    return Ok(());
                }
                if preempted {
                    // Discard its visible partial answer, but retain this attempt's charge.
                    content.truncate(c0);
                    thinking.truncate(t0);
                    run.emit("run.preempted", json!({ "content": content, "thinking": thinking }));
                    continue;
                }
                steps_used += 1;
                calls = step_calls;
                step_text = text;
                break;
            }
            calls.retain(|c| !c.1.is_empty());
            if cancelled || over_budget.is_some() || calls.is_empty() {
                break;
            }

            // Engine permits are released before tools, delegation and approval waits.
            for (i, c) in calls.iter_mut().enumerate() {
                // Canonical IDs cannot collide with another model call or an inner sequence.
                c.0 = format!("call_{step}_{i}");
            }
            let tc: Vec<Value> = calls
                .iter()
                .map(|(id, name, args)| json!({ "id": id, "type": "function", "function": { "name": name, "arguments": args } }))
                .collect();
            let mut asst = ChatMessage::new("assistant", step_text);
            asst.tool_calls = Some(Value::Array(tc));
            history.push(asst);
            if !content.is_empty() && !content.ends_with("\n\n") {
                content.push_str("\n\n");
                // Live viewers get the same paragraph break as the saved text.
                run.emit("message.delta", json!({ "text": "\n\n" }));
            }
            let before = dispatcher.records().len();
            for (id, name, args) in &calls {
                let args_v: Value = if args.trim().is_empty() { json!({}) } else { serde_json::from_str(args).unwrap_or_else(|_| json!(args)) };
                let record = dispatcher.call(id.clone(), name.clone(), args_v, None, run.cancel_token()).await;
                history.push(record.message());
                if let Some(error) = dispatcher.failure() { anyhow::bail!("{error}"); }
                if run.cancel.is_cancelled() { cancelled = true; break; }
                if deadline.is_some_and(|d| tokio::time::Instant::now() >= d) { over_budget = Some(time_over(&budget)); break; }
            }
            // Inner calls are a separate, valid assistant/tool exchange after all outer replies.
            let inner: Vec<_> = dispatcher.records().into_iter().skip(before).filter(|r| r.parent.is_some()).collect();
            if !inner.is_empty() && !cancelled && over_budget.is_none() {
                let mut message = ChatMessage::new("assistant", "Actions performed inside code_mode (results retained independently of the program's return value).");
                message.tool_calls = Some(json!(inner.iter().map(|r| json!({"id":r.id,"type":"function","function":{"name":r.name,"arguments":r.arguments.to_string()}})).collect::<Vec<_>>()));
                history.push(message);
                history.extend(inner.iter().map(tool_dispatch::Record::message));
            }
            if cancelled || over_budget.is_some() {
                break;
            }
        }
        Ok(())
    }
    .await;

    // All early exits (including send/stream errors, cancellation and timeout) reconcile once.
    accounting.reconcile();
    // Generation has ended. Stop descendants without cancelling optional title work.
    run.descendants.cancel();
    // Owned CodeMode supervisors retain their slot and close inner approvals before run.ended.
    dispatcher.wait_idle().await;
    let learn = dispatcher.learning.lock().unwrap().clone();
    for record in dispatcher.records() {
        sources.extend(record.sources.clone());
        tool_log.push(record.log());
    }

    let usage = accounting.snapshot();
    run.emit("usage", usage.clone());

    let (status, err) = match (&result, cancelled, &over_budget) {
        (_, true, _) => ("cancelled", None),
        (Err(e), _, _) => ("failed", Some(e.to_string())),
        (Ok(()), _, Some(what)) => ("failed", Some(format!("budget exceeded: {what}"))),
        (Ok(()), _, None) => ("done", None),
    };
    let thinking_seconds = (!thinking.is_empty()).then(|| first_content.unwrap_or(started.elapsed().as_secs_f64()));
    let extra = json!({ "finish_reason": finish_reason, "thinking_seconds": thinking_seconds, "sources": sources });
    let tools_used = (!tool_log.is_empty() || !sources.is_empty()).then(|| ToolUse {
        calls: if tool_log.is_empty() { Value::Null } else { Value::Array(tool_log) },
        sources: Value::Array(sources),
    });
    finish(
        &state,
        &spec,
        &run,
        &content,
        &thinking,
        Some(&usage),
        tools_used.as_ref(),
        status,
        err.as_deref(),
        extra,
    )
    .await;
    crate::learning::after_run(state.clone(), learn, status);
    if let Some(done) = done {
        let _ = done.send(Outcome {
            status,
            content,
            error: err,
            tokens: accounting.total(),
            estimated: accounting.estimated(),
            measured_tokens: usage["measured_tokens"].as_u64().unwrap_or(0),
            estimated_tokens: usage["estimated_tokens"].as_u64().unwrap_or(0),
            steps: steps_used,
            seconds: started.elapsed().as_secs_f64(),
        });
    }
}

#[allow(clippy::too_many_arguments)]
async fn finish(
    state: &AppState,
    spec: &RunSpec,
    run: &RunState,
    content: &str,
    thinking: &str,
    usage: Option<&Value>,
    tools_used: Option<&ToolUse>,
    status: &'static str,
    err: Option<&str>,
    extra: Value,
) {
    let saved = async {
        let mut tx = db::tenant_tx(&state.db, spec.owner).await?;
        store::finish_run(
            &mut tx,
            spec.run_id,
            spec.assistant_message_id,
            content,
            thinking,
            usage,
            status,
            err,
        )
        .await?;
        if let Some(t) = tools_used {
            store::save_tool_use(&mut tx, spec.assistant_message_id, &t.calls, &t.sources).await?;
        }
        tx.commit().await
    }
    .await;
    if let Err(e) = saved {
        tracing::error!(run_id = %spec.run_id, error = ?e, "saving run result failed");
    }
    match status {
        "done" => {
            let mut data = json!({ "assistant_message_id": spec.assistant_message_id });
            if let (Value::Object(d), Value::Object(x)) = (&mut data, extra) {
                d.extend(x);
            }
            run.emit("message.completed", data);
            if spec.needs_title {
                make_title(state, spec, content, run).await;
            }
        }
        "cancelled" => run.emit("run.cancelled", json!({})),
        _ => {
            tracing::warn!(run_id = %spec.run_id, error = err.unwrap_or(""), "run failed");
            let code = if err.is_some_and(|e| e.starts_with("budget exceeded")) {
                "budget_exceeded"
            } else {
                "engine_error"
            };
            run.emit("run.failed", json!({ "code": code, "message": err.unwrap_or("unknown error") }));
        }
    }
    if spec.needs_title {
        let title = fallback_title(&spec.history);
        if !title.is_empty() {
            let saved = async {
                let mut tx = db::tenant_tx(&state.db, spec.owner).await?;
                let changed = store::set_title_if_empty(&mut tx, spec.conversation_id, &title).await?;
                tx.commit().await?;
                Ok::<bool, sqlx::Error>(changed)
            }.await;
            if matches!(saved, Ok(true)) { run.emit("title.updated", json!({"conversation_id":spec.conversation_id,"title":title})); }
        }
    }
    run.emit("run.ended", json!({ "status": status }));
    state.events.publish(
        spec.owner,
        "run.ended",
        json!({ "run_id": spec.run_id, "conversation_id": spec.conversation_id, "status": status }),
    );
    state.events.publish(
        spec.owner,
        "conversation.updated",
        json!({ "conversation_id": spec.conversation_id }),
    );
}

async fn make_title(state: &AppState, spec: &RunSpec, reply: &str, run: &RunState) {
    let first_user = spec
        .history
        .iter()
        .rev()
        .find(|m| m.role == "user")
        .map(|m| m.content.as_str())
        .unwrap_or("");
    let clip = |s: &str| s.chars().take(1500).collect::<String>();
    let prompt = [
        ChatMessage::new(
            "system",
            "Write a short title (3 to 6 words) for this conversation. Reply with the title only, no quotes or final punctuation.",
        ),
        ChatMessage::new("user", format!("User: {}\n\nAssistant: {}", clip(first_user), clip(reply))),
    ];
    let lane = spec.autonomy.background.unwrap_or(Priority::Interactive);
    let work = async {
        let title_model = match state.engine.title_model().await {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(error = %e, "no model for titles");
                return;
            }
        };
        let permit = state.engine_slots.acquire(lane).await;
        let result = state.engine.complete(&title_model, &prompt, 24).await;
        drop(permit);
        let title = match result {
            Ok(t) => t
                .trim()
                .trim_matches(|c| c == '"' || c == '\'')
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(80)
                .collect::<String>(),
            Err(e) => {
                tracing::warn!(error = %e, "title generation failed");
                return;
            }
        };
        if title.is_empty() {
            return;
        }
        let saved = async {
            let mut tx = db::tenant_tx(&state.db, spec.owner).await?;
            let changed = store::set_title_if_empty(&mut tx, spec.conversation_id, &title).await?;
            tx.commit().await?;
            Ok::<bool, sqlx::Error>(changed)
        }
        .await;
        if matches!(saved, Ok(true)) {
            run.emit("title.updated", json!({ "conversation_id": spec.conversation_id, "title": title }));
            state.events.publish(
                spec.owner,
                "conversation.updated",
                json!({ "conversation_id": spec.conversation_id }),
            );
        }
    };
    let _ = tokio::select! {
        _ = tokio::time::timeout(std::time::Duration::from_secs(30), work) => {}
        _ = run.cancel.cancelled() => {}
    };
}

fn fallback_title(history: &[ChatMessage]) -> String {
    history.iter().find(|m| m.role == "user").map(|m| m.content.split_whitespace().take(8).collect::<Vec<_>>().join(" ").chars().take(80).collect()).unwrap_or_default()
}

#[cfg(test)]
mod title_fallback_tests {
    use super::*;
    #[test] fn names_use_the_first_user_message_and_are_bounded() {
        let history = vec![ChatMessage::new("system", "private instructions"), ChatMessage::new("user", "  Design a new app\nfor my team today please "), ChatMessage::new("user", "later message")];
        assert_eq!(fallback_title(&history), "Design a new app for my team today");
        assert!(fallback_title(&[]).is_empty());
    }
}
