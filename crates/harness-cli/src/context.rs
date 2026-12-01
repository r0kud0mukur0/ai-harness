//! Custom instructions, pinned chat/project knowledge, the project codebase
//! diagram and Claude Code/Codex sign-in in the workspace runtime.

use std::time::Duration;

use clap::Subcommand;
use reqwest::Method;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::client::Client;

#[derive(Subcommand, Debug)]
pub enum Instructions {
    /// Show your custom instructions (or a project's with --project).
    Get {
        #[arg(long)]
        project: Option<Uuid>,
    },
    /// Replace them. Use --file to read from a file, or pass the text.
    Set {
        text: Vec<String>,
        #[arg(long, conflicts_with = "text")]
        file: Option<std::path::PathBuf>,
        #[arg(long)]
        project: Option<Uuid>,
    },
    /// Remove them.
    Clear {
        #[arg(long)]
        project: Option<Uuid>,
    },
}

#[derive(Subcommand, Debug)]
pub enum Pin {
    /// List files and knowledge bases pinned to a chat or project.
    List {
        #[arg(long, conflicts_with = "project", required_unless_present = "project")]
        chat: Option<Uuid>,
        #[arg(long)]
        project: Option<Uuid>,
    },
    /// Pin a document (--file) or knowledge base (--knowledge).
    Add {
        #[arg(long, conflicts_with = "project", required_unless_present = "project")]
        chat: Option<Uuid>,
        #[arg(long)]
        project: Option<Uuid>,
        #[arg(long, conflicts_with = "knowledge", required_unless_present = "knowledge")]
        file: Option<Uuid>,
        #[arg(long)]
        knowledge: Option<Uuid>,
    },
    /// Remove a pin by its id (from `pin list`).
    Remove {
        pin: Uuid,
        #[arg(long, conflicts_with = "project", required_unless_present = "project")]
        chat: Option<Uuid>,
        #[arg(long)]
        project: Option<Uuid>,
    },
}

#[derive(Subcommand, Debug)]
pub enum Codebase {
    /// Show the last scan of a project's repository.
    Show { project: Uuid },
    /// Scan the project's workspace again (sandbox projects, owner only).
    Scan { project: Uuid },
    /// Skills and connectors this project can use.
    Integrations { project: Uuid },
}

#[derive(Subcommand, Debug)]
pub enum Provider {
    /// Sign-in status for Claude Code and Codex (or one of them).
    Status {
        #[arg(value_parser = ["claude", "codex"])]
        provider: Option<String>,
    },
    /// Start signing in. Prints the link to open and any code to enter.
    Login {
        #[arg(value_parser = ["claude", "codex"])]
        provider: String,
    },
    /// Type a line (such as the code from the website) or press a key in the sign-in.
    Input {
        #[arg(value_parser = ["claude", "codex"])]
        provider: String,
        #[arg(long, conflicts_with = "key", required_unless_present = "key")]
        text: Option<String>,
        #[arg(long, value_parser = ["enter", "up", "down", "escape"])]
        key: Option<String>,
    },
    /// Stop a sign-in in progress.
    Cancel {
        #[arg(value_parser = ["claude", "codex"])]
        provider: String,
    },
    /// Sign out.
    Logout {
        #[arg(value_parser = ["claude", "codex"])]
        provider: String,
    },
}

fn owner_path(chat: Option<Uuid>, project: Option<Uuid>) -> anyhow::Result<String> {
    match (chat, project) {
        (Some(c), None) => Ok(format!("/v1/conversations/{c}/knowledge")),
        (None, Some(p)) => Ok(format!("/v1/projects/{p}/knowledge")),
        _ => anyhow::bail!("give either --chat or --project"),
    }
}

fn print(value: &Value, json: bool, human: impl FnOnce(&Value)) -> anyhow::Result<()> {
    if json { println!("{}", serde_json::to_string(value)?) } else { human(value) }
    Ok(())
}

async fn set_project_instructions(c: &Client, project: Uuid, text: &str) -> anyhow::Result<Value> {
    let current = c.get(&format!("/v1/projects/{project}")).await?;
    let revision = current["revision"].as_i64().unwrap_or(0);
    c.call(Method::PATCH, &format!("/v1/projects/{project}"), Some(&json!({"expected_revision": revision, "instructions": text}))).await
}

pub async fn instructions(c: &Client, cmd: Instructions, json: bool) -> anyhow::Result<()> {
    let value = match cmd {
        Instructions::Get { project: Some(p) } => json!({"instructions": c.get(&format!("/v1/projects/{p}")).await?["instructions"]}),
        Instructions::Get { project: None } => c.get("/v1/me/instructions").await?,
        Instructions::Set { text, file, project } => {
            let text = match file { Some(path) => std::fs::read_to_string(path)?, None => text.join(" ") };
            match project {
                Some(p) => json!({"instructions": set_project_instructions(c, p, &text).await?["instructions"]}),
                None => c.call(Method::PUT, "/v1/me/instructions", Some(&json!({"instructions": text}))).await?,
            }
        }
        Instructions::Clear { project: Some(p) } => json!({"instructions": set_project_instructions(c, p, "").await?["instructions"]}),
        Instructions::Clear { project: None } => c.call(Method::PUT, "/v1/me/instructions", Some(&json!({"instructions": ""}))).await?,
    };
    print(&value, json, |v| {
        let text = v["instructions"].as_str().unwrap_or("");
        println!("{}", if text.is_empty() { "(no instructions)" } else { text });
    })
}

pub async fn pin(c: &Client, cmd: Pin, json: bool) -> anyhow::Result<()> {
    let value = match cmd {
        Pin::List { chat, project } => c.get(&owner_path(chat, project)?).await?,
        Pin::Add { chat, project, file, knowledge } => {
            let body = match (file, knowledge) {
                (Some(f), None) => json!({"type": "file", "id": f}),
                (None, Some(k)) => json!({"type": "knowledge", "id": k}),
                _ => anyhow::bail!("give either --file or --knowledge"),
            };
            c.post(&owner_path(chat, project)?, &body).await?
        }
        Pin::Remove { pin, chat, project } => {
            c.delete(&format!("{}/{pin}", owner_path(chat, project)?), None).await?;
            json!({"removed": pin})
        }
    };
    print(&value, json, |v| {
        if let Some(id) = v["removed"].as_str() { crate::output::done(format!("Removed {id}")); return; }
        let rows = v["data"].as_array().cloned().unwrap_or_default();
        if rows.is_empty() { crate::output::done("Nothing pinned."); }
        for p in rows {
            println!("{}  {:<9}  {}", p["id"].as_str().unwrap_or(""), p["type"].as_str().unwrap_or(""), p["name"].as_str().unwrap_or("(unavailable)"));
        }
    })
}

pub async fn codebase(c: &Client, cmd: Codebase, json: bool) -> anyhow::Result<()> {
    match cmd {
        Codebase::Integrations { project } => {
            let v = c.get(&format!("/v1/projects/{project}/integrations")).await?;
            print(&v, json, |v| {
                println!("Skills:");
                for s in v["skills"].as_array().into_iter().flatten() {
                    println!("  {}  [{}]", s["name"].as_str().unwrap_or(""), if s["scope"] == "project" { "this project" } else { "all projects" });
                }
                println!("Connectors:");
                for m in v["connectors"].as_array().into_iter().flatten() {
                    println!("  {}  {} tools  [{}]", m["name"].as_str().unwrap_or(""), m["tool_count"], if m["scope"] == "project" { "this project" } else { "all projects" });
                }
            })
        }
        Codebase::Show { project } | Codebase::Scan { project } => {
            let scan = matches!(cmd, Codebase::Scan { .. });
            let v = if scan {
                c.call_timeout(Method::POST, &format!("/v1/projects/{project}/scan"), None, Duration::from_secs(180)).await?
            } else {
                c.get(&format!("/v1/projects/{project}/codegraph")).await?
            };
            print(&v, json, |v| {
                let g = &v["graph"];
                if g.is_null() { crate::output::done(format!("No scan yet. Run: burrow codebase scan {project}")); return; }
                let files = g["files"].as_array().cloned().unwrap_or_default();
                let edges = g["edges"].as_array().map(|e| e.len()).unwrap_or(0);
                println!("{} files, {} imports{} (scanned {})", files.len(), edges,
                    if g["truncated"] == true { ", truncated" } else { "" }, v["scanned_at"].as_str().unwrap_or("?"));
                let mut folders: std::collections::BTreeMap<String, (usize, i64)> = Default::default();
                for f in &files {
                    let path = f["path"].as_str().unwrap_or("");
                    let folder = path.rsplit_once('/').map(|(d, _)| d.split('/').take(2).collect::<Vec<_>>().join("/")).unwrap_or_else(|| "(root)".into());
                    let e = folders.entry(folder).or_default();
                    e.0 += 1;
                    e.1 += f["lines"].as_i64().unwrap_or(0);
                }
                for (folder, (n, lines)) in folders { println!("  {folder:<40} {n:>5} files {lines:>8} lines"); }
            })
        }
    }
}

pub async fn provider(c: &Client, cmd: Provider, json: bool) -> anyhow::Result<()> {
    let v = match cmd {
        Provider::Status { provider: None } => c.get("/v1/providers").await?,
        Provider::Status { provider: Some(p) } => c.get(&format!("/v1/providers/{p}")).await?,
        Provider::Login { provider } => c.post(&format!("/v1/providers/{provider}/login"), &json!({})).await?,
        Provider::Input { provider, text, key } => {
            let body = match (text, key) { (Some(t), _) => json!({"text": t}), (None, Some(k)) => json!({"key": k}), _ => anyhow::bail!("give --text or --key") };
            c.post(&format!("/v1/providers/{provider}/login/input"), &body).await?
        }
        Provider::Cancel { provider } => c.delete(&format!("/v1/providers/{provider}/login"), None).await?,
        Provider::Logout { provider } => c.post(&format!("/v1/providers/{provider}/logout"), &json!({})).await?,
    };
    print(&v, json, |v| {
        let rows = v["data"].as_array().cloned().unwrap_or_else(|| vec![v.clone()]);
        for p in rows {
            let name = if p["provider"] == "codex" { "Codex" } else { "Claude Code" };
            let state = if p["installed"] != true { "not installed" } else if p["signed_in"] == true { "signed in" } else { "not signed in" };
            println!("{name}: {state}{}", p["version"].as_str().map(|v| format!(" ({v})")).unwrap_or_default());
            if let Some(detail) = p["detail"].as_str().filter(|d| !d.is_empty()) { println!("  {}", crate::terminal::visible(detail)); }
            let login = &p["login"];
            if login["active"] == true {
                for url in login["urls"].as_array().into_iter().flatten() { println!("  Open: {}", url.as_str().unwrap_or("")); }
                if let Some(code) = login["code"].as_str() { println!("  Code: {code}"); }
                println!("  Paste a code with: burrow provider input {} --text <code>", p["provider"].as_str().unwrap_or(""));
            }
        }
    })
}
