//! `harness-cli`: talk to Harness from a terminal.
//!
//! Works with any AI Harness server. When the server is behind Cloudflare
//! Access, the CLI sends a service token with every request; a server reached
//! directly (e.g. on the local network) ignores it. See `harness-cli help`.

mod agent;
mod activity;
mod advisor;
mod artifacts;
mod client;
mod files;
mod local_tools;
mod store;
mod users;
mod terminal;
mod lifeos;
mod autonomy;
mod mcp;
mod library;
mod access;
mod meetings;
mod ship;
mod workspace;
mod projects;
mod context;

use std::io::{IsTerminal, Read, Write};

use anyhow::{Context, bail};
use clap::{CommandFactory, Parser, Subcommand};
use futures::StreamExt;
use reqwest::Method;
use serde_json::{Value, json};

use client::{Client, Event};
use store::{Config, Connection};
use terminal::{BOLD, DIM, RESET};

#[derive(Parser)]
#[command(name = "harness-cli", version, about = "Chat with your AI Harness server from the terminal", color = clap::ColorChoice::Never,
    after_help = "Start: harness-cli login, then harness-cli chat\nSend once: harness-cli chat Explain this change\nPipe input: git diff | harness-cli chat Review this diff\n\nChat and agent replies go to stdout. Prompts, thinking, tools and approvals go to stderr.\nRedirect either output stream or set NO_COLOR to disable terminal styling.")]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Sessions {
    /// List active runs across every conversation on this account
    List,
    /// Cancel an active run by id or unique prefix
    Cancel {
        id: String,
        /// Required when stdin is not interactive
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum Cmd {
    /// Open the shared interactive workspace (terminal required).
    Ui {
        #[arg(long)]
        conv: Option<String>,
    },
    /// Scheduled jobs: create, update, preview, run, pause and history.
    Job { #[command(subcommand)] command: autonomy::Job, #[arg(long, global=true)] json: bool },
    /// Inbox notifications and read state.
    Inbox { #[command(subcommand)] command: autonomy::Inbox, #[arg(long, global=true)] json: bool },
    /// Autonomy status, account/global emergency stop and admin budgets.
    Autonomy { #[command(subcommand)] command: autonomy::Autonomy, #[arg(long, global=true)] json: bool },
    /// List delegated runs and cancel an existing run.
    Subagent { #[command(subcommand)] command: autonomy::Subagent, #[arg(long, global=true)] json: bool },
    /// Active chat runs across all your conversations, and their controls.
    Sessions { #[command(subcommand)] command: Option<Sessions>, #[arg(long, global=true)] json: bool },
    /// Connector tasks, input requests, remote skills, private files and approvals.
    Mcp { #[command(subcommand)] command: mcp::Command, #[arg(long, global=true)] json: bool },
    /// Meetings, companion capture grants, notes, exports and reviewed artifact proposals.
    Meeting { #[command(subcommand)] command: meetings::MeetingCommand, #[arg(long, global=true)] json: bool },
    /// Ship a workspace change as a pull request: prepare, review, publish, monitor.
    Ship { #[command(subcommand)] command: ship::Ship, #[arg(long, global=true)] json: bool },
    /// Personal plan. Example: plan create --title "Ship" --actual-value 0 --json
    Plan { #[command(subcommand)] command: lifeos::Plan, #[arg(long, global=true)] json: bool },
    /// Acceptance criteria with explicit, timestamped evidence.
    Criteria { #[command(subcommand)] command: lifeos::Criteria, #[arg(long, global=true)] json: bool },
    /// Private-span-stripped capture inbox and explicit routing.
    Capture { #[command(subcommand)] command: lifeos::Capture, #[arg(long, global=true)] json: bool },
    /// Response feedback and explicitly requested memory proposals.
    Feedback { #[command(subcommand)] command: lifeos::Feedback, #[arg(long, global=true)] json: bool },
    /// Memory details, validity, archive, removal and permanent forget.
    Memory { #[command(subcommand)] command: lifeos::Memory, #[arg(long, global=true)] json: bool },
    /// Learning settings and pending card approval/rejection/undo.
    Learning { #[command(subcommand)] command: lifeos::Learning, #[arg(long, global=true)] json: bool },
    /// Advisor: opt-in second-opinion model, settings and bounded reviews.
    Advisor { #[command(subcommand)] command: advisor::Advisor, #[arg(long, global=true)] json: bool },
    /// Skills, files, history and rollback.
    Skill { #[command(subcommand)] command: lifeos::Skill, #[arg(long, global=true)] json: bool },
    /// Groups: list, create, update, delete and replace membership.
    Group { #[command(subcommand)] command: access::GroupCmd, #[arg(long, global=true)] json: bool },
    /// Resource grants: list, create and delete.
    Grant { #[command(subcommand)] command: access::GrantCmd, #[arg(long, global=true)] json: bool },
    /// Conversation share links: list, get, create/refresh and revoke.
    Share { #[command(subcommand)] command: access::ShareCmd, #[arg(long, global=true)] json: bool },
    /// Admin audit log.
    Audit { #[command(subcommand)] command: access::AuditCmd, #[arg(long, global=true)] json: bool },
    /// Projects: list, create, get, rename, archive, restore, chats, map and impact.
    Projects { #[command(subcommand)] command: projects::Projects, #[arg(long, global=true)] json: bool },
    /// Read or change a chat's coding mode. Plan disables execution tools.
    ChatMode {
        conversation: uuid::Uuid,
        #[arg(long, value_parser=["plan","build"])] mode: Option<String>,
    },
    /// Custom instructions for every chat, or for one project's chats (--project).
    Instructions { #[command(subcommand)] command: context::Instructions, #[arg(long, global=true)] json: bool },
    /// Files and knowledge bases pinned to a chat or project.
    Pin { #[command(subcommand)] command: context::Pin, #[arg(long, global=true)] json: bool },
    /// A project's codebase diagram (scan) and the skills and connectors it can use.
    Codebase { #[command(subcommand)] command: context::Codebase, #[arg(long, global=true)] json: bool },
    /// Sign in to Claude Code or Codex in your workspace runtime.
    Provider { #[command(subcommand)] command: context::Provider, #[arg(long, global=true)] json: bool },
    /// Read or assign a skill/connector to all projects or selected projects.
    IntegrationScope {
        #[arg(value_parser=["skill","mcp"])] kind: String,
        id: uuid::Uuid,
        #[arg(long, conflicts_with="project")] all: bool,
        #[arg(long)] project: Vec<uuid::Uuid>,
    },
    /// Native artifact commands: documents, boards, sheets, charts, sharing and history
    Artifact {
        #[command(subcommand)] command: artifacts::Command,
        /// Emit compact JSON; exports wrap their content in a JSON object
        #[arg(long, global = true)] json: bool,
    },
    /// Unified activity view and monthly recap (read-only).
    Activity { #[command(subcommand)] command: activity::Activity, #[arg(long, global=true)] json: bool },
    /// Folders: list, create, update, delete and move a conversation.
    Folder { #[command(subcommand)] command: library::Folder, #[arg(long, global=true)] json: bool },
    /// Tags: list and replace a conversation's tag set.
    Tag { #[command(subcommand)] command: library::Tag, #[arg(long, global=true)] json: bool },
    /// Prompt library: list, get, create, update, delete and versions.
    Prompt { #[command(subcommand)] command: library::Prompt, #[arg(long, global=true)] json: bool },
    /// Model presets: list, get, create, update and delete.
    Preset { #[command(subcommand)] command: library::Preset, #[arg(long, global=true)] json: bool },
    /// Your files: list, get, upload, download, extracted text and delete
    File { #[command(subcommand)] command: files::File, #[arg(long, global=true)] json: bool },
    /// Knowledge bases: list, get, create, rename, files, sharing and search
    Knowledge { #[command(subcommand)] command: files::Knowledge, #[arg(long, global=true)] json: bool },
    /// Sign in (asks for the server and, if needed, a Cloudflare Access service token)
    Login {
        /// Server URL, e.g. https://ai.example.com (asked the first time)
        #[arg(long)]
        server: Option<String>,
        #[arg(long)]
        email: Option<String>,
        /// Ask for the Cloudflare Access service token again
        #[arg(long)]
        service_token: bool,
        /// Forget the service token (server not behind Cloudflare Access)
        #[arg(long, conflicts_with = "service_token")]
        no_service_token: bool,
    },
    /// Create an account with an invite code
    Register {
        #[arg(long)]
        invite: String,
        #[arg(long)]
        server: Option<String>,
    },
    /// Sign out on this computer
    Logout,
    /// Show the signed-in account and server
    Whoami,
    /// Test the connection to the server and the Cloudflare Access token
    Check,
    /// Send a message and stream the reply (no message: interactive chat)
    Chat {
        /// The message; stdin is appended when piped (`git diff | harness-cli chat review this`)
        message: Vec<String>,
        /// Continue the last conversation
        #[arg(short = 'c', long = "continue")]
        cont: bool,
        /// Continue this conversation (id or a unique prefix)
        #[arg(long = "conv", conflicts_with = "cont")]
        conv: Option<String>,
        /// Model id (see `harness-cli models`)
        #[arg(short, long)]
        model: Option<String>,
        /// Print the model's thinking (to stderr)
        #[arg(short = 't', long)]
        thinking: bool,
    },
    /// Remote-controllable coding agent: the model's tools run here, in DIR;
    /// watch, steer and approve from the Harness app
    Agent {
        /// Folder the agent works in (default: the current folder)
        dir: Option<std::path::PathBuf>,
        /// First message to send
        #[arg(short = 'p', long = "prompt", num_args = 1..)]
        message: Vec<String>,
        /// Continue the last agent session in this folder
        #[arg(short = 'c', long = "continue")]
        cont: bool,
        /// Run everything without asking (no approvals)
        #[arg(long, conflicts_with = "mode")]
        yolo: bool,
        /// Approval policy: ask (default: edits and commands ask), edits (edits run), yolo
        #[arg(long)]
        mode: Option<String>,
        #[arg(short, long)]
        model: Option<String>,
        /// Shell for commands: powershell, cmd, bash, sh, or a path (default: PowerShell on Windows, $SHELL elsewhere)
        #[arg(long)]
        shell: Option<String>,
    },
    /// List conversations
    Ls {
        /// Search titles and messages
        #[arg(short, long)]
        query: Option<String>,
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: u32,
        /// Only chats with a reply in progress
        #[arg(long)]
        active: bool,
        /// Only chats in this project (`none` for personal chats)
        #[arg(long)]
        project: Option<String>,
    },
    /// Print a conversation
    Show { id: String },
    /// Delete a conversation
    Rm { id: String },
    /// List models
    Models,
    /// Set the default model
    UseModel { model: String },
    /// Change your password (also replaces a temporary one from an admin)
    Passwd,
    /// Admin: manage users (list, add, set-role, reset-password, disable, enable, rm)
    User {
        #[command(subcommand)]
        cmd: users::UserCmd,
    },
    /// Admin: create an invite code
    Invite {
        #[arg(long, default_value = "user")]
        role: String,
        #[arg(long)]
        email: Option<String>,
        #[arg(long, default_value_t = 7)]
        days: u32,
    },
}

#[tokio::main]
async fn main() {
    if let Err(e) = run(Cli::parse()).await {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    let command = match cli.cmd {
        Some(command) => command,
        None if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() => Cmd::Ui { conv: None },
        None => { Cli::command().print_help()?; println!(); return Ok(()); }
    };
    let mut cfg = Config::load()?;
    match command {
        Cmd::Ui { conv } => workspace::run(&signed_in(&cfg)?, &cfg, conv).await,
        Cmd::Job { command, json } => autonomy::run(&signed_in(&cfg)?, autonomy::Command::Job { command }, json).await,
        Cmd::Inbox { command, json } => autonomy::run(&signed_in(&cfg)?, autonomy::Command::Inbox { command }, json).await,
        Cmd::Autonomy { command, json } => autonomy::run(&signed_in(&cfg)?, autonomy::Command::Autonomy { command }, json).await,
        Cmd::Subagent { command, json } => autonomy::run(&signed_in(&cfg)?, autonomy::Command::Subagent { command }, json).await,
        Cmd::Mcp { command, json } => mcp::run(&signed_in(&cfg)?, command, json).await.map_err(|e| anyhow::anyhow!("{}", mcp::terminal_safe(&format!("{e:#}")))),
        Cmd::Meeting { command, json } => meetings::run(&signed_in(&cfg)?, command, json).await,
        Cmd::Ship { command, json } => ship::run(&signed_in(&cfg)?, command, json).await,
        Cmd::Plan { command, json } => lifeos::run(&signed_in(&cfg)?, lifeos::Command::Plan(command), json).await,
        Cmd::Criteria { command, json } => lifeos::run(&signed_in(&cfg)?, lifeos::Command::Criteria(command), json).await,
        Cmd::Capture { command, json } => lifeos::run(&signed_in(&cfg)?, lifeos::Command::Capture(command), json).await,
        Cmd::Feedback { command, json } => lifeos::run(&signed_in(&cfg)?, lifeos::Command::Feedback(command), json).await,
        Cmd::Memory { command, json } => lifeos::run(&signed_in(&cfg)?, lifeos::Command::Memory(command), json).await,
        Cmd::Learning { command, json } => lifeos::run(&signed_in(&cfg)?, lifeos::Command::Learning(command), json).await,
        Cmd::Advisor { command, json } => advisor::run(&signed_in(&cfg)?, command, json).await,
        Cmd::Skill { command, json } => lifeos::run(&signed_in(&cfg)?, lifeos::Command::Skill(command), json).await,
        Cmd::Group { command, json } => access::run_group(&signed_in(&cfg)?, access::GroupArgs { command }, json).await,
        Cmd::Grant { command, json } => access::run_grant(&signed_in(&cfg)?, access::GrantArgs { command }, json).await,
        Cmd::Share { command, json } => access::run_share(&signed_in(&cfg)?, access::ShareArgs { command }, json).await,
        Cmd::Audit { command, json } => access::run_audit(&signed_in(&cfg)?, access::AuditArgs { command }, json).await,
        Cmd::Projects { command, json } => projects::run(&signed_in(&cfg)?, command, json).await.map_err(|e| anyhow::anyhow!("{}", terminal::visible(&format!("{e:#}")))),
        Cmd::ChatMode { conversation, mode } => {
            let c = signed_in(&cfg)?;
            let path = format!("/v1/conversations/{conversation}/mode");
            let response = match mode {
                Some(mode) => c.mcp_call(Method::PUT, &path, Some(&json!({"mode":mode}))).await?,
                None => c.get(&path).await?,
            };
            println!("{}", serde_json::to_string_pretty(&response)?);
            Ok(())
        }
        Cmd::Instructions { command, json } => context::instructions(&signed_in(&cfg)?, command, json).await,
        Cmd::Pin { command, json } => context::pin(&signed_in(&cfg)?, command, json).await,
        Cmd::Codebase { command, json } => context::codebase(&signed_in(&cfg)?, command, json).await,
        Cmd::Provider { command, json } => context::provider(&signed_in(&cfg)?, command, json).await,
        Cmd::IntegrationScope { kind, id, all, project } => {
            let c = signed_in(&cfg)?;
            let path = format!("/v1/integration-scopes/{kind}/{id}");
            let response = if all || !project.is_empty() {
                c.mcp_call(Method::PUT, &path, Some(&json!({"all_projects":all,"project_ids":project}))).await?
            } else { c.get(&path).await? };
            println!("{}", serde_json::to_string_pretty(&response)?);
            Ok(())
        }
        Cmd::Artifact { command, json } => artifacts::run(&signed_in(&cfg)?, command, json).await,
        Cmd::Activity { command, json } => activity::run(&signed_in(&cfg)?, command, json).await,
        Cmd::Folder { command, json } => library::run(&signed_in(&cfg)?, library::Command::Folder(command), json).await,
        Cmd::Tag { command, json } => library::run(&signed_in(&cfg)?, library::Command::Tag(command), json).await,
        Cmd::Prompt { command, json } => library::run(&signed_in(&cfg)?, library::Command::Prompt(command), json).await,
        Cmd::Preset { command, json } => library::run(&signed_in(&cfg)?, library::Command::Preset(command), json).await,
        Cmd::File { command, json } => files::run_file(&signed_in(&cfg)?, command, json).await,
        Cmd::Knowledge { command, json } => files::run_knowledge(&signed_in(&cfg)?, command, json).await,
        Cmd::Login { server, email, service_token, no_service_token } => login(&mut cfg, server, email, service_token, no_service_token).await,
        Cmd::Register { invite, server } => register(&mut cfg, invite, server).await,
        Cmd::Logout => {
            let c = Client::new(&cfg)?;
            if c.signed_in() {
                let _ = c.post("/v1/auth/logout", &json!({})).await;
            }
            store::delete_secret(&store::session_key(&cfg.server()));
            println!("signed out of {}", cfg.server());
            Ok(())
        }
        Cmd::Whoami => {
            let c = signed_in(&cfg)?;
            let me = c.get("/v1/me").await?;
            let u = &me["user"];
            println!("{} <{}> ({}) on {}", s(&u["name"]), s(&u["email"]), s(&u["role"]), c.base);
            Ok(())
        }
        Cmd::Check => check(&cfg).await,
        Cmd::Chat { message, cont, conv, model, thinking } => chat(&mut cfg, message, cont, conv, model, thinking).await,
        Cmd::Sessions { command, json } => sessions(&cfg, command.unwrap_or(Sessions::List), json).await,
        Cmd::Agent { dir, message, cont, yolo, mode, model, shell } => {
            let mode = if yolo { Some("yolo".to_string()) } else { mode };
            agent::run(&mut cfg, agent::AgentArgs { dir, mode, cont, model, shell, message }).await
        }
        Cmd::Ls { query, limit, active, project } => {
            let c = signed_in(&cfg)?;
            let mut path = format!("/v1/conversations?limit={limit}");
            if active { path.push_str("&active=true"); }
            if let Some(p) = project { path.push_str(&format!("&project_id={}", urlencode(&p))); }
            if let Some(q) = query {
                path.push_str(&format!("&q={}", urlencode(&q)));
            }
            let active: Vec<String> = c.get("/v1/runs").await?["data"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|r| r["conversation_id"].as_str())
                .map(str::to_string)
                .collect();
            for conv in c.get(&path).await?["data"].as_array().cloned().unwrap_or_default() {
                let id = s(&conv["id"]);
                println!(
                    "{}  {}  {}{}{}",
                    short(&id),
                    s(&conv["updated_at"]).get(..16).unwrap_or("").replace('T', " "),
                    if conv["pinned"] == json!(true) { "* " } else { "" },
                    if active.iter().any(|a| a == &id) { "▶ " } else { "" },
                    conv["title"].as_str().unwrap_or("New chat")
                );
            }
            Ok(())
        }
        Cmd::Show { id } => {
            let c = signed_in(&cfg)?;
            let id = resolve(&c, &id).await?;
            let d = c.get(&format!("/v1/conversations/{id}")).await?;
            println!("# {}\n", d["conversation"]["title"].as_str().unwrap_or("New chat"));
            for m in d["messages"].as_array().cloned().unwrap_or_default() {
                let who = if m["role"] == "user" { "you".to_string() } else { format!("harness ({})", s(&m["model"])) };
                println!("── {who}\n{}\n", s(&m["content"]));
            }
            Ok(())
        }
        Cmd::Rm { id } => {
            let c = signed_in(&cfg)?;
            let id = resolve(&c, &id).await?;
            c.delete(&format!("/v1/conversations/{id}"), None).await?;
            if cfg.last_conversation.as_deref() == Some(id.as_str()) {
                cfg.last_conversation = None;
                cfg.save()?;
            }
            println!("deleted {}", short(&id));
            Ok(())
        }
        Cmd::Models => {
            let c = signed_in(&cfg)?;
            let list = c.get("/v1/models").await?;
            let default = cfg.model.clone().unwrap_or_else(|| s(&list["default"]));
            for m in list["data"].as_array().cloned().unwrap_or_default() {
                let id = s(&m["id"]);
                println!("{}{id}", if id == default { "* " } else { "  " });
            }
            Ok(())
        }
        Cmd::UseModel { model } => {
            cfg.model = Some(model.clone());
            cfg.save()?;
            println!("default model: {model}");
            Ok(())
        }
        Cmd::Passwd => users::passwd(&signed_in(&cfg)?).await,
        Cmd::User { cmd } => users::run(&signed_in(&cfg)?, cmd).await,
        Cmd::Invite { role, email, days } => {
            let c = signed_in(&cfg)?;
            let r = c.post("/v1/admin/invites", &json!({ "role": role, "email": email, "days": days })).await?;
            println!("{}", s(&r["code"]));
            eprintln!("{role} invite, expires {}", s(&r["invite"]["expires_at"]));
            Ok(())
        }
    }
}

async fn check(cfg: &Config) -> anyhow::Result<()> {
    let c = Client::with_token(cfg, None)?;
    if c.base.is_empty() {
        bail!("no server yet: run `harness-cli login`");
    }
    if !reqwest::Url::parse(&c.base).is_ok_and(|u| u.has_host() && matches!(u.scheme(), "http" | "https")) {
        bail!("enter a valid server address");
    }
    let info = match c.get("/v1/info").await {
        Ok(info) => info,
        Err(e) => {
            let msg = format!("{e:#}");
            if msg.contains("(404 Not Found)") || msg.contains("not JSON") {
                bail!("that address answered, but it isn't an AI Harness server (or it's an older version)");
            }
            if cfg.connection == Some(Connection::Tailscale) && msg.contains("can't reach") {
                bail!("{msg}\nis Tailscale up? (`tailscale status`)");
            }
            return Err(e);
        }
    };
    if info["name"].as_str() != Some("AI Harness") || info["version"].as_str().is_none() {
        bail!("that address answered, but it isn't an AI Harness server (or it's an older version)");
    }
    println!("ok: {} — AI Harness {}", c.base, s(&info["version"]));

    let c = Client::new(cfg)?;
    if c.signed_in() {
        let me = c.get("/v1/me").await?;
        println!("signed in as {} ({})", s(&me["user"]["name"]), s(&me["user"]["email"]));
    }
    Ok(())
}

fn s(v: &Value) -> String {
    v.as_str().map(str::to_string).unwrap_or_else(|| if v.is_null() { String::new() } else { v.to_string() })
}

fn urlencode(q: &str) -> String {
    q.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn signed_in(cfg: &Config) -> anyhow::Result<Client> {
    let c = Client::new(cfg)?;
    if !c.signed_in() {
        if cfg.server().is_empty() {
            bail!("no server yet: run `harness-cli login`");
        }
        bail!("not signed in to {}: run `harness-cli login`", cfg.server());
    }
    Ok(c)
}

fn prompt(label: &str, default: Option<&str>) -> anyhow::Result<String> {
    match default {
        Some(d) => eprint!("{label} [{d}]: "),
        None => eprint!("{label}: "),
    }
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let line = line.trim().to_string();
    Ok(if line.is_empty() { default.unwrap_or("").to_string() } else { line })
}

fn device_name() -> String {
    let host = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "computer".into());
    format!("CLI on {host}")
}

/// Use the --server flag, the saved server, or ask for one.
fn choose_server(cfg: &mut Config, flag: Option<String>) -> anyhow::Result<()> {
    let sv = match flag {
        Some(sv) => sv,
        None if !cfg.server().is_empty() => return Ok(()),
        None => prompt("Server URL (e.g. https://ai.example.com)", None)?,
    };
    let sv = store::normalize_server(&sv);
    if sv.is_empty() {
        bail!("a server URL is required");
    }
    cfg.server = Some(sv);
    Ok(())
}

fn default_connection(cfg: &Config) -> Connection {
    let host = reqwest::Url::parse(&cfg.server()).ok().and_then(|u| u.host_str().map(str::to_string));
    if host.as_deref().is_some_and(|h| h.ends_with(".ts.net")) {
        return Connection::Tailscale;
    }
    cfg.connection.unwrap_or_else(|| {
        if cfg.service_token_id.as_deref().is_some_and(|id| !id.is_empty()) { Connection::Cloudflare } else { Connection::Direct }
    })
}

fn parse_connection(input: &str, default: Connection) -> anyhow::Result<(Connection, bool)> {
    let choice = match input.trim().to_ascii_lowercase().as_str() {
        "" => return Ok((default, false)),
        "d" | "direct" => Connection::Direct,
        "c" | "cloudflare" | "cloudflare access" | "access" => Connection::Cloudflare,
        "t" | "tailscale" => Connection::Tailscale,
        other => bail!("connection must be d, c, or t (got {other:?})"),
    };
    Ok((choice, true))
}

fn prompt_connection(default: Connection) -> anyhow::Result<(Connection, bool)> {
    let letter = match default {
        Connection::Direct => "d",
        Connection::Cloudflare => "c",
        Connection::Tailscale => "t",
    };
    eprintln!("Connection: [d]irect, [c]loudflare Access, [t]ailscale");
    let input = prompt(&format!("  Choice [{letter}]"), None)?;
    parse_connection(&input, default)
}

/// Pick the connection type and set up (or clear) the service token to match.
fn choose_connection(cfg: &mut Config, forced: Option<Connection>, force_token: bool) -> anyhow::Result<Connection> {
    let (choice, explicit) = match forced {
        Some(c) => (c, true),
        None => prompt_connection(default_connection(cfg))?,
    };
    cfg.connection = Some(choice);
    match choice {
        Connection::Cloudflare => setup_service_token(cfg, force_token, false)?,
        Connection::Direct | Connection::Tailscale => {
            if explicit && (cfg.service_token_id.is_some() || store::get_secret(store::SERVICE_SECRET_KEY).is_some()) {
                setup_service_token(cfg, false, true)?;
            }
        }
    }
    Ok(choice)
}

#[cfg(test)]
mod connection_tests {
    use super::*;

    #[test]
    fn legacy_access_and_tailnet_defaults() {
        let mut cfg = Config { server: Some("https://ai.example.com".into()), service_token_id: Some("example-id".into()), ..Default::default() };
        assert_eq!(default_connection(&cfg), Connection::Cloudflare);
        cfg.server = Some("https://ai.example.ts.net".into());
        assert_eq!(default_connection(&cfg), Connection::Tailscale);
        cfg.server = Some("https://example.ts.net.evil.test".into());
        assert_eq!(default_connection(&cfg), Connection::Cloudflare);
    }

    #[test]
    fn accepting_default_is_not_an_explicit_token_clear() {
        assert_eq!(parse_connection("", Connection::Tailscale).unwrap(), (Connection::Tailscale, false));
        assert_eq!(parse_connection("  ", Connection::Cloudflare).unwrap(), (Connection::Cloudflare, false));
        assert_eq!(parse_connection("d", Connection::Cloudflare).unwrap(), (Connection::Direct, true));
        assert_eq!(parse_connection(" TAILSCALE ", Connection::Direct).unwrap(), (Connection::Tailscale, true));
        assert!(parse_connection("wrong", Connection::Direct).is_err());
    }
}

/// Ask for the service token when there is none (or when asked to).
fn setup_service_token(cfg: &mut Config, force: bool, clear: bool) -> anyhow::Result<()> {
    if clear {
        cfg.service_token_id = None;
        store::delete_secret(store::SERVICE_SECRET_KEY);
        eprintln!("service token removed");
        return Ok(());
    }
    let have = cfg.service_token_id.is_some() && store::get_secret(store::SERVICE_SECRET_KEY).is_some();
    if have && !force {
        return Ok(());
    }
    eprintln!("Protected by Cloudflare Access? Enter the service token (leave empty if not)");
    let id = prompt("  Client ID", cfg.service_token_id.as_deref())?;
    if id.is_empty() {
        return Ok(());
    }
    let secret = rpassword::prompt_password("  Client Secret (hidden): ")?;
    if secret.trim().is_empty() {
        bail!("the Client Secret is required with a Client ID");
    }
    cfg.service_token_id = Some(id);
    store::set_secret(store::SERVICE_SECRET_KEY, secret.trim())?;
    Ok(())
}

async fn login(cfg: &mut Config, server: Option<String>, email: Option<String>, force: bool, clear: bool) -> anyhow::Result<()> {
    choose_server(cfg, server)?;
    let forced = if clear { Some(Connection::Direct) } else if force { Some(Connection::Cloudflare) } else { None };
    choose_connection(cfg, forced, force)?;
    cfg.save()?;
    let email = match email {
        Some(e) => e,
        None => prompt("Email", cfg.email.as_deref())?,
    };
    let password = rpassword::prompt_password("Password (hidden): ")?;
    let c = Client::with_token(cfg, None)?;
    let r = c.post("/v1/auth/login", &json!({ "email": email, "password": password, "device_name": device_name() })).await?;
    store::set_secret(&store::session_key(&cfg.server()), &s(&r["token"]))?;
    cfg.email = Some(email);
    cfg.save()?;
    println!("signed in as {} on {}", s(&r["user"]["name"]), cfg.server());
    println!("Run harness-cli to open your workspace.");
    Ok(())
}

async fn register(cfg: &mut Config, invite: String, server: Option<String>) -> anyhow::Result<()> {
    choose_server(cfg, server)?;
    choose_connection(cfg, None, false)?;
    cfg.save()?;
    let name = prompt("Your name", None)?;
    let email = prompt("Email", None)?;
    let password = rpassword::prompt_password("Password, at least 10 characters (hidden): ")?;
    if rpassword::prompt_password("Again: ")? != password {
        bail!("the passwords differ");
    }
    let c = Client::with_token(cfg, None)?;
    let r = c
        .post("/v1/auth/register", &json!({ "invite": invite, "email": email, "name": name, "password": password, "device_name": device_name() }))
        .await?;
    store::set_secret(&store::session_key(&cfg.server()), &s(&r["token"]))?;
    cfg.email = Some(email);
    cfg.save()?;
    println!("account created; signed in as {} ({})", s(&r["user"]["name"]), s(&r["user"]["role"]));
    Ok(())
}

/// Full conversation id from an id or a unique prefix.
/// Short id shown by `ls`: the random tail of the UUIDv7 (its head is a timestamp,
/// so chats made in the same minute would share it).
fn short(id: &str) -> &str {
    &id[id.len().saturating_sub(8)..]
}

async fn resolve(c: &Client, id: &str) -> anyhow::Result<String> {
    if id.len() == 36 {
        return Ok(id.to_string());
    }
    let all = c.get("/v1/conversations?limit=200").await?;
    let hits: Vec<String> = all["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["id"].as_str())
        .filter(|i| i.starts_with(id) || i.ends_with(id))
        .map(str::to_string)
        .collect();
    match hits.len() {
        1 => Ok(hits[0].clone()),
        0 => bail!("no conversation matches {id}"),
        n => bail!("{n} conversations match {id}; give more characters"),
    }
}

async fn sessions(cfg: &Config, cmd: Sessions, json_out: bool) -> anyhow::Result<()> {
    let c = signed_in(cfg)?;
    match cmd {
        Sessions::List => {
            let v = c.get("/v1/runs").await?;
            if json_out {
                println!("{}", serde_json::to_string(&v)?);
                return Ok(());
            }
            let runs = v["data"].as_array().cloned().unwrap_or_default();
            if runs.is_empty() {
                println!("no active sessions");
                return Ok(());
            }
            for r in runs {
                println!(
                    "{}  {}  {}",
                    short(s(&r["run_id"]).as_str()),
                    short(s(&r["conversation_id"]).as_str()),
                    r["title"].as_str().unwrap_or("New chat")
                );
            }
        }
        Sessions::Cancel { id, yes } => {
            if !yes {
                if !std::io::stdin().is_terminal() {
                    bail!("--yes is required when stdin is not interactive");
                }
                let answer = prompt("Cancel this session? [y/N]", Some("n"))?;
                if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                    bail!("not cancelled");
                }
            }
            let id = resolve_run(&c, &id).await?;
            c.post(&format!("/v1/runs/{id}/cancel"), &json!({})).await?;
            if json_out {
                println!("{}", serde_json::to_string(&json!({ "cancelled": id }))?);
            } else {
                println!("cancelled {id}");
            }
        }
    }
    Ok(())
}

/// Full run id from an id or a unique prefix among active runs.
async fn resolve_run(c: &Client, id: &str) -> anyhow::Result<String> {
    if id.len() == 36 {
        return Ok(id.to_string());
    }
    let all = c.get("/v1/runs").await?;
    let hits: Vec<String> = all["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["run_id"].as_str())
        .filter(|i| i.starts_with(id) || i.ends_with(id))
        .map(str::to_string)
        .collect();
    match hits.len() {
        1 => Ok(hits[0].clone()),
        0 => bail!("no active run matches {id}"),
        n => bail!("{n} active runs match {id}; give more characters"),
    }
}

async fn chat(cfg: &mut Config, words: Vec<String>, cont: bool, conv: Option<String>, model: Option<String>, thinking: bool) -> anyhow::Result<()> {
    let c = signed_in(cfg)?;
    let model = model.or_else(|| cfg.model.clone());
    let mut text = words.join(" ");
    if !std::io::stdin().is_terminal() {
        let mut piped = String::new();
        std::io::stdin().read_to_string(&mut piped)?;
        if !piped.trim().is_empty() {
            text = if text.is_empty() { piped } else { format!("{text}\n\n{piped}") };
        }
    }
    let mut conv_id = match (conv, cont) {
        (Some(id), _) => Some(resolve(&c, &id).await?),
        (None, true) => Some(cfg.last_conversation.clone().context("no previous conversation to continue")?),
        _ => None,
    };

    if !text.trim().is_empty() {
        let id = send(&c, cfg, conv_id.as_deref(), &text, model.as_deref(), thinking).await?;
        cfg.last_conversation = Some(id);
        cfg.save()?;
        return Ok(());
    }
    if !std::io::stdin().is_terminal() {
        bail!("nothing to send: pass a message or pipe text to `harness-cli chat`");
    }

    eprintln!("chatting on {} ({}). /new starts over, /model NAME switches, /exit or Ctrl-D quits.", c.base, model.as_deref().unwrap_or("default model"));
    let mut model = model;
    loop {
        eprint!("\n{BOLD}you>{RESET} ");
        std::io::stderr().flush()?;
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line)? == 0 {
            eprintln!();
            break;
        }
        let line = line.trim();
        match line {
            "" => continue,
            "/exit" | "/quit" => break,
            "/new" => {
                conv_id = None;
                eprintln!("(new conversation)");
                continue;
            }
            _ if line.starts_with("/model ") => {
                model = Some(line[7..].trim().to_string());
                eprintln!("(model: {})", model.as_deref().unwrap_or(""));
                continue;
            }
            _ => {}
        }
        match send(&c, cfg, conv_id.as_deref(), line, model.as_deref(), thinking).await {
            Ok(id) => {
                conv_id = Some(id.clone());
                cfg.last_conversation = Some(id);
                cfg.save()?;
            }
            Err(e) => eprintln!("error: {e:#}"),
        }
    }
    Ok(())
}

/// Output state for one streamed reply.
#[derive(Default)]
struct Render {
    run_id: Option<String>,
    last_id: u64,
    printed: usize,
    thinking_shown: bool,
    in_thinking: bool,
    ended: bool,
    failed: Option<String>,
}

impl Render {
    fn handle(&mut self, ev: Event, show_thinking: bool) {
        if let Some(id) = ev.id {
            self.last_id = self.last_id.max(id);
        }
        let d = &ev.data;
        match ev.kind.as_str() {
            "message.created" | "run.started" => {
                if let Some(r) = d["run_id"].as_str() {
                    self.run_id = Some(r.to_string());
                }
            }
            "run.queued" => eprintln!("{DIM}(waiting for the model){RESET}"),
            "thinking.delta" => {
                if show_thinking {
                    eprint!("{DIM}{}{RESET}", s(&d["text"]));
                    self.in_thinking = true;
                } else if !self.thinking_shown {
                    eprint!("{DIM}thinking…{RESET}");
                    self.thinking_shown = true;
                    self.in_thinking = true;
                }
            }
            "message.delta" => {
                self.end_thinking();
                let t = s(&d["text"]);
                self.printed += t.chars().count();
                print!("{t}");
                let _ = std::io::stdout().flush();
            }
            "tool.started" => {
                self.end_thinking();
                let a = &d["arguments"];
                let what = match d["name"].as_str().unwrap_or("") {
                    "web_search" => format!("searching the web: {}", s(&a["query"])),
                    "fetch_url" => format!("reading {}", s(&a["url"])),
                    "run_shell" => format!("running: {}", s(&a["command"]).lines().next().unwrap_or("")),
                    "read_file" => format!("reading file {}", s(&a["path"])),
                    "write_file" => format!("writing file {}", s(&a["path"])),
                    "list_files" => format!("listing {}", s(&a["path"])),
                    other => format!("using {other}"),
                };
                let nested = if d["parent_call_id"].is_string() { "CodeMode · " } else { "" };
                eprintln!("{DIM}· {nested}{}{RESET}", terminal::visible(&what));
            }
            "tool.completed" | "tool.failed" | "tool.cancelled" => {
                if d["ok"] == json!(false) {
                    eprintln!("{DIM}  ✗ {} {}{RESET}", terminal::visible(&s(&d["name"])), terminal::visible(d["status"].as_str().unwrap_or("failed")));
                }
            }
            "approval.requested" => {
                self.end_thinking();
                eprintln!("{DIM}Approval pending: {}\nArguments: {}\nAnswer in Harness; Ctrl-C stops this run.{RESET}", terminal::visible(&s(&d["summary"])), terminal::visible(&d["arguments"].to_string()));
            }
            "approval.resolved" => eprintln!("{DIM}Approval {}: {}{RESET}", terminal::visible(&s(&d["approval_id"])), terminal::visible(&s(&d["decision"]))),
            "message.completed" => {
                self.end_thinking();
                println!();
                let sources = d["sources"].as_array().cloned().unwrap_or_default();
                if !sources.is_empty() {
                    eprintln!("{DIM}sources:{RESET}");
                    for src in sources {
                        eprintln!("{DIM}  {} — {}{RESET}", s(&src["title"]), s(&src["url"]));
                    }
                }
            }
            "message.snapshot" => {
                // Resumed after the run left memory: print whatever was missed.
                let content = s(&d["message"]["content"]);
                let rest: String = content.chars().skip(self.printed).collect();
                self.end_thinking();
                print!("{rest}");
                println!();
                self.printed = content.chars().count();
                if let Some(e) = d["error"].as_str() {
                    self.failed = Some(e.to_string());
                }
            }
            "run.failed" => self.failed = Some(s(&d["message"])),
            "run.cancelled" => {
                self.end_thinking();
                eprintln!("{DIM}(stopped){RESET}");
            }
            "run.ended" => self.ended = true,
            _ => {}
        }
    }

    fn end_thinking(&mut self) {
        if self.in_thinking {
            eprintln!();
            self.in_thinking = false;
        }
    }
}

/// Send one message, stream the reply, resume on dropped connections.
/// Returns the conversation id.
async fn send(c: &Client, cfg: &Config, conv: Option<&str>, text: &str, model: Option<&str>, show_thinking: bool) -> anyhow::Result<String> {
    let conv_id = match conv {
        Some(id) => id.to_string(),
        None => {
            let r = c.post("/v1/conversations", &json!({ "model": model.or(cfg.model.as_deref()) })).await?;
            s(&r["id"])
        }
    };
    let key = uuid::Uuid::new_v4().to_string();
    let body = json!({ "content": text, "model": model, "stream": true });
    let mut r = Render::default();
    let mut attempt = 0;
    loop {
        let stream = if let Some(run) = &r.run_id {
            c.stream(Method::GET, &format!("/v1/runs/{run}/events"), None, &[("Last-Event-ID", r.last_id.to_string())]).await
        } else {
            // Same Idempotency-Key: a retry returns the original run, not a second reply.
            c.stream(Method::POST, &format!("/v1/conversations/{conv_id}/messages"), Some(&body), &[("Idempotency-Key", key.clone())]).await
        };
        let result: anyhow::Result<()> = match stream {
            Ok(mut st) => loop {
                tokio::select! {
                    ev = st.next() => match ev {
                        Some(Ok(ev)) => { r.handle(ev, show_thinking); if r.ended { break Ok(()); } }
                        Some(Err(e)) => break Err(e),
                        None => break Err(anyhow::anyhow!("the connection closed early")),
                    },
                    _ = tokio::signal::ctrl_c() => {
                        if let Some(run) = &r.run_id {
                            let _ = c.post(&format!("/v1/runs/{run}/cancel"), &json!({})).await;
                        }
                        r.end_thinking();
                        eprintln!("\n{DIM}(stopped){RESET}");
                        return Ok(conv_id);
                    }
                }
            },
            Err(e) => Err(e),
        };
        match result {
            Ok(()) => break,
            Err(e) => {
                let msg = format!("{e:#}");
                // Auth and request errors will not get better by retrying.
                if msg.contains("not signed in") || msg.contains("Cloudflare Access") || attempt >= 5 {
                    return Err(e);
                }
                attempt += 1;
                eprintln!("{DIM}(connection lost: {msg}; resuming){RESET}");
                tokio::time::sleep(std::time::Duration::from_millis(800 * attempt)).await;
            }
        }
    }
    if let Some(f) = r.failed {
        bail!("the reply failed: {f}");
    }
    Ok(conv_id)
}
