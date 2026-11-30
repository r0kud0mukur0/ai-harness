//! Ship commands: prepare a pull request from a connected workspace, review it,
//! publish it explicitly, and watch it for up to seven days.
use std::path::PathBuf;

use anyhow::{Context, bail};
use clap::Subcommand;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::autonomy::{list_summary, read_bounded, require_yes, summary, visible};
use crate::client::Client;

/// PR body upload bound (the server stores at most 50000 characters).
const MAX_BODY: u64 = 100_000;
// `ship show --json` includes a bounded diff as well as the reviewed PR text.
const MAX_REVIEW: u64 = 2 * 1024 * 1024;

#[derive(Subcommand, Debug)]
pub enum Ship {
    /// List connected workspaces (harness-cli agent sessions) you can ship from.
    Sessions,
    /// List ship requests.
    List,
    /// Show one request: status, PR text, checks, diff and monitor state.
    Show {
        id: Uuid,
        /// Print the full diff (truncated to 400 lines otherwise).
        #[arg(long)]
        full_diff: bool,
    },
    /// Prepare a request: gather the workspace change set and draft the PR text.
    Prepare {
        /// Agent session id of the workspace (see `harness-cli ship sessions`).
        #[arg(long)]
        session: Uuid,
        /// Base branch (default: the remote's HEAD, e.g. main).
        #[arg(long)]
        base: Option<String>,
        /// Checks command to run during preparation (e.g. "cargo test").
        #[arg(long)]
        checks: Option<String>,
    },
    /// Run preparation again after the workspace moved.
    Reprepare { id: Uuid },
    /// Edit the PR title, body or base branch before publishing.
    Edit {
        id: Uuid,
        #[arg(long)]
        title: Option<String>,
        #[arg(long, conflicts_with = "body_file")]
        body: Option<String>,
        /// Read the PR body from a file ("-" for stdin).
        #[arg(long = "body-file")]
        body_file: Option<PathBuf>,
        #[arg(long)]
        base: Option<String>,
    },
    /// Publish exactly the saved PR text you reviewed (requires --head and --yes).
    /// First: harness-cli ship show ID --json > review.json
    /// Then: harness-cli ship publish ID --head COMMIT --reviewed-file review.json --yes
    Publish {
        id: Uuid,
        /// The reviewed revision (the request's head_revision). A mismatch
        /// means the workspace moved; prepare again and review the new state.
        #[arg(long)]
        head: String,
        /// Retained JSON from `ship show ID --json` ("-" for stdin). Review its
        /// title, body and base_branch first; newer server text is never adopted.
        #[arg(long)]
        reviewed_file: Option<PathBuf>,
        #[arg(long)]
        yes: bool,
    },
    /// Start or stop the bounded PR monitor (expires 7 days after publish).
    Monitor {
        id: Uuid,
        #[arg(long, conflicts_with = "stop")]
        start: bool,
        #[arg(long)]
        stop: bool,
    },
    /// Delete a request (requires --yes).
    Delete {
        id: Uuid,
        #[arg(long)]
        yes: bool,
    },
}

fn monitor_action(start: bool, stop: bool) -> anyhow::Result<&'static str> {
    match (start, stop) {
        (true, false) => Ok("start"),
        (false, true) => Ok("stop"),
        _ => bail!("pass exactly one of --start or --stop"),
    }
}

fn reviewed_publish(id: Uuid, head: &str, bytes: &[u8]) -> anyhow::Result<Value> {
    let reviewed: Value = serde_json::from_slice(bytes).context("the reviewed file must contain JSON from `harness-cli ship show ID --json`")?;
    if reviewed["id"].as_str().and_then(|v| Uuid::parse_str(v).ok()) != Some(id) {
        bail!("the reviewed file belongs to a different ship request");
    }
    if reviewed["head_revision"].as_str() != Some(head) {
        bail!("--head does not match the reviewed file's head_revision; review the matching snapshot first");
    }
    let mut body = json!({ "expected_head": head });
    for field in ["title", "body", "base_branch"] {
        let value = reviewed[field].as_str().with_context(|| format!("the reviewed file is missing the {field} string; use `ship show ID --json`"))?;
        body[format!("expected_{field}")] = json!(value);
    }
    Ok(body)
}

fn show(value: &Value, json_output: bool, full_diff: bool) {
    if json_output {
        summary(value, true);
        return;
    }
    let mut v = value.clone();
    // The diff can be long; print it last, truncated unless asked otherwise.
    let diff = v.as_object_mut().and_then(|o| o.remove("diff")).and_then(|d| d.as_str().map(str::to_string)).unwrap_or_default();
    summary(&v, false);
    if diff.is_empty() {
        return;
    }
    let lines: Vec<&str> = diff.lines().collect();
    let cap = if full_diff { lines.len() } else { 400 };
    println!("Diff:");
    for line in lines.iter().take(cap) {
        println!("{}", visible(line));
    }
    if lines.len() > cap {
        println!("… ({} more lines; pass --full-diff)", lines.len() - cap);
    }
}

pub async fn run(client: &Client, command: Ship, json_output: bool) -> anyhow::Result<()> {
    match command {
        Ship::Sessions => {
            let v = client.get("/v1/agent/sessions").await?;
            if json_output {
                summary(&v, true);
            } else if let Some(rows) = v.get("data").and_then(Value::as_array) {
                if rows.is_empty() {
                    println!("No workspaces. Start one with `harness-cli agent` in a repository.");
                }
                for row in rows {
                    let online = if row["online"] == json!(true) { "online" } else { "offline" };
                    println!(
                        "{}  {}  {}  {}  {}",
                        row["id"].as_str().unwrap_or(""),
                        visible(row["host"].as_str().unwrap_or("")),
                        visible(row["cwd"].as_str().unwrap_or("")),
                        visible(row["mode"].as_str().unwrap_or("")),
                        online
                    );
                }
            }
        }
        Ship::List => {
            let v = client.get("/v1/ship").await?;
            list_summary(&v, json_output);
        }
        Ship::Show { id, full_diff } => {
            let v = client.get(&format!("/v1/ship/{id}")).await?;
            show(&v, json_output, full_diff);
        }
        Ship::Prepare { session, base, checks } => {
            let mut body = json!({ "session_id": session.to_string() });
            if let Some(b) = base.as_deref().map(str::trim).filter(|b| !b.is_empty()) {
                body["base_branch"] = json!(b);
            }
            if let Some(c) = checks.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
                body["checks"] = json!(c);
            }
            let v = client.post("/v1/ship", &body).await?;
            summary(&v, json_output);
            if !json_output {
                println!("Preparing in the background; watch progress with `harness-cli ship show {}`.", v["id"].as_str().unwrap_or(""));
            }
        }
        Ship::Reprepare { id } => {
            let v = client.post(&format!("/v1/ship/{id}/prepare"), &json!({})).await?;
            summary(&v, json_output);
        }
        Ship::Edit { id, title, body, body_file, base } => {
            let mut patch = json!({});
            if let Some(t) = &title {
                patch["title"] = json!(t);
            }
            let text = if let Some(path) = &body_file {
                Some(String::from_utf8(read_bounded(path, MAX_BODY, "PR body")?).context("the PR body is not valid UTF-8")?)
            } else {
                body
            };
            if let Some(b) = &text {
                patch["body"] = json!(b);
            }
            if let Some(b) = &base {
                patch["base_branch"] = json!(b);
            }
            if patch.as_object().is_some_and(|o| o.is_empty()) {
                bail!("nothing to change: pass --title, --body, --body-file or --base");
            }
            let v = client.call(reqwest::Method::PATCH, &format!("/v1/ship/{id}"), Some(&patch)).await?;
            summary(&v, json_output);
        }
        Ship::Publish { id, head, reviewed_file, yes } => {
            require_yes(yes, "open a pull request on GitHub")?;
            let head = head.trim();
            if head.is_empty() || head.len() > 64 || !head.chars().all(|c| c.is_ascii_hexdigit()) {
                bail!("--head must be the reviewed commit id (hex), exactly as `harness-cli ship show` prints it");
            }
            let path = reviewed_file.context("pass --reviewed-file review.json after reviewing `harness-cli ship show ID --json > review.json`; publishing never adopts newer PR text automatically")?;
            let body = reviewed_publish(id, head, &read_bounded(&path, MAX_REVIEW, "reviewed PR snapshot")?)?;
            let v = client.post(&format!("/v1/ship/{id}/publish"), &body).await?;
            summary(&v, json_output);
            if !json_output {
                println!("Publishing in the background; the result lands in your inbox and `harness-cli ship show {id}`.");
            }
        }
        Ship::Monitor { id, start, stop } => {
            let action = monitor_action(start, stop)?;
            let v = client.post(&format!("/v1/ship/{id}/monitor"), &json!({ "action": action })).await?;
            summary(&v, json_output);
        }
        Ship::Delete { id, yes } => {
            require_yes(yes, "delete this ship request")?;
            let v = client.delete(&format!("/v1/ship/{id}"), None).await?;
            summary(&v, json_output);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    // Parse through the real CLI so global flags and conflicts behave as shipped.
    fn parse(args: &[&str]) -> Result<crate::Cli, clap::Error> {
        crate::Cli::try_parse_from(args)
    }

    #[test]
    fn edit_rejects_conflicting_body_sources() {
        let id = Uuid::new_v4().to_string();
        assert!(parse(&["harness-cli", "ship", "edit", &id, "--body", "x", "--body-file", "b.md"]).is_err());
        assert!(parse(&["harness-cli", "ship", "edit", &id, "--body", "x"]).is_ok());
        assert!(parse(&["harness-cli", "ship", "edit", &id, "--body-file", "-"]).is_ok());
    }

    #[test]
    fn monitor_requires_exactly_one_action() {
        assert!(monitor_action(true, false).is_ok());
        assert!(monitor_action(false, true).is_ok());
        assert!(monitor_action(false, false).is_err());
        assert!(monitor_action(true, true).is_err());
        let id = Uuid::new_v4().to_string();
        assert!(parse(&["harness-cli", "ship", "monitor", &id, "--start", "--stop"]).is_err());
        assert!(parse(&["harness-cli", "ship", "monitor", &id, "--start"]).is_ok());
    }

    #[test]
    fn publish_requires_the_reviewed_head() {
        let id = Uuid::new_v4().to_string();
        // --head is required; --yes is a runtime check (require_yes), not clap's.
        assert!(parse(&["harness-cli", "ship", "publish", &id, "--yes"]).is_err());
        assert!(parse(&["harness-cli", "ship", "publish", &id, "--head", "abc123"]).is_ok());
        assert!(parse(&["harness-cli", "ship", "publish", &id, "--head", "abc123", "--reviewed-file", "-", "--yes"]).is_ok());
    }

    #[test]
    fn publish_binds_exact_reviewed_text_and_identity() {
        let id = Uuid::new_v4();
        let reviewed = json!({"id":id,"head_revision":"abc123","title":"Reviewed title","body":"Body\n\nwith trailing space ","base_branch":"release"});
        let bytes = serde_json::to_vec(&reviewed).unwrap();
        assert_eq!(reviewed_publish(id, "abc123", &bytes).unwrap(), json!({
            "expected_head":"abc123","expected_title":"Reviewed title","expected_body":"Body\n\nwith trailing space ","expected_base_branch":"release"
        }));
        assert!(reviewed_publish(Uuid::new_v4(), "abc123", &bytes).is_err());
        assert!(reviewed_publish(id, "def456", &bytes).is_err());
        for field in ["title", "body", "base_branch"] {
            let mut invalid = reviewed.clone();
            invalid.as_object_mut().unwrap().remove(field);
            assert!(reviewed_publish(id, "abc123", &serde_json::to_vec(&invalid).unwrap()).is_err());
        }
    }

    #[test]
    fn delete_and_publish_parse_yes_flag() {
        let id = Uuid::new_v4().to_string();
        assert!(matches!(
            parse(&["harness-cli", "ship", "delete", &id, "--yes"]).unwrap().cmd,
            Some(crate::Cmd::Ship { command: Ship::Delete { yes: true, .. }, .. })
        ));
        assert!(parse(&["harness-cli", "ship", "delete", &id]).is_ok(), "clap accepts it; require_yes refuses at runtime");
    }
}
