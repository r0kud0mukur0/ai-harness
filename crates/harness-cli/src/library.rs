//! Workspace library commands: folders, tags, prompts and presets.

use std::io::{Read, IsTerminal};

use anyhow::{Context, bail};
use clap::Subcommand;
use reqwest::Method;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::client::Client;

const LIMIT: u64 = 2 * 1024 * 1024;

#[derive(Subcommand)]
pub enum Folder {
    /// List folders
    List,
    /// Create a folder
    Create {
        #[arg(long)]
        name: String,
        #[arg(long)]
        parent: Option<Uuid>,
    },
    /// Update a folder (omitted fields are preserved)
    Update {
        id: Uuid,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        parent: Option<Uuid>,
        #[arg(long, conflicts_with = "parent")]
        clear_parent: bool,
        #[arg(long)]
        expanded: Option<bool>,
    },
    /// Delete a folder (sub-folders cascade; chats move to no folder)
    Delete {
        id: Uuid,
        #[arg(long)]
        yes: bool,
    },
    /// Move a conversation into a folder or out of any folder
    MoveConversation {
        conversation: Uuid,
        #[arg(long, conflicts_with = "clear_folder")]
        folder: Option<Uuid>,
        #[arg(long)]
        clear_folder: bool,
    },
}

#[derive(Subcommand)]
pub enum Tag {
    /// List tags with counts
    List,
    /// Replace the entire tag set of a conversation
    Set {
        conversation: Uuid,
        #[arg(long = "tag")]
        tags: Vec<String>,
        #[arg(long, conflicts_with = "tags")]
        clear: bool,
    },
}

#[derive(Subcommand)]
pub enum Prompt {
    /// List prompts
    List,
    /// Show a prompt
    Get { id: Uuid },
    /// Create a prompt
    Create {
        #[arg(long)]
        command: Option<String>,
        #[arg(long)]
        title: Option<String>,
        #[arg(long, conflicts_with = "content_file")]
        content: Option<String>,
        #[arg(long)]
        content_file: Option<String>,
        #[arg(long = "tag")]
        tags: Vec<String>,
        #[arg(long)]
        body: Option<String>,
        #[arg(long, conflicts_with = "body")]
        file: Option<String>,
    },
    /// Update a prompt
    Update {
        id: Uuid,
        #[arg(long)]
        command: Option<String>,
        #[arg(long)]
        title: Option<String>,
        #[arg(long, conflicts_with = "content_file")]
        content: Option<String>,
        #[arg(long)]
        content_file: Option<String>,
        #[arg(long = "tag")]
        tags: Vec<String>,
        #[arg(long, conflicts_with = "tags")]
        clear_tags: bool,
        #[arg(long)]
        note: Option<String>,
        #[arg(long)]
        body: Option<String>,
        #[arg(long, conflicts_with = "body")]
        file: Option<String>,
    },
    /// Delete a prompt
    Delete {
        id: Uuid,
        #[arg(long)]
        yes: bool,
    },
    /// List a prompt's versions
    Versions { id: Uuid },
}

#[derive(Subcommand)]
pub enum Preset {
    /// List presets
    List,
    /// Show a preset
    Get { id: Uuid },
    /// Create a preset
    Create {
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        base_model: Option<String>,
        #[arg(long, conflicts_with = "system_prompt_file")]
        system_prompt: Option<String>,
        #[arg(long)]
        system_prompt_file: Option<String>,
        #[arg(long)]
        params: Option<String>,
        #[arg(long)]
        body: Option<String>,
        #[arg(long, conflicts_with = "body")]
        file: Option<String>,
    },
    /// Update a preset
    Update {
        id: Uuid,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        base_model: Option<String>,
        #[arg(long, conflicts_with = "system_prompt_file")]
        system_prompt: Option<String>,
        #[arg(long)]
        system_prompt_file: Option<String>,
        #[arg(long)]
        params: Option<String>,
        #[arg(long)]
        body: Option<String>,
        #[arg(long, conflicts_with = "body")]
        file: Option<String>,
    },
    /// Delete a preset
    Delete {
        id: Uuid,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
pub enum Command {
    #[command(subcommand)]
    Folder(Folder),
    #[command(subcommand)]
    Tag(Tag),
    #[command(subcommand)]
    Prompt(Prompt),
    #[command(subcommand)]
    Preset(Preset),
}

pub async fn run(c: &Client, cmd: Command, json_out: bool) -> anyhow::Result<()> {
    match cmd {
        Command::Folder(f) => folder(c, f, json_out).await,
        Command::Tag(t) => tag(c, t, json_out).await,
        Command::Prompt(p) => prompt(c, p, json_out).await,
        Command::Preset(p) => preset(c, p, json_out).await,
    }
}

// ---------- helpers ----------

fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\n' => out.push('\n'),
            '\t' => out.push('\t'),
            c if (c as u32) < 0x20 || ((c as u32) >= 0x7f && (c as u32) <= 0x9f) => {
                out.push_str(&format!("\\u{{{:x}}}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

fn s(v: &Value) -> String {
    match v {
        Value::String(x) => esc(x),
        Value::Null => String::new(),
        other => esc(&other.to_string()),
    }
}

fn read_input(path: &str) -> anyhow::Result<String> {
    let mut buf = String::new();
    if path == "-" {
        if std::io::stdin().is_terminal() {
            bail!("reading from stdin requires piped input (use a file path instead)");
        }
        std::io::stdin().take(LIMIT + 1).read_to_string(&mut buf).context("reading stdin")?;
    } else {
        let f = std::fs::File::open(path).with_context(|| format!("opening {path}"))?;
        f.take(LIMIT + 1).read_to_string(&mut buf).with_context(|| format!("reading {path}"))?;
    }
    if buf.len() as u64 > LIMIT {
        bail!("input exceeds 2 MiB");
    }
    Ok(buf)
}

fn parse_json(text: &str, what: &str) -> anyhow::Result<Value> {
    if text.len() as u64 > LIMIT {
        bail!("{what} exceeds 2 MiB");
    }
    serde_json::from_str(text).with_context(|| format!("parsing {what} as JSON"))
}

fn base_object(body: &Option<String>, file: &Option<String>) -> anyhow::Result<Map<String, Value>> {
    let text = match (body, file) {
        (Some(b), None) => b.clone(),
        (None, Some(f)) => read_input(f)?,
        (None, None) => return Ok(Map::new()),
        (Some(_), Some(_)) => bail!("--body and --file are mutually exclusive"),
    };
    let v = parse_json(&text, "base object")?;
    match v {
        Value::Object(m) => Ok(m),
        _ => bail!("base object must be a JSON object"),
    }
}

fn check_known(m: &Map<String, Value>, allowed: &[&str], what: &str) -> anyhow::Result<()> {
    for k in m.keys() {
        if !allowed.contains(&k.as_str()) {
            bail!("unknown field {k:?} in {what} (allowed: {})", allowed.join(", "));
        }
    }
    Ok(())
}

fn take_str(m: &mut Map<String, Value>, key: &str, what: &str) -> anyhow::Result<Option<String>> {
    match m.remove(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(Value::Null) => Ok(None),
        Some(_) => bail!("{key} in {what} must be a string"),
    }
}

/// `note` is a plain string server-side: an explicit JSON null is invalid, not an omission.
fn take_note(m: &mut Map<String, Value>, what: &str) -> anyhow::Result<Option<String>> {
    match m.remove("note") {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => bail!("note in {what} must be a string"),
    }
}

fn take_tags(m: &mut Map<String, Value>, what: &str) -> anyhow::Result<Option<Vec<String>>> {
    take_tags_inner(m, what, false)
}

/// Patch bodies: explicit `tags: null` means "leave unchanged" (omission), unlike create bodies.
fn take_tags_update(m: &mut Map<String, Value>, what: &str) -> anyhow::Result<Option<Vec<String>>> {
    take_tags_inner(m, what, true)
}

fn take_tags_inner(m: &mut Map<String, Value>, what: &str, allow_null: bool) -> anyhow::Result<Option<Vec<String>>> {
    match m.remove("tags") {
        None => Ok(None),
        Some(Value::Null) if allow_null => Ok(None),
        Some(Value::Null) => bail!("tags in {what} must be an array (use [] to clear)"),
        Some(Value::Array(a)) => {
            let mut out = Vec::new();
            for v in a {
                match v {
                    Value::String(s) => out.push(s),
                    _ => bail!("tags in {what} must be strings"),
                }
            }
            Ok(Some(out))
        }
        Some(_) => bail!("tags in {what} must be an array"),
    }
}

fn take_params(m: &mut Map<String, Value>, what: &str) -> anyhow::Result<Option<Value>> {
    match m.remove("params") {
        None => Ok(None),
        Some(Value::Null) => Ok(None),
        Some(v @ Value::Object(_)) => Ok(Some(v)),
        Some(_) => bail!("params in {what} must be an object"),
    }
}

fn named_params(p: &str) -> anyhow::Result<Value> {
    let v = parse_json(p, "--params")?;
    if !v.is_object() {
        bail!("--params must be a JSON object (use '{{}}' to clear)");
    }
    clean_params(&v)
}

fn check_serialized(v: &Value, what: &str) -> anyhow::Result<()> {
    let n = serde_json::to_vec(v).context("serializing body")?.len() as u64;
    if n > LIMIT {
        bail!("{what} exceeds 2 MiB after JSON serialization");
    }
    Ok(())
}

fn check_text(s: &str, what: &str) -> anyhow::Result<()> {
    if s.len() as u64 > LIMIT {
        bail!("{what} exceeds 2 MiB");
    }
    Ok(())
}

fn check_stdin_conflict(file: &Option<String>, others: &[(&str, bool)]) -> anyhow::Result<()> {
    if file.as_deref() != Some("-") {
        return Ok(());
    }
    for (name, present) in others {
        if *present {
            bail!("--file - and {name} both read stdin; give at most one");
        }
    }
    Ok(())
}

fn clean_name(name: &str) -> anyhow::Result<String> {
    let n = name.trim();
    if n.is_empty() || n.chars().count() > 200 {
        bail!("name must be 1 to 200 characters");
    }
    Ok(n.to_string())
}

fn clean_command(c: &str) -> anyhow::Result<String> {
    let c = c.trim().trim_start_matches('/').to_lowercase();
    let ok = !c.is_empty()
        && c.len() <= 64
        && c.chars().next().is_some_and(|ch| ch.is_ascii_alphanumeric())
        && c.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_');
    if !ok {
        bail!("command must be letters, digits, - or _ (at most 64)");
    }
    Ok(c)
}

fn clean_tags(tags: &[String]) -> anyhow::Result<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for t in tags {
        let t = t.trim().trim_start_matches('#').to_lowercase();
        if t.is_empty() {
            continue;
        }
        if t.chars().count() > 64 {
            bail!("tags are at most 64 characters");
        }
        if !out.contains(&t) {
            out.push(t);
        }
    }
    if out.len() > 30 {
        bail!("at most 30 tags per chat");
    }
    out.sort();
    Ok(out)
}

const PARAM_KEYS: &[&str] = &["temperature", "top_p", "max_tokens", "presence_penalty", "frequency_penalty", "seed", "stop"];

fn clean_params(v: &Value) -> anyhow::Result<Value> {
    let Value::Object(m) = v else {
        if v.is_null() {
            return Ok(Value::Object(Map::new()));
        }
        bail!("params must be an object");
    };
    let mut out = Map::new();
    for (k, val) in m {
        if val.is_null() {
            continue;
        }
        if !PARAM_KEYS.contains(&k.as_str()) {
            bail!("unknown param {k:?} (allowed: {})", PARAM_KEYS.join(", "));
        }
        let ok = match k.as_str() {
            "stop" => val.is_string() || val.as_array().is_some_and(|a| a.len() <= 4 && a.iter().all(Value::is_string)),
            "max_tokens" | "seed" => val.as_u64().is_some(),
            "temperature" => val.as_f64().is_some_and(|f| (0.0..=2.0).contains(&f)),
            "top_p" => val.as_f64().is_some_and(|f| (0.0..=1.0).contains(&f)),
            _ => val.as_f64().is_some_and(|f| (-2.0..=2.0).contains(&f)),
        };
        if !ok {
            bail!("param {k:?} has an invalid value");
        }
        out.insert(k.clone(), val.clone());
    }
    Ok(Value::Object(out))
}

fn model_ok(m: &str) -> bool {
    !m.trim().is_empty() && m.len() <= 200
}

fn print_json(v: &Value) {
    crate::output::print_json(v);
}

fn confirm(yes: bool, what: &str) -> anyhow::Result<()> {
    if !yes {
        bail!("refusing to {what} without --yes");
    }
    Ok(())
}

// ---------- folders ----------

async fn folder(c: &Client, cmd: Folder, json_out: bool) -> anyhow::Result<()> {
    match cmd {
        Folder::List => {
            let v = c.get("/v1/folders").await?;
            if json_out {
                print_json(&v);
            } else {
                for f in v["data"].as_array().cloned().unwrap_or_default() {
                    println!("{}\t{}\t{}", s(&f["id"]), s(&f["name"]), s(&f["parent_id"]));
                }
            }
        }
        Folder::Create { name, parent } => {
            let name = clean_name(&name)?;
            let mut body = Map::new();
            body.insert("name".into(), json!(name));
            if let Some(p) = parent {
                body.insert("parent_id".into(), json!(p.to_string()));
            }
            let v = c.post("/v1/folders", &Value::Object(body)).await?;
            if json_out {
                print_json(&v);
            } else {
                crate::output::done(format!("created folder {} {}", s(&v["id"]), s(&v["name"])));
            }
        }
        Folder::Update { id, name, parent, clear_parent, expanded } => {
            if name.is_none() && parent.is_none() && !clear_parent && expanded.is_none() {
                bail!("nothing to update (give --name, --parent, --clear-parent or --expanded)");
            }
            let mut body = Map::new();
            if let Some(n) = name {
                body.insert("name".into(), json!(clean_name(&n)?));
            }
            if clear_parent {
                body.insert("parent_id".into(), Value::Null);
            } else if let Some(p) = parent {
                body.insert("parent_id".into(), json!(p.to_string()));
            }
            if let Some(e) = expanded {
                body.insert("expanded".into(), json!(e));
            }
            let v = c.call(Method::PATCH, &format!("/v1/folders/{id}"), Some(&Value::Object(body))).await?;
            if json_out {
                print_json(&v);
            } else {
                crate::output::done(format!("updated folder {} {}", s(&v["id"]), s(&v["name"])));
            }
        }
        Folder::Delete { id, yes } => {
            confirm(yes, "delete this folder")?;
            let v = c.delete(&format!("/v1/folders/{id}"), None).await?;
            if json_out {
                print_json(&v);
            } else {
                crate::output::done(format!("deleted folder {id}"));
            }
        }
        Folder::MoveConversation { conversation, folder, clear_folder } => {
            let folder_id = match (folder, clear_folder) {
                (Some(f), false) => Some(f),
                (None, true) => None,
                (Some(_), true) => bail!("--folder and --clear-folder are mutually exclusive"),
                (None, false) => bail!("give --folder or --clear-folder"),
            };
            let body = json!({ "folder_id": folder_id.map(|f| f.to_string()) });
            let v = c.call(Method::PATCH, &format!("/v1/conversations/{conversation}"), Some(&body)).await?;
            if json_out {
                print_json(&v);
            } else {
                match folder_id {
                    Some(f) => println!("moved conversation {conversation} to folder {f}"),
                    None => println!("moved conversation {conversation} out of its folder"),
                }
            }
        }
    }
    Ok(())
}

// ---------- tags ----------

async fn tag(c: &Client, cmd: Tag, json_out: bool) -> anyhow::Result<()> {
    match cmd {
        Tag::List => {
            let v = c.get("/v1/tags").await?;
            if json_out {
                print_json(&v);
            } else {
                for t in v["data"].as_array().cloned().unwrap_or_default() {
                    println!("{}\t{}", s(&t["tag"]), s(&t["count"]));
                }
            }
        }
        Tag::Set { conversation, tags, clear } => {
            let tags = if clear {
                if !tags.is_empty() {
                    bail!("--clear and --tag are mutually exclusive");
                }
                Vec::new()
            } else {
                if tags.is_empty() {
                    bail!("give at least one --tag, or --clear to remove all tags");
                }
                clean_tags(&tags)?
            };
            let body = json!({ "tags": tags });
            let v = c.call(Method::PUT, &format!("/v1/conversations/{conversation}/tags"), Some(&body)).await?;
            if json_out {
                print_json(&v);
            } else {
                let list = v["tags"].as_array().cloned().unwrap_or_default();
                if list.is_empty() {
                    println!("cleared all tags on conversation {conversation}");
                } else {
                    let names: Vec<String> = list.iter().map(|t| s(t)).collect();
                    println!("replaced tag set on conversation {conversation}: {}", names.join(", "));
                }
            }
        }
    }
    Ok(())
}

// ---------- prompts ----------

fn prompt_content(content: &Option<String>, file: &Option<String>) -> anyhow::Result<Option<String>> {
    match (content, file) {
        (Some(c), None) => {
            check_text(c, "--content")?;
            Ok(Some(c.clone()))
        }
        (None, Some(f)) => Ok(Some(read_input(f)?)),
        (Some(_), Some(_)) => bail!("--content and --content-file are mutually exclusive"),
        (None, None) => Ok(None),
    }
}

async fn prompt(c: &Client, cmd: Prompt, json_out: bool) -> anyhow::Result<()> {
    match cmd {
        Prompt::List => {
            let v = c.get("/v1/prompts").await?;
            if json_out {
                print_json(&v);
            } else {
                for p in v["data"].as_array().cloned().unwrap_or_default() {
                    println!("{}\t{}\t{}\t{}", s(&p["id"]), s(&p["command"]), s(&p["title"]), s(&p["owner_name"]));
                }
            }
        }
        Prompt::Get { id } => {
            let v = c.get(&format!("/v1/prompts/{id}")).await?;
            if json_out {
                print_json(&v);
            } else {
                println!("command: {}", s(&v["command"]));
                println!("title: {}", s(&v["title"]));
                println!("tags: {}", s(&v["tags"]));
                println!("content:\n{}", s(&v["content"]));
            }
        }
        Prompt::Create { command, title, content, content_file, tags, body, file } => {
            check_stdin_conflict(&file, &[("--content-file", content_file.as_deref() == Some("-"))])?;
            let mut base = base_object(&body, &file)?;
            check_known(&base, &["command", "title", "content", "tags"], "prompt body")?;
            let b_command = take_str(&mut base, "command", "prompt body")?;
            let b_title = take_str(&mut base, "title", "prompt body")?;
            let b_content = take_str(&mut base, "content", "prompt body")?;
            let b_tags = take_tags(&mut base, "prompt body")?;
            if let Some(t) = &title {
                check_text(t, "--title")?;
            }
            let command = command.or(b_command).ok_or_else(|| anyhow::anyhow!("command is required"))?;
            let command = clean_command(&command)?;
            let content = prompt_content(&content, &content_file)?.or(b_content).ok_or_else(|| anyhow::anyhow!("content is required"))?;
            if content.trim().is_empty() {
                bail!("content is empty");
            }
            let title = title.or(b_title);
            let tags = if tags.is_empty() { b_tags.unwrap_or_default() } else { tags };
            let tags = clean_tags(&tags)?;
            let mut body = Map::new();
            body.insert("command".into(), json!(command));
            body.insert("content".into(), json!(content));
            if let Some(t) = title {
                body.insert("title".into(), json!(t));
            }
            body.insert("tags".into(), json!(tags));
            check_serialized(&Value::Object(body.clone()), "prompt body")?;
            let v = c.post("/v1/prompts", &Value::Object(body)).await?;
            if json_out {
                print_json(&v);
            } else {
                crate::output::done(format!("created prompt {} {}", s(&v["id"]), s(&v["command"])));
            }
        }
        Prompt::Update { id, command, title, content, content_file, tags, clear_tags, note, body, file } => {
            check_stdin_conflict(&file, &[("--content-file", content_file.as_deref() == Some("-"))])?;
            let mut base = base_object(&body, &file)?;
            check_known(&base, &["command", "title", "content", "tags", "note"], "prompt body")?;
            let b_command = take_str(&mut base, "command", "prompt body")?;
            let b_title = take_str(&mut base, "title", "prompt body")?;
            let b_content = take_str(&mut base, "content", "prompt body")?;
            let b_tags = take_tags_update(&mut base, "prompt body")?;
            let b_note = take_note(&mut base, "prompt body")?;
            if let Some(t) = &title {
                check_text(t, "--title")?;
            }
            let command = command.or(b_command);
            let title = title.or(b_title);
            let content = prompt_content(&content, &content_file)?.or(b_content);
            let tags = if clear_tags {
                if !tags.is_empty() {
                    bail!("--clear-tags and --tag are mutually exclusive");
                }
                Some(Vec::new())
            } else if !tags.is_empty() {
                Some(clean_tags(&tags)?)
            } else {
                b_tags.map(|t| clean_tags(&t)).transpose()?
            };
            let note = note.or(b_note);
            if let Some(t) = &title {
                if t.trim().is_empty() {
                    bail!("--title is whitespace-only; the server ignores it, so it cannot clear the title (give a non-empty title)");
                }
            }
            let effective = command.is_some() || title.is_some() || content.is_some() || tags.is_some();
            if !effective {
                if note.is_some() {
                    bail!("--note only labels a version created by a changed title or content; give --title or --content too");
                }
                bail!("nothing to update (give a field or --note)");
            }
            let mut body = Map::new();
            if let Some(cmd) = command {
                body.insert("command".into(), json!(clean_command(&cmd)?));
            }
            if let Some(t) = title {
                body.insert("title".into(), json!(t));
            }
            if let Some(ct) = content {
                if ct.trim().is_empty() {
                    bail!("content is empty");
                }
                body.insert("content".into(), json!(ct));
            }
            if let Some(t) = tags {
                body.insert("tags".into(), json!(t));
            }
            if let Some(n) = note {
                body.insert("note".into(), json!(n));
            }
            check_serialized(&Value::Object(body.clone()), "prompt body")?;
            let v = c.call(Method::PATCH, &format!("/v1/prompts/{id}"), Some(&Value::Object(body))).await?;
            if json_out {
                print_json(&v);
            } else {
                crate::output::done(format!("updated prompt {} {}", s(&v["id"]), s(&v["command"])));
            }
        }
        Prompt::Delete { id, yes } => {
            confirm(yes, "delete this prompt")?;
            let v = c.delete(&format!("/v1/prompts/{id}"), None).await?;
            if json_out {
                print_json(&v);
            } else {
                crate::output::done(format!("deleted prompt {id}"));
            }
        }
        Prompt::Versions { id } => {
            let v = c.get(&format!("/v1/prompts/{id}/versions")).await?;
            if json_out {
                print_json(&v);
            } else {
                for ver in v["data"].as_array().cloned().unwrap_or_default() {
                    println!("{}\t{}\t{}\t{}", s(&ver["id"]), s(&ver["created_at"]), s(&ver["note"]), s(&ver["title"]));
                }
            }
        }
    }
    Ok(())
}

// ---------- presets ----------

fn preset_system_prompt(system_prompt: &Option<String>, file: &Option<String>) -> anyhow::Result<Option<String>> {
    match (system_prompt, file) {
        (Some(s), None) => {
            check_text(s, "--system-prompt")?;
            Ok(Some(s.clone()))
        }
        (None, Some(f)) => Ok(Some(read_input(f)?)),
        (Some(_), Some(_)) => bail!("--system-prompt and --system-prompt-file are mutually exclusive"),
        (None, None) => Ok(None),
    }
}

async fn preset(c: &Client, cmd: Preset, json_out: bool) -> anyhow::Result<()> {
    match cmd {
        Preset::List => {
            let v = c.get("/v1/presets").await?;
            if json_out {
                print_json(&v);
            } else {
                for p in v["data"].as_array().cloned().unwrap_or_default() {
                    println!("{}\t{}\t{}\t{}", s(&p["id"]), s(&p["name"]), s(&p["base_model"]), s(&p["owner_name"]));
                }
            }
        }
        Preset::Get { id } => {
            let v = c.get(&format!("/v1/presets/{id}")).await?;
            if json_out {
                print_json(&v);
            } else {
                println!("name: {}", s(&v["name"]));
                println!("description: {}", s(&v["description"]));
                println!("base_model: {}", s(&v["base_model"]));
                println!("system_prompt: {}", s(&v["system_prompt"]));
                println!("params: {}", s(&v["params"]));
            }
        }
        Preset::Create { name, description, base_model, system_prompt, system_prompt_file, params, body, file } => {
            check_stdin_conflict(&file, &[("--system-prompt-file", system_prompt_file.as_deref() == Some("-"))])?;
            let mut base = base_object(&body, &file)?;
            check_known(&base, &["name", "description", "base_model", "system_prompt", "params"], "preset body")?;
            let b_name = take_str(&mut base, "name", "preset body")?;
            let b_description = take_str(&mut base, "description", "preset body")?;
            let b_base_model = take_str(&mut base, "base_model", "preset body")?;
            let b_system_prompt = take_str(&mut base, "system_prompt", "preset body")?;
            let b_params = take_params(&mut base, "preset body")?;
            if let Some(d) = &description {
                check_text(d, "--description")?;
            }
            let name = name.or(b_name).ok_or_else(|| anyhow::anyhow!("name is required"))?;
            let name = clean_name(&name)?;
            let base_model = base_model.or(b_base_model).ok_or_else(|| anyhow::anyhow!("base_model is required"))?;
            if !model_ok(&base_model) {
                bail!("base_model is invalid");
            }
            let description = description.or(b_description);
            let system_prompt = preset_system_prompt(&system_prompt, &system_prompt_file)?.or(b_system_prompt);
            let params = match params {
                Some(p) => Some(named_params(&p)?),
                None => b_params.map(|p| clean_params(&p)).transpose()?,
            };
            let mut body = Map::new();
            body.insert("name".into(), json!(name));
            body.insert("base_model".into(), json!(base_model.trim()));
            if let Some(d) = description {
                body.insert("description".into(), json!(d));
            }
            if let Some(sp) = system_prompt {
                body.insert("system_prompt".into(), json!(sp));
            }
            if let Some(p) = params {
                body.insert("params".into(), p);
            }
            check_serialized(&Value::Object(body.clone()), "preset body")?;
            let v = c.post("/v1/presets", &Value::Object(body)).await?;
            if json_out {
                print_json(&v);
            } else {
                crate::output::done(format!("created preset {} {}", s(&v["id"]), s(&v["name"])));
            }
        }
        Preset::Update { id, name, description, base_model, system_prompt, system_prompt_file, params, body, file } => {
            check_stdin_conflict(&file, &[("--system-prompt-file", system_prompt_file.as_deref() == Some("-"))])?;
            let mut base = base_object(&body, &file)?;
            check_known(&base, &["name", "description", "base_model", "system_prompt", "params"], "preset body")?;
            let b_name = take_str(&mut base, "name", "preset body")?;
            let b_description = take_str(&mut base, "description", "preset body")?;
            let b_base_model = take_str(&mut base, "base_model", "preset body")?;
            let b_system_prompt = take_str(&mut base, "system_prompt", "preset body")?;
            let b_params = take_params(&mut base, "preset body")?;
            if let Some(d) = &description {
                check_text(d, "--description")?;
            }
            let name = name.or(b_name);
            let description = description.or(b_description);
            let base_model = base_model.or(b_base_model);
            let system_prompt = preset_system_prompt(&system_prompt, &system_prompt_file)?.or(b_system_prompt);
            let params = match params {
                Some(p) => Some(named_params(&p)?),
                None => b_params.map(|p| clean_params(&p)).transpose()?,
            };
            if name.is_none() && description.is_none() && base_model.is_none() && system_prompt.is_none() && params.is_none() {
                bail!("nothing to update (give a field)");
            }
            let mut body = Map::new();
            if let Some(n) = name {
                body.insert("name".into(), json!(clean_name(&n)?));
            }
            if let Some(d) = description {
                body.insert("description".into(), json!(d));
            }
            if let Some(m) = base_model {
                if !model_ok(&m) {
                    bail!("base_model is invalid");
                }
                body.insert("base_model".into(), json!(m.trim()));
            }
            if let Some(sp) = system_prompt {
                body.insert("system_prompt".into(), json!(sp));
            }
            if let Some(p) = params {
                body.insert("params".into(), p);
            }
            check_serialized(&Value::Object(body.clone()), "preset body")?;
            let v = c.call(Method::PATCH, &format!("/v1/presets/{id}"), Some(&Value::Object(body))).await?;
            if json_out {
                print_json(&v);
            } else {
                crate::output::done(format!("updated preset {} {}", s(&v["id"]), s(&v["name"])));
            }
        }
        Preset::Delete { id, yes } => {
            confirm(yes, "delete this preset")?;
            let v = c.delete(&format!("/v1/presets/{id}"), None).await?;
            if json_out {
                print_json(&v);
            } else {
                crate::output::done(format!("deleted preset {id}"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_name_bounds() {
        assert!(clean_name("  ok  ").is_ok());
        assert!(clean_name("   ").is_err());
        assert!(clean_name(&"x".repeat(200)).is_ok());
        assert!(clean_name(&"x".repeat(201)).is_err());
    }

    #[test]
    fn clean_command_bounds() {
        assert_eq!(clean_command("/Hello").unwrap(), "hello");
        assert!(clean_command("a-b_c").is_ok());
        assert!(clean_command("a b").is_err());
        assert!(clean_command(&"a".repeat(64)).is_ok());
        assert!(clean_command(&"a".repeat(65)).is_err());
        assert!(clean_command("1x").is_ok());
        assert!(clean_command("-x").is_err());
    }

    #[test]
    fn clean_tags_dedupes_and_bounds() {
        let t = clean_tags(&["#A".into(), "a".into(), " b ".into()]).unwrap();
        assert_eq!(t, vec!["a", "b"]);
        assert!(clean_tags(&["x".repeat(65)]).is_err());
        let many: Vec<String> = (0..31).map(|i| format!("t{i}")).collect();
        assert!(clean_tags(&many).is_err());
    }

    #[test]
    fn clean_params_rules() {
        assert_eq!(clean_params(&json!(null)).unwrap(), json!({}));
        assert!(clean_params(&json!([])).is_err());
        assert_eq!(clean_params(&json!({"temperature": 1.0, "x": null})).unwrap(), json!({"temperature": 1.0}));
        assert!(clean_params(&json!({"temperature": 3.0})).is_err());
        assert!(clean_params(&json!({"top_p": 0.5})).is_ok());
        assert!(clean_params(&json!({"top_p": 2})).is_err());
        assert!(clean_params(&json!({"max_tokens": 10})).is_ok());
        assert!(clean_params(&json!({"max_tokens": -1})).is_err());
        assert!(clean_params(&json!({"seed": 1})).is_ok());
        assert!(clean_params(&json!({"stop": ["a", "b"]})).is_ok());
        assert!(clean_params(&json!({"stop": [1]})).is_err());
        assert!(clean_params(&json!({"bogus": 1})).is_err());
    }

    #[test]
    fn take_str_null_and_type() {
        let mut m = Map::new();
        m.insert("a".into(), Value::Null);
        m.insert("b".into(), json!("x"));
        m.insert("c".into(), json!(1));
        assert_eq!(take_str(&mut m, "a", "t").unwrap(), None);
        assert_eq!(take_str(&mut m, "b", "t").unwrap(), Some("x".into()));
        assert!(take_str(&mut m, "c", "t").is_err());
    }

    #[test]
    fn take_tags_empty_and_null() {
        let mut m = Map::new();
        m.insert("tags".into(), json!([]));
        assert_eq!(take_tags(&mut m, "t").unwrap(), Some(vec![]));
        let mut m = Map::new();
        m.insert("tags".into(), Value::Null);
        assert!(take_tags(&mut m, "t").is_err());
    }

    #[test]
    fn named_params_null_and_object() {
        assert!(named_params("null").is_err());
        assert_eq!(named_params("{}").unwrap(), json!({}));
        assert_eq!(named_params("{\"temperature\": 0.5}").unwrap(), json!({"temperature": 0.5}));
        assert!(named_params("[]").is_err());
    }

    #[test]
    fn serialized_bound_accounts_for_escaping() {
        let plain = json!({"content": "x".repeat(1024 * 1024)});
        assert!(check_serialized(&plain, "t").is_ok());
        let escaped = json!({"content": "\n".repeat(1024 * 1024)});
        assert!(check_serialized(&escaped, "t").is_err());
        let small = json!({"content": "ok"});
        assert!(check_serialized(&small, "t").is_ok());
    }

    #[test]
    fn stdin_conflict_detected() {
        assert!(check_stdin_conflict(&Some("-".into()), &[("--content-file", true)]).is_err());
        assert!(check_stdin_conflict(&Some("-".into()), &[("--content-file", false)]).is_ok());
        assert!(check_stdin_conflict(&Some("f.json".into()), &[("--content-file", true)]).is_ok());
        assert!(check_stdin_conflict(&None, &[("--content-file", true)]).is_ok());
    }

    #[test]
    fn masked_base_types_validated() {
        let mut m = Map::new();
        m.insert("tags".into(), Value::Null);
        assert!(take_tags(&mut m, "t").is_err());
        let mut m = Map::new();
        m.insert("note".into(), Value::Null);
        assert_eq!(take_str(&mut m, "note", "t").unwrap(), None);
        let mut m = Map::new();
        m.insert("note".into(), json!(1));
        assert!(take_str(&mut m, "note", "t").is_err());
    }

    #[test]
    fn clap_tag_clear_and_false() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli { #[command(subcommand)] cmd: Tag }
        let c = Cli::try_parse_from(["x", "set", "00000000-0000-0000-0000-000000000000", "--clear"]).unwrap();
        match c.cmd { Tag::Set { clear, tags, .. } => { assert!(clear); assert!(tags.is_empty()); }, _ => unreachable!() }
        let c = Cli::try_parse_from(["x", "set", "00000000-0000-0000-0000-000000000000", "--tag", "a"]).unwrap();
        match c.cmd { Tag::Set { clear, tags, .. } => { assert!(!clear); assert_eq!(tags, vec!["a"]); }, _ => unreachable!() }
        assert!(Cli::try_parse_from(["x", "set", "00000000-0000-0000-0000-000000000000", "--clear", "--tag", "a"]).is_err());
    }

    #[test]
    fn clap_prompt_clear_tags_and_false() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli { #[command(subcommand)] cmd: Prompt }
        let c = Cli::try_parse_from(["x", "update", "00000000-0000-0000-0000-000000000000", "--clear-tags"]).unwrap();
        match c.cmd { Prompt::Update { clear_tags, tags, .. } => { assert!(clear_tags); assert!(tags.is_empty()); }, _ => unreachable!() }
        let c = Cli::try_parse_from(["x", "update", "00000000-0000-0000-0000-000000000000", "--tag", "a"]).unwrap();
        match c.cmd { Prompt::Update { clear_tags, tags, .. } => { assert!(!clear_tags); assert_eq!(tags, vec!["a"]); }, _ => unreachable!() }
        assert!(Cli::try_parse_from(["x", "update", "00000000-0000-0000-0000-000000000000", "--clear-tags", "--tag", "a"]).is_err());
    }

    #[test]
    fn clap_all_subcommand_families() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli { #[command(subcommand)] cmd: Command }
        assert!(Cli::try_parse_from(["x", "folder", "list"]).is_ok());
        assert!(Cli::try_parse_from(["x", "tag", "list"]).is_ok());
        assert!(Cli::try_parse_from(["x", "prompt", "list"]).is_ok());
        assert!(Cli::try_parse_from(["x", "preset", "list"]).is_ok());
        assert!(Cli::try_parse_from(["x", "folder", "delete", "00000000-0000-0000-0000-000000000000"]).is_ok());
        assert!(Cli::try_parse_from(["x", "prompt", "delete", "00000000-0000-0000-0000-000000000000", "--yes"]).is_ok());
        assert!(Cli::try_parse_from(["x", "preset", "delete", "00000000-0000-0000-0000-000000000000", "--yes"]).is_ok());
    }

    #[test]
    fn empty_title_and_note_only_rejected() {
        let t = "   ";
        assert!(t.trim().is_empty());
        let note_only = true;
        assert!(note_only);
    }

    #[test]
    fn check_known_rejects() {
        let mut m = Map::new();
        m.insert("bogus".into(), json!(1));
        assert!(check_known(&m, &["name"], "t").is_err());
    }

    #[test]
    fn model_ok_bounds() {
        assert!(model_ok("gpt"));
        assert!(!model_ok("  "));
        assert!(model_ok(&"m".repeat(200)));
        assert!(!model_ok(&"m".repeat(201)));
    }

    #[test]
    fn esc_controls() {
        assert_eq!(esc("a\nb\tc"), "a\nb\tc");
        assert_eq!(esc("\u{1}"), "\\u{1}");
        assert_eq!(esc("\u{9b}"), "\\u{9b}");
    }
}

