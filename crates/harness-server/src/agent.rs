//! Remote control: `harness-cli agent [dir]` runs the model's tools on the
//! user's own computer.
//!
//! Protocol (see docs/API.md, "Remote agents"):
//! 1. The CLI registers a session (`POST /v1/agent/sessions`), which owns one
//!    conversation, then holds `GET /v1/agent/sessions/{id}/connect` open.
//!    While that stream is open the session is online.
//! 2. Any client sends messages to the conversation as usual. Runs on an agent
//!    conversation offer the agent tools; each call is checked against the
//!    session's approval policy, then sent to the CLI as `tool.request`.
//! 3. The CLI executes it in its directory, streams output with
//!    `POST /v1/agent/tool-output` and answers with `POST /v1/agent/tool-results`.
//!    The run loop continues with the result.
//!
//! Requests sent while the CLI is offline wait (up to [`OFFLINE_WAIT`]) and are
//! re-sent when it reconnects. The server trusts the CLI with the result; the
//! CLI trusts the server with the request (it confines file tools to its
//! directory; shell commands are what approvals are for).

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, anyhow, bail};
use chrono::{DateTime, Utc};
use futures::Stream;
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::FromRow;
use tokio::sync::{Notify, mpsc, oneshot};
use uuid::Uuid;

use crate::{
    AppState,
    approvals::{self, AlwaysOption},
    db::{self, Tx},
    engine::ChatMessage,
    runs::RunState,
    store::Message,
    tools::ToolOutput,
};

/// How long a tool call waits for an offline CLI to come back.
pub const OFFLINE_WAIT: Duration = Duration::from_secs(120);
/// Longest any single tool call may take on the computer.
const MAX_TOOL_SECS: u64 = 30 * 60;
const MAX_RESULT_CHARS: usize = 16_000;
/// Engine round trips per reply for agent runs (chat runs use fewer).
pub const MAX_STEPS: usize = 60;

pub const MODES: [&str; 3] = ["ask", "edits", "yolo"];

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct AgentSession {
    pub id: Uuid,
    pub conversation_id: Uuid,
    pub host: String,
    pub cwd: String,
    pub os: String,
    pub shell: String,
    pub mode: String,
    pub allow_rules: Value,
    pub created_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
}

const COLS: &str = "id, conversation_id, host, cwd, os, shell, mode, allow_rules, created_at, last_seen_at";

/// What a run needs to route tool calls to the computer.
#[derive(Debug, Clone)]
pub struct RemoteCtx {
    pub session_id: Uuid,
    pub host: String,
}

// ---------- store ----------

pub async fn by_conversation(tx: &mut Tx, conversation_id: Uuid) -> sqlx::Result<Option<AgentSession>> {
    sqlx::query_as(&format!("SELECT {COLS} FROM agent_sessions WHERE conversation_id = $1"))
        .bind(conversation_id)
        .fetch_optional(&mut **tx)
        .await
}

pub async fn get(tx: &mut Tx, id: Uuid) -> sqlx::Result<AgentSession> {
    sqlx::query_as(&format!("SELECT {COLS} FROM agent_sessions WHERE id = $1")).bind(id).fetch_one(&mut **tx).await
}

pub async fn list(tx: &mut Tx) -> sqlx::Result<Vec<AgentSession>> {
    sqlx::query_as(&format!(
        "SELECT {COLS} FROM agent_sessions a
         WHERE EXISTS (SELECT 1 FROM conversations c WHERE c.id = a.conversation_id AND c.deleted_at IS NULL)
         ORDER BY last_seen_at DESC LIMIT 200"
    ))
    .fetch_all(&mut **tx)
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn upsert(
    tx: &mut Tx,
    owner: Uuid,
    conversation_id: Uuid,
    host: &str,
    cwd: &str,
    os: &str,
    shell: &str,
    mode: Option<&str>,
) -> sqlx::Result<AgentSession> {
    sqlx::query_as(&format!(
        "INSERT INTO agent_sessions (id, owner_id, conversation_id, host, cwd, os, shell, mode)
         VALUES ($1, $2, $3, $4, $5, $6, $7, COALESCE($8, 'ask'))
         ON CONFLICT (conversation_id) DO UPDATE SET host = $4, cwd = $5, os = $6, shell = $7,
             mode = COALESCE($8, agent_sessions.mode), last_seen_at = now()
         RETURNING {COLS}"
    ))
    .bind(db::new_id())
    .bind(owner)
    .bind(conversation_id)
    .bind(host)
    .bind(cwd)
    .bind(os)
    .bind(shell)
    .bind(mode)
    .fetch_one(&mut **tx)
    .await
}

pub async fn set_mode(tx: &mut Tx, id: Uuid, mode: &str) -> sqlx::Result<()> {
    sqlx::query("UPDATE agent_sessions SET mode = $2 WHERE id = $1").bind(id).bind(mode).execute(&mut **tx).await?;
    Ok(())
}

pub async fn clear_rules(tx: &mut Tx, id: Uuid) -> sqlx::Result<()> {
    sqlx::query("UPDATE agent_sessions SET allow_rules = '[]' WHERE id = $1").bind(id).execute(&mut **tx).await?;
    Ok(())
}

async fn add_rule(tx: &mut Tx, id: Uuid, rule: &Value) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE agent_sessions SET allow_rules = allow_rules || jsonb_build_array($2::jsonb)
         WHERE id = $1 AND NOT allow_rules @> jsonb_build_array($2::jsonb)",
    )
    .bind(id)
    .bind(rule)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn delete(tx: &mut Tx, id: Uuid) -> sqlx::Result<bool> {
    Ok(sqlx::query("DELETE FROM agent_sessions WHERE id = $1").bind(id).execute(&mut **tx).await?.rows_affected() > 0)
}

async fn touch(st: &AppState, owner: Uuid, id: Uuid) {
    if let Ok(mut tx) = db::tenant_tx(&st.db, owner).await {
        let _ = sqlx::query("UPDATE agent_sessions SET last_seen_at = now() WHERE id = $1").bind(id).execute(&mut *tx).await;
        let _ = tx.commit().await;
    }
}

// ---------- live connections ----------

struct Conn {
    owner: Uuid,
    conn_id: Uuid,
    tx: mpsc::UnboundedSender<(&'static str, Value)>,
}

struct PendingTool {
    owner: Uuid,
    session: Uuid,
    request: Value,
    call_id: String,
    run: Arc<RunState>,
    tx: oneshot::Sender<(bool, String)>,
}

#[derive(Default)]
pub struct AgentHub {
    conns: Mutex<HashMap<Uuid, Conn>>,
    pending: Mutex<HashMap<Uuid, PendingTool>>,
    online_changed: Notify,
}

impl AgentHub {
    pub fn online(&self, session: Uuid) -> bool {
        self.conns.lock().unwrap().contains_key(&session)
    }

    /// Register the CLI's stream. A second connection for the same session replaces the first.
    fn attach(&self, session: Uuid, owner: Uuid) -> (Uuid, mpsc::UnboundedReceiver<(&'static str, Value)>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let conn_id = Uuid::now_v7();
        // Re-send requests that were waiting for this session.
        for p in self.pending.lock().unwrap().values().filter(|p| p.session == session) {
            let _ = tx.send(("tool.request", p.request.clone()));
        }
        self.conns.lock().unwrap().insert(session, Conn { owner, conn_id, tx });
        self.online_changed.notify_waiters();
        (conn_id, rx)
    }

    fn detach(&self, session: Uuid, conn_id: Uuid) -> bool {
        let mut c = self.conns.lock().unwrap();
        if c.get(&session).is_some_and(|x| x.conn_id == conn_id) {
            c.remove(&session);
            return true;
        }
        false
    }

    fn send(&self, session: Uuid, kind: &'static str, data: Value) -> bool {
        self.conns.lock().unwrap().get(&session).is_some_and(|c| c.tx.send((kind, data)).is_ok())
    }

    /// The CLI's answer to a `tool.request`.
    pub fn complete(&self, owner: Uuid, request_id: Uuid, ok: bool, output: String) -> bool {
        let mut p = self.pending.lock().unwrap();
        if !p.get(&request_id).is_some_and(|x| x.owner == owner) {
            return false;
        }
        let x = p.remove(&request_id).unwrap();
        let _ = x.tx.send((ok, output));
        true
    }

    /// Live output while a tool is running (shell stdout/stderr).
    pub fn output(&self, owner: Uuid, request_id: Uuid, text: &str) -> bool {
        let p = self.pending.lock().unwrap();
        match p.get(&request_id) {
            Some(x) if x.owner == owner => {
                x.run.emit("tool.output", json!({ "id": x.call_id, "text": text }));
                true
            }
            _ => false,
        }
    }

    /// Close the CLI streams of one user (account deletion).
    pub fn drop_owner(&self, owner: Uuid) {
        self.conns.lock().unwrap().retain(|_, c| c.owner != owner);
    }
}

/// The CLI's long-lived stream: `hello`, then `tool.request` / `tool.cancel`.
pub fn connect(st: AppState, owner: Uuid, session: AgentSession) -> impl Stream<Item = (&'static str, Value)> + Send + 'static {
    let sid = session.id;
    let (conn_id, mut rx) = st.agents.attach(sid, owner);
    let presence = json!({ "session_id": sid, "conversation_id": session.conversation_id, "host": session.host, "online": true });
    st.events.publish(owner, "agent.presence", presence);
    struct Guard {
        st: AppState,
        owner: Uuid,
        sid: Uuid,
        conv: Uuid,
        host: String,
        conn_id: Uuid,
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            if self.st.agents.detach(self.sid, self.conn_id) {
                self.st.events.publish(
                    self.owner,
                    "agent.presence",
                    json!({ "session_id": self.sid, "conversation_id": self.conv, "host": self.host, "online": false }),
                );
                let (st, owner, sid) = (self.st.clone(), self.owner, self.sid);
                tokio::spawn(async move { touch(&st, owner, sid).await });
            }
        }
    }
    let guard = Guard { st: st.clone(), owner, sid, conv: session.conversation_id, host: session.host.clone(), conn_id };
    let hello = json!({ "session": session });
    async_stream::stream! {
        let _guard = guard;
        yield ("hello", hello);
        while let Some(item) = rx.recv().await {
            yield item;
        }
    }
}

// ---------- tools and policy ----------

pub fn is_agent_tool(name: &str) -> bool {
    matches!(name, "run_shell" | "read_file" | "write_file" | "edit_file" | "list_files" | "search_files")
}

fn is_read(name: &str) -> bool {
    matches!(name, "read_file" | "list_files" | "search_files")
}

pub fn definitions(s: &AgentSession) -> Vec<Value> {
    let f = |name: &str, desc: String, props: Value, req: &[&str]| {
        json!({ "type": "function", "function": {
            "name": name, "description": desc,
            "parameters": { "type": "object", "properties": props, "required": req } } })
    };
    let shell = if s.shell.is_empty() { "the system shell".to_string() } else { s.shell.clone() };
    vec![
        f(
            "run_shell",
            format!(
                "Run a command with {shell} on {} ({}), working directory {}. Returns the exit code and output. \
                 May need the user's approval; if they deny it, do not retry the same command.",
                s.host, s.os, s.cwd
            ),
            json!({ "command": { "type": "string" }, "timeout_s": { "type": "integer", "description": "Default 120, max 1800" } }),
            &["command"],
        ),
        f(
            "read_file",
            "Read a text file. Paths are relative to the session directory. Lines are numbered; use offset/limit for big files.".into(),
            json!({ "path": { "type": "string" }, "offset": { "type": "integer", "description": "First line (1-based)" }, "limit": { "type": "integer", "description": "Number of lines, default 2000" } }),
            &["path"],
        ),
        f(
            "write_file",
            "Create or overwrite a file (parent folders are created). Prefer edit_file for changes to an existing file.".into(),
            json!({ "path": { "type": "string" }, "content": { "type": "string" } }),
            &["path", "content"],
        ),
        f(
            "edit_file",
            "Replace an exact piece of text in a file. old_string must appear exactly once unless replace_all is true.".into(),
            json!({ "path": { "type": "string" }, "old_string": { "type": "string" }, "new_string": { "type": "string" }, "replace_all": { "type": "boolean" } }),
            &["path", "old_string", "new_string"],
        ),
        f(
            "list_files",
            "List a folder (relative to the session directory; empty = the directory itself). recursive lists the tree (skips .git, target, node_modules).".into(),
            json!({ "path": { "type": "string" }, "recursive": { "type": "boolean" } }),
            &[],
        ),
        f(
            "search_files",
            "Search file contents with a regular expression. Returns path:line: text for each match.".into(),
            json!({ "pattern": { "type": "string" }, "path": { "type": "string", "description": "Folder to search, default the session directory" }, "glob": { "type": "string", "description": "File name filter such as *.rs" } }),
            &["pattern"],
        ),
    ]
}

pub fn system_prompt(s: &AgentSession) -> String {
    format!(
        "You are Harness, a coding agent working on the user's computer \"{host}\" ({os}) in the directory {cwd}. \
         Use the tools to inspect and change files and to run commands there; the user may be watching from their \
         phone. Read before you edit, keep changes focused, run the project's tests when it makes sense, and say \
         briefly what you did. Commands run with {shell}. Writes and commands may need the user's approval: if one \
         is denied, ask or take another approach instead of repeating it.",
        host = s.host,
        os = if s.os.is_empty() { "unknown OS" } else { &s.os },
        cwd = s.cwd,
        shell = if s.shell.is_empty() { "the system shell" } else { &s.shell },
    )
}

/// Earlier turns as the model sees them: assistant replies carry a short list of
/// the tools they used, so the model remembers what it already did.
pub fn history(system: String, branch: &[Message]) -> Vec<ChatMessage> {
    let mut h = vec![ChatMessage::new("system", system)];
    for m in branch {
        if m.role != "user" && m.role != "assistant" {
            continue;
        }
        let mut content = m.content.clone();
        if m.role == "assistant" {
            let calls = m.tool_calls.as_ref().and_then(Value::as_array).cloned().unwrap_or_default();
            if !calls.is_empty() {
                let lines: Vec<String> = calls
                    .iter()
                    .take(40)
                    .map(|c| format!("- {} {} ({})", c["name"].as_str().unwrap_or("?"), short_args(&c["arguments"]), if c["ok"] == json!(true) { "ok" } else { "failed" }))
                    .collect();
                content = format!("[tools used in this turn]\n{}\n\n{content}", lines.join("\n"));
            }
        }
        if !content.is_empty() {
            h.push(ChatMessage::new(&m.role, content));
        }
    }
    h
}

fn short_args(a: &Value) -> String {
    let s = a["command"].as_str().or(a["path"].as_str()).or(a["pattern"].as_str()).unwrap_or("");
    let s: String = s.chars().take(120).collect();
    if s.is_empty() { String::new() } else { format!("`{s}`") }
}

/// Does this call need a person to say yes?
pub fn needs_approval(mode: &str, rules: &Value, name: &str, args: &Value) -> bool {
    if is_read(name) || mode == "yolo" {
        return false;
    }
    if mode == "edits" && matches!(name, "write_file" | "edit_file") {
        return false;
    }
    let cmd = args["command"].as_str().map(str::trim);
    let allowed = rules.as_array().into_iter().flatten().any(|r| {
        r["tool"].as_str() == Some(name) && match r.get("command").and_then(Value::as_str) {
            None => true,
            Some(c) => cmd == Some(c.trim()),
        }
    });
    !allowed
}

fn always_options(name: &str, args: &Value) -> Vec<AlwaysOption> {
    let mut v = Vec::new();
    if name == "run_shell" {
        if let Some(c) = args["command"].as_str() {
            let c: String = c.trim().chars().take(80).collect();
            v.push(AlwaysOption { scope: "command", label: format!("Always allow `{c}` in this session") });
        }
        v.push(AlwaysOption { scope: "tool", label: "Always allow shell commands in this session".into() });
    } else {
        v.push(AlwaysOption { scope: "tool", label: "Always allow file edits in this session".into() });
    }
    v
}

fn summary(host: &str, name: &str, args: &Value) -> String {
    let a = |k: &str| args[k].as_str().unwrap_or("").to_string();
    let first: String = a("command").lines().next().unwrap_or("").chars().take(160).collect();
    match name {
        "run_shell" => format!("Run `{first}` on {host}"),
        "write_file" => format!("Write {} on {host}", a("path")),
        "edit_file" => format!("Edit {} on {host}", a("path")),
        other => format!("Use {other} on {host}"),
    }
}

/// Run one agent tool call: approval (when the policy asks), then the computer.
#[allow(clippy::too_many_arguments)]
pub async fn run_tool(
    st: &AppState,
    run: &Arc<RunState>,
    owner: Uuid,
    run_id: Uuid,
    ctx: &RemoteCtx,
    call_id: &str,
    name: &str,
    raw_args: &str,
    project: Option<crate::projects::execution::Call<'_>>,
) -> anyhow::Result<ToolOutput> {
    let args: Value = if raw_args.trim().is_empty() { json!({}) } else { serde_json::from_str(raw_args).context("tool arguments are not valid JSON")? };
    // Fresh policy each call: a mode switch or "always" from another device applies at once.
    let mut tx = db::tenant_tx(&st.db, owner).await?;
    let s = get(&mut tx, ctx.session_id).await.context("the agent session is gone")?;
    tx.commit().await?;

    if needs_approval(&s.mode, &s.allow_rules, name, &args) {
        let d = approvals::request(
            st,
            run,
            owner,
            run_id,
            approvals::Request {
                conversation_id: run.conversation_id,
                tool: name.to_string(),
                summary: summary(&s.host, name, &args),
                arguments: args.clone(),
                source: format!("agent:{}", s.host),
                always: always_options(name, &args),
            },
        )
        .await;
        if !d.approved {
            let why = d.reason.map(|r| format!(": {r}")).unwrap_or_default();
            bail!("the user {} this action{why}", match d.outcome { "expired" => "did not answer", "cancelled" => "stopped", _ => "denied" });
        }
        if let Some(scope) = d.always.as_deref() {
            let rule = match scope {
                "command" => json!({ "tool": name, "command": args["command"].as_str().unwrap_or("").trim() }),
                _ => json!({ "tool": name }),
            };
            let mut tx = db::tenant_tx(&st.db, owner).await?;
            add_rule(&mut tx, s.id, &rule).await?;
            tx.commit().await?;
            st.events.publish(owner, "agent.updated", json!({ "session_id": s.id, "conversation_id": s.conversation_id }));
        }
    }

    // Recheck the immutable project source after any approval wait.
    let _lease=match project {Some(project)=>Some(project.begin(owner,name,&args).await?),None=>None};
    let result=dispatch(st, run, owner, run_id, &s, call_id, name, args.clone()).await?;
    if let Some(project)=project {project.finish(owner,name,&args,&result.text).await?;}
    Ok(result)
}

/// Send one tool call to the session's computer and wait for the result.
///
/// This is the transport half of [`run_tool`]: the caller has already handled
/// policy/approval. The ship monitor uses it directly for its pre-declared,
/// read-only `gh pr view` poll, which the user consented to when they started
/// the monitor; everything else goes through `run_tool` so the session's
/// approval policy applies.
pub(crate) async fn dispatch(
    st: &AppState,
    run: &Arc<RunState>,
    owner: Uuid,
    run_id: Uuid,
    s: &AgentSession,
    call_id: &str,
    name: &str,
    args: Value,
) -> anyhow::Result<ToolOutput> {
    let request_id = db::new_id();
    let request = json!({ "request_id": request_id, "run_id": run_id, "call_id": call_id, "name": name, "arguments": args });
    let (tx, rx) = oneshot::channel();
    st.agents.pending.lock().unwrap().insert(
        request_id,
        PendingTool { owner, session: s.id, request: request.clone(), call_id: call_id.to_string(), run: run.clone(), tx },
    );
    struct Cleanup<'a>(&'a AgentHub, Uuid, Uuid);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            if self.0.pending.lock().unwrap().remove(&self.1).is_some() {
                // Still pending: the run stopped or timed out; tell the CLI to give up.
                self.0.send(self.2, "tool.cancel", json!({ "request_id": self.1 }));
            }
        }
    }
    let _cleanup = Cleanup(&st.agents, request_id, s.id);

    if !st.agents.send(s.id, "tool.request", request) {
        run.emit("agent.waiting", json!({ "id": call_id, "host": s.host, "seconds": OFFLINE_WAIT.as_secs() }));
        let deadline = tokio::time::Instant::now() + OFFLINE_WAIT;
        // attach() re-sends pending requests, so only wait for it to happen.
        loop {
            let notified = st.agents.online_changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if st.agents.online(s.id) {
                break;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                bail!("the computer {} is offline (harness-cli agent is not running)", s.host);
            }
        }
    }
    let secs = args["timeout_s"].as_u64().unwrap_or(120).clamp(1, MAX_TOOL_SECS) + 60;
    let limit = if name == "run_shell" { secs } else { 120 };
    let (ok, output) = tokio::time::timeout(Duration::from_secs(limit), rx)
        .await
        .map_err(|_| anyhow!("the computer did not answer within {limit} s"))?
        .map_err(|_| anyhow!("the tool call was dropped"))?;
    let text = clip(&output, MAX_RESULT_CHARS);
    if !ok {
        bail!("{text}");
    }
    Ok(ToolOutput { text, sources: vec![] })
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    // Keep the head and the tail: errors are usually at the end.
    let head: String = s.chars().take(n / 2).collect();
    let tail: String = s.chars().rev().take(n / 2).collect::<Vec<_>>().into_iter().rev().collect();
    format!("{head}\n…[truncated]…\n{tail}")
}

/// A session with what clients show: online, title, active run.
pub fn session_json(st: &AppState, owner: Uuid, s: &AgentSession, title: Option<&str>) -> Value {
    let mut v = json!(s);
    v["online"] = json!(st.agents.online(s.id));
    v["title"] = json!(title);
    v["active_run_id"] = json!(st.runs.active_in(owner, s.conversation_id));
    v
}

pub fn is_valid_mode(m: &str) -> bool {
    MODES.contains(&m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_reads_free_writes_and_shell_ask() {
        let none = json!([]);
        assert!(!needs_approval("ask", &none, "read_file", &json!({})));
        assert!(!needs_approval("ask", &none, "list_files", &json!({})));
        assert!(!needs_approval("ask", &none, "search_files", &json!({})));
        assert!(needs_approval("ask", &none, "write_file", &json!({})));
        assert!(needs_approval("ask", &none, "edit_file", &json!({})));
        assert!(needs_approval("ask", &none, "run_shell", &json!({ "command": "ls" })));
    }

    #[test]
    fn looser_modes() {
        let none = json!([]);
        assert!(!needs_approval("edits", &none, "write_file", &json!({})));
        assert!(needs_approval("edits", &none, "run_shell", &json!({ "command": "ls" })));
        assert!(!needs_approval("yolo", &none, "run_shell", &json!({ "command": "rm -rf x" })));
    }

    #[test]
    fn always_rules() {
        let rules = json!([{ "tool": "run_shell", "command": "cargo test" }, { "tool": "edit_file" }]);
        assert!(!needs_approval("ask", &rules, "run_shell", &json!({ "command": " cargo test " })));
        assert!(needs_approval("ask", &rules, "run_shell", &json!({ "command": "cargo test; rm -rf /" })));
        assert!(!needs_approval("ask", &rules, "edit_file", &json!({ "path": "a" })));
        assert!(needs_approval("ask", &rules, "write_file", &json!({ "path": "a" })));
        let any_shell = json!([{ "tool": "run_shell" }]);
        assert!(!needs_approval("ask", &any_shell, "run_shell", &json!({ "command": "anything" })));
    }

    #[test]
    fn clip_keeps_head_and_tail() {
        let s = format!("{}{}", "a".repeat(100), "b".repeat(100));
        let c = clip(&s, 20);
        assert!(c.starts_with("aaaaaaaaaa"));
        assert!(c.ends_with("bbbbbbbbbb"));
    }

    #[test]
    fn history_includes_persisted_tool_calls() {
        let message = Message {
            id: Uuid::now_v7(), owner_id: Uuid::now_v7(), conversation_id: Uuid::now_v7(), parent_id: None,
            role: "assistant".into(), content: "Created the file.".into(),
            thinking: None, model: None,
            tool_calls: Some(json!([
                { "name": "write_file", "arguments": { "path": "hello.txt" }, "ok": true },
                { "name": "run_shell", "arguments": { "command": "cargo test" }, "ok": false }
            ])),
            sources: None, attachments: None, usage: None, status: "done".into(),
            created_at: chrono::Utc::now(), sibling_ids: vec![],
        };
        let result = history("System".into(), &[message]);
        assert_eq!(result.len(), 2);
        assert!(result[1].content.contains("- write_file `hello.txt` (ok)"));
        assert!(result[1].content.contains("- run_shell `cargo test` (failed)"));
        assert!(result[1].content.ends_with("Created the file."));
    }
}
