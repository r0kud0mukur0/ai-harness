//! One captured authority boundary for model calls and CodeMode inner calls.
use std::{collections::HashSet, sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}}, time::Instant};

use anyhow::{Context as _, bail, ensure};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{AppState, agent, approvals, autonomy, db, engine::ChatMessage, learning::{self, RunLearning}, mcp, runs::{RunSpec, RunState}, tools::{self, ToolOutput}};

pub(crate) fn definition() -> Value {
    json!({"type":"function","function":{
        "name":"code_mode",
        "description":"Compose available tools in bounded JavaScript. Use await tools.call(name, arguments) and tools.list(); calls return {text,sources}. Promise.all can overlap up to four calls. Every action is visible and uses its normal permissions and approvals. Await all work; unfinished calls are cancelled on return. Committed changes are not rolled back. No host, filesystem, network or model APIs. Maximum 32 calls and 120 seconds including queues and approval waits.",
        "parameters":{"type":"object","properties":{"code":{"type":"string","description":"Body of an async function. Return a JSON value; source is limited to 32 KiB."}},"required":["code"],"additionalProperties":false}
    }})
}

#[derive(Clone)]
pub(crate) struct Record {
    pub id: String,
    pub name: String,
    pub arguments: Value,
    pub parent: Option<String>,
    pub status: &'static str,
    pub text: String,
    pub sources: Vec<Value>,
}
impl Record {
    pub fn log(&self) -> Value {
        json!({"id":self.id,"name":self.name,"arguments":self.arguments,"parent_call_id":self.parent,
            "ok":self.status == "completed","status":self.status,
            "execution_succeeded":(self.name == "run_shell").then(|| self.status == "completed" && (self.text == "exit code 0" || self.text.starts_with("exit code 0\n"))),
            "result_chars":self.text.len(),"preview":self.text.chars().take(300).collect::<String>(),"sources":self.sources})
    }
    pub fn message(&self) -> ChatMessage {
        let mut message = ChatMessage::new("tool", self.text.clone());
        message.tool_call_id = Some(self.id.clone());
        message
    }
}

pub(crate) struct Dispatch {
    state: AppState,
    pub spec: Arc<RunSpec>,
    run: Arc<RunState>,
    mcp: mcp::RunTools,
    definitions: Vec<Value>,
    allowed: HashSet<String>,
    deadline: Option<tokio::time::Instant>,
    pub learning: Mutex<RunLearning>,
    records: Mutex<Vec<Record>>,
    active: AtomicBool,
    idle: tokio::sync::Notify,
    cleanup: Arc<approvals::Cleanup>,
    fatal: Mutex<Option<String>>,
}

impl Dispatch {
    pub fn new(state: AppState, spec: Arc<RunSpec>, run: Arc<RunState>, mcp: mcp::RunTools, definitions: Option<&Value>, deadline: Option<tokio::time::Instant>, learning: RunLearning) -> Arc<Self> {
        let definitions: Vec<Value> = definitions.and_then(Value::as_array).into_iter().flatten()
            .filter_map(|v| v.get("function").cloned()).collect();
        let allowed = definitions.iter().filter_map(|v| v["name"].as_str().map(str::to_owned)).collect();
        Arc::new(Self { state, spec, run, mcp, definitions, allowed, deadline, learning: Mutex::new(learning), records: Mutex::new(vec![]), active: AtomicBool::new(false), idle: Default::default(), cleanup: Default::default(), fatal: Default::default() })
    }

    pub fn records(&self) -> Vec<Record> { self.records.lock().unwrap().clone() }
    pub fn failure(&self) -> Option<String> { self.fatal.lock().unwrap().clone() }

    pub async fn wait_idle(&self) {
        loop {
            let notified = self.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.active.load(Ordering::SeqCst) { break; }
            notified.await;
        }
        self.cleanup.wait().await;
    }

    pub fn call(self: &Arc<Self>, id: String, name: String, arguments: Value, parent: Option<String>, cancel: CancellationToken) -> BoxFuture<'static, Record> {
        let this = self.clone();
        Box::pin(async move {
            let mut guard = CallGuard::new(this.clone(), id, name, arguments, parent);
            let record = &guard.record;
            let scope = approvals::ToolScope { call_id: record.id.clone(), parent_call_id: record.parent.clone(), cleanup: this.cleanup.clone() };
            let outcome = tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(anyhow::anyhow!("Call cancelled; already committed changes may remain.")),
                _ = crate::runs::sleep_until(this.deadline) => Err(anyhow::anyhow!("Run deadline reached; already committed changes may remain.")),
                result = approvals::TOOL_SCOPE.scope(scope, this.execute(record, cancel.clone())) => result,
            };
            let status = if cancel.is_cancelled() { "cancelled" }
                else if outcome.is_ok() { "completed" } else { "failed" };
            let output = match outcome { Ok(output) => output, Err(error) => ToolOutput { text: format!("Error: {error:#}"), sources: vec![] } };
            guard.finish(status, output);
            // Keep the actual action/result even if persistence or the caller fails afterwards.
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {},
                _ = crate::runs::sleep_until(this.deadline) => {},
                saved = this.persist_context() => if let Err(error) = saved { *this.fatal.lock().unwrap() = Some(format!("Could not retain tool context: {error:#}")); },
            }
            guard.record.clone()
        })
    }

    async fn execute(self: &Arc<Self>, call: &Record, cancel: CancellationToken) -> anyhow::Result<ToolOutput> {
        let name = call.name.as_str();
        if let Some(error) = self.failure() { bail!("{error}"); }
        ensure!(self.allowed.contains(name), "tool {name:?} was not advertised for this run");
        ensure!(call.arguments.is_object(), "tool arguments must be a JSON object");
        if call.parent.is_some() {
            ensure!(name != "code_mode", "recursive CodeMode is not allowed");
            for key in ["owner", "owner_id", "run_id", "conversation_id", "session_id", "workspace", "remote", "call_id", "project", "project_id", "workspace_root"] {
                ensure!(call.arguments.get(key).is_none(), "{key} is server-controlled context, not a tool argument");
            }
        }
        if let Some(ctx)=&self.spec.project { drop(crate::projects::execution::lease(&self.state.db,self.spec.owner,ctx).await?); }
        let project=self.spec.project.as_ref().map(|context|crate::projects::execution::Call {context,pool:&self.state.db,message:self.spec.assistant_message_id,run:self.spec.run_id});
        if name == "code_mode" {
            ensure!(self.spec.tools && self.state.cfg.tools_enabled, "CodeMode is disabled");
        }
        // Persist a conservative boundary before any parallel calls or writes can start.
        self.learning.lock().unwrap().observe_tool(name);
        self.persist_context().await?;
        let mut snapshot = self.learning.lock().unwrap().clone();
        let args = call.arguments.to_string();
        let remote = self.spec.remote.as_ref().filter(|_| agent::is_agent_tool(name));
        let result = if name == "code_mode" {
            self.code_mode(call, cancel.clone()).await
        } else if name == "delegate_agent" {
            let _lease=if call.arguments["mode"]=="work" {
                let project=project.context("Work delegation requires a project")?;
                Some(project.begin(self.spec.owner,"run_shell",&call.arguments).await?)
            } else {None};
            crate::provider_bridge::delegate(&self.state,&self.spec,&call.arguments).await
        } else if name=="project_map" {
            let ctx=self.spec.project.as_ref().context("project_map is unavailable outside a project")?;
            let value=crate::projects::tool(&self.state.db,self.spec.owner,ctx,self.spec.assistant_message_id,self.spec.run_id,&call.arguments).await?;
            Ok(ToolOutput {text:value.to_string(),sources:vec![]})
        } else if crate::lifeos::is_tool(name) {
            crate::lifeos::run_read(&self.state.db, self.spec.owner, self.spec.project.as_ref().map(|p|p.id), &args).await.map(|text| ToolOutput { text, sources: vec![] })
        } else if learning::tools::is_tool(name) {
            learning::tools::run(&self.state.db, &mut snapshot, name, &args).await.map(|output| {
                for card in &output.cards { self.run.emit("learning.learned", json!(card)); }
                ToolOutput { text: output.text, sources: vec![] }
            })
        } else {
            if remote.is_none() {
                if let Some(reason) = tools::needs_approval(name) {
                    let decision = approvals::request(&self.state, &self.run, self.spec.owner, self.spec.run_id, approvals::Request {
                        conversation_id: self.spec.conversation_id, tool: name.into(), summary: reason.into(), arguments: call.arguments.clone(),
                        source: if crate::artifact_tools::handles(name) { "artifacts" } else { "sandbox" }.into(), always: vec![],
                    }).await;
                    if !decision.approved { bail!("action {}{}", decision.outcome, decision.reason.map(|r| format!(": {r}")).unwrap_or_default()); }
                }
            }
            ensure!(!cancel.is_cancelled(), "call cancelled before execution");
            match remote {
                Some(remote) => agent::run_tool(&self.state, &self.run, self.spec.owner, self.spec.run_id, remote, &call.id, name, &args, project).await,
                None if crate::artifact_tools::handles(name) => crate::artifact_tools::run_in(&self.state, self.spec.owner, crate::artifacts::ArtifactScope { conversation_id: Some(self.spec.conversation_id), project_id: self.spec.project.as_ref().map(|p| p.id) }, name, &args).await,
                None if autonomy::tools::handles(name) => autonomy::tools::run_scoped(&self.state, &self.spec, &self.run, &call.id, name, &args, cancel).await,
                None if self.mcp.handles(name) => mcp::call(&self.state, &mcp::CallContext { owner: self.spec.owner, run_id: self.spec.run_id, conversation_id: self.spec.conversation_id, cancel }, &self.mcp, name, &args).await,
                None => tools::run(&tools::ToolCtx { cfg: &self.state.cfg, sandboxes: self.state.sandboxes.as_deref(), owner: self.spec.owner, env: self.state.sbx.exec_env(), project,
                    rag: if self.spec.tools { self.state.rag.as_deref().zip(self.spec.rag_scope.as_ref()) } else { None } }, name, &args).await,
            }
        };
        if self.private_source(name) {
            if let Ok(output) = &result { snapshot.private_context |= learning::privacy::has_private_boundary(&output.text); }
        }
        {
            let mut learning = self.learning.lock().unwrap();
            merge_learning(&mut learning, snapshot);
            // The call's own output can carry outside content; later calls and turns observe it.
            if self.private_source(name) {
                learning.tainted = true;
                let reason = format!("{name} context may contain external source text");
                if !learning.taint_reasons.contains(&reason) { learning.taint_reasons.push(reason); }
            }
        }
        result
    }

    fn private_source(&self, name: &str) -> bool {
        name=="browser" || name=="project_map" || (self.spec.project.is_some() && agent::is_agent_tool(name)) || crate::lifeos::is_tool(name) || name == "memory" || crate::rag::Rag::is_tool(name) || crate::artifact_tools::handles(name) || self.mcp.handles(name)
    }

    async fn persist_context(&self) -> anyhow::Result<()> {
        let learning = self.learning.lock().unwrap().clone();
        if !learning.tainted && !learning.private_context { return Ok(()); }
        let mut tx = db::tenant_tx(&self.state.db, self.spec.owner).await?;
        learning::record_context(&mut tx, self.spec.conversation_id, &learning.taint_reasons, learning.private_context).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn code_mode(self: &Arc<Self>, call: &Record, parent: CancellationToken) -> anyhow::Result<ToolOutput> {
        ensure!(call.arguments.as_object().is_some_and(|a| a.len() == 1), "code_mode accepts only code");
        let source = call.arguments["code"].as_str().context("code must be a string")?.to_owned();
        ensure!(!self.active.swap(true, Ordering::SeqCst), "a CodeMode invocation is already active for this run");
        let lease = InvocationLease(self.clone());
        let cancel = parent.child_token();
        let _cancel_on_drop = cancel.clone().drop_guard();
        let this = self.clone();
        let outer_id = call.id.clone();
        let definitions = self.definitions.iter().filter(|v| v["name"] != "code_mode").cloned().collect();
        let remaining = self.deadline.map(|d| d.saturating_duration_since(tokio::time::Instant::now())).unwrap_or(harness_code_mode::TIMEOUT);
        // This task, not the caller's future, owns the slot until worker and audit cleanup finish.
        let task = tokio::spawn(async move {
            let _lease = lease;
            let inner = this.clone();
            let inner_cancel = cancel.clone();
            let result = executor().execute_with_timeout(&source, definitions, move |call: harness_code_mode::ToolCall| {
                let context = inner.clone();
                let cancel = inner_cancel.clone();
                let parent = outer_id.clone();
                async move {
                    let record = context.call(format!("{parent}:{}", call.sequence), call.name, call.arguments, Some(parent), cancel).await;
                    if let Some(error) = context.failure() { return Err(error); }
                    if record.status == "completed" { Ok(json!({"text":record.text,"sources":record.sources})) } else { Err(record.text) }
                }
            }, cancel.clone(), remaining).await;
            cancel.cancel();
            this.cleanup.wait().await;
            result
        });
        let text = task.await.context("CodeMode supervisor failed")??;
        Ok(ToolOutput { text, sources: vec![] })
    }
}

fn executor() -> harness_code_mode::Executor {
    #[cfg(test)]
    {
        let path = std::env::current_exe().unwrap().parent().unwrap().parent().unwrap().join(if cfg!(windows) { "harness-code-mode-worker.exe" } else { "harness-code-mode-worker" });
        return harness_code_mode::Executor::with_worker_path(path).expect("build the packaged CodeMode worker before server tests");
    }
    #[cfg(not(test))]
    harness_code_mode::Executor::default()
}

fn merge_learning(current: &mut RunLearning, snapshot: RunLearning) {
    current.tainted |= snapshot.tainted;
    current.private_context |= snapshot.private_context;
    current.viewed_skills.extend(snapshot.viewed_skills);
    for reason in snapshot.taint_reasons { if !current.taint_reasons.contains(&reason) { current.taint_reasons.push(reason); } }
    // Policy, owner, loaded prompt, unattended/review flags and counters never come back from snapshots.
}

struct InvocationLease(Arc<Dispatch>);
impl Drop for InvocationLease {
    fn drop(&mut self) { self.0.active.store(false, Ordering::SeqCst); self.0.idle.notify_waiters(); }
}

struct CallGuard { dispatch: Arc<Dispatch>, record: Record, started: Instant, finished: bool }
impl CallGuard {
    fn new(dispatch: Arc<Dispatch>, id: String, name: String, arguments: Value, parent: Option<String>) -> Self {
        dispatch.run.emit("tool.started", json!({"id":id,"name":name,"arguments":arguments,"parent_call_id":parent}));
        Self { dispatch, record: Record { id, name, arguments, parent, status: "cancelled", text: String::new(), sources: vec![] }, started: Instant::now(), finished: false }
    }
    fn finish(&mut self, status: &'static str, output: ToolOutput) {
        self.record.status = status; self.record.text = output.text; self.record.sources = output.sources;
        let mut event = self.record.log();
        event["seconds"] = json!(self.started.elapsed().as_secs_f64());
        if self.dispatch.spec.remote.is_some() && agent::is_agent_tool(&self.record.name) { event["output"] = json!(self.record.text.chars().take(8000).collect::<String>()); }
        let kind = if self.record.parent.is_none() { "tool.completed" }
            else { match status { "completed" => "tool.completed", "cancelled" => "tool.cancelled", _ => "tool.failed" } };
        self.dispatch.run.emit(kind, event);
        self.dispatch.records.lock().unwrap().push(self.record.clone());
        self.finished = true;
    }
}
impl Drop for CallGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.finish("cancelled", ToolOutput { text: "Call cancelled; already committed changes may remain.".into(), sources: vec![] });
        }
    }
}
