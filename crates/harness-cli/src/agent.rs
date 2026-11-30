//! `harness-cli agent [dir]`: a remote-controllable coding agent.
//!
//! The model runs on the server; its tools run here, in `dir`. The session is
//! a normal Harness conversation marked "remote: <host>", so the iPhone and web
//! apps can watch it live, send messages, stop it and answer approvals. This
//! terminal does all of that too.
//!
//! Tasks: one holds the connect stream and executes `tool.request`s, one
//! follows `/v1/events` to notice runs started from other devices, one reads
//! stdin, and one renders each run's event stream. They talk to the main loop
//! over a channel.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::Write,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use futures::StreamExt;
use reqwest::Method;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    client::Client,
    local_tools::{Shell, Workspace},
    s,
    store::Config,
    terminal::{BOLD, CYAN, DIM, GREEN, RED, RESET, YELLOW, finish_reply},
};

pub struct AgentArgs {
    pub dir: Option<PathBuf>,
    pub mode: Option<String>,
    pub cont: bool,
    pub model: Option<String>,
    pub shell: Option<String>,
    pub message: Vec<String>,
}

enum Ui {
    Line(String),
    Eof,
    CtrlC,
    Attach(String),
    RunEnded(String),
    Approval(Value),
    ApprovalResolved(String),
    Mode(String),
}

fn host_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .filter(|h| !h.is_empty())
        .or_else(|| {
            std::process::Command::new("hostname").output().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        })
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "computer".into())
}

/// `\\?\C:\x` → `C:\x` (Windows canonical paths), so paths read naturally and compare as typed.
fn plain_path(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    match s.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC") => PathBuf::from(rest),
        _ => p,
    }
}

fn os_name() -> String {
    match std::env::consts::OS {
        "windows" => "Windows".into(),
        "macos" => "macOS".into(),
        "linux" => "Linux".into(),
        o => o.into(),
    }
}

fn mode_hint(mode: &str) -> &'static str {
    match mode {
        "yolo" => "everything runs without asking",
        "edits" => "file edits run; shell commands ask first",
        _ => "reads run; edits and shell commands ask first",
    }
}

pub async fn run(cfg: &mut Config, a: AgentArgs) -> anyhow::Result<()> {
    let c = Arc::new(crate::signed_in(cfg)?);
    let dir = a.dir.clone().unwrap_or(std::env::current_dir()?);
    let root = plain_path(dir.canonicalize().with_context(|| format!("{} does not exist", dir.display()))?);
    if !root.is_dir() {
        bail!("{} is not a folder", root.display());
    }
    let shell = Shell::detect(a.shell.as_deref());
    let host = host_name();
    let key = format!("{}|{}", c.base, root.display());
    let resume = if a.cont { cfg.agent_sessions.get(&key).cloned() } else { None };
    if a.cont && resume.is_none() {
        eprintln!("{DIM}(no earlier session in this folder; starting a new one){RESET}");
    }
    if let Some(m) = &a.mode {
        if !["ask", "edits", "yolo"].contains(&m.as_str()) {
            bail!("--mode must be ask, edits or yolo");
        }
    }
    let title = format!("{} on {host}", root.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_else(|| root.display().to_string()));
    let r = c
        .post(
            "/v1/agent/sessions",
            &json!({
                "host": host, "cwd": root.display().to_string(), "os": os_name(), "shell": shell.name(),
                "mode": a.mode, "conversation_id": resume, "title": title,
                "model": a.model.clone().or(cfg.model.clone()),
            }),
        )
        .await?;
    let session = r["session"].clone();
    let sid = s(&session["id"]);
    let conv = s(&session["conversation_id"]);
    let mode = s(&session["mode"]);
    cfg.agent_sessions.insert(key, conv.clone());
    cfg.last_conversation = Some(conv.clone());
    cfg.save()?;

    eprintln!(
        "{BOLD}Harness agent{RESET} on {CYAN}{host}{RESET} in {}\n{DIM}mode {mode}: {}. Watch and steer it from the Harness app (Remote sessions).\n\
         Type a message. /mode ask|edits|yolo, /stop (or Ctrl-C) stops the agent, /exit quits.{RESET}",
        root.display(),
        mode_hint(&mode)
    );
    if resume.is_some() {
        eprintln!("{DIM}(continuing the earlier session in this folder){RESET}");
    }

    let ws = Arc::new(Workspace { root, shell });
    let (ui, mut rx) = mpsc::unbounded_channel::<Ui>();
    let stop = CancellationToken::new();

    tokio::spawn(tool_loop(c.clone(), sid.clone(), ws.clone(), stop.clone()));
    tokio::spawn(events_loop(c.clone(), conv.clone(), ui.clone(), stop.clone()));
    {
        let ui = ui.clone();
        std::thread::spawn(move || {
            let stdin = std::io::stdin();
            loop {
                let mut line = String::new();
                match stdin.read_line(&mut line) {
                    Ok(0) | Err(_) => {
                        let _ = ui.send(Ui::Eof);
                        return;
                    }
                    Ok(_) => {
                        if ui.send(Ui::Line(line.trim_end_matches(['\r', '\n']).to_string())).is_err() {
                            return;
                        }
                    }
                }
            }
        });
    }
    {
        let ui = ui.clone();
        tokio::spawn(async move {
            while tokio::signal::ctrl_c().await.is_ok() {
                if ui.send(Ui::CtrlC).is_err() {
                    return;
                }
            }
        });
    }

    let mut st = Main {
        c: c.clone(),
        conv,
        model: a.model,
        ui: ui.clone(),
        current: None,
        attached: HashSet::new(),
        approvals: VecDeque::new(),
        queued: VecDeque::new(),
        sent: Arc::new(Mutex::new(Vec::new())),
        last_ctrl_c: None,
    };
    let first = a.message.join(" ");
    if !first.trim().is_empty() {
        st.send_message(first).await;
    } else {
        prompt();
    }

    while let Some(ev) = rx.recv().await {
        match ev {
            Ui::Eof => break,
            Ui::Line(line) => {
                if st.handle_line(line, &sid).await {
                    break;
                }
            }
            Ui::CtrlC => {
                if let Some(run) = st.current.clone() {
                    let _ = c.post(&format!("/v1/runs/{run}/cancel"), &json!({})).await;
                    eprintln!("\n{DIM}(stopping){RESET}");
                } else if st.last_ctrl_c.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
                    break;
                } else {
                    st.last_ctrl_c = Some(Instant::now());
                    eprintln!("\n{DIM}(Ctrl-C again to quit){RESET}");
                    prompt();
                }
            }
            Ui::Attach(run) => st.attach(run),
            Ui::RunEnded(run) => {
                if st.current.as_deref() == Some(run.as_str()) {
                    st.current = None;
                }
                st.approvals.retain(|a| s(&a["run_id"]) != run);
                if let Some(next) = st.queued.pop_front() {
                    st.send_message(next).await;
                } else {
                    prompt();
                }
            }
            Ui::Approval(a) => {
                let id = s(&a["approval_id"]);
                if !st.approvals.iter().any(|x| s(&x["approval_id"]) == id) {
                    st.approvals.push_back(a);
                    if st.approvals.len() == 1 {
                        show_approval(&st.approvals[0]);
                    }
                }
            }
            Ui::ApprovalResolved(id) => {
                let was_front = st.approvals.front().is_some_and(|a| s(&a["approval_id"]) == id);
                st.approvals.retain(|a| s(&a["approval_id"]) != id);
                if was_front {
                    if let Some(next) = st.approvals.front() {
                        show_approval(next);
                    }
                }
            }
            Ui::Mode(m) => eprintln!("{DIM}(mode is now {m}: {}){RESET}", mode_hint(&m)),
        }
    }
    stop.cancel();
    eprintln!("{DIM}(agent stopped; the session stays in the app. `harness-cli agent -c` continues it here){RESET}");
    Ok(())
}

fn prompt() {
    eprint!("\n{BOLD}you>{RESET} ");
    let _ = std::io::stderr().flush();
}

fn show_approval(a: &Value) {
    let opts = a["always_options"].as_array().cloned().unwrap_or_default();
    let mut keys = vec!["[y] yes".to_string(), "[n] no".to_string()];
    for o in &opts {
        match o["scope"].as_str() {
            Some("command") => keys.push("[c] always this command".into()),
            Some("tool") => keys.push("[t] always this tool".into()),
            _ => {}
        }
    }
    eprintln!("\n{YELLOW}{BOLD}? {}{RESET}", crate::terminal::visible(&s(&a["summary"])));
    if a["parent_call_id"].is_string() { eprintln!("{DIM}CodeMode action arguments: {}{RESET}", crate::terminal::visible(&a["arguments"].to_string())); }
    if a["tool"] == json!("write_file") || a["tool"] == json!("edit_file") {
        let args = &a["arguments"];
        let body = if a["tool"] == json!("edit_file") {
            format!("- {}\n+ {}", s(&args["old_string"]).replace('\n', "\n- "), s(&args["new_string"]).replace('\n', "\n+ "))
        } else {
            s(&args["content"])
        };
        let lines: Vec<&str> = body.lines().collect();
        for l in lines.iter().take(20) {
            eprintln!("{DIM}  {l}{RESET}");
        }
        if lines.len() > 20 {
            eprintln!("{DIM}  … {} more lines{RESET}", lines.len() - 20);
        }
    }
    eprint!("{YELLOW}  {}  (or answer in the app){RESET} ", keys.join("  "));
    let _ = std::io::stderr().flush();
}

struct Main {
    c: Arc<Client>,
    conv: String,
    model: Option<String>,
    ui: mpsc::UnboundedSender<Ui>,
    current: Option<String>,
    attached: HashSet<String>,
    approvals: VecDeque<Value>,
    queued: VecDeque<String>,
    /// Messages typed here, so the renderer does not echo them back.
    sent: Arc<Mutex<Vec<String>>>,
    last_ctrl_c: Option<Instant>,
}

impl Main {
    /// Returns true to quit.
    async fn handle_line(&mut self, line: String, sid: &str) -> bool {
        let t = line.trim();
        if let Some(a) = self.approvals.front().cloned() {
            let (decision, always) = match t.to_lowercase().as_str() {
                "y" | "yes" => ("approve", None),
                "n" | "no" => ("deny", None),
                "c" => ("approve", Some("command")),
                "t" | "a" => ("approve", Some("tool")),
                "" => {
                    show_approval(&a);
                    return false;
                }
                _ if !t.starts_with('/') => {
                    eprint!("{YELLOW}  answer y, n, c or t:{RESET} ");
                    let _ = std::io::stderr().flush();
                    return false;
                }
                _ => ("", None),
            };
            if !decision.is_empty() {
                let path = format!("/v1/runs/{}/approvals/{}", s(&a["run_id"]), s(&a["approval_id"]));
                if let Err(e) = self.c.post(&path, &json!({ "decision": decision, "always": always })).await {
                    eprintln!("{DIM}({e:#}){RESET}");
                }
                let id = s(&a["approval_id"]);
                self.approvals.retain(|x| s(&x["approval_id"]) != id);
                if let Some(next) = self.approvals.front() {
                    show_approval(next);
                }
                return false;
            }
        }
        match t {
            "" => {
                if self.current.is_none() {
                    prompt();
                }
                false
            }
            "/exit" | "/quit" => true,
            "/stop" => {
                match &self.current {
                    Some(run) => {
                        let _ = self.c.post(&format!("/v1/runs/{run}/cancel"), &json!({})).await;
                    }
                    None => {
                        eprintln!("{DIM}(nothing is running){RESET}");
                        prompt();
                    }
                }
                false
            }
            "/help" => {
                eprintln!("{DIM}/mode ask|edits|yolo   approval policy\n/stop                  stop the agent\n/exit                  quit (the session stays in the app){RESET}");
                prompt();
                false
            }
            _ if t.starts_with("/mode") => {
                let m = t[5..].trim();
                if !["ask", "edits", "yolo"].contains(&m) {
                    eprintln!("{DIM}(/mode ask, /mode edits or /mode yolo){RESET}");
                } else if let Err(e) = self.c.call(Method::PATCH, &format!("/v1/agent/sessions/{sid}"), Some(&json!({ "mode": m }))).await {
                    eprintln!("{DIM}({e:#}){RESET}");
                }
                if self.current.is_none() {
                    prompt();
                }
                false
            }
            _ => {
                if self.current.is_some() {
                    self.queued.push_back(t.to_string());
                    eprintln!("{DIM}(queued; sent when the agent finishes){RESET}");
                } else {
                    self.send_message(t.to_string()).await;
                }
                false
            }
        }
    }

    async fn send_message(&mut self, text: String) {
        self.sent.lock().unwrap().push(text.clone());
        let key = uuid::Uuid::new_v4().to_string();
        let body = json!({ "content": text, "model": self.model, "stream": false });
        let path = format!("/v1/conversations/{}/messages", self.conv);
        let mut tries = 0;
        loop {
            let r = self.c.call_with_headers(Method::POST, &path, Some(&body), &[("Idempotency-Key", key.clone())]).await;
            match r {
                Ok(v) => {
                    self.attach(s(&v["run_id"]));
                    return;
                }
                Err(e) if tries < 3 && format!("{e:#}").contains("can't reach") => {
                    tries += 1;
                    tokio::time::sleep(Duration::from_millis(700 * tries)).await;
                }
                Err(e) => {
                    let m = format!("{e:#}");
                    if m.contains("still working") {
                        self.queued.push_back(text);
                        eprintln!("{DIM}(the agent is busy; queued){RESET}");
                    } else {
                        eprintln!("{RED}error:{RESET} {m}");
                        prompt();
                    }
                    return;
                }
            }
        }
    }

    fn attach(&mut self, run: String) {
        if run.is_empty() || !self.attached.insert(run.clone()) {
            return;
        }
        self.current = Some(run.clone());
        tokio::spawn(render_run(self.c.clone(), run, self.ui.clone(), self.sent.clone()));
    }
}

/// Follow one run's events and print them; resumes after dropped connections.
async fn render_run(c: Arc<Client>, run: String, ui: mpsc::UnboundedSender<Ui>, sent: Arc<Mutex<Vec<String>>>) {
    let mut r = Render { sent, ..Default::default() };
    let mut attempt = 0u64;
    loop {
        let st = c.stream(Method::GET, &format!("/v1/runs/{run}/events"), None, &[("Last-Event-ID", r.last_id.to_string())]).await;
        if let Ok(mut st) = st {
            while let Some(ev) = st.next().await {
                let Ok(ev) = ev else { break };
                attempt = 0;
                if let Some(id) = ev.id {
                    r.last_id = r.last_id.max(id);
                }
                match ev.kind.as_str() {
                    "approval.requested" => {
                        r.end_line();
                        let _ = ui.send(Ui::Approval(ev.data.clone()));
                    }
                    "approval.resolved" => {
                        let _ = ui.send(Ui::ApprovalResolved(s(&ev.data["approval_id"])));
                        r.handle(&ev.kind, &ev.data);
                    }
                    _ => r.handle(&ev.kind, &ev.data),
                }
                if r.ended {
                    let _ = ui.send(Ui::RunEnded(run));
                    return;
                }
            }
        }
        attempt += 1;
        if attempt > 30 {
            eprintln!("{DIM}(lost the run's event stream){RESET}");
            let _ = ui.send(Ui::RunEnded(run));
            return;
        }
        tokio::time::sleep(Duration::from_millis(500 * attempt.min(10))).await;
    }
}

#[derive(Default)]
struct Render {
    last_id: u64,
    in_thinking: bool,
    mid_line: bool,
    reply_mid_line: bool,
    ended: bool,
    sent: Arc<Mutex<Vec<String>>>,
    tools: HashMap<String, String>,
}

impl Render {
    fn end_line(&mut self) {
        finish_reply(&mut std::io::stdout(), &mut self.reply_mid_line);
        if self.in_thinking || self.mid_line {
            eprintln!();
            self.in_thinking = false;
            self.mid_line = false;
        }
    }

    fn handle(&mut self, kind: &str, d: &Value) {
        match kind {
            "message.created" => {
                if let Some(content) = d["user_message"]["content"].as_str() {
                    let mine = {
                        let mut sent = self.sent.lock().unwrap();
                        match sent.iter().position(|x| x == content) {
                            Some(i) => {
                                sent.remove(i);
                                true
                            }
                            None => false,
                        }
                    };
                    if !mine {
                        self.end_line();
                        eprintln!("\n{CYAN}{BOLD}you (another device)>{RESET} {content}");
                    }
                }
            }
            "run.queued" => eprintln!("{DIM}(waiting for the model){RESET}"),
            "thinking.delta" => {
                if !self.in_thinking {
                    self.end_line();
                    eprint!("{DIM}thinking…{RESET}");
                    self.in_thinking = true;
                }
            }
            "message.delta" => {
                if self.in_thinking {
                    eprintln!();
                    self.in_thinking = false;
                }
                let t = s(&d["text"]);
                print!("{t}");
                let _ = std::io::stdout().flush();
                if !t.is_empty() { self.reply_mid_line = !t.ends_with('\n'); }
            }
            "tool.started" => {
                self.end_line();
                let a = &d["arguments"];
                let name = s(&d["name"]);
                let what = match name.as_str() {
                    "run_shell" => format!("$ {}", s(&a["command"])),
                    "read_file" => format!("read {}", s(&a["path"])),
                    "write_file" => format!("write {}", s(&a["path"])),
                    "edit_file" => format!("edit {}", s(&a["path"])),
                    "list_files" => format!("list {}", if s(&a["path"]).is_empty() { ".".into() } else { s(&a["path"]) }),
                    "search_files" => format!("search /{}/ {}", s(&a["pattern"]), s(&a["glob"])),
                    "web_search" => format!("web search: {}", s(&a["query"])),
                    "fetch_url" => format!("fetch {}", s(&a["url"])),
                    other => other.to_string(),
                };
                self.tools.insert(s(&d["id"]), name);
                let nested = if d["parent_call_id"].is_string() { "CodeMode · " } else { "" };
                eprintln!("{CYAN}● {nested}{}{RESET}", crate::terminal::visible(&what));
            }
            "tool.output" => {
                let t = s(&d["text"]);
                eprint!("{DIM}{}{RESET}", crate::terminal::visible(&t));
                self.mid_line = !t.ends_with('\n');
            }
            "tool.completed" | "tool.failed" | "tool.cancelled" => {
                self.end_line();
                let visible = crate::terminal::visible(d["output"].as_str().unwrap_or(d["preview"].as_str().unwrap_or("")));
                let out = visible.as_str();
                let shell = self.tools.get(&s(&d["id"])).is_some_and(|n| n == "run_shell");
                if d["ok"] == json!(false) {
                    eprintln!("{RED}  ✗ {}{RESET}", out.lines().next().unwrap_or("failed"));
                } else if shell {
                    eprintln!("{DIM}  ↳ {}{RESET}", out.lines().next().unwrap_or(""));
                } else {
                    let lines: Vec<&str> = out.lines().collect();
                    for l in lines.iter().take(4) {
                        eprintln!("{DIM}  {l}{RESET}");
                    }
                    if lines.len() > 4 {
                        eprintln!("{DIM}  … {} more lines{RESET}", lines.len() - 4);
                    }
                }
            }
            "approval.resolved" => {
                let by = d["by"].as_str().map(|b| format!(" ({b})")).unwrap_or_default();
                match d["decision"].as_str().unwrap_or("") {
                    "approved" => eprintln!("\n{GREEN}  ✓ approved{by}{RESET}"),
                    "denied" => eprintln!("\n{RED}  ✗ denied{by}{RESET}"),
                    other => eprintln!("\n{DIM}  ({other}){RESET}"),
                }
            }
            "agent.waiting" => eprintln!("{DIM}(the server lost this computer's connection; reconnecting){RESET}"),
            "message.completed" => {
                self.end_line();
            }
            "message.snapshot" => {
                self.end_line();
                println!("{}", s(&d["message"]["content"]));
            }
            "run.failed" => {
                self.end_line();
                eprintln!("{RED}error:{RESET} {}", s(&d["message"]));
            }
            "run.cancelled" => {
                self.end_line();
                eprintln!("{DIM}(stopped){RESET}");
            }
            "run.ended" => {
                self.end_line();
                self.ended = true;
            }
            _ => {}
        }
    }
}

/// Watch the account's events for runs on this conversation started elsewhere.
async fn events_loop(c: Arc<Client>, conv: String, ui: mpsc::UnboundedSender<Ui>, stop: CancellationToken) {
    let mut attempt = 0u64;
    while !stop.is_cancelled() {
        if let Ok(mut st) = c.stream(Method::GET, "/v1/events", None, &[]).await {
            loop {
                let ev = tokio::select! {
                    _ = stop.cancelled() => return,
                    ev = st.next() => ev,
                };
                let Some(Ok(ev)) = ev else { break };
                attempt = 0;
                let d = &ev.data;
                match ev.kind.as_str() {
                    "hello" => {
                        for r in d["active_runs"].as_array().into_iter().flatten() {
                            if s(&r["conversation_id"]) == conv {
                                let _ = ui.send(Ui::Attach(s(&r["run_id"])));
                            }
                        }
                        for a in d["approvals"].as_array().into_iter().flatten() {
                            if s(&a["conversation_id"]) == conv {
                                let _ = ui.send(Ui::Approval(a.clone()));
                            }
                        }
                    }
                    "run.started" if s(&d["conversation_id"]) == conv => {
                        let _ = ui.send(Ui::Attach(s(&d["run_id"])));
                    }
                    "agent.updated" if s(&d["conversation_id"]) == conv => {
                        if let Some(m) = d["mode"].as_str() {
                            let _ = ui.send(Ui::Mode(m.to_string()));
                        }
                    }
                    _ => {}
                }
            }
        }
        attempt += 1;
        tokio::time::sleep(Duration::from_millis(500 * attempt.min(20))).await;
    }
}

/// Hold the connect stream (this is what makes the session "online") and run tool requests.
async fn tool_loop(c: Arc<Client>, sid: String, ws: Arc<Workspace>, stop: CancellationToken) {
    let running: Arc<Mutex<HashMap<String, CancellationToken>>> = Default::default();
    let seen: Arc<Mutex<HashSet<String>>> = Default::default();
    let mut attempt = 0u64;
    let mut was_online = false;
    while !stop.is_cancelled() {
        match c.stream(Method::GET, &format!("/v1/agent/sessions/{sid}/connect"), None, &[]).await {
            Ok(mut st) => loop {
                let ev = tokio::select! {
                    _ = stop.cancelled() => return,
                    ev = st.next() => ev,
                };
                let Some(Ok(ev)) = ev else { break };
                attempt = 0;
                match ev.kind.as_str() {
                    "hello" => {
                        if was_online {
                            eprintln!("{DIM}(reconnected){RESET}");
                        }
                        was_online = true;
                    }
                    "tool.request" => {
                        let id = s(&ev.data["request_id"]);
                        if !seen.lock().unwrap().insert(id.clone()) {
                            continue; // re-sent after a reconnect, already running
                        }
                        let cancel = CancellationToken::new();
                        running.lock().unwrap().insert(id.clone(), cancel.clone());
                        let (c, ws, running) = (c.clone(), ws.clone(), running.clone());
                        tokio::spawn(async move {
                            execute(&c, &ws, ev.data, cancel).await;
                            running.lock().unwrap().remove(&id);
                        });
                    }
                    "tool.cancel" => {
                        if let Some(t) = running.lock().unwrap().get(&s(&ev.data["request_id"])) {
                            t.cancel();
                        }
                    }
                    _ => {}
                }
            },
            Err(e) => {
                if attempt == 0 {
                    eprintln!("{DIM}(offline: {e:#}; retrying){RESET}");
                }
            }
        }
        attempt += 1;
        tokio::time::sleep(Duration::from_millis(500 * attempt.min(20))).await;
    }
}

async fn execute(c: &Client, ws: &Workspace, req: Value, cancel: CancellationToken) {
    let id = s(&req["request_id"]);
    let name = s(&req["name"]);
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    // Batch live output into a few posts a second.
    let poster = {
        let c2 = c.clone();
        let id = id.clone();
        tokio::spawn(async move {
            let mut buf = String::new();
            loop {
                let more = tokio::time::timeout(Duration::from_millis(250), rx.recv()).await;
                match more {
                    Ok(Some(t)) => {
                        buf.push_str(&t);
                        if buf.len() < 8000 {
                            continue;
                        }
                    }
                    Ok(None) => {
                        if !buf.is_empty() {
                            let _ = c2.post("/v1/agent/tool-output", &json!({ "request_id": id, "text": buf })).await;
                        }
                        return;
                    }
                    Err(_) => {}
                }
                if !buf.is_empty() {
                    let _ = c2.post("/v1/agent/tool-output", &json!({ "request_id": id, "text": std::mem::take(&mut buf) })).await;
                }
            }
        })
    };
    let out = ws.run(&name, &req["arguments"], tx, cancel).await;
    let _ = poster.await;
    let (ok, output) = match out {
        Ok(o) => (true, o),
        Err(e) => (false, format!("Error: {e:#}")),
    };
    let body = json!({ "request_id": id, "ok": ok, "output": output });
    for i in 0..5u64 {
        match c.post("/v1/agent/tool-results", &body).await {
            Ok(_) => return,
            Err(e) if format!("{e:#}").contains("no tool call is waiting") => return,
            Err(_) => tokio::time::sleep(Duration::from_millis(600 * (i + 1))).await,
        }
    }
}
