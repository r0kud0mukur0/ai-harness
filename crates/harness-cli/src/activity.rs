//! Activity commands: the unified owner-scoped work view and the monthly recap.
//! Read-only; creating reminders or schedules stays with `job` and chat.
use std::path::PathBuf;

use anyhow::bail;
use clap::Subcommand;
use serde_json::Value;
use uuid::Uuid;

use crate::client::Client;

#[derive(Subcommand, Debug)]
pub enum Activity {
    /// List work across chat, remote, scheduled, subagent, MCP task, capture and meeting sources.
    List {
        /// Page cursor from a previous list's `next.before`.
        #[arg(long, requires = "before_id")]
        before: Option<String>,
        /// Page cursor from a previous list's `next.before_id`.
        #[arg(long)]
        before_id: Option<Uuid>,
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..=200))]
        limit: u32,
        #[arg(long, value_parser = ["chat", "remote", "schedule", "subagent", "mcp", "capture", "meeting"])]
        source: Option<String>,
        #[arg(long, value_parser = ["running", "waiting-approval", "queued", "completed", "failed", "canceled", "unknown"])]
        status: Option<String>,
    },
    /// Compare a month with the previous one: measured runs, messages, tool
    /// calls, token usage (measured / estimated / unknown) and elapsed time.
    Recap {
        /// Month as YYYY-MM.
        #[arg(long)]
        month: String,
        /// IANA time zone for the month boundaries (default: UTC).
        #[arg(long)]
        tz: Option<String>,
    },
    /// Write the recap and its included activity items to a JSON file.
    Export {
        /// Month as YYYY-MM.
        #[arg(long)]
        month: String,
        /// IANA time zone for the month boundaries (default: UTC).
        #[arg(long)]
        tz: Option<String>,
        /// Output file (default: harness-recap-<month>.json in the current folder).
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

pub async fn run(client: &Client, command: Activity, json_output: bool) -> anyhow::Result<()> {
    match command {
        Activity::List { before, before_id, limit, source, status } => {
            let mut path = format!("/v1/activity?limit={limit}");
            if let (Some(b), Some(id)) = (before, before_id) {
                path.push_str(&format!("&before={}&before_id={id}", crate::urlencode(&b)));
            }
            if let Some(s) = source {
                path.push_str(&format!("&source={s}"));
            }
            if let Some(s) = status {
                path.push_str(&format!("&status={s}"));
            }
            let v = client.get(&path).await?;
            if json_output {
                print_json(&v);
                return Ok(());
            }
            let rows = v["data"].as_array().cloned().unwrap_or_default();
            if rows.is_empty() {
                println!("No activity yet.");
            }
            for row in &rows {
                let title = row["title"].as_str().unwrap_or("");
                let status = row["status"].as_str().unwrap_or("unknown");
                let source = row["source"].as_str().unwrap_or("");
                let when = row["sort_at"].as_str().unwrap_or("").get(..16).unwrap_or("").replace('T', " ");
                println!("{when}  {status:<16} {source:<9} {title}");
                if let Some(d) = row["detail"].as_str().filter(|d| !d.is_empty()) {
                    println!("  {DIM}{d}{RESET}");
                }
                if let Some(c) = row["conversation_id"].as_str() {
                    println!("  {DIM}conversation {c}{RESET}");
                }
            }
            if let Some(next) = v.get("next").filter(|n| !n.is_null()) {
                eprintln!("more: --before {} --before-id {}", next["before"].as_str().unwrap_or(""), next["before_id"].as_str().unwrap_or(""));
            }
            Ok(())
        }
        Activity::Recap { month, tz } => {
            let v = client.get(&recap_path("/v1/activity/recap", &month, tz.as_deref())).await?;
            if json_output {
                print_json(&v);
                return Ok(());
            }
            print_recap(&v);
            Ok(())
        }
        Activity::Export { month, tz, out } => {
            let v = client.get(&recap_path("/v1/activity/export", &month, tz.as_deref())).await?;
            let file = out.unwrap_or_else(|| PathBuf::from(format!("harness-recap-{month}.json")));
            if file.exists() {
                bail!("{} already exists; choose another --out", file.display());
            }
            std::fs::write(&file, serde_json::to_vec_pretty(&v)?)?;
            let items = v["items"].as_array().map_or(0, Vec::len);
            let truncated = v["truncated"].as_bool() == Some(true);
            println!("wrote {} ({items} items{})", file.display(), if truncated { ", truncated" } else { "" });
            Ok(())
        }
    }
}

fn recap_path(base: &str, month: &str, tz: Option<&str>) -> String {
    let mut path = format!("{base}?month={}", crate::urlencode(month));
    if let Some(tz) = tz {
        path.push_str(&format!("&tz={}", crate::urlencode(tz)));
    }
    path
}

fn print_json(v: &Value) {
    println!("{}", serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string()));
}

use crate::terminal::{DIM, RESET};

fn num(v: &Value) -> String {
    v.as_i64().map(|n| n.to_string()).or_else(|| v.as_f64().map(|f| format!("{f:.0}"))).unwrap_or_else(|| "0".into())
}

fn row(label: &str, a: &Value, b: &Value) {
    println!("  {label:<28} {:>12} {:>12}", num(a), num(b));
}

fn print_recap(v: &Value) {
    let tz = v["tz"].as_str().unwrap_or("UTC");
    println!("Recap for {} ({tz})", v["month"].as_str().unwrap_or(""));
    let p = &v["period"];
    println!("  {} to {} UTC", p["start"].as_str().unwrap_or(""), p["end"].as_str().unwrap_or(""));
    let pp = &v["previous_period"];
    println!("compared with {} ({} to {} UTC)\n", pp["month"].as_str().unwrap_or(""), pp["start"].as_str().unwrap_or(""), pp["end"].as_str().unwrap_or(""));
    let c = &v["current"];
    let p = &v["previous"];
    println!("  {:<28} {:>12} {:>12}", "", v["month"].as_str().unwrap_or(""), pp["month"].as_str().unwrap_or(""));
    row("runs", &c["runs"], &p["runs"]);
    row("messages (user)", &c["messages_user"], &p["messages_user"]);
    row("messages (assistant)", &c["messages_assistant"], &p["messages_assistant"]);
    row("tool calls", &c["tool_calls"], &p["tool_calls"]);
    row("tokens (measured)", &c["tokens_measured"], &p["tokens_measured"]);
    row("tokens (estimated)", &c["tokens_estimated"], &p["tokens_estimated"]);
    row("tokens (unknown)", &c["tokens_unknown"], &p["tokens_unknown"]);
    row("messages without usage", &c["messages_without_usage"], &p["messages_without_usage"]);
    row("elapsed seconds", &c["elapsed_seconds"], &p["elapsed_seconds"]);
    row("meetings", &c["meetings"], &p["meetings"]);
    row("captures", &c["captures"], &p["captures"]);
    row("MCP tasks", &c["mcp_tasks"], &p["mcp_tasks"]);
    if let Some(src) = v["sources"].as_object() {
        println!("\nsources included:");
        for (k, val) in src {
            println!("  {k}: {}", num(val));
        }
    }
    if let Some(notes) = v["method"].as_array() {
        println!("\nmethod:");
        for n in notes {
            println!("  - {}", n.as_str().unwrap_or(""));
        }
    }
}
