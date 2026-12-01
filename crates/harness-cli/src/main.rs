//! `burrow`: talk to Burrow from a terminal.
//!
//! Works with any Burrow server. When the server is behind Cloudflare
//! Access, the CLI sends a service token with every request; a server reached
//! directly (e.g. on the local network) ignores it. See `burrow help`.

mod account;
mod admin;
mod agent;
mod activity;
mod advisor;
mod artifacts;
mod chats;
mod client;
mod files;
mod help;
mod integrations;
mod local_tools;
mod nouns;
mod output;
mod resolve;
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

use std::io::{IsTerminal, Write};

use anyhow::bail;
use clap::{FromArgMatches, Parser, Subcommand};
use reqwest::Method;
use serde_json::{Value, json};

use client::Client;
use output::{Kind, emit};
use store::{Config, Connection};
use terminal::ColorWhen;

#[derive(Parser)]
#[command(name = "burrow", version, about = "Chat with your Burrow server from the terminal", color = clap::ColorChoice::Never,
    after_help = "Start: burrow login, then burrow chat\nSend once: burrow chat Explain this change\nPipe input: git diff | burrow chat Review this diff\nDetails for any command: burrow <command> --help\n\nData goes to stdout; prompts, progress and confirmations go to stderr.\nExit codes: 0 ok, 1 failed, 2 usage, 3 not signed in, 4 not found, 5 permission, 6 network or server.")]
struct Cli {
    /// Print compact JSON (errors too: {"error":{"code","message"}})
    #[arg(long, global = true, help_heading = "Global options")]
    json: bool,
    /// No confirmations or progress messages on stderr
    #[arg(long, global = true, help_heading = "Global options")]
    quiet: bool,
    /// Color and styling: auto (terminals only, NO_COLOR respected), always or never
    #[arg(long, global = true, help_heading = "Global options", value_enum, value_name = "WHEN", default_value_t = ColorWhen::Auto)]
    color: ColorWhen,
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
    // ---------- Start ----------
    /// Sign in (asks for the server and, if needed, a Cloudflare Access service token).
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
    /// Sign out on this computer.
    Logout,
    /// Create an account with an invite code.
    Register {
        #[arg(long)]
        invite: String,
        #[arg(long)]
        server: Option<String>,
    },
    /// Show the signed-in account and server.
    Whoami,
    /// Test the connection to the server and the Cloudflare Access token.
    Check,
    /// Open the interactive workspace (terminal required; the default with no command).
    Ui {
        /// Open this chat (id, prefix or title)
        #[arg(long)]
        conv: Option<String>,
    },

    // ---------- Chat ----------
    /// Send a message and stream the reply, or manage chats (chat list, chat get, …).
    #[command(args_conflicts_with_subcommands = true, subcommand_value_name = "ACTION", subcommand_help_heading = "Manage chats")]
    Chat {
        #[command(subcommand)]
        action: Option<chats::ChatCmd>,
        #[command(flatten)]
        send: chats::SendArgs,
    },
    /// Models you can chat with, and your default model.
    #[command(subcommand)]
    Model(chats::ModelCmd),
    /// Coding agent whose tools run here, in DIR; watch, steer and approve from the Burrow app.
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

    // ---------- Projects ----------
    /// Projects: chats, members, instructions, knowledge, codebase and map.
    #[command(subcommand, alias = "projects")]
    Project(nouns::ProjectCmd),

    // ---------- Library ----------
    /// Artifacts: documents, boards, sheets and charts, with sharing and history.
    #[command(subcommand)]
    Artifact(artifacts::Command),
    /// Knowledge bases: files you can search and attach to chats.
    #[command(subcommand)]
    Knowledge(files::Knowledge),
    /// Your files: list, upload, download, read extracted text and delete.
    #[command(subcommand)]
    File(files::File),
    /// Saved prompts you can reuse in chats.
    #[command(subcommand)]
    Prompt(library::Prompt),
    /// Model presets: a model with its own instructions and settings.
    #[command(subcommand)]
    Preset(library::Preset),
    /// Folders for organizing chats.
    #[command(subcommand)]
    Folder(library::Folder),
    /// Tags on chats.
    #[command(subcommand)]
    Tag(library::Tag),

    // ---------- Automations ----------
    /// Automations: prompts that run on a schedule, and pausing background work.
    #[command(subcommand)]
    Automation(nouns::AutomationCmd),
    /// Notifications from automations and background work.
    #[command(subcommand, alias = "inbox")]
    Notification(autonomy::Inbox),
    /// What happened across chats and automations, and the monthly recap.
    #[command(subcommand)]
    Activity(activity::Activity),

    // ---------- Memory ----------
    /// Memory: what the assistant remembers about you, and what it learned.
    #[command(subcommand)]
    Memory(nouns::MemoryCmd),
    /// Skills: reusable instructions the assistant can follow.
    #[command(subcommand)]
    Skill(nouns::SkillCmd),
    /// Quick notes: jot something down now and file it later.
    #[command(subcommand, alias = "capture")]
    Note(lifeos::Capture),
    /// Goals and plan items for you or a project.
    #[command(subcommand)]
    Plan(lifeos::Plan),
    /// Acceptance criteria for goals, with evidence.
    #[command(subcommand)]
    Criteria(lifeos::Criteria),
    /// Rate or correct a reply so the assistant learns from it.
    #[command(subcommand)]
    Feedback(lifeos::Feedback),

    // ---------- Integrations ----------
    /// Connectors: other apps and services the assistant can use.
    #[command(subcommand)]
    Connector(integrations::ConnectorCmd),
    /// Tool actions waiting for your approval.
    #[command(subcommand)]
    Approval(integrations::ApprovalCmd),
    /// Secrets such as API keys, sent only to the hosts you choose.
    #[command(subcommand)]
    Secret(integrations::SecretCmd),
    /// Your sandbox: network rules and the request log.
    #[command(subcommand)]
    Sandbox(integrations::SandboxCmd),
    /// Sign in to Claude Code or Codex in your workspace.
    #[command(subcommand)]
    Provider(context::Provider),
    /// Ship a chat's code changes as a pull request.
    #[command(subcommand)]
    Ship(ship::Ship),
    /// Meetings: capture, transcripts, notes and exports.
    #[command(subcommand)]
    Meeting(meetings::MeetingCommand),
    /// Advisor: an optional second opinion on replies.
    #[command(subcommand)]
    Advisor(advisor::Advisor),

    // ---------- Account ----------
    /// Your account: profile, password, instructions and deletion.
    #[command(subcommand)]
    Account(account::AccountCmd),
    /// Computers and phones signed in to your account.
    #[command(subcommand)]
    Device(account::DeviceCmd),

    // ---------- Admin ----------
    /// Server administration (admins only).
    #[command(subcommand)]
    Admin(admin::AdminCmd),

    // ---------- Old names, kept so scripts keep working ----------
    #[command(hide = true, subcommand)]
    Job(autonomy::Job),
    #[command(hide = true, subcommand)]
    Autonomy(autonomy::Autonomy),
    #[command(hide = true, subcommand)]
    Subagent(autonomy::Subagent),
    #[command(hide = true)]
    Sessions {
        #[command(subcommand)]
        command: Option<Sessions>,
    },
    #[command(hide = true, subcommand)]
    Mcp(mcp::Command),
    #[command(hide = true, subcommand)]
    Learning(lifeos::Learning),
    #[command(hide = true, subcommand)]
    Group(access::GroupCmd),
    #[command(hide = true, subcommand)]
    Grant(access::GrantCmd),
    #[command(hide = true, subcommand)]
    Share(access::ShareCmd),
    #[command(hide = true, subcommand)]
    Audit(access::AuditCmd),
    #[command(hide = true)]
    ChatMode {
        conversation: String,
        #[arg(long, value_parser = ["plan", "build"])]
        mode: Option<String>,
    },
    #[command(hide = true, subcommand)]
    Instructions(context::Instructions),
    #[command(hide = true, subcommand)]
    Pin(context::Pin),
    #[command(hide = true, subcommand)]
    Codebase(context::Codebase),
    #[command(hide = true)]
    IntegrationScope {
        #[arg(value_parser = ["skill", "mcp"])]
        kind: String,
        id: uuid::Uuid,
        #[arg(long, conflicts_with = "project")]
        all: bool,
        #[arg(long)]
        project: Vec<uuid::Uuid>,
    },
    #[command(hide = true)]
    Ls {
        #[arg(short, long)]
        query: Option<String>,
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: u32,
        #[arg(long)]
        active: bool,
        #[arg(long)]
        project: Option<String>,
    },
    #[command(hide = true)]
    Show { id: String },
    #[command(hide = true)]
    Rm { id: String },
    #[command(hide = true)]
    Models,
    #[command(hide = true)]
    UseModel { model: String },
    #[command(hide = true)]
    Passwd,
    #[command(hide = true, subcommand)]
    User(users::UserCmd),
    #[command(hide = true)]
    Invite {
        #[arg(long, default_value = "user")]
        role: String,
        #[arg(long)]
        email: Option<String>,
        #[arg(long, default_value_t = 7)]
        days: u32,
    },
}

/// Read global flags before clap runs, so even usage errors follow them.
fn prescan(args: &[String]) -> (bool, ColorWhen) {
    let json = args.iter().skip(1).take_while(|a| *a != "--").any(|a| a == "--json");
    let mut color = ColorWhen::Auto;
    for (i, a) in args.iter().enumerate().skip(1) {
        if a == "--" {
            break;
        }
        let v = a.strip_prefix("--color=").map(str::to_string).or_else(|| (a == "--color").then(|| args.get(i + 1).cloned().unwrap_or_default()));
        match v.as_deref() {
            Some("always") => color = ColorWhen::Always,
            Some("never") => color = ColorWhen::Never,
            Some("auto") => color = ColorWhen::Auto,
            _ => {}
        }
    }
    (json, color)
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (pre_json, color) = prescan(&args);
    terminal::set_color(color);
    let mut cmd = help::build();
    if terminal::color_on() {
        cmd = cmd.color(clap::ColorChoice::Always);
    }
    let matches = match cmd.try_get_matches_from(&args) {
        Ok(m) => m,
        Err(e) => {
            if pre_json && e.use_stderr() {
                let msg = e.to_string();
                let first = msg.lines().next().unwrap_or("").trim_start_matches("error: ").to_string();
                println!("{}", json!({ "error": { "code": "usage", "message": first } }));
                std::process::exit(output::EXIT_USAGE);
            }
            e.exit();
        }
    };
    let cli = match Cli::from_arg_matches(&matches) {
        Ok(c) => c,
        Err(e) => e.exit(),
    };
    output::init(output::Opts { json: cli.json, quiet: cli.quiet });
    if let Err(e) = run(cli).await {
        std::process::exit(output::report(&e));
    }
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    let command = match cli.cmd {
        Some(command) => command,
        None if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() && !cli.json => Cmd::Ui { conv: None },
        None => {
            help::build().print_help()?;
            println!();
            return Ok(());
        }
    };
    let json_out = cli.json;
    let mut cfg = Config::load()?;
    match command {
        Cmd::Login { server, email, service_token, no_service_token } => login(&mut cfg, server, email, service_token, no_service_token).await,
        Cmd::Register { invite, server } => register(&mut cfg, invite, server).await,
        Cmd::Logout => {
            let c = Client::new(&cfg)?;
            if c.signed_in() {
                let _ = c.post("/v1/auth/logout", &json!({})).await;
            }
            store::delete_secret(&store::session_key(&cfg.server()));
            output::done_or_json(&json!({ "signed_out": cfg.server() }), format!("Signed out of {}.", cfg.server()));
            Ok(())
        }
        Cmd::Whoami => account::whoami(&cfg).await,
        Cmd::Check => check(&cfg).await,
        Cmd::Ui { conv } => {
            let c = signed_in(&cfg)?;
            let conv = match conv {
                Some(id) => Some(resolve::chat(&c, &id).await?),
                None => None,
            };
            workspace::run(&c, &cfg, conv).await
        }
        Cmd::Chat { action: Some(action), .. } => chats::run(&mut cfg, action).await,
        Cmd::Chat { action: None, send } => chats::send_cmd(&mut cfg, send).await,
        Cmd::Model(m) => chats::model(&mut cfg, m).await,
        Cmd::Agent { dir, message, cont, yolo, mode, model, shell } => {
            let mode = if yolo { Some("yolo".to_string()) } else { mode };
            agent::run(&mut cfg, agent::AgentArgs { dir, mode, cont, model, shell, message }).await
        }
        Cmd::Project(p) => nouns::project(&signed_in(&cfg)?, p).await,
        Cmd::Artifact(command) => artifacts::run(&signed_in(&cfg)?, command, json_out).await,
        Cmd::Knowledge(command) => files::run_knowledge(&signed_in(&cfg)?, command, json_out).await,
        Cmd::File(command) => files::run_file(&signed_in(&cfg)?, command, json_out).await,
        Cmd::Prompt(command) => library::run(&signed_in(&cfg)?, library::Command::Prompt(command), json_out).await,
        Cmd::Preset(command) => library::run(&signed_in(&cfg)?, library::Command::Preset(command), json_out).await,
        Cmd::Folder(command) => library::run(&signed_in(&cfg)?, library::Command::Folder(command), json_out).await,
        Cmd::Tag(command) => library::run(&signed_in(&cfg)?, library::Command::Tag(command), json_out).await,
        Cmd::Automation(a) => nouns::automation(&signed_in(&cfg)?, a).await,
        Cmd::Notification(command) => autonomy::run(&signed_in(&cfg)?, autonomy::Command::Inbox { command }, json_out).await,
        Cmd::Activity(command) => activity::run(&signed_in(&cfg)?, command, json_out).await,
        Cmd::Memory(m) => nouns::memory(&signed_in(&cfg)?, m).await,
        Cmd::Skill(s) => nouns::skill(&signed_in(&cfg)?, s).await,
        Cmd::Note(command) => lifeos::run(&signed_in(&cfg)?, lifeos::Command::Capture(command), json_out).await,
        Cmd::Plan(command) => lifeos::run(&signed_in(&cfg)?, lifeos::Command::Plan(command), json_out).await,
        Cmd::Criteria(command) => lifeos::run(&signed_in(&cfg)?, lifeos::Command::Criteria(command), json_out).await,
        Cmd::Feedback(command) => lifeos::run(&signed_in(&cfg)?, lifeos::Command::Feedback(command), json_out).await,
        Cmd::Connector(command) => integrations::connector(&signed_in(&cfg)?, command).await,
        Cmd::Approval(command) => integrations::approval(&signed_in(&cfg)?, command).await,
        Cmd::Secret(command) => integrations::secret(&signed_in(&cfg)?, command).await,
        Cmd::Sandbox(command) => integrations::sandbox(&signed_in(&cfg)?, command).await,
        Cmd::Provider(command) => context::provider(&signed_in(&cfg)?, command, json_out).await,
        Cmd::Ship(command) => ship::run(&signed_in(&cfg)?, command, json_out).await,
        Cmd::Meeting(command) => meetings::run(&signed_in(&cfg)?, command, json_out).await,
        Cmd::Advisor(command) => advisor::run(&signed_in(&cfg)?, command, json_out).await,
        Cmd::Account(command) => account::run(&mut cfg, command).await,
        Cmd::Device(command) => account::device(&cfg, command).await,
        Cmd::Admin(command) => admin::run(&signed_in(&cfg)?, command).await,

        // Old names.
        Cmd::Job(command) => autonomy::run(&signed_in(&cfg)?, autonomy::Command::Job { command }, json_out).await,
        Cmd::Autonomy(command) => autonomy::run(&signed_in(&cfg)?, autonomy::Command::Autonomy { command }, json_out).await,
        Cmd::Subagent(command) => autonomy::run(&signed_in(&cfg)?, autonomy::Command::Subagent { command }, json_out).await,
        Cmd::Sessions { command } => match command.unwrap_or(Sessions::List) {
            Sessions::List => chats::run(&mut cfg, chats::ChatCmd::Runs).await,
            Sessions::Cancel { id, yes } => chats::run(&mut cfg, chats::ChatCmd::Stop { run: Some(id), yes }).await,
        },
        Cmd::Mcp(command) => mcp::run(&signed_in(&cfg)?, command, json_out).await.map_err(|e| anyhow::anyhow!("{}", mcp::terminal_safe(&format!("{e:#}")))),
        Cmd::Learning(command) => lifeos::run(&signed_in(&cfg)?, lifeos::Command::Learning(command), json_out).await,
        Cmd::Group(command) => access::run_group(&signed_in(&cfg)?, access::GroupArgs { command }, json_out).await,
        Cmd::Grant(command) => access::run_grant(&signed_in(&cfg)?, access::GrantArgs { command }, json_out).await,
        Cmd::Share(command) => access::run_share(&signed_in(&cfg)?, access::ShareArgs { command }, json_out).await,
        Cmd::Audit(command) => access::run_audit(&signed_in(&cfg)?, access::AuditArgs { command }, json_out).await,
        Cmd::ChatMode { conversation, mode } => chats::run(&mut cfg, chats::ChatCmd::Mode { chat: conversation, mode }).await,
        Cmd::Instructions(command) => context::instructions(&signed_in(&cfg)?, command, json_out).await,
        Cmd::Pin(command) => context::pin(&signed_in(&cfg)?, command, json_out).await,
        Cmd::Codebase(command) => context::codebase(&signed_in(&cfg)?, command, json_out).await,
        Cmd::IntegrationScope { kind, id, all, project } => {
            let c = signed_in(&cfg)?;
            let path = format!("/v1/integration-scopes/{kind}/{id}");
            let response = if all || !project.is_empty() {
                c.call(Method::PUT, &path, Some(&json!({"all_projects": all, "project_ids": project}))).await?
            } else {
                c.get(&path).await?
            };
            emit(&response);
            Ok(())
        }
        Cmd::Ls { query, limit, active, project } => {
            let c = signed_in(&cfg)?;
            chats::list(&c, chats::ListArgs { search: query, project, pinned: false, archived: false, active, folder: None, tag: None, limit, before: None }).await
        }
        Cmd::Show { id } => chats::run(&mut cfg, chats::ChatCmd::Get { chat: id, format: chats::Format::Text }).await,
        Cmd::Rm { id } => {
            // The old command never asked; keep that for existing scripts.
            let c = signed_in(&cfg)?;
            let id = resolve::chat(&c, &id).await?;
            chats::delete(&mut cfg, &c, &id).await
        }
        Cmd::Models => chats::model(&mut cfg, chats::ModelCmd::List).await,
        Cmd::UseModel { model } => chats::model(&mut cfg, chats::ModelCmd::Use { model }).await,
        Cmd::Passwd => users::passwd(&signed_in(&cfg)?).await,
        Cmd::User(cmd) => users::run(&signed_in(&cfg)?, cmd).await,
        Cmd::Invite { role, email, days } => admin::invite(&signed_in(&cfg)?, role, email, days).await,
    }
}

async fn check(cfg: &Config) -> anyhow::Result<()> {
    let c = Client::with_token(cfg, None)?;
    if c.base.is_empty() {
        bail!("no server yet: run `burrow login`");
    }
    if !reqwest::Url::parse(&c.base).is_ok_and(|u| u.has_host() && matches!(u.scheme(), "http" | "https")) {
        bail!("enter a valid server address");
    }
    let info = match c.get("/v1/info").await {
        Ok(info) => info,
        Err(e) => {
            let msg = format!("{e:#}");
            if msg.contains("(404 Not Found)") || msg.contains("not JSON") {
                bail!("that address answered, but it isn't a Burrow server (or it's an older version)");
            }
            if cfg.connection == Some(Connection::Tailscale) && msg.contains("can't reach") {
                bail!("{msg}\nis Tailscale up? (`tailscale status`)");
            }
            return Err(e);
        }
    };
    if !client::is_server_name(&info["name"]) || info["version"].as_str().is_none() {
        bail!("that address answered, but it isn't a Burrow server (or it's an older version)");
    }
    println!("ok: {} — Burrow {}", c.base, s(&info["version"]));

    let c = Client::new(cfg)?;
    if c.signed_in() {
        let me = c.get("/v1/me").await?;
        crate::output::done(format!("signed in as {} ({})", s(&me["user"]["name"]), s(&me["user"]["email"])));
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
            return Err(output::err(Kind::NotSignedIn, "no server yet: run `burrow login`"));
        }
        return Err(output::err(Kind::NotSignedIn, format!("not signed in to {}: run `burrow login`", cfg.server())));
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
    crate::output::done(format!("signed in as {} on {}", s(&r["user"]["name"]), cfg.server()));
    println!("Run burrow to open your workspace.");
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

/// Short id shown in lists: the random tail of the UUIDv7 (its head is a
/// timestamp, so chats made in the same minute would share it).
fn short(id: &str) -> &str {
    &id[id.len().saturating_sub(8)..]
}
