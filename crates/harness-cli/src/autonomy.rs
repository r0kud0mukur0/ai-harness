//! Autonomy commands: scheduled jobs, inbox, ESTOP and subagents.
use std::io::Read;
use std::path::PathBuf;

use anyhow::{Context, bail};
use clap::{Args, Subcommand};
use reqwest::Method;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::client::Client;

const MAX_BODY: u64 = 2 * 1024 * 1024;
const MAX_PROMPT: u64 = 20_000;

#[derive(Subcommand, Debug)]
pub enum Job {
    /// List scheduled jobs.
    List,
    /// Show one job and its recent runs.
    Get { id: Uuid },
    /// Create a job.
    Create(JobFields),
    /// Update a job; omitted fields stay unchanged, --clear resets nullable fields.
    Update {
        id: Uuid,
        #[command(flatten)]
        fields: JobFields,
    },
    /// Delete a job (requires --yes).
    Delete {
        id: Uuid,
        #[arg(long)]
        yes: bool,
    },
    /// Preview the next occurrences of a schedule expression.
    Preview {
        #[arg(long, value_parser = ["cron", "interval", "once", "rrule"])]
        kind: String,
        #[arg(long)]
        expr: String,
        #[arg(long)]
        tz: Option<String>,
    },
    /// Run a job now.
    Run { id: Uuid },
    /// List runs of a job.
    Runs {
        id: Uuid,
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..=200))]
        limit: u32,
    },
    /// Pause a job.
    Pause { id: Uuid },
    /// Resume a job.
    Resume { id: Uuid },
}

#[derive(Subcommand, Debug)]
pub enum Inbox {
    /// List inbox items.
    List {
        /// true filters unread items; false includes read and unread.
        #[arg(long, action = clap::ArgAction::Set)]
        unread: Option<bool>,
        #[arg(long)]
        before: Option<String>,
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=100))]
        limit: u32,
    },
    /// Mark an item read.
    Read { id: Uuid },
    /// Mark an item unread.
    Unread { id: Uuid },
    /// Mark every item read.
    ReadAll,
    /// Delete an item (requires --yes).
    Delete {
        id: Uuid,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum Autonomy {
    /// Show autonomy status.
    Status,
    /// Pause unattended work for this account.
    Pause {
        /// Admin: pause unattended work server-wide.
        #[arg(long)]
        global: bool,
    },
    /// Resume unattended work for this account.
    Resume {
        /// Admin: resume unattended work server-wide.
        #[arg(long)]
        global: bool,
    },
    /// Kill: cancel every run of this account (chats included) and stop its sandbox.
    Kill {
        #[arg(long)]
        yes: bool,
        /// Admin: cancel ALL users' runs (including chats) and stop ALL sandboxes.
        #[arg(long)]
        global: bool,
    },
    /// Admin: show another user's autonomy status.
    UserStatus { id: Uuid },
    /// Admin: patch another user's autonomy limits.
    UserBudget {
        id: Uuid,
        #[command(flatten)]
        fields: BudgetFields,
    },
}

#[derive(Subcommand, Debug)]
pub enum Subagent {
    /// Cancel an existing run using the owner-authorized run endpoint (requires --yes).
    Cancel {
        id: Uuid,
        #[arg(long)]
        yes: bool,
    },
    /// List subagents of a run or of the run that wrote a message.
    List {
        #[arg(long, conflicts_with = "message")]
        run: Option<Uuid>,
        #[arg(long)]
        message: Option<Uuid>,
    },
}

#[derive(Subcommand, Debug)]
pub enum Command {
    Job {
        #[command(subcommand)]
        command: Job,
    },
    Inbox {
        #[command(subcommand)]
        command: Inbox,
    },
    Autonomy {
        #[command(subcommand)]
        command: Autonomy,
    },
    Subagent {
        #[command(subcommand)]
        command: Subagent,
    },
}

#[derive(Args, Debug, Default)]
pub struct JobFields {
    /// JSON object file, or - for stdin (maximum 2 MiB).
    #[arg(long, conflicts_with = "body")]
    file: Option<PathBuf>,
    /// Literal JSON object. Omitted PATCH fields stay unchanged; null clears nullable fields.
    #[arg(long)]
    body: Option<String>,
    #[arg(long)]
    name: Option<String>,
    #[arg(long, value_parser = ["cron", "interval", "once", "rrule"])]
    kind: Option<String>,
    #[arg(long)]
    expr: Option<String>,
    #[arg(long)]
    tz: Option<String>,
    #[arg(long)]
    prompt: Option<String>,
    /// Prompt file, or - for stdin (maximum 20,000 bytes).
    #[arg(long, conflicts_with = "prompt")]
    prompt_file: Option<PathBuf>,
    #[arg(long)]
    model: Option<String>,
    #[arg(long, value_parser = clap::value_parser!(bool))]
    notify: Option<bool>,
    #[arg(long, value_parser = clap::value_parser!(bool))]
    enabled: Option<bool>,
    /// Maximum steps per run: 1-50; omit to keep the server default/current value.
    #[arg(long, value_parser = clap::value_parser!(i64).range(1..=50))]
    max_steps: Option<i64>,
    /// Maximum tokens per run: 100-2,000,000.
    #[arg(long, value_parser = clap::value_parser!(i64).range(100..=2_000_000))]
    max_tokens: Option<i64>,
    /// Maximum seconds per run: 10-86,400.
    #[arg(long, value_parser = clap::value_parser!(i64).range(10..=86_400))]
    max_seconds: Option<i64>,
    /// Reset a nullable field to the server default: model, max_steps, max_tokens, max_seconds.
    #[arg(long, value_name = "FIELD", value_parser = ["model", "max_steps", "max_tokens", "max_seconds"])]
    clear: Vec<String>,
}

#[derive(Args, Debug, Default)]
pub struct BudgetFields {
    /// JSON object file, or - for stdin (maximum 2 MiB).
    #[arg(long, conflicts_with = "body")]
    file: Option<PathBuf>,
    /// JSON object; null resets a nullable limit to the server default.
    #[arg(long)]
    body: Option<String>,
    #[arg(long, value_parser = clap::value_parser!(bool))]
    paused: Option<bool>,
    /// Daily token limit: 0-9223372036854775807; zero blocks admission.
    #[arg(long, value_parser = clap::value_parser!(i64).range(0..))]
    daily_tokens: Option<i64>,
    /// Daily run limit: 0-2147483647.
    #[arg(long, value_parser = clap::value_parser!(i32).range(0..))]
    daily_runs: Option<i32>,
    /// Schedule count limit: 0-2147483647.
    #[arg(long, value_parser = clap::value_parser!(i32).range(0..))]
    max_schedules: Option<i32>,
    /// Reset a nullable limit to the server default: daily_tokens, daily_runs, max_schedules.
    #[arg(long, value_name = "FIELD", value_parser = ["daily_tokens", "daily_runs", "max_schedules"])]
    clear: Vec<String>,
}

pub(crate) fn read_bounded(path: &PathBuf, max: u64, what: &str) -> anyhow::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if path.as_os_str() == "-" {
        std::io::stdin().take(max + 1).read_to_end(&mut bytes)?;
    } else {
        std::fs::File::open(path)
            .with_context(|| format!("can't open {}", path.display()))?
            .take(max + 1)
            .read_to_end(&mut bytes)?;
    }
    if bytes.len() as u64 > max {
        bail!("{what} exceeds {max} bytes");
    }
    Ok(bytes)
}

fn read_body(file: &Option<PathBuf>, body: &Option<String>) -> anyhow::Result<Value> {
    let bytes = if let Some(path) = file {
        read_bounded(path, MAX_BODY, "JSON body")?
    } else if let Some(b) = body {
        if b.len() as u64 > MAX_BODY {
            bail!("JSON body exceeds 2 MiB");
        }
        b.as_bytes().to_vec()
    } else {
        return Ok(json!({}));
    };
    let value: Value = serde_json::from_slice(&bytes)
        .context("expected a JSON object; use --file PATH or --file -")?;
    if !value.is_object() {
        bail!("body must be a JSON object");
    }
    Ok(value)
}

fn read_prompt(fields: &JobFields) -> anyhow::Result<Option<String>> {
    if let Some(path) = &fields.prompt_file {
        let bytes = read_bounded(path, MAX_PROMPT, "prompt")?;
        let s = String::from_utf8(bytes).context("prompt is not valid UTF-8")?;
        return Ok(Some(s));
    }
    if let Some(p) = &fields.prompt {
        if p.len() as u64 > MAX_PROMPT {
            bail!("prompt exceeds 20,000 bytes");
        }
        return Ok(Some(p.clone()));
    }
    Ok(None)
}

fn insert_opt(obj: &mut Map<String, Value>, key: &str, value: Option<Value>) -> anyhow::Result<()> {
    if let Some(value) = value {
        if obj.get(key).is_some_and(Value::is_null) {
            bail!("{key}: JSON null conflicts with a named value; choose set or clear");
        }
        obj.insert(key.into(), value);
    }
    Ok(())
}

fn apply_clears(obj: &mut Map<String, Value>, clear: &[String]) -> anyhow::Result<()> {
    for field in clear {
        if obj.get(field).is_some_and(|v| !v.is_null()) {
            bail!("{field}: a JSON/named value conflicts with --clear {field}");
        }
        obj.insert(field.clone(), Value::Null);
    }
    Ok(())
}

fn number(value: &Value, key: &str, min: i64, max: i64) -> anyhow::Result<()> {
    if !value.as_i64().is_some_and(|n| (min..=max).contains(&n)) {
        bail!("{key} must be an integer from {min} to {max}, or null to reset");
    }
    Ok(())
}

fn validate_job(obj: &Map<String, Value>, creating: bool) -> anyhow::Result<()> {
    for (key, value) in obj {
        match key.as_str() {
            "model" if value.is_null() => {}
            "max_steps" | "max_tokens" | "max_seconds" if value.is_null() => {}
            "tz" if creating && value.is_null() => {}
            "name" | "kind" | "expr" | "tz" | "prompt" | "model" => {
                let text = value
                    .as_str()
                    .with_context(|| format!("{key} must be a string; omit unchanged fields"))?;
                match key.as_str() {
                    "name" if text.trim().is_empty() || text.trim().chars().count() > 120 => {
                        bail!("name must be 1-120 characters")
                    }
                    "prompt" if text.trim().is_empty() || text.len() > MAX_PROMPT as usize => {
                        bail!("prompt must be nonblank and at most 20,000 UTF-8 bytes")
                    }
                    "kind" if !["cron", "interval", "once", "rrule"].contains(&text) => {
                        bail!("kind must be cron, interval, once or rrule")
                    }
                    _ => {}
                }
            }
            "notify" | "enabled" if value.is_boolean() => {}
            "notify" | "enabled" => bail!("{key} must be true or false; omit to keep its value"),
            "max_steps" => number(value, key, 1, 50)?,
            "max_tokens" => number(value, key, 100, 2_000_000)?,
            "max_seconds" => number(value, key, 10, 86_400)?,
            _ => bail!("unknown job field: {key}"),
        }
    }
    if creating {
        for required in ["name", "kind", "expr", "prompt"] {
            if !obj.contains_key(required) {
                bail!("create requires {required} in JSON or --{required}");
            }
        }
    }
    Ok(())
}

fn finish_body(obj: Map<String, Value>) -> anyhow::Result<Value> {
    if obj.is_empty() {
        bail!("provide at least one field to update");
    }
    let value = Value::Object(obj);
    if serde_json::to_vec(&value)?.len() as u64 > MAX_BODY {
        bail!("merged JSON body exceeds 2 MiB");
    }
    Ok(value)
}

fn job_body(fields: &JobFields, creating: bool) -> anyhow::Result<Value> {
    if fields.file.as_deref() == Some(std::path::Path::new("-"))
        && fields.prompt_file.as_deref() == Some(std::path::Path::new("-"))
    {
        bail!("--file - and --prompt-file - cannot both consume stdin");
    }
    let Value::Object(mut obj) = read_body(&fields.file, &fields.body)? else {
        unreachable!()
    };
    insert_opt(&mut obj, "name", fields.name.clone().map(Value::String))?;
    insert_opt(&mut obj, "kind", fields.kind.clone().map(Value::String))?;
    insert_opt(&mut obj, "expr", fields.expr.clone().map(Value::String))?;
    insert_opt(&mut obj, "tz", fields.tz.clone().map(Value::String))?;
    insert_opt(&mut obj, "prompt", read_prompt(fields)?.map(Value::String))?;
    insert_opt(&mut obj, "model", fields.model.clone().map(Value::String))?;
    insert_opt(&mut obj, "notify", fields.notify.map(Value::Bool))?;
    insert_opt(&mut obj, "enabled", fields.enabled.map(Value::Bool))?;
    insert_opt(&mut obj, "max_steps", fields.max_steps.map(|v| json!(v)))?;
    insert_opt(&mut obj, "max_tokens", fields.max_tokens.map(|v| json!(v)))?;
    insert_opt(
        &mut obj,
        "max_seconds",
        fields.max_seconds.map(|v| json!(v)),
    )?;
    apply_clears(&mut obj, &fields.clear)?;
    validate_job(&obj, creating)?;
    finish_body(obj)
}

fn budget_body(fields: &BudgetFields) -> anyhow::Result<Value> {
    let Value::Object(mut obj) = read_body(&fields.file, &fields.body)? else {
        unreachable!()
    };
    insert_opt(&mut obj, "paused", fields.paused.map(Value::Bool))?;
    insert_opt(
        &mut obj,
        "daily_tokens",
        fields.daily_tokens.map(|v| json!(v)),
    )?;
    insert_opt(&mut obj, "daily_runs", fields.daily_runs.map(|v| json!(v)))?;
    insert_opt(
        &mut obj,
        "max_schedules",
        fields.max_schedules.map(|v| json!(v)),
    )?;
    apply_clears(&mut obj, &fields.clear)?;
    for (key, value) in &obj {
        match key.as_str() {
            "paused" if value.is_boolean() => {}
            "paused" => bail!("paused must be true or false; omit to keep its value"),
            "daily_tokens" | "daily_runs" | "max_schedules" if value.is_null() => {}
            "daily_tokens" => number(value, key, 0, i64::MAX)?,
            "daily_runs" | "max_schedules" => number(value, key, 0, i32::MAX.into())?,
            _ => bail!("unknown budget field: {key}"),
        }
    }
    finish_body(obj)
}

fn inbox_query(
    unread: Option<bool>,
    before: &Option<String>,
    limit: u32,
) -> anyhow::Result<String> {
    let mut url = reqwest::Url::parse("http://x/v1/inbox").expect("static url");
    {
        let mut q = url.query_pairs_mut();
        if let Some(unread) = unread {
            q.append_pair("unread", if unread { "true" } else { "false" });
        }
        if let Some(b) = before {
            q.append_pair("before", b);
        }
        q.append_pair("limit", &limit.to_string());
    }
    Ok(format!(
        "{}{}",
        url.path(),
        url.query().map(|q| format!("?{q}")).unwrap_or_default()
    ))
}

fn runs_query(id: Uuid, limit: u32) -> String {
    format!("/v1/schedules/{id}/runs?limit={limit}")
}

// Text output preserves all detail fields; JSON mode emits the untouched API envelope.
fn plain(value: &Value, depth: usize) {
    let indent = "  ".repeat(depth);
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                let label = visible(&key.replace('_', " "));
                if value.is_object() || value.is_array() {
                    println!("{indent}{label}:");
                    plain(value, depth + 1);
                } else {
                    println!("{indent}{label}: {}", scalar(value));
                }
            }
        }
        Value::Array(rows) => {
            if rows.is_empty() {
                println!("{indent}(none)");
            }
            for (index, row) in rows.iter().enumerate() {
                println!("{indent}{}.", index + 1);
                plain(row, depth + 1);
            }
        }
        _ => println!("{indent}{}", scalar(value)),
    }
}

fn scalar(value: &Value) -> String {
    match value {
        Value::String(text) => visible(text),
        Value::Null => "—".into(),
        _ => visible(&value.to_string()),
    }
}

// Inbox and delegated output may contain terminal escape sequences. Keep normal
// line breaks/tabs, and show all other C0/C1 controls as literal escape text.
pub(crate) fn visible(text: &str) -> String {
    let mut output = String::new();
    for c in text.chars() {
        if c.is_control() && c != '\n' && c != '\t' {
            output.extend(c.escape_default());
        } else {
            output.push(c);
        }
    }
    output
}

pub(crate) fn summary(value: &Value, json_output: bool) {
    if json_output {
        println!("{value}");
    } else if value.is_null() {
        crate::output::done("Done.");
    } else {
        plain(value, 0);
    }
}

pub(crate) fn list_summary(value: &Value, json_output: bool) {
    if json_output {
        summary(value, true);
        return;
    }
    if let Some(rows) = value.get("data").and_then(Value::as_array) {
        if rows.iter().all(Value::is_object) && !rows.is_empty() && value.get("run_id").is_none() {
            crate::output::human(value);
            return;
        }
        if rows.is_empty() {
            crate::output::done("No items.");
        }
        for row in rows {
            let name = visible(row["name"].as_str().or(row["title"].as_str()).unwrap_or(""));
            let status = visible(
                row["status"]
                    .as_str()
                    .or(row["kind"].as_str())
                    .unwrap_or(""),
            );
            println!("{}  {name}  {status}", scalar(&row["id"]));
            for field in [
                "enabled",
                "next_run_at",
                "read_at",
                "tokens",
                "estimated",
                "error",
                "content",
                "body",
            ] {
                if let Some(v) = row.get(field).filter(|v| !v.is_null()) {
                    println!("  {}: {}", field.replace('_', " "), scalar(v));
                }
            }
        }
        if let Some(n) = value.get("unread_count") {
            println!("Unread: {}", scalar(n));
        }
        if let Some(cursor) = value.get("next_before").and_then(Value::as_str) {
            println!("Next before: {}", visible(cursor));
        }
        if let Some(run) = value.get("run_id").and_then(Value::as_str) {
            println!("Parent run: {}", visible(run));
        }
    } else {
        summary(value, false);
    }
}

fn estop_path(global: bool) -> &'static str {
    if global {
        "/v1/admin/estop"
    } else {
        "/v1/autonomy/estop"
    }
}

pub(crate) fn require_yes(yes: bool, what: &str) -> anyhow::Result<()> {
    if !yes {
        bail!("refusing to {what} without --yes");
    }
    Ok(())
}

pub async fn run(client: &Client, command: Command, json_output: bool) -> anyhow::Result<()> {
    match command {
        Command::Job { command } => run_job(client, command, json_output).await,
        Command::Inbox { command } => run_inbox(client, command, json_output).await,
        Command::Autonomy { command } => run_autonomy(client, command, json_output).await,
        Command::Subagent { command } => run_subagent(client, command, json_output).await,
    }
}

async fn run_job(client: &Client, command: Job, json_output: bool) -> anyhow::Result<()> {
    match command {
        Job::List => {
            let v = client.get("/v1/schedules").await?;
            list_summary(&v, json_output);
        }
        Job::Get { id } => {
            let v = client.get(&format!("/v1/schedules/{id}")).await?;
            summary(&v, json_output);
        }
        Job::Create(fields) => {
            let body = job_body(&fields, true)?;
            let v = client.post("/v1/schedules", &body).await?;
            summary(&v, json_output);
        }
        Job::Update { id, fields } => {
            let body = job_body(&fields, false)?;
            let v = client
                .call(Method::PATCH, &format!("/v1/schedules/{id}"), Some(&body))
                .await?;
            summary(&v, json_output);
        }
        Job::Delete { id, yes } => {
            require_yes(yes, "delete this job")?;
            let v = client.delete(&format!("/v1/schedules/{id}"), None).await?;
            summary(&v, json_output);
        }
        Job::Preview { kind, expr, tz } => {
            let mut body = json!({"kind": kind, "expr": expr});
            if let Some(tz) = tz {
                body["tz"] = Value::String(tz);
            }
            let v = client.post("/v1/schedules/preview", &body).await?;
            summary(&v, json_output);
        }
        Job::Run { id } => {
            let v = client
                .post(&format!("/v1/schedules/{id}/run"), &json!({}))
                .await?;
            summary(&v, json_output);
        }
        Job::Runs { id, limit } => {
            let v = client.get(&runs_query(id, limit)).await?;
            list_summary(&v, json_output);
        }
        Job::Pause { id } => {
            let v = client
                .call(
                    Method::PATCH,
                    &format!("/v1/schedules/{id}"),
                    Some(&json!({"enabled": false})),
                )
                .await?;
            summary(&v, json_output);
        }
        Job::Resume { id } => {
            let v = client
                .call(
                    Method::PATCH,
                    &format!("/v1/schedules/{id}"),
                    Some(&json!({"enabled": true})),
                )
                .await?;
            summary(&v, json_output);
        }
    }
    Ok(())
}

async fn run_inbox(client: &Client, command: Inbox, json_output: bool) -> anyhow::Result<()> {
    match command {
        Inbox::List {
            unread,
            before,
            limit,
        } => {
            let v = client.get(&inbox_query(unread, &before, limit)?).await?;
            list_summary(&v, json_output);
        }
        Inbox::Read { id } => {
            let v = client
                .call(
                    Method::PATCH,
                    &format!("/v1/inbox/{id}"),
                    Some(&json!({"read": true})),
                )
                .await?;
            summary(&v, json_output);
        }
        Inbox::Unread { id } => {
            let v = client
                .call(
                    Method::PATCH,
                    &format!("/v1/inbox/{id}"),
                    Some(&json!({"read": false})),
                )
                .await?;
            summary(&v, json_output);
        }
        Inbox::ReadAll => {
            let v = client.post("/v1/inbox/read-all", &json!({})).await?;
            summary(&v, json_output);
        }
        Inbox::Delete { id, yes } => {
            require_yes(yes, "delete this inbox item")?;
            let v = client.delete(&format!("/v1/inbox/{id}"), None).await?;
            summary(&v, json_output);
        }
    }
    Ok(())
}

async fn run_autonomy(client: &Client, command: Autonomy, json_output: bool) -> anyhow::Result<()> {
    match command {
        Autonomy::Status => {
            let v = client.get("/v1/autonomy").await?;
            summary(&v, json_output);
        }
        Autonomy::Pause { global } => {
            let v = client
                .post(estop_path(global), &json!({"action": "pause"}))
                .await?;
            summary(&v, json_output);
        }
        Autonomy::Resume { global } => {
            let v = client
                .post(estop_path(global), &json!({"action": "resume"}))
                .await?;
            summary(&v, json_output);
        }
        Autonomy::Kill { yes, global } => {
            require_yes(
                yes,
                if global {
                    "kill ALL users’ runs (chats included) and stop ALL sandboxes"
                } else {
                    "kill every run of this account (chats included) and stop its sandbox"
                },
            )?;
            let v = client
                .post(estop_path(global), &json!({"action": "kill"}))
                .await?;
            summary(&v, json_output);
        }
        Autonomy::UserStatus { id } => {
            let v = client
                .get(&format!("/v1/admin/users/{id}/autonomy"))
                .await?;
            summary(&v, json_output);
        }
        Autonomy::UserBudget { id, fields } => {
            let body = budget_body(&fields)?;
            let v = client
                .call(
                    Method::PATCH,
                    &format!("/v1/admin/users/{id}/autonomy"),
                    Some(&body),
                )
                .await?;
            summary(&v, json_output);
        }
    }
    Ok(())
}

async fn run_subagent(client: &Client, command: Subagent, json_output: bool) -> anyhow::Result<()> {
    match command {
        Subagent::Cancel { id, yes } => {
            require_yes(yes, "cancel this run")?;
            let value = client
                .post(&format!("/v1/runs/{id}/cancel"), &json!({}))
                .await?;
            summary(&value, json_output);
        }
        Subagent::List { run, message } => {
            let v = match (run, message) {
                (Some(run), None) => client.get(&format!("/v1/runs/{run}/children")).await?,
                (None, Some(message)) => {
                    client
                        .get(&format!("/v1/messages/{message}/subagents"))
                        .await?
                }
                (None, None) => bail!("subagent list requires --run UUID or --message UUID"),
                (Some(_), Some(_)) => bail!("--run and --message are mutually exclusive"),
            };
            list_summary(&v, json_output);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patch(value: Value) -> anyhow::Result<Value> {
        job_body(
            &JobFields {
                body: Some(value.to_string()),
                ..Default::default()
            },
            false,
        )
    }

    #[test]
    fn patch_preserves_absent_false_null_and_named_precedence() {
        let fields = JobFields {
            body: Some(json!({"name":"Original","notify":true,"model":null}).to_string()),
            name: Some("Updated".into()),
            notify: Some(false),
            clear: vec!["max_steps".into()],
            ..Default::default()
        };
        assert_eq!(
            job_body(&fields, false).unwrap(),
            json!({"name":"Updated","notify":false,"model":null,"max_steps":null})
        );
        assert_eq!(
            patch(json!({"enabled":false})).unwrap(),
            json!({"enabled":false})
        );
    }

    #[test]
    fn json_and_named_clear_conflicts_reject() {
        for body in [json!({"model":"m"}), json!({"max_steps":2})] {
            let field = body.as_object().unwrap().keys().next().unwrap().clone();
            assert!(
                job_body(
                    &JobFields {
                        body: Some(body.to_string()),
                        clear: vec![field],
                        ..Default::default()
                    },
                    false
                )
                .is_err()
            );
        }
        assert!(
            job_body(
                &JobFields {
                    model: Some("m".into()),
                    clear: vec!["model".into()],
                    ..Default::default()
                },
                false
            )
            .is_err()
        );
        assert!(
            job_body(
                &JobFields {
                    model: Some("m".into()),
                    body: Some("{\"model\":null}".into()),
                    ..Default::default()
                },
                false
            )
            .is_err()
        );
        assert!(
            budget_body(&BudgetFields {
                daily_runs: Some(1),
                body: Some("{\"daily_runs\":null}".into()),
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            budget_body(&BudgetFields {
                body: Some("{\"daily_runs\":0}".into()),
                clear: vec!["daily_runs".into()],
                ..Default::default()
            })
            .is_err()
        );
    }

    #[test]
    fn fields_types_and_budget_boundaries_match_server() {
        for (key, min, max) in [
            ("max_steps", 1, 50),
            ("max_tokens", 100, 2_000_000),
            ("max_seconds", 10, 86_400),
        ] {
            for value in [json!(min), json!(max), Value::Null] {
                assert!(patch(json!({key:value})).is_ok());
            }
            for value in [
                json!(min - 1),
                json!(max + 1),
                json!(1.5),
                json!("10"),
                json!(false),
            ] {
                assert!(patch(json!({key:value})).is_err());
            }
        }
        for value in [
            json!({"enabled":null}),
            json!({"name":null}),
            json!({"tz":null}),
            json!({"notify":"false"}),
            json!({"unknown":1}),
            json!({"kind":"daily"}),
            json!({"name":" "}),
            json!({}),
        ] {
            assert!(patch(value).is_err());
        }
        assert!(patch(json!({"prompt":"é".repeat(10_000)})).is_ok());
        assert!(patch(json!({"prompt":"é".repeat(10_001)})).is_err());
        assert!(patch(json!({"name":"a".repeat(121)})).is_err());
        for value in [
            json!({"daily_tokens":i64::MAX,"daily_runs":i32::MAX,"max_schedules":0,"paused":false}),
            json!({"daily_tokens":null}),
        ] {
            assert!(
                budget_body(&BudgetFields {
                    body: Some(value.to_string()),
                    ..Default::default()
                })
                .is_ok()
            );
        }
        for value in [
            json!({"daily_runs":-1}),
            json!({"daily_runs":i64::from(i32::MAX)+1}),
            json!({"daily_tokens":u64::MAX}),
            json!({"paused":null}),
            json!({"unknown":0}),
        ] {
            assert!(
                budget_body(&BudgetFields {
                    body: Some(value.to_string()),
                    ..Default::default()
                })
                .is_err()
            );
        }
    }

    #[test]
    fn create_requirements_and_stdin_ownership() {
        assert!(
            job_body(
                &JobFields {
                    name: Some("Job".into()),
                    ..Default::default()
                },
                true
            )
            .is_err()
        );
        let fields = JobFields {
            body: Some(
                json!({"name":"Job","kind":"interval","expr":"1h","prompt":"Check","tz":null})
                    .to_string(),
            ),
            ..Default::default()
        };
        assert!(job_body(&fields, true).is_ok());
        assert!(
            job_body(
                &JobFields {
                    file: Some("-".into()),
                    prompt_file: Some("-".into()),
                    ..Default::default()
                },
                true
            )
            .is_err()
        );
        assert!(read_body(&None, &Some("[]".into())).is_err());
        assert!(read_body(&None, &Some("x".repeat(MAX_BODY as usize + 1))).is_err());
    }

    #[test]
    fn cursor_encoding_exact_path_and_explicit_global_scope() {
        let cursor = "2026-11-28T01:00:00+03:00&limit=999";
        let path = inbox_query(Some(false), &Some(cursor.into()), 5).unwrap();
        let url = reqwest::Url::parse(&format!("http://fixture{path}")).unwrap();
        let pairs: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(pairs["before"], cursor);
        assert_eq!(pairs["limit"], "5");
        assert_eq!(pairs["unread"], "false");
        assert_eq!(
            runs_query(Uuid::nil(), 7),
            format!("/v1/schedules/{}/runs?limit=7", Uuid::nil())
        );
        assert_eq!(estop_path(false), "/v1/autonomy/estop");
        assert_eq!(estop_path(true), "/v1/admin/estop");
    }
}
