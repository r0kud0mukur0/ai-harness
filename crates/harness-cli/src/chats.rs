//! `burrow chat`: send a message (`burrow chat "text"`), or manage chats
//! (`burrow chat list|get|rename|pin|archive|…`), plus `burrow model`.

use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;

use anyhow::{Context, bail};
use clap::{Args, Subcommand, ValueEnum};
use futures::StreamExt;
use reqwest::Method;
use serde_json::{Value, json};

use crate::client::{Client, Event};
use crate::output::{self, emit};
use crate::resolve;
use crate::store::Config;
use crate::terminal::{self, BOLD, DIM, RESET};
use crate::{access, context, library, s, short, signed_in, urlencode};

/// Options for sending a message.
#[derive(Args, Debug, Default, Clone)]
pub struct SendArgs {
    /// The message; stdin is appended when piped. Start with -- if it begins with a command word (burrow chat -- list the steps)
    pub message: Vec<String>,
    /// Continue the last chat
    #[arg(short = 'c', long = "continue")]
    pub cont: bool,
    /// Continue this chat (id, unique prefix or title)
    #[arg(long = "conv", visible_alias = "chat", conflicts_with = "cont")]
    pub conv: Option<String>,
    /// Model id (see `burrow model list`)
    #[arg(short, long)]
    pub model: Option<String>,
    /// Print the model's thinking (to stderr)
    #[arg(short = 't', long)]
    pub thinking: bool,
    /// Coding mode for the chat: build runs tools, plan only plans
    #[arg(long, value_parser = ["build", "plan"])]
    pub mode: Option<String>,
    /// Start the new chat inside this project (id, prefix or name)
    #[arg(long, conflicts_with_all = ["cont", "conv"])]
    pub project: Option<String>,
    /// Upload a file and attach it to the message (repeat for more)
    #[arg(long, value_name = "PATH")]
    pub attach: Vec<PathBuf>,
    /// Attach a knowledge base to the message (id, prefix or name; repeat for more)
    #[arg(long = "kb", value_name = "KNOWLEDGE")]
    pub kb: Vec<String>,
}

#[derive(Subcommand, Debug)]
pub enum ChatCmd {
    /// List your chats, newest first.
    #[command(alias = "ls")]
    List(ListArgs),
    /// Show a chat's messages, or export it as Markdown or JSON.
    #[command(alias = "show")]
    Get {
        /// Chat id, unique prefix or title
        chat: String,
        /// text (default), md (Markdown export) or json (the full API record)
        #[arg(long, value_enum, default_value_t = Format::Text)]
        format: Format,
    },
    /// Rename a chat.
    Rename {
        chat: String,
        /// The new title
        #[arg(required = true, num_args = 1..)]
        title: Vec<String>,
    },
    /// Pin a chat to the top of your list.
    Pin { chat: String },
    /// Unpin a chat.
    Unpin { chat: String },
    /// Archive a chat (hidden from the list, kept for later).
    Archive { chat: String },
    /// Bring an archived chat back.
    Restore { chat: String },
    /// Delete a chat permanently.
    #[command(alias = "rm")]
    Delete {
        chat: String,
        /// Skip the confirmation question
        #[arg(long)]
        yes: bool,
    },
    /// Show or switch a chat's coding mode (build runs tools, plan only plans).
    Mode {
        chat: String,
        #[arg(value_parser = ["build", "plan"])]
        mode: Option<String>,
    },
    /// Move a chat into a folder, or out of any folder with --folder none.
    Move {
        chat: String,
        /// Folder id, prefix or name; `none` removes it from its folder
        #[arg(long)]
        folder: String,
    },
    /// Replace a chat's tags (no tags clears them).
    Tag {
        chat: String,
        tags: Vec<String>,
    },
    /// Create or refresh a public read-only link to a snapshot of the chat.
    Share {
        chat: String,
        /// Confirm publishing the snapshot
        #[arg(long)]
        yes: bool,
    },
    /// Revoke a chat's share link.
    Unshare {
        chat: String,
        #[arg(long)]
        yes: bool,
    },
    /// List every share link you have created.
    Shares,
    /// Ask for a new reply in place of the last one (or of --message).
    Regenerate {
        /// Chat id, prefix or title, or the id of an assistant message
        target: String,
        /// The assistant message to replace (id or prefix within the chat)
        #[arg(long)]
        message: Option<String>,
        #[arg(short, long)]
        model: Option<String>,
        #[arg(short = 't', long)]
        thinking: bool,
    },
    /// Edit your last message (or --message) and get a fresh reply.
    Edit {
        /// Chat id, prefix or title, or the id of one of your messages
        target: String,
        /// The new text
        #[arg(required = true, num_args = 1..)]
        text: Vec<String>,
        /// Your message to edit (id or prefix within the chat)
        #[arg(long)]
        message: Option<String>,
        #[arg(short, long)]
        model: Option<String>,
        #[arg(short = 't', long)]
        thinking: bool,
    },
    /// Files and knowledge bases pinned to a chat.
    #[command(subcommand)]
    Knowledge(Knowledge),
    /// List the artifacts made in a chat.
    Artifacts { chat: String },
    /// Stop a reply that is still running.
    Stop {
        /// Run id, prefix or chat title (default: the only running reply)
        run: Option<String>,
        /// Skip the confirmation question
        #[arg(long)]
        yes: bool,
    },
    /// List replies that are running right now, across all your chats.
    Runs,
}

#[derive(Args, Debug)]
pub struct ListArgs {
    /// Search titles and messages
    #[arg(short = 's', long = "search", visible_alias = "query")]
    pub search: Option<String>,
    /// Only chats in this project (id, prefix or name; `none` for personal chats)
    #[arg(long)]
    pub project: Option<String>,
    /// Only pinned chats
    #[arg(long)]
    pub pinned: bool,
    /// Archived chats instead of current ones
    #[arg(long)]
    pub archived: bool,
    /// Only chats with a reply in progress
    #[arg(long)]
    pub active: bool,
    /// Only chats in this folder (id, prefix or name; `none` for chats outside folders)
    #[arg(long)]
    pub folder: Option<String>,
    /// Only chats with this tag
    #[arg(long)]
    pub tag: Option<String>,
    /// How many to show
    #[arg(short = 'n', long, default_value_t = 20)]
    pub limit: u32,
    /// Show chats updated before this time (from the previous page)
    #[arg(long)]
    pub before: Option<String>,
}

#[derive(Subcommand, Debug)]
pub enum Knowledge {
    /// List files and knowledge bases pinned to a chat.
    List { chat: String },
    /// Pin a file (--file) or knowledge base (--kb) to a chat.
    Add {
        chat: String,
        /// File id
        #[arg(long, conflicts_with = "kb", required_unless_present = "kb")]
        file: Option<uuid::Uuid>,
        /// Knowledge base id, prefix or name
        #[arg(long)]
        kb: Option<String>,
    },
    /// Unpin by the pin id shown in `chat knowledge list`.
    Remove { chat: String, pin: uuid::Uuid },
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Text,
    Md,
    Json,
}

#[derive(Subcommand, Debug)]
pub enum ModelCmd {
    /// List the models you can chat with; * marks your default.
    #[command(alias = "ls")]
    List,
    /// Set the default model for new chats on this computer.
    Use { model: String },
}

const FOLDER: resolve::Source<'static> =
    resolve::Source { what: "folder", path: "/v1/folders", list_keys: &["data"], id_key: "id", name_keys: &["name"] };

pub async fn run(cfg: &mut Config, cmd: ChatCmd) -> anyhow::Result<()> {
    let c = signed_in(cfg)?;
    match cmd {
        ChatCmd::List(a) => list(&c, a).await,
        ChatCmd::Get { chat, format } => {
            let id = resolve::chat(&c, &chat).await?;
            let d = c.get(&format!("/v1/conversations/{id}")).await?;
            print_chat(&d, if output::json() { Format::Json } else { format });
            Ok(())
        }
        ChatCmd::Rename { chat, title } => {
            let id = resolve::chat(&c, &chat).await?;
            let title = title.join(" ");
            let v = patch(&c, &id, json!({ "title": title })).await?;
            output::done_or_json(&v, format!("Renamed chat {} to \"{title}\".", short(&id)));
            Ok(())
        }
        ChatCmd::Pin { chat } => flag(&c, &chat, "pinned", true, "Pinned").await,
        ChatCmd::Unpin { chat } => flag(&c, &chat, "pinned", false, "Unpinned").await,
        ChatCmd::Archive { chat } => flag(&c, &chat, "archived", true, "Archived").await,
        ChatCmd::Restore { chat } => flag(&c, &chat, "archived", false, "Restored").await,
        ChatCmd::Delete { chat, yes } => {
            let id = resolve::chat(&c, &chat).await?;
            confirm(yes, &format!("Delete chat {} permanently?", short(&id)))?;
            delete(cfg, &c, &id).await
        }
        ChatCmd::Mode { chat, mode } => {
            let id = resolve::chat(&c, &chat).await?;
            let path = format!("/v1/conversations/{id}/mode");
            let v = match &mode {
                Some(m) => c.call(Method::PUT, &path, Some(&json!({ "mode": m }))).await?,
                None => c.get(&path).await?,
            };
            emit(&v);
            Ok(())
        }
        ChatCmd::Move { chat, folder } => {
            let id = resolve::chat(&c, &chat).await?;
            let conversation = uuid::Uuid::parse_str(&id)?;
            let cmd = if folder.eq_ignore_ascii_case("none") {
                library::Folder::MoveConversation { conversation, folder: None, clear_folder: true }
            } else {
                let f = resolve::uuid(&c, &FOLDER, &folder).await?;
                library::Folder::MoveConversation { conversation, folder: Some(f), clear_folder: false }
            };
            library::run(&c, library::Command::Folder(cmd), output::json()).await
        }
        ChatCmd::Tag { chat, tags } => {
            let id = resolve::chat(&c, &chat).await?;
            let conversation = uuid::Uuid::parse_str(&id)?;
            let clear = tags.is_empty();
            library::run(&c, library::Command::Tag(library::Tag::Set { conversation, tags, clear }), output::json()).await
        }
        ChatCmd::Share { chat, yes } => {
            let id = resolve::chat(&c, &chat).await?;
            access::run_share(&c, access::ShareArgs { command: access::ShareCmd::Create { conversation: id, yes } }, output::json()).await
        }
        ChatCmd::Unshare { chat, yes } => {
            let id = resolve::chat(&c, &chat).await?;
            access::run_share(&c, access::ShareArgs { command: access::ShareCmd::Revoke { conversation: id, yes } }, output::json()).await
        }
        ChatCmd::Shares => access::run_share(&c, access::ShareArgs { command: access::ShareCmd::List }, output::json()).await,
        ChatCmd::Regenerate { target, message, model, thinking } => {
            let (conv, msg) = target_message(&c, &target, message.as_deref(), "assistant").await?;
            let body = json!({ "model": model, "stream": true });
            let conv = stream_reply(&c, &conv, Method::POST, &format!("/v1/messages/{msg}/regenerate"), &body, thinking).await?;
            remember(cfg, conv)
        }
        ChatCmd::Edit { target, text, message, model, thinking } => {
            let (conv, msg) = target_message(&c, &target, message.as_deref(), "user").await?;
            let body = json!({ "content": text.join(" "), "model": model, "stream": true });
            let conv = stream_reply(&c, &conv, Method::POST, &format!("/v1/messages/{msg}/edit"), &body, thinking).await?;
            remember(cfg, conv)
        }
        ChatCmd::Knowledge(k) => {
            let pin = match k {
                Knowledge::List { chat } => context::Pin::List { chat: Some(chat_uuid(&c, &chat).await?), project: None },
                Knowledge::Add { chat, file, kb } => {
                    let knowledge = match kb {
                        Some(kb) => Some(resolve::uuid(&c, &resolve::KNOWLEDGE, &kb).await?),
                        None => None,
                    };
                    context::Pin::Add { chat: Some(chat_uuid(&c, &chat).await?), project: None, file, knowledge }
                }
                Knowledge::Remove { chat, pin } => context::Pin::Remove { pin, chat: Some(chat_uuid(&c, &chat).await?), project: None },
            };
            context::pin(&c, pin, output::json()).await
        }
        ChatCmd::Artifacts { chat } => {
            let id = resolve::chat(&c, &chat).await?;
            let v = c.get(&format!("/v1/artifacts?conversation_id={id}")).await?;
            if output::json() {
                output::print_json(&v);
            } else {
                let rows: Vec<Vec<String>> = v["data"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|a| vec![s(&a["id"]), s(&a["kind"]), s(&a["title"]), output::cell(&a["updated_at"])])
                    .collect();
                output::table(&["ID", "KIND", "TITLE", "UPDATED"], rows);
            }
            Ok(())
        }
        ChatCmd::Stop { run, yes } => stop(&c, run, yes).await,
        ChatCmd::Runs => runs(&c).await,
    }
}

async fn chat_uuid(c: &Client, chat: &str) -> anyhow::Result<uuid::Uuid> {
    Ok(uuid::Uuid::parse_str(&resolve::chat(c, chat).await?)?)
}

fn remember(cfg: &mut Config, conv: String) -> anyhow::Result<()> {
    if conv.is_empty() {
        return Ok(());
    }
    cfg.last_conversation = Some(conv);
    cfg.save()
}

async fn patch(c: &Client, id: &str, body: Value) -> anyhow::Result<Value> {
    c.call(Method::PATCH, &format!("/v1/conversations/{id}"), Some(&body)).await
}

async fn flag(c: &Client, chat: &str, key: &str, value: bool, verb: &str) -> anyhow::Result<()> {
    let id = resolve::chat(c, chat).await?;
    let v = patch(c, &id, json!({ key: value })).await?;
    output::done_or_json(&v, format!("{verb} chat {}.", short(&id)));
    Ok(())
}

/// Ask on a terminal; require --yes otherwise.
pub fn confirm(yes: bool, question: &str) -> anyhow::Result<()> {
    if yes {
        return Ok(());
    }
    if !std::io::stdin().is_terminal() || output::json() {
        return Err(output::usage(format!("{question} Pass --yes to confirm")));
    }
    let answer = crate::prompt(&format!("{question} [y/N]"), Some("n"))?;
    if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        bail!("cancelled");
    }
    Ok(())
}

pub async fn delete(cfg: &mut Config, c: &Client, id: &str) -> anyhow::Result<()> {
    c.delete(&format!("/v1/conversations/{id}"), None).await?;
    if cfg.last_conversation.as_deref() == Some(id) {
        cfg.last_conversation = None;
        cfg.save()?;
    }
    output::done_or_json(&json!({ "deleted": id }), format!("Deleted chat {}.", short(id)));
    Ok(())
}

pub async fn list(c: &Client, a: ListArgs) -> anyhow::Result<()> {
    let mut path = format!("/v1/conversations?limit={}", a.limit);
    if a.active {
        path.push_str("&active=true");
    }
    if a.archived {
        path.push_str("&archived=true");
    }
    if let Some(p) = &a.project {
        let p = if p.eq_ignore_ascii_case("none") { "none".to_string() } else { resolve::project(c, p).await?.to_string() };
        path.push_str(&format!("&project_id={}", urlencode(&p)));
    }
    if let Some(f) = &a.folder {
        let f = if f.eq_ignore_ascii_case("none") { "none".to_string() } else { resolve::lookup(c, &FOLDER, f).await? };
        path.push_str(&format!("&folder_id={}", urlencode(&f)));
    }
    if let Some(t) = &a.tag {
        path.push_str(&format!("&tag={}", urlencode(t)));
    }
    if let Some(q) = &a.search {
        path.push_str(&format!("&q={}", urlencode(q)));
    }
    if let Some(b) = &a.before {
        path.push_str(&format!("&before={}", urlencode(b)));
    }
    let mut v = c.get(&path).await?;
    if let Some(rows) = v["data"].as_array_mut().filter(|_| a.pinned) {
        rows.retain(|r| r["pinned"] == json!(true));
    }
    if output::json() {
        output::print_json(&v);
        return Ok(());
    }
    let active: Vec<String> =
        c.get("/v1/runs").await?["data"].as_array().into_iter().flatten().filter_map(|r| r["conversation_id"].as_str()).map(str::to_string).collect();
    let rows: Vec<Vec<String>> = v["data"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|conv| {
            let id = s(&conv["id"]);
            let mut flags = String::new();
            if conv["pinned"] == json!(true) {
                flags.push('*');
            }
            if active.contains(&id) {
                flags.push('>');
            }
            vec![
                short(&id).to_string(),
                output::cell(&conv["updated_at"]),
                flags,
                output::truncate(conv["title"].as_str().unwrap_or("New chat"), 70),
            ]
        })
        .collect();
    output::table(&["ID", "UPDATED", "", "TITLE"], rows);
    if let Some(next) = v["next_before"].as_str() {
        eprintln!("{DIM}more: burrow chat list --before {next}{RESET}");
    }
    Ok(())
}

fn print_chat(d: &Value, format: Format) {
    let title = d["conversation"]["title"].as_str().unwrap_or("New chat");
    let msgs = d["messages"].as_array().cloned().unwrap_or_default();
    match format {
        Format::Json => output::print_json(d),
        Format::Md => {
            println!("# {title}\n");
            for m in msgs {
                let who = if m["role"] == "user" { "You".to_string() } else { format!("Assistant ({})", s(&m["model"])) };
                println!("**{who}** · {}\n\n{}\n", output::cell(&m["created_at"]), s(&m["content"]));
            }
        }
        Format::Text => {
            println!("{BOLD}{}{RESET}\n", terminal::visible(title));
            for m in msgs {
                let who = if m["role"] == "user" { "you".to_string() } else { format!("assistant ({})", s(&m["model"])) };
                println!("{DIM}── {who} · {}{RESET}\n{}\n", short(&s(&m["id"])), terminal::visible(&s(&m["content"])));
            }
        }
    }
}

/// Find the conversation and message for regenerate/edit: the target can be a
/// chat (use its last message with `role`) or a message id.
async fn target_message(c: &Client, target: &str, message: Option<&str>, role: &str) -> anyhow::Result<(String, String)> {
    let (conv, d) = match c.get(&format!("/v1/conversations/{}", target.trim())).await {
        Ok(d) if uuid::Uuid::parse_str(target.trim()).is_ok() => (target.trim().to_string(), d),
        _ => match resolve::chat(c, target).await {
            Ok(id) => {
                let d = c.get(&format!("/v1/conversations/{id}")).await?;
                (id, d)
            }
            Err(e) if uuid::Uuid::parse_str(target.trim()).is_ok() => {
                // A message id: the server checks it belongs to this account.
                let _ = e;
                return Ok((String::new(), target.trim().to_string()));
            }
            Err(e) => return Err(e),
        },
    };
    let msgs = d["messages"].as_array().cloned().unwrap_or_default();
    let pick = match message {
        Some(m) => {
            let hits: Vec<&Value> = msgs.iter().filter(|x| s(&x["id"]).starts_with(m) || s(&x["id"]).ends_with(m)).collect();
            match hits.as_slice() {
                [one] => (*one).clone(),
                [] => return Err(output::not_found(format!("no message in this chat matches {m}"))),
                _ => return Err(output::usage(format!("several messages match {m}; give more characters"))),
            }
        }
        None => msgs.iter().rev().find(|m| m["role"] == role).cloned().with_context(|| format!("this chat has no {role} message"))?,
    };
    if pick["role"] != role {
        return Err(output::usage(if role == "user" { "only your own messages can be edited" } else { "only assistant replies can be regenerated" }));
    }
    Ok((conv, s(&pick["id"])))
}

async fn runs(c: &Client) -> anyhow::Result<()> {
    let v = c.get("/v1/runs").await?;
    if output::json() {
        output::print_json(&v);
        return Ok(());
    }
    let rows: Vec<Vec<String>> = v["data"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| vec![short(&s(&r["run_id"])).to_string(), short(&s(&r["conversation_id"])).to_string(), r["title"].as_str().unwrap_or("New chat").to_string()])
        .collect();
    if rows.is_empty() {
        output::done("No replies are running.");
        return Ok(());
    }
    output::table(&["RUN", "CHAT", "TITLE"], rows);
    Ok(())
}

async fn stop(c: &Client, run: Option<String>, yes: bool) -> anyhow::Result<()> {
    let id = match run {
        Some(r) => resolve::lookup(c, &resolve::RUN, &r).await?,
        None => {
            let v = c.get("/v1/runs").await?;
            let ids: Vec<String> = v["data"].as_array().into_iter().flatten().filter_map(|r| r["run_id"].as_str()).map(str::to_string).collect();
            match ids.as_slice() {
                [one] => one.clone(),
                [] => return Err(output::not_found("no reply is running")),
                _ => return Err(output::usage(format!("{} replies are running; name one (see `burrow chat runs`)", ids.len()))),
            }
        }
    };
    confirm(yes, &format!("Stop run {}?", short(&id)))?;
    c.post(&format!("/v1/runs/{id}/cancel"), &json!({})).await?;
    output::done_or_json(&json!({ "cancelled": id }), format!("Stopped run {}.", short(&id)));
    Ok(())
}

pub async fn model(cfg: &mut Config, cmd: ModelCmd) -> anyhow::Result<()> {
    match cmd {
        ModelCmd::List => {
            let c = signed_in(cfg)?;
            let list = c.get("/v1/models").await?;
            if output::json() {
                output::print_json(&list);
                return Ok(());
            }
            let default = cfg.model.clone().unwrap_or_else(|| s(&list["default"]));
            let rows: Vec<Vec<String>> = list["data"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|m| {
                    let id = s(&m["id"]);
                    vec![if id == default { "*".into() } else { String::new() }, id]
                })
                .collect();
            output::table(&["", "MODEL"], rows);
            Ok(())
        }
        ModelCmd::Use { model } => {
            cfg.model = Some(model.clone());
            cfg.save()?;
            output::done_or_json(&json!({ "default_model": model }), format!("Default model: {model}"));
            Ok(())
        }
    }
}

// ---------- sending and streaming ----------

pub async fn send_cmd(cfg: &mut Config, a: SendArgs) -> anyhow::Result<()> {
    let c = signed_in(cfg)?;
    let model = a.model.clone().or_else(|| cfg.model.clone());
    let mut text = a.message.join(" ");
    if !std::io::stdin().is_terminal() {
        let mut piped = String::new();
        std::io::stdin().read_to_string(&mut piped)?;
        if !piped.trim().is_empty() {
            text = if text.is_empty() { piped } else { format!("{text}\n\n{piped}") };
        }
    }
    let mut conv_id = match (&a.conv, a.cont) {
        (Some(id), _) => Some(resolve::chat(&c, id).await?),
        (None, true) => Some(cfg.last_conversation.clone().context("no previous chat to continue")?),
        _ => None,
    };
    let project = match &a.project {
        Some(p) => Some(resolve::project(&c, p).await?),
        None => None,
    };
    let mut attachments = Vec::new();
    for path in &a.attach {
        let f = crate::files::upload_for_chat(&c, path).await?;
        output::done(format!("Uploaded {}", path.display()));
        attachments.push(json!({ "type": "file", "id": f["id"] }));
    }
    for kb in &a.kb {
        let id = resolve::uuid(&c, &resolve::KNOWLEDGE, kb).await?;
        attachments.push(json!({ "type": "knowledge", "id": id }));
    }

    if !text.trim().is_empty() {
        let id = send(&c, cfg, conv_id.as_deref(), &text, model.as_deref(), a.thinking, project, a.mode.as_deref(), &attachments).await?;
        return remember(cfg, id);
    }
    if !attachments.is_empty() {
        return Err(output::usage("attachments need a message: burrow chat --attach FILE \"what to do with it\""));
    }
    if !std::io::stdin().is_terminal() {
        return Err(output::usage("nothing to send: pass a message or pipe text to `burrow chat`"));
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
        let first = conv_id.is_none();
        match send(&c, cfg, conv_id.as_deref(), line, model.as_deref(), a.thinking, if first { project } else { None }, if first { a.mode.as_deref() } else { None }, &[]).await {
            Ok(id) => {
                conv_id = Some(id.clone());
                remember(cfg, id)?;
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
    /// `--json`: collect the reply instead of printing it.
    json: bool,
    text: String,
    message_id: Option<String>,
}

impl Render {
    fn handle(&mut self, ev: Event, show_thinking: bool) {
        if let Some(id) = ev.id {
            self.last_id = self.last_id.max(id);
        }
        let quiet = self.json || output::quiet();
        let d = &ev.data;
        match ev.kind.as_str() {
            "message.created" | "run.started" => {
                if let Some(r) = d["run_id"].as_str() {
                    self.run_id = Some(r.to_string());
                }
                if let Some(m) = d["assistant_message"]["id"].as_str().or(d["message_id"].as_str()) {
                    self.message_id = Some(m.to_string());
                }
            }
            "run.queued" if !quiet => eprintln!("{DIM}(waiting for the model){RESET}"),
            "thinking.delta" if !quiet => {
                if show_thinking {
                    eprint!("{DIM}{}{RESET}", terminal::visible(&s(&d["text"])));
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
                if self.json {
                    self.text.push_str(&t);
                } else {
                    print!("{t}");
                    let _ = std::io::stdout().flush();
                }
            }
            "tool.started" if !quiet => {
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
            "tool.completed" | "tool.failed" | "tool.cancelled" if !quiet => {
                if d["ok"] == json!(false) {
                    eprintln!("{DIM}  ✗ {} {}{RESET}", terminal::visible(&s(&d["name"])), terminal::visible(d["status"].as_str().unwrap_or("failed")));
                }
            }
            "approval.requested" if !quiet => {
                self.end_thinking();
                eprintln!(
                    "{DIM}Approval pending: {}\nArguments: {}\nAnswer in Burrow; Ctrl-C stops this run.{RESET}",
                    terminal::visible(&s(&d["summary"])),
                    terminal::visible(&d["arguments"].to_string())
                );
            }
            "approval.resolved" if !quiet => {
                eprintln!("{DIM}Approval {}: {}{RESET}", terminal::visible(&s(&d["approval_id"])), terminal::visible(&s(&d["decision"])))
            }
            "message.completed" => {
                self.end_thinking();
                if !self.json {
                    println!();
                }
                let sources = d["sources"].as_array().cloned().unwrap_or_default();
                if !sources.is_empty() && !quiet {
                    eprintln!("{DIM}sources:{RESET}");
                    for src in sources {
                        eprintln!("{DIM}  {} — {}{RESET}", terminal::visible(&s(&src["title"])), terminal::visible(&s(&src["url"])));
                    }
                }
            }
            "message.snapshot" => {
                // Resumed after the run left memory: print whatever was missed.
                let content = s(&d["message"]["content"]);
                let rest: String = content.chars().skip(self.printed).collect();
                self.end_thinking();
                if self.json {
                    self.text.push_str(&rest);
                } else {
                    print!("{rest}");
                    println!();
                }
                self.printed = content.chars().count();
                if let Some(e) = d["error"].as_str() {
                    self.failed = Some(e.to_string());
                }
            }
            "run.failed" => self.failed = Some(s(&d["message"])),
            "run.cancelled" => {
                self.end_thinking();
                if !quiet {
                    eprintln!("{DIM}(stopped){RESET}");
                }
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
/// Returns the chat id.
#[allow(clippy::too_many_arguments)]
pub async fn send(
    c: &Client,
    cfg: &Config,
    conv: Option<&str>,
    text: &str,
    model: Option<&str>,
    show_thinking: bool,
    project: Option<uuid::Uuid>,
    mode: Option<&str>,
    attachments: &[Value],
) -> anyhow::Result<String> {
    let conv_id = match conv {
        Some(id) => id.to_string(),
        None => {
            let r = c.post("/v1/conversations", &json!({ "model": model.or(cfg.model.as_deref()), "project_id": project })).await?;
            s(&r["id"])
        }
    };
    if let Some(mode) = mode {
        c.call(Method::PUT, &format!("/v1/conversations/{conv_id}/mode"), Some(&json!({ "mode": mode }))).await?;
    }
    let body = json!({ "content": text, "model": model, "stream": true, "attachments": attachments });
    stream_reply(c, &conv_id, Method::POST, &format!("/v1/conversations/{conv_id}/messages"), &body, show_thinking).await
}

/// Start a streamed reply with `method path body` and follow it to the end.
async fn stream_reply(c: &Client, conv_id: &str, method: Method, path: &str, body: &Value, show_thinking: bool) -> anyhow::Result<String> {
    let key = uuid::Uuid::new_v4().to_string();
    let mut r = Render { json: output::json(), ..Default::default() };
    let mut conv_id = conv_id.to_string();
    let mut attempt = 0;
    loop {
        let stream = if let Some(run) = &r.run_id {
            c.stream(Method::GET, &format!("/v1/runs/{run}/events"), None, &[("Last-Event-ID", r.last_id.to_string())]).await
        } else {
            // Same Idempotency-Key: a retry returns the original run, not a second reply.
            c.stream(method.clone(), path, Some(body), &[("Idempotency-Key", key.clone())]).await
        };
        let result: anyhow::Result<()> = match stream {
            Ok(mut st) => loop {
                tokio::select! {
                    ev = st.next() => match ev {
                        Some(Ok(ev)) => {
                            if let Some(cid) = ev.data["conversation_id"].as_str().filter(|_| conv_id.is_empty()) {
                                conv_id = cid.to_string();
                            }
                            r.handle(ev, show_thinking);
                            if r.ended { break Ok(()); }
                        }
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
                let (code, _) = output::classify(&e);
                // Auth, permission and request errors will not get better by retrying.
                if r.run_id.is_none() && code != output::EXIT_NETWORK || code == output::EXIT_AUTH || attempt >= 5 {
                    return Err(e);
                }
                attempt += 1;
                if !output::quiet() {
                    eprintln!("{DIM}(connection lost: {e:#}; resuming){RESET}");
                }
                tokio::time::sleep(std::time::Duration::from_millis(800 * attempt)).await;
            }
        }
    }
    if r.json {
        output::print_json(&json!({ "conversation_id": conv_id, "run_id": r.run_id, "message_id": r.message_id, "reply": r.text, "error": r.failed }));
    }
    if let Some(f) = r.failed {
        bail!("the reply failed: {f}");
    }
    Ok(conv_id)
}
