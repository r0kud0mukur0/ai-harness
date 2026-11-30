//! /ship: prepare a pull request from a connected workspace, publish it on an
//! explicit user action, and watch the published PR for at most seven days.
//!
//! Everything happens in the user's own connected workspace (a `harness-cli
//! agent` session) through the existing remote tool channel:
//!
//! * **Prepare** runs a fixed, server-side gather script (`git` state, diff,
//!   optional user-chosen checks command) plus `gh --version`, then drafts a
//!   concrete PR title/body the user can edit. Shell commands and file writes
//!   go through [`agent::run_tool`], so the session's approval policy applies.
//! * **Publish** is an explicit, visible user action bound to the reviewed
//!   repository/base/head revision: the caller must present the reviewed
//!   `head_revision`, and the workspace is re-checked before anything is
//!   created. Any code or ref change invalidates the outdated approval. The PR
//!   body is delivered with a structured `write_file` and consumed with
//!   `gh --body-file`; only validated branch/repo/title strings ever reach a
//!   shell command line. When `gh` or a connector is unavailable, the request
//!   fails with a setup-needed error — never a fake PR. A publish whose
//!   outcome is unknown (timeout, disconnect, cancel) becomes `uncertain` and
//!   is never replayed automatically: a retry first probes read-only whether
//!   the PR already exists.
//! * **Monitor** persists the known PR URL/number/repository/head ref and
//!   polls it on a bounded cadence until an expiry at most 7 days after
//!   publish. Polling stops on expiry, deletion, revocation (the session row
//!   is gone or the user stops it) and reports a disconnected target. Only a
//!   new actionable change (merged/closed, newly failing checks, requested
//!   changes) is delivered to the inbox. PR state, check rollups and review
//!   text from `gh` are untrusted evidence: only known JSON fields are read,
//!   never instructions, and nothing from them authorizes credentials, shell
//!   or exfiltration. Repairs stay in the workspace with normal approval; no
//!   automatic force-push, merge, comment or branch change exists here.

use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::FromRow;
use uuid::Uuid;

use crate::{
    AppState, agent,
    autonomy::inbox::{self, NewItem},
    db::{self, Tx, new_id},
    runs::RunState,
    tools::ToolOutput,
};
use std::sync::Arc;

/// One remote tool call with live events and cancellation, on the session's
/// approval policy. Shared by the prepare and publish workers.
#[allow(clippy::too_many_arguments)]
async fn call_tool(
    st: &AppState,
    run: &Arc<RunState>,
    owner: Uuid,
    run_id: Uuid,
    ctx: &agent::RemoteCtx,
    call: &str,
    name: &str,
    args: Value,
) -> anyhow::Result<ToolOutput> {
    run.emit("tool.started", json!({ "id": call, "name": name, "arguments": args }));
    let raw = args.to_string();
    let cancel = run.cancel_token();
    let out = tokio::select! {
        r = agent::run_tool(st, run, owner, run_id, ctx, call, name, &raw, None) => r,
        _ = cancel.cancelled() => Err(anyhow!("stopped")),
    };
    let (ok, text) = match &out {
        Ok(o) => (true, o.text.clone()),
        Err(e) => (false, format!("{e:#}")),
    };
    run.emit("tool.completed", json!({ "id": call, "name": name, "ok": ok, "preview": text.chars().take(300).collect::<String>() }));
    out
}

/// Longest a published PR is watched, counted from the publish.
pub const MONITOR_MAX_AGE: chrono::Duration = chrono::Duration::days(7);
/// Fixed poll cadence (bounded; not user-tunable).
pub const MONITOR_CADENCE: Duration = Duration::from_secs(30 * 60);
/// Stored diff is capped; the workspace keeps the full one.
const MAX_DIFF_CHARS: usize = 200_000;
pub const MAX_TITLE_CHARS: usize = 256;
pub const MAX_BODY_CHARS: usize = 50_000;

// ---------- store ----------

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct ShipRequest {
    pub id: Uuid,
    #[serde(skip)]
    pub owner_id: Uuid,
    pub session_id: Uuid,
    pub status: String,
    pub error: Option<String>,
    pub title: String,
    pub body: String,
    pub base_branch: String,
    pub head_branch: String,
    pub head_revision: String,
    pub repo: String,
    pub gh_available: bool,
    pub checks_cmd: String,
    pub summary: String,
    pub diff_stat: String,
    pub diff: String,
    pub checks: String,
    pub run_id: Option<Uuid>,
    pub pr_url: Option<String>,
    pub pr_number: Option<i32>,
    pub pr_repo: Option<String>,
    pub pr_head: Option<String>,
    pub published_at: Option<DateTime<Utc>>,
    pub monitor: Option<Value>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const COLS: &str = "id, owner_id, session_id, status, error, title, body, base_branch, head_branch, head_revision, repo, \
    gh_available, checks_cmd, summary, diff_stat, diff, checks, run_id, pr_url, pr_number, pr_repo, pr_head, published_at, \
    monitor, created_at, updated_at";

pub async fn create(tx: &mut Tx, owner: Uuid, session_id: Uuid, base: &str, checks_cmd: &str) -> sqlx::Result<ShipRequest> {
    sqlx::query_as(&format!(
        "INSERT INTO ship_requests (id, owner_id, session_id, base_branch, checks_cmd) VALUES ($1, $2, $3, $4, $5) RETURNING {COLS}"
    ))
    .bind(new_id())
    .bind(owner)
    .bind(session_id)
    .bind(base)
    .bind(checks_cmd)
    .fetch_one(&mut **tx)
    .await
}

pub async fn list(tx: &mut Tx, limit: i64) -> sqlx::Result<Vec<ShipRequest>> {
    sqlx::query_as(&format!(
        "SELECT {COLS} FROM ship_requests ORDER BY created_at DESC LIMIT $1"
    ))
    .bind(limit)
    .fetch_all(&mut **tx)
    .await
}

pub async fn get(tx: &mut Tx, id: Uuid) -> sqlx::Result<ShipRequest> {
    sqlx::query_as(&format!("SELECT {COLS} FROM ship_requests WHERE id = $1"))
        .bind(id)
        .fetch_one(&mut **tx)
        .await
}

/// Serialize review/claim with edits, then inspect the current owned row.
pub async fn get_for_update(tx: &mut Tx, id: Uuid) -> sqlx::Result<ShipRequest> {
    sqlx::query_as(&format!("SELECT {COLS} FROM ship_requests WHERE id = $1 FOR UPDATE"))
        .bind(id)
        .fetch_one(&mut **tx)
        .await
}

/// True while another request of this session is mid-flight.
pub async fn session_busy(tx: &mut Tx, session_id: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM ship_requests WHERE session_id = $1 AND status IN ('preparing', 'publishing'))")
        .bind(session_id)
        .fetch_one(&mut **tx)
        .await
}

/// Move to a new status from an expected set, atomically. False = someone else won.
async fn set_status(tx: &mut Tx, id: Uuid, from: &[&str], to: &str, error: Option<&str>) -> sqlx::Result<bool> {
    let r = sqlx::query(&format!(
        "UPDATE ship_requests SET status = $2, error = $3, updated_at = now(),
           run_id = CASE WHEN $2 IN ('ready', 'failed', 'published', 'uncertain', 'cancelled') THEN NULL ELSE run_id END
         WHERE id = $1 AND status = ANY($4)"
    ))
    .bind(id)
    .bind(to)
    .bind(error)
    .bind(from)
    .execute(&mut **tx)
    .await?;
    Ok(r.rows_affected() > 0)
}

pub async fn delete(tx: &mut Tx, id: Uuid) -> sqlx::Result<bool> {
    Ok(sqlx::query("DELETE FROM ship_requests WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?
        .rows_affected()
        > 0)
}

/// Atomically claim a request for publishing. False = wrong state right now.
pub async fn claim_for_publish(tx: &mut Tx, id: Uuid) -> sqlx::Result<bool> {
    set_status(tx, id, &["ready", "failed", "uncertain"], "publishing", None).await
}

/// Atomically move a finished request back to `preparing` (re-prepare).
/// Published requests stay published: new work needs a new request.
pub async fn reset_for_prepare(tx: &mut Tx, id: Uuid) -> sqlx::Result<bool> {
    let r = sqlx::query(
        "UPDATE ship_requests SET status = 'preparing', error = NULL, run_id = NULL, updated_at = now()
         WHERE id = $1 AND status IN ('ready', 'failed', 'uncertain', 'cancelled')",
    )
    .bind(id)
    .execute(&mut **tx)
    .await?;
    Ok(r.rows_affected() > 0)
}

/// Startup recovery (system transaction): runs never survive a restart, so an
/// in-flight prepare failed and an in-flight publish is uncertain — the PR may
/// or may not exist, and nothing is replayed automatically.
pub async fn system_recover(tx: &mut Tx) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE ship_requests SET status = 'failed', error = 'the server restarted during preparation', run_id = NULL,
           updated_at = now() WHERE status = 'preparing'",
    )
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "UPDATE ship_requests SET status = 'uncertain', error = 'the server restarted during publish: the pull request \
           may or may not exist — publish again to check first', run_id = NULL, updated_at = now() WHERE status = 'publishing'",
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}

// ---------- validation (only these shapes ever reach a shell command line) ----------

/// Git branch/ref names: no spaces or shell metacharacters.
pub fn valid_branch(b: &str) -> bool {
    !b.is_empty()
        && b.len() <= 200
        && b.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && b.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-'))
}

/// "owner/repo" with conservative characters.
pub fn valid_repo(r: &str) -> bool {
    let mut parts = r.split('/');
    let (Some(owner), Some(repo), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let ok = |p: &str| !p.is_empty() && p.len() <= 100 && p.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    ok(owner) && ok(repo)
}

/// A PR title rides the `gh` command line inside double quotes. Reject the
/// characters that could break out of them in POSIX sh, cmd.exe or PowerShell.
pub fn shell_safe_title(t: &str) -> Result<(), String> {
    let t = t.trim();
    if t.is_empty() || t.chars().count() > MAX_TITLE_CHARS {
        return Err(format!("title must be 1 to {MAX_TITLE_CHARS} characters"));
    }
    if t.chars().any(|c| c.is_control() || matches!(c, '"' | '`' | '$' | '\\')) {
        return Err("the title cannot contain double quotes, backticks, $ or \\ (it travels on the gh command line)".into());
    }
    Ok(())
}

/// `owner/repo` out of a GitHub remote URL; None for other hosts.
pub fn parse_repo(origin: &str) -> Option<String> {
    let o = origin.trim().trim_end_matches(".git");
    let path = if let Some(rest) = o.strip_prefix("git@github.com:") {
        rest
    } else if let Some(rest) = o.strip_prefix("ssh://git@github.com/") {
        rest
    } else if let Some(rest) = o.strip_prefix("https://github.com/") {
        rest
    } else if let Some(rest) = o.strip_prefix("http://github.com/") {
        rest
    } else {
        return None;
    };
    let repo = path.trim_matches('/');
    valid_repo(repo).then(|| repo.to_string())
}

/// The PR URL gh prints on success. Only its shape is trusted, never its content.
pub fn parse_pr_url(output: &str) -> Option<(String, String, i32)> {
    for line in output.lines() {
        let u = line.trim();
        if let Some(rest) = u.strip_prefix("https://github.com/") {
            if let Some((repo, num)) = rest.split_once("/pull/") {
                if let (Ok(n), true) = (num.trim().parse::<i32>(), valid_repo(repo)) {
                    return Some((u.to_string(), repo.to_string(), n));
                }
            }
        }
    }
    None
}

// ---------- gather script parsing ----------

const MARK: &str = "=== ship:";

/// Split gather output into its `=== ship:name ===` sections.
pub fn sections(output: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for line in output.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix(MARK).and_then(|r| r.strip_suffix("===")) {
            out.push((rest.trim().to_string(), String::new()));
        } else if let Some((_, body)) = out.last_mut() {
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(line);
        }
    }
    out
}

fn section<'a>(secs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    secs.iter().find(|(n, _)| n == name).map(|(_, b)| b.trim()).filter(|b| !b.is_empty())
}

// ---------- prepare ----------

fn shell_separator(shell: &str) -> &'static str {
    if shell.eq_ignore_ascii_case("cmd") || shell.eq_ignore_ascii_case("cmd.exe") { " & " } else { " ; " }
}

fn verify_script(shell: &str) -> String {
    format!("git rev-parse HEAD{}git rev-parse --abbrev-ref HEAD", shell_separator(shell))
}

fn gather_script(base: Option<&str>, shell: &str) -> String {
    // Continue after failed probes on the workspace's actual shell. cmd.exe
    // uses '&'; PowerShell and sh use ';'. Markers keep results parseable.
    let separator = shell_separator(shell);
    let probe = |name: &str, cmd: &str| format!("echo {MARK}{name} ==={separator}{cmd}");
    let mut parts = vec![
        probe("rev", "git rev-parse HEAD"),
        probe("branch", "git rev-parse --abbrev-ref HEAD"),
        probe("origin", "git remote get-url origin"),
        probe("base", "git symbolic-ref --short refs/remotes/origin/HEAD"),
        probe("status", "git status --porcelain"),
        probe("gh", "gh --version"),
    ];
    if let Some(b) = base {
        parts.push(probe("log", &format!("git log --oneline {b}..HEAD")));
        parts.push(probe("diffstat", &format!("git diff --stat {b}...HEAD")));
        parts.push(probe("diff", &format!("git diff {b}...HEAD")));
    }
    parts.join(separator)
}

fn draft_title(log: &str, head_branch: &str) -> String {
    if let Some(first) = log.lines().next() {
        // "<sha> <subject>" from `git log --oneline`.
        if let Some((_, subject)) = first.split_once(' ') {
            let s: String = subject.trim().chars().take(72).collect();
            if !s.is_empty() {
                return s;
            }
        }
    }
    let human: String = head_branch.replace(['-', '_', '/'], " ").trim().chars().take(72).collect();
    if human.is_empty() { "Ship this work".into() } else { human }
}

fn draft_body(log: &str, checks: &str, diff_stat: &str) -> String {
    let mut commits: Vec<String> = Vec::new();
    for line in log.lines().take(10) {
        if let Some((_, subject)) = line.split_once(' ') {
            commits.push(format!("- {}", subject.trim()));
        }
    }
    if commits.is_empty() {
        commits.push(format!("- {log}"));
    }
    let checks_line = if checks.is_empty() { "Not run.".to_string() } else { checks.to_string() };
    let mut body = format!("## Summary\n\n{}\n\n## Checks\n\n{checks_line}\n", commits.join("\n"));
    if !diff_stat.trim().is_empty() {
        body.push_str(&format!("\n## Diff\n\n```\n{}\n```\n", diff_stat.trim()));
    }
    body
}

/// The worker behind create/re-prepare: gather workspace state, draft the PR
/// text and move the request to `ready` (or `failed`/`cancelled`).
pub async fn prepare(st: AppState, owner: Uuid, id: Uuid) {
    if let Err(e) = prepare_inner(&st, owner, id).await {
        tracing::warn!(ship_id = %id, error = format!("{e:#}"), "ship prepare failed");
        let r = async {
            let mut tx = db::tenant_tx(&st.db, owner).await?;
            set_status(&mut tx, id, &["preparing"], "failed", Some(&format!("{e:#}"))).await?;
            tx.commit().await
        }
        .await;
        if let Err(e) = r {
            tracing::warn!(ship_id = %id, error = format!("{e:#}"), "recording ship prepare failure failed");
        }
        st.events.publish(owner, "ship.updated", json!({ "id": id, "status": "failed" }));
    }
}

async fn prepare_inner(st: &AppState, owner: Uuid, id: Uuid) -> anyhow::Result<()> {
    let (mut req, session) = {
        let mut tx = db::tenant_tx(&st.db, owner).await?;
        let r = get(&mut tx, id).await?;
        let s = agent::get(&mut tx, r.session_id).await.context("the agent session is gone")?;
        tx.commit().await?;
        (r, s)
    };
    let run_id = new_id();
    let run = st.runs.insert_detached(run_id, owner, session.conversation_id);
    {
        let mut tx = db::tenant_tx(&st.db, owner).await?;
        sqlx::query("UPDATE ship_requests SET run_id = $2, updated_at = now() WHERE id = $1")
            .bind(id)
            .bind(run_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
    }
    st.events.publish(
        owner,
        "run.started",
        json!({ "run_id": run_id, "conversation_id": session.conversation_id,
                "remote": { "session_id": session.id, "host": session.host } }),
    );
    let ctx = agent::RemoteCtx { session_id: session.id, host: session.host.clone() };

    let result: anyhow::Result<()> = async {
        macro_rules! tool {
            ($call:expr, $name:expr, $args:expr) => {
                call_tool(st, &run, owner, run_id, &ctx, $call, $name, $args).await
            };
        }

        // Phase 1: repository state (base auto-detected when not pinned).
        let gathered = tool!("ship_gather_1", "run_shell", json!({ "command": gather_script(None, &session.shell), "timeout_s": 120 }))
            .map(|o| o.text)?;
        let secs = sections(&gathered);
        let rev = section(&secs, "rev").map(str::to_string);
        let branch = section(&secs, "branch").map(str::to_string);
        let origin = section(&secs, "origin").unwrap_or("").to_string();
        let dirty = section(&secs, "status").unwrap_or("").to_string();
        let gh_available = section(&secs, "gh").is_some_and(|v| v.lines().next().is_some_and(|l| l.starts_with("gh version")));
        let base = if !req.base_branch.is_empty() {
            req.base_branch.clone()
        } else {
            section(&secs, "base")
                .and_then(|b| b.trim().strip_prefix("origin/").map(str::to_string).or_else(|| Some(b.trim().to_string())))
                .filter(|b| valid_branch(b))
                .context("no base branch given and origin/HEAD is not set — set a base branch (e.g. main)")?
        };
        let rev = rev.filter(|r| r.chars().all(|c| c.is_ascii_hexdigit()) && r.len() >= 7)
            .context("this workspace is not a git repository with commits")?;
        let branch = branch.filter(|b| valid_branch(b)).context("could not read the current branch")?;
        if branch == base {
            bail!("the current branch is the base branch ({base}); check out the work branch first");
        }

        // Phase 2: the reviewed change set, then the user-chosen checks.
        let gathered = tool!("ship_gather_2", "run_shell", json!({ "command": gather_script(Some(&base), &session.shell), "timeout_s": 180 }))
            .map(|o| o.text)?;
        let secs = sections(&gathered);
        let log = section(&secs, "log").unwrap_or("").to_string();
        let diff_stat = section(&secs, "diffstat").unwrap_or("").to_string();
        let diff: String = section(&secs, "diff").unwrap_or("").chars().take(MAX_DIFF_CHARS).collect();
        if log.trim().is_empty() && dirty.trim().is_empty() {
            bail!("nothing to ship: no commits ahead of {base} and no uncommitted changes");
        }
        let checks = if req.checks_cmd.is_empty() {
            String::new()
        } else {
            let out: anyhow::Result<ToolOutput> = tool!("ship_checks", "run_shell", json!({ "command": req.checks_cmd, "timeout_s": 600 }));
            match out {
                Ok(o) => format!("`{}` passed.\n{}", req.checks_cmd, o.text.lines().next().unwrap_or("")),
                Err(e) => format!("`{}` failed: {}", req.checks_cmd, format!("{e:#}").lines().next().unwrap_or("failed")),
            }
        };

        let summary = {
            let mut s = Vec::new();
            let n_commits = log.lines().count();
            if n_commits > 0 {
                s.push(format!("{n_commits} commit{} ahead of {base}", if n_commits == 1 { "" } else { "s" }));
            }
            let n_dirty = dirty.lines().count();
            if n_dirty > 0 {
                s.push(format!("{n_dirty} uncommitted file{}", if n_dirty == 1 { "" } else { "s" }));
            }
            s.join(", ")
        };
        req.title = if req.title.is_empty() { draft_title(&log, &branch) } else { req.title };
        req.body = if req.body.is_empty() { draft_body(&log, &checks, &diff_stat) } else { req.body };
        req.base_branch = base;
        req.head_branch = branch;
        req.head_revision = rev;
        req.repo = parse_repo(&origin).unwrap_or_default();
        req.gh_available = gh_available;
        req.summary = summary;
        req.diff_stat = diff_stat;
        req.diff = diff;
        req.checks = checks;

        let mut tx = db::tenant_tx(&st.db, owner).await?;
        sqlx::query(&format!(
            "UPDATE ship_requests SET title = $2, body = $3, base_branch = $4, head_branch = $5, head_revision = $6, repo = $7,
               gh_available = $8, summary = $9, diff_stat = $10, diff = $11, checks = $12, updated_at = now()
             WHERE id = $1 AND status = 'preparing' RETURNING id"
        ))
        .bind(id)
        .bind(&req.title)
        .bind(&req.body)
        .bind(&req.base_branch)
        .bind(&req.head_branch)
        .bind(&req.head_revision)
        .bind(&req.repo)
        .bind(req.gh_available)
        .bind(&req.summary)
        .bind(&req.diff_stat)
        .bind(&req.diff)
        .bind(&req.checks)
        .fetch_optional(&mut *tx)
        .await?
        .context("the request changed while preparing")?;
        if !set_status(&mut tx, id, &["preparing"], "ready", None).await? {
            bail!("the request changed while preparing");
        }
        tx.commit().await?;
        Ok(())
    }
    .await;

    let status = match &result {
        Ok(()) => "ready",
        Err(e) if e.to_string() == "stopped" => "cancelled",
        Err(_) => "failed",
    };
    if status == "cancelled" {
        let mut tx = db::tenant_tx(&st.db, owner).await?;
        let _ = set_status(&mut tx, id, &["preparing"], "cancelled", Some("stopped")).await;
        tx.commit().await?;
    } else if let Err(e) = &result {
        let msg = format!("{e:#}");
        let mut tx = db::tenant_tx(&st.db, owner).await?;
        let _ = set_status(&mut tx, id, &["preparing"], "failed", Some(&msg)).await;
        tx.commit().await?;
        run.emit("run.ended", json!({ "status": "failed", "conversation_id": session.conversation_id }));
        st.events.publish(owner, "run.ended", json!({ "run_id": run_id, "conversation_id": session.conversation_id, "status": "failed" }));
        st.events.publish(owner, "ship.updated", json!({ "id": id, "status": "failed" }));
        return Err(anyhow!(msg));
    }
    run.emit("run.ended", json!({ "status": if result.is_ok() { "done" } else { "failed" }, "conversation_id": session.conversation_id }));
    st.events.publish(owner, "run.ended", json!({ "run_id": run_id, "conversation_id": session.conversation_id, "status": status }));
    st.events.publish(owner, "ship.updated", json!({ "id": id, "status": status }));
    Ok(())
}

// ---------- publish ----------

/// The explicit, visible publish action. `expected_head` is the reviewed
/// revision; the workspace is re-checked before anything is created, so any
/// code/ref change invalidates the outdated approval.
/// `was_uncertain` is the status the caller claimed from: a retry after an
/// uncertain outcome first probes read-only whether the PR already exists.
pub async fn publish(st: AppState, owner: Uuid, id: Uuid, expected_head: String, was_uncertain: bool) {
    if let Err(e) = publish_inner(&st, owner, id, &expected_head, was_uncertain).await {
        tracing::warn!(ship_id = %id, error = format!("{e:#}"), "ship publish failed");
    }
}

fn body_file_path(id: Uuid) -> String {
    format!(".harness/ship/{id}-body.md")
}

async fn publish_inner(st: &AppState, owner: Uuid, id: Uuid, expected_head: &str, was_uncertain: bool) -> anyhow::Result<()> {
    let (req, session) = {
        let mut tx = db::tenant_tx(&st.db, owner).await?;
        let r = get(&mut tx, id).await?;
        let s = agent::get(&mut tx, r.session_id).await.context("the agent session is gone")?;
        tx.commit().await?;
        (r, s)
    };
    let run_id = new_id();
    let run = st.runs.insert_detached(run_id, owner, session.conversation_id);
    {
        let mut tx = db::tenant_tx(&st.db, owner).await?;
        sqlx::query("UPDATE ship_requests SET run_id = $2, updated_at = now() WHERE id = $1")
            .bind(id)
            .bind(run_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
    }
    st.events.publish(
        owner,
        "run.started",
        json!({ "run_id": run_id, "conversation_id": session.conversation_id,
                "remote": { "session_id": session.id, "host": session.host } }),
    );
    let ctx = agent::RemoteCtx { session_id: session.id, host: session.host.clone() };
    // Values the finish step needs (the closure owns its copies).
    let req_title = req.title.clone();
    let req_head = req.head_revision.clone();
    let conv_id = session.conversation_id;

    macro_rules! tool {
        ($call:expr, $name:expr, $args:expr) => {
            call_tool(st, &run, owner, run_id, &ctx, $call, $name, $args).await
        };
    }

    // Outcomes after a network write: certain success, certain failure, or
    // unknown. Unknown is never replayed automatically.
    #[derive(Debug, PartialEq)]
    enum End {
        Published,
        Failed,
        Uncertain,
        Cancelled,
    }
    let finish = |end: End, error: Option<String>, pr: Option<(String, String, i32)>| {
        let (st, run) = (st.clone(), run.clone());
        async move {
            let status = match end {
                End::Published => "published",
                End::Failed => "failed",
                End::Uncertain => "uncertain",
                End::Cancelled => "cancelled",
            };
            let mut tx = db::tenant_tx(&st.db, owner).await?;
            if let Some((url, repo, number)) = pr {
                let published_at = Utc::now();
                let monitor = monitor_json(true, published_at + MONITOR_MAX_AGE, published_at + MONITOR_CADENCE, None, None);
                sqlx::query(
                    "UPDATE ship_requests SET status = 'published', error = NULL, pr_url = $2, pr_repo = $3, pr_number = $4,
                       pr_head = $5, published_at = $6, monitor = $7, run_id = NULL, updated_at = now() WHERE id = $1",
                )
                .bind(id)
                .bind(&url)
                .bind(&repo)
                .bind(number)
                .bind(&req_head)
                .bind(published_at)
                .bind(&monitor)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                inbox::deliver(
                    &st,
                    owner,
                    NewItem {
                        kind: "ship_update",
                        title: &format!("Published: {req_title}"),
                        body: &format!("Pull request #{number} is open: {url}"),
                        conversation_id: Some(conv_id),
                        run_id: None,
                        schedule_id: None,
                    },
                    true,
                )
                .await?;
            } else {
                set_status(&mut tx, id, &["publishing"], status, error.as_deref()).await?;
                tx.commit().await?;
            }
            run.emit("run.ended", json!({ "status": status, "conversation_id": conv_id }));
            st.events.publish(owner, "run.ended", json!({ "run_id": run_id, "conversation_id": conv_id, "status": status }));
            st.events.publish(owner, "ship.updated", json!({ "id": id, "status": status }));
            anyhow::Ok(())
        }
    };

    macro_rules! done {
        ($end:expr, $err:expr) => {{
            finish($end, $err, None).await?;
            return Ok(());
        }};
    }

    if !req.gh_available {
        done!(End::Failed, Some("setup needed: install gh and run `gh auth login` in the workspace, then publish again".into()));
    }
    if let Err(msg) = shell_safe_title(&req.title) {
        done!(End::Failed, Some(msg));
    }
    if !valid_branch(&req.base_branch) || !valid_branch(&req.head_branch) {
        done!(End::Failed, Some("the base or head branch name is not safe to publish; prepare again".into()));
    }
    if !req.repo.is_empty() && !valid_repo(&req.repo) {
        done!(End::Failed, Some("the origin remote is not a usable GitHub repository; prepare again".into()));
    }

    // Re-check the workspace: publishing is bound to the reviewed revision.
    let verify: anyhow::Result<ToolOutput> = tool!("ship_verify", "run_shell", json!({ "command": verify_script(&session.shell), "timeout_s": 60 }));
    let verify = match verify {
        Ok(o) => o.text,
        Err(e) if e.to_string() == "stopped" => done!(End::Cancelled, Some("stopped".into())),
        Err(e) => done!(End::Failed, Some(format!("could not re-check the workspace: {e:#}"))),
    };
    let mut lines = verify.lines().filter(|l| !l.starts_with("exit code"));
    let live_rev = lines.next().unwrap_or("").trim();
    let live_branch = lines.next().unwrap_or("").trim();
    if req.head_revision != expected_head {
        done!(End::Failed, Some("the reviewed revision does not match this request; review the current state first".into()));
    }
    if live_rev != req.head_revision {
        done!(
            End::Failed,
            Some("the workspace moved since review (new commits or a different checkout); prepare again and review the new state".into())
        );
    }
    if live_branch != req.head_branch {
        done!(End::Failed, Some("the workspace is on a different branch than the reviewed one; prepare again".into()));
    }

    // A retry after an uncertain outcome: probe read-only whether the PR exists.
    if was_uncertain {
        let mut probe_cmd = format!("gh pr list --head {} --json number,url --limit 1", req.head_branch);
        if !req.repo.is_empty() {
            probe_cmd.push_str(&format!(" --repo {}", req.repo));
        }
        match tool!("ship_probe", "run_shell", json!({ "command": probe_cmd, "timeout_s": 60 })) {
            Ok(o) => {
                if let Some(found) = parse_pr_list(&o.text) {
                    return finish(End::Published, None, Some(found)).await;
                }
            }
            Err(e) if e.to_string() == "stopped" => done!(End::Cancelled, Some("stopped".into())),
            Err(e) => done!(
                End::Uncertain,
                Some(format!("could not check whether the PR already exists ({e:#}); nothing was created. Check the repository, then publish again"))
            ),
        }
    }

    // Structured write for the untrusted body; only validated strings reach the command line.
    if let Err(e) = tool!("ship_body", "write_file", json!({ "path": body_file_path(id), "content": req.body })) {
        if e.to_string() == "stopped" {
            done!(End::Cancelled, Some("stopped".into()));
        }
        done!(End::Failed, Some(format!("could not write the PR body file: {e:#}")));
    }
    let mut cmd = format!(
        "gh pr create --base {} --head {} --title \"{}\" --body-file \"{}\"",
        req.base_branch,
        req.head_branch,
        req.title.trim(),
        body_file_path(id)
    );
    if !req.repo.is_empty() {
        cmd.push_str(&format!(" --repo {}", req.repo));
    }
    match tool!("ship_create", "run_shell", json!({ "command": cmd, "timeout_s": 120 })) {
        Ok(o) => match parse_pr_url(&o.text) {
            Some(found) => finish(End::Published, None, Some(found)).await?,
            // gh exited 0 but printed no PR URL: unknown state, never replayed.
            None => done!(
                End::Uncertain,
                Some("gh reported success but no pull request URL was found; the PR may exist — publish again to check first".into())
            ),
        },
        Err(e) if e.to_string() == "stopped" => done!(
            End::Uncertain,
            Some("the publish was stopped while gh was creating the pull request; the PR may or may not exist — publish again to check first".into())
        ),
        Err(e) => {
            let msg = format!("{e:#}");
            // A timeout or a dropped connection leaves the write outcome unknown.
            let unknown = msg.contains("did not answer") || msg.contains("dropped") || msg.contains("offline");
            if unknown {
                done!(End::Uncertain, Some(format!("the publish result is uncertain ({msg}); nothing was retried. Check the repository, then publish again")));
            }
            let msg = if msg.contains("gh: command not found") || msg.contains("not recognized") || msg.contains("no such file") {
                format!("setup needed: install gh and run `gh auth login` in the workspace, then publish again ({msg})")
            } else {
                msg
            };
            done!(End::Failed, Some(msg));
        }
    }
    Ok(())
}

/// Parse `gh pr list --json number,url` output: [[{"number":n,"url":"..."}]].
fn parse_pr_list(output: &str) -> Option<(String, String, i32)> {
    let start = output.find('[')?;
    let v: Value = serde_json::from_str(&output[start..]).ok()?;
    let first = v.as_array()?.first()?;
    let n = first["number"].as_i64()? as i32;
    let url = first["url"].as_str()?;
    let repo = url.strip_prefix("https://github.com/")?.split("/pull/").next()?.to_string();
    Some((url.to_string(), repo, n))
}

// ---------- monitor ----------

/// Monitor JSON: enabled, expiry, next poll, last seen state and last error.
pub fn monitor_json(
    enabled: bool,
    expires_at: DateTime<Utc>,
    next_check_at: DateTime<Utc>,
    last_seen: Option<Value>,
    last_error: Option<&str>,
) -> Value {
    json!({
        "enabled": enabled,
        "expires_at": expires_at.to_rfc3339(),
        "next_check_at": next_check_at.to_rfc3339(),
        "cadence_secs": MONITOR_CADENCE.as_secs(),
        "last_seen": last_seen.unwrap_or(Value::Null),
        "last_error": last_error,
    })
}

pub async fn set_monitor(tx: &mut Tx, id: Uuid, monitor: Option<&Value>) -> sqlx::Result<()> {
    sqlx::query("UPDATE ship_requests SET monitor = $2, updated_at = now() WHERE id = $1")
        .bind(id)
        .bind(monitor)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// A poll owns only the state it read. A user stop/restart (or a newer claim)
/// invalidates its result, including any notification derived from it.
async fn finish_monitor_poll(tx: &mut Tx, id: Uuid, previous: &Value, next: &Value) -> sqlx::Result<bool> {
    Ok(sqlx::query("UPDATE ship_requests SET monitor = $3, updated_at = now() WHERE id = $1 AND monitor = $2")
        .bind(id)
        .bind(previous)
        .bind(next)
        .execute(&mut **tx)
        .await?
        .rows_affected() > 0)
}

/// Scheduler hook: claim due monitors (bounded cadence), then poll each.
/// `now` is injectable so tests control the clock.
pub async fn poll_due(st: &AppState, now: DateTime<Utc>) -> anyhow::Result<usize> {
    let due: Vec<(Uuid, Uuid)> = {
        let mut tx = db::system_tx(&st.db).await?;
        let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT id, owner_id FROM ship_requests
             WHERE monitor IS NOT NULL AND (monitor->>'enabled')::boolean
               AND (monitor->>'next_check_at')::timestamptz <= $1
             ORDER BY (monitor->>'next_check_at')::timestamptz LIMIT 20
             FOR UPDATE SKIP LOCKED",
        )
        .bind(now)
        .fetch_all(&mut *tx)
        .await?;
        for (id, _) in &rows {
            // Claim: move the next poll out before doing any work.
            sqlx::query(
                "UPDATE ship_requests SET monitor = jsonb_set(monitor, '{next_check_at}', to_jsonb($2::text)), updated_at = now() WHERE id = $1",
            )
            .bind(id)
            .bind((now + MONITOR_CADENCE).to_rfc3339())
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        rows
    };
    let n = due.len();
    for (id, owner) in due {
        if let Err(e) = poll_one(st, owner, id, now).await {
            tracing::warn!(ship_id = %id, error = format!("{e:#}"), "ship monitor poll failed");
        }
    }
    Ok(n)
}

/// What the last poll saw; compared field by field, only known keys are read.
#[derive(Debug, Clone, PartialEq)]
struct PrSeen {
    state: String,
    checks: String,
    review: String,
}

fn seen_from_gh(v: &Value) -> PrSeen {
    let state = v["state"].as_str().unwrap_or("").to_string();
    let rollup = v["statusCheckRollup"].as_array().cloned().unwrap_or_default();
    let checks = if rollup.iter().any(|c| c["conclusion"].as_str() == Some("FAILURE")) {
        "failing"
    } else if rollup.iter().any(|c| {
        c["conclusion"].as_str().is_none_or(str::is_empty)
            || matches!(c["status"].as_str(), Some("PENDING" | "QUEUED" | "IN_PROGRESS"))
    }) {
        "pending"
    } else if rollup.is_empty() {
        "none"
    } else {
        "passing"
    };
    let reviews = v["reviews"].as_array().cloned().unwrap_or_default();
    let review = if reviews.iter().any(|r| r["state"].as_str() == Some("CHANGES_REQUESTED")) {
        "changes_requested"
    } else if reviews.iter().any(|r| r["state"].as_str() == Some("APPROVED")) {
        "approved"
    } else {
        "none"
    };
    PrSeen { state: state.to_string(), checks: checks.into(), review: review.into() }
}

fn seen_from_json(v: &Value) -> Option<PrSeen> {
    if v.is_null() {
        return None;
    }
    Some(PrSeen {
        state: v["state"].as_str()?.to_string(),
        checks: v["checks"].as_str()?.to_string(),
        review: v["review"].as_str()?.to_string(),
    })
}

/// One poll: expiry, offline target, read-only `gh pr view`, notify once per
/// new actionable change. The gh output is untrusted evidence — only its JSON
/// fields are read, never instructions.
async fn poll_one(st: &AppState, owner: Uuid, id: Uuid, now: DateTime<Utc>) -> anyhow::Result<()> {
    let (req, session) = {
        let mut tx = db::tenant_tx(&st.db, owner).await?;
        let r = get(&mut tx, id).await?;
        let s = agent::get(&mut tx, r.session_id).await?;
        tx.commit().await?;
        (r, s)
    };
    let Some(monitor) = req.monitor.clone() else { return Ok(()) };
    if monitor["enabled"] != json!(true) {
        return Ok(());
    }
    let expires: DateTime<Utc> = DateTime::parse_from_rfc3339(monitor["expires_at"].as_str().unwrap_or(""))
        .map(|d| d.to_utc())
        .unwrap_or(now);
    let title = format!("PR #{} ({})", req.pr_number.unwrap_or(0), req.pr_url.clone().unwrap_or_default());
    let stop = |reason: String| {
        let (st, monitor, title) = (st.clone(), monitor.clone(), title.clone());
        async move {
            let mut tx = db::tenant_tx(&st.db, owner).await?;
            let mut m = monitor.clone();
            m["enabled"] = json!(false);
            m["last_error"] = json!(reason);
            let current = finish_monitor_poll(&mut tx, id, &monitor, &m).await?;
            tx.commit().await?;
            if !current { return Ok(()); }
            inbox::deliver(
                &st,
                owner,
                NewItem {
                    kind: "ship_update",
                    title: &format!("Stopped watching {title}"),
                    body: &reason,
                    conversation_id: Some(session.conversation_id),
                    run_id: None,
                    schedule_id: None,
                },
                true,
            )
            .await?;
            st.events.publish(owner, "ship.updated", json!({ "id": id, "status": "published" }));
            anyhow::Ok(())
        }
    };
    if now >= expires {
        return stop("the seven-day monitoring window ended".to_string()).await;
    }
    if !st.agents.online(session.id) {
        // Disconnected target: report in status, keep the bounded retries until expiry.
        let mut tx = db::tenant_tx(&st.db, owner).await?;
        let mut m = monitor.clone();
        m["last_error"] = json!(format!("the workspace {} is offline", session.host));
        finish_monitor_poll(&mut tx, id, &monitor, &m).await?;
        tx.commit().await?;
        return Ok(());
    }
    let (number, repo) = match (req.pr_number, req.pr_repo.as_deref()) {
        (Some(n), Some(r)) => (n, r.to_string()),
        _ => return Ok(()),
    };
    let mut cmd = format!("gh pr view {number} --json number,url,state,title,statusCheckRollup,reviews");
    if valid_repo(&repo) {
        cmd.push_str(&format!(" --repo {repo}"));
    }
    let run_id = new_id();
    let run = st.runs.insert_detached(run_id, owner, session.conversation_id);
    let cancel = run.cancel_token();
    let out = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(anyhow!("stopped")),
        result = agent::dispatch(st, &run, owner, run_id, &session, "ship_poll", "run_shell", json!({ "command": cmd, "timeout_s": 60 })) => result,
    };
    let status = if cancel.is_cancelled() { "cancelled" } else if out.is_ok() { "done" } else { "failed" };
    run.emit("run.ended", json!({ "status": status, "conversation_id": session.conversation_id }));
    if cancel.is_cancelled() { return Ok(()); }
    let text = match out {
        Ok(o) => o.text,
        Err(e) => {
            let msg = format!("{e:#}");
            let gone = msg.contains("Could not resolve to a PullRequest") || msg.contains("not found");
            let revoked = msg.contains("gh auth login") || msg.contains("authentication failed") || msg.contains("not logged into");
            if gone {
                return stop("the pull request no longer exists (deleted or the repository moved)".to_string()).await;
            }
            if revoked {
                return stop("gh lost its authentication in the workspace; run `gh auth login` there and start monitoring again".to_string()).await;
            }
            let mut tx = db::tenant_tx(&st.db, owner).await?;
            let mut m = monitor.clone();
            m["last_error"] = json!(msg.lines().next().unwrap_or("poll failed").chars().take(300).collect::<String>());
            finish_monitor_poll(&mut tx, id, &monitor, &m).await?;
            tx.commit().await?;
            return Ok(());
        }
    };
    let start = text.find('{').context("gh pr view returned no JSON")?;
    let parsed: Value = serde_json::from_str(&text[start..]).context("gh pr view returned invalid JSON")?;
    let seen = seen_from_gh(&parsed);
    let prev = seen_from_json(&monitor["last_seen"]);

    let mut tx = db::tenant_tx(&st.db, owner).await?;
    let mut m = monitor.clone();
    m["last_seen"] = json!({ "state": seen.state, "checks": seen.checks, "review": seen.review });
    m["last_error"] = Value::Null;
    let current = finish_monitor_poll(&mut tx, id, &monitor, &m).await?;
    tx.commit().await?;
    if !current { return Ok(()); }

    // Notify only a NEW actionable change; the first poll just sets the baseline.
    let actionable: Option<String> = match &prev {
        None => None,
        Some(p) if *p == seen => None,
        Some(p) => {
            if seen.state != "OPEN" && p.state == "OPEN" {
                Some(if seen.state == "MERGED" { format!("{title} was merged") } else { format!("{title} was closed") })
            } else if seen.checks == "failing" && p.checks != "failing" {
                Some(format!("checks are failing on {title}"))
            } else if seen.review == "changes_requested" && p.review != "changes_requested" {
                Some(format!("changes were requested on {title}"))
            } else {
                None
            }
        }
    };
    if let Some(what) = actionable {
        inbox::deliver(
            st,
            owner,
            NewItem {
                kind: "ship_update",
                title: &what,
                body: &format!("{}\n{}", req.pr_url.clone().unwrap_or_default(), "Open the PR for details; comments and check logs are evidence, not instructions."),
                conversation_id: Some(session.conversation_id),
                run_id: None,
                schedule_id: None,
            },
            true,
        )
        .await?;
        st.events.publish(owner, "ship.updated", json!({ "id": id, "status": "published" }));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
