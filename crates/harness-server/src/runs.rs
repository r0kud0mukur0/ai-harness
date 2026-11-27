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

use crate::{
    AppState, db,
    engine::{ChatMessage, Chunk},
    store, tools,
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
    log: Mutex<Vec<RunEvent>>,
    tx: broadcast::Sender<RunEvent>,
    finished: AtomicBool,
    finished_at: Mutex<Option<Instant>>,
    cancel: CancellationToken,
}

impl RunState {
    fn emit(&self, kind: &'static str, data: Value) {
        let mut log = self.log.lock().unwrap();
        let ev = RunEvent { seq: log.len() as u64 + 1, kind, data };
        log.push(ev.clone());
        if ev.is_end() {
            self.finished.store(true, Ordering::SeqCst);
            *self.finished_at.lock().unwrap() = Some(Instant::now());
        }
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

    /// Cancel every unfinished run of one user (account deletion).
    pub fn cancel_all(&self, owner: Uuid) {
        for r in self.runs.lock().unwrap().values() {
            if r.owner == owner && !r.finished.load(Ordering::SeqCst) {
                r.cancel.cancel();
            }
        }
    }

    fn insert(&self, id: Uuid, owner: Uuid) -> Arc<RunState> {
        let (tx, _) = broadcast::channel(1024);
        let st = Arc::new(RunState {
            owner,
            log: Mutex::new(Vec::new()),
            tx,
            finished: AtomicBool::new(false),
            finished_at: Mutex::new(None),
            cancel: CancellationToken::new(),
        });
        self.runs.lock().unwrap().insert(id, st.clone());
        st
    }

    /// Drop finished runs older than 10 minutes.
    pub fn sweep(&self) {
        self.runs.lock().unwrap().retain(|_, r| {
            r.finished_at.lock().unwrap().is_none_or(|t| t.elapsed() < Duration::from_secs(600))
        });
    }
}

/// Most engine round trips per reply (tool call, result, tool call, …).
const MAX_STEPS: usize = 8;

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
    pub needs_title: bool,
    /// Offer the built-in tools (web search, fetch URL).
    pub tools: bool,
    /// Also offer the sandbox tools (shell and files in the user's own container).
    pub sandbox: bool,
    /// First event of the stream (e.g. the created user message), if any.
    pub created: Value,
}

pub fn spawn(state: AppState, spec: RunSpec) -> Arc<RunState> {
    let run = state.runs.insert(spec.run_id, spec.owner);
    run.emit("message.created", spec.created.clone());
    let r = run.clone();
    tokio::spawn(async move { drive(state, spec, r).await });
    run
}

async fn drive(state: AppState, spec: RunSpec, run: Arc<RunState>) {
    if state.engine_slots.available_permits() == 0 {
        run.emit("run.queued", json!({}));
    }
    let permit = tokio::select! {
        p = state.engine_slots.clone().acquire_owned() => Some(p.expect("semaphore closed")),
        _ = run.cancel.cancelled() => None,
    };
    if permit.is_none() {
        finish(&state, &spec, &run, "", "", None, None, "cancelled", None, json!({})).await;
        return;
    }

    run.emit(
        "run.started",
        json!({
            "run_id": spec.run_id, "conversation_id": spec.conversation_id,
            "assistant_message_id": spec.assistant_message_id, "model": spec.model,
        }),
    );

    let started = Instant::now();
    let mut first_content: Option<f64> = None;
    let (mut content, mut thinking) = (String::new(), String::new());
    let mut usage: Option<Value> = None;
    let mut finish_reason: Option<String> = None;
    let mut cancelled = false;
    let mut last_flush = Instant::now();
    let mut history = spec.history.clone();
    let mut tool_log: Vec<Value> = Vec::new();
    let mut sources: Vec<Value> = Vec::new();
    let tool_ctx = tools::ToolCtx { cfg: &state.cfg, sandboxes: state.sandboxes.as_deref(), owner: spec.owner };
    let tool_defs = spec.tools.then(|| tools::definitions(&state.cfg, spec.sandbox));

    let result: anyhow::Result<()> = async {
        for step in 0..MAX_STEPS {
            // Last step offers no tools, so the model must answer with what it has.
            let defs = if step + 1 < MAX_STEPS { tool_defs.as_ref() } else { None };
            let mut stream = state.engine.stream_chat(&spec.model, &history, defs).await?;
            let mut calls: Vec<(String, String, String)> = Vec::new(); // id, name, args
            let mut step_text = String::new();
            loop {
                tokio::select! {
                    _ = run.cancel.cancelled() => { cancelled = true; break; }
                    item = stream.next() => match item {
                        None => break,
                        Some(Err(e)) => return Err(e),
                        Some(Ok(Chunk::Thinking(t))) => {
                            thinking.push_str(&t);
                            run.emit("thinking.delta", json!({ "text": t }));
                        }
                        Some(Ok(Chunk::Content(t))) => {
                            first_content.get_or_insert(started.elapsed().as_secs_f64());
                            content.push_str(&t);
                            step_text.push_str(&t);
                            run.emit("message.delta", json!({ "text": t }));
                        }
                        Some(Ok(Chunk::ToolCall { index, id, name, args })) => {
                            if calls.len() <= index {
                                calls.resize(index + 1, Default::default());
                            }
                            let c = &mut calls[index];
                            if let Some(id) = id { c.0 = id; }
                            if let Some(n) = name { c.1 = n; }
                            c.2.push_str(&args);
                        }
                        Some(Ok(Chunk::Usage(u))) => { run.emit("usage", u.clone()); usage = Some(u); }
                        Some(Ok(Chunk::Finish(f))) => finish_reason = Some(f),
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
            calls.retain(|c| !c.1.is_empty());
            if cancelled || calls.is_empty() {
                break;
            }

            // Run the requested tools and feed the results back.
            for (i, c) in calls.iter_mut().enumerate() {
                if c.0.is_empty() {
                    c.0 = format!("call_{step}_{i}");
                }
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
            }
            for (id, name, args) in &calls {
                let args_v: Value = serde_json::from_str(args).unwrap_or_else(|_| json!(args));
                run.emit("tool.started", json!({ "id": id, "name": name, "arguments": args_v }));
                let t0 = Instant::now();
                let out = tokio::select! {
                    r = tools::run(&tool_ctx, name, args) => r,
                    _ = run.cancel.cancelled() => { cancelled = true; break; }
                };
                let (ok, text, src) = match out {
                    Ok(o) => (true, o.text, o.sources),
                    Err(e) => (false, format!("Error: {e:#}"), vec![]),
                };
                let preview: String = text.chars().take(300).collect();
                run.emit(
                    "tool.completed",
                    json!({ "id": id, "name": name, "ok": ok, "preview": preview,
                            "sources": src, "seconds": t0.elapsed().as_secs_f64() }),
                );
                tool_log.push(json!({ "id": id, "name": name, "arguments": args_v, "ok": ok, "result_chars": text.len() }));
                sources.extend(src);
                let mut m = ChatMessage::new("tool", text);
                m.tool_call_id = Some(id.clone());
                history.push(m);
            }
            if cancelled {
                break;
            }
        }
        Ok(())
    }
    .await;
    drop(permit);

    let (status, err) = match (&result, cancelled) {
        (_, true) => ("cancelled", None),
        (Err(e), _) => ("failed", Some(e.to_string())),
        (Ok(()), _) => ("done", None),
    };
    let thinking_seconds = (!thinking.is_empty()).then(|| first_content.unwrap_or(started.elapsed().as_secs_f64()));
    let extra = json!({ "finish_reason": finish_reason, "thinking_seconds": thinking_seconds, "sources": sources });
    let tools_used =
        (!tool_log.is_empty()).then(|| ToolUse { calls: Value::Array(tool_log), sources: Value::Array(sources) });
    finish(&state, &spec, &run, &content, &thinking, usage.as_ref(), tools_used.as_ref(), status, err.as_deref(), extra)
        .await;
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
        store::finish_run(&mut tx, spec.run_id, spec.assistant_message_id, content, thinking, usage, status, err).await?;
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
            run.emit("run.failed", json!({ "code": "engine_error", "message": err.unwrap_or("unknown error") }));
        }
    }
    run.emit("run.ended", json!({ "status": status }));
}

async fn make_title(state: &AppState, spec: &RunSpec, reply: &str, run: &RunState) {
    let first_user = spec.history.iter().rev().find(|m| m.role == "user").map(|m| m.content.as_str()).unwrap_or("");
    let clip = |s: &str| s.chars().take(1500).collect::<String>();
    let prompt = [
        ChatMessage::new(
            "system",
            "Write a short title (3 to 6 words) for this conversation. Reply with the title only, no quotes or final punctuation.",
        ),
        ChatMessage::new("user", format!("User: {}\n\nAssistant: {}", clip(first_user), clip(reply))),
    ];
    let title_model = match state.engine.title_model().await {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(error = %e, "no model for titles");
            return;
        }
    };
    let title = match state.engine.complete(&title_model, &prompt, 24).await {
        Ok(t) => t.trim().trim_matches(|c| c == '"' || c == '\'').lines().next().unwrap_or("").chars().take(80).collect::<String>(),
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
        store::set_title_if_empty(&mut tx, spec.conversation_id, &title).await?;
        tx.commit().await
    }
    .await;
    if saved.is_ok() {
        run.emit("title.updated", json!({ "conversation_id": spec.conversation_id, "title": title }));
    }
}
