//! Unified owner-scoped activity view and monthly recap.
//!
//! Database authority only: every row comes from the tenant transaction, so
//! RLS keeps accounts apart and replayed streams cannot double-count. Known
//! same work is deduplicated: a scheduled run and its underlying `runs` row are
//! one item (the run, attributed to its schedule); subagent and remote runs are
//! attributed the same way. MCP tasks, captures and meetings are distinct work
//! items; their model cost rides on their owning run's recorded usage, so the
//! recap never adds ledger or task rows on top of message usage.
//!
//! Token usage is split into measured (provider-reported), estimated
//! (byte-counted, see `run_usage.rs`) and unknown (legacy usage JSON without
//! the measured/estimated split). Nothing here invents productivity scores.

use chrono::{DateTime, TimeZone, Utc};
use chrono_tz::Tz;
use serde::Serialize;
use serde_json::Value;
use sqlx::Row;
use uuid::Uuid;

use crate::{
    db::Tx,
    error::{ApiError, ApiResult},
};

/// Unified statuses, per the activity contract.
pub const STATUSES: [&str; 7] = ["running", "waiting-approval", "queued", "completed", "failed", "canceled", "unknown"];

pub const SOURCES: [&str; 7] = ["chat", "remote", "schedule", "subagent", "mcp", "capture", "meeting"];

/// runs.status (+ pending approvals) → unified status.
pub fn run_status(status: &str, waiting_approval: bool) -> &'static str {
    match status {
        "queued" => "queued",
        "running" if waiting_approval => "waiting-approval",
        "running" => "running",
        "done" => "completed",
        "failed" => "failed",
        "cancelled" => "canceled",
        _ => "unknown",
    }
}

pub fn mcp_status(status: &str) -> &'static str {
    match status {
        "working" | "cancel_requested" => "running",
        "input_required" => "waiting-approval",
        "completed" => "completed",
        "failed" | "expired" => "failed",
        "cancelled" => "canceled",
        _ => "unknown",
    }
}

pub fn capture_status(state: &str) -> &'static str {
    match state {
        "new" => "queued",
        "processing" => "running",
        "ready" | "routed" => "completed",
        "failed" | "quarantined" => "failed",
        _ => "unknown",
    }
}

pub fn meeting_status(status: &str) -> &'static str {
    match status {
        "live" => "running",
        "stopped" => "completed",
        _ => "unknown",
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct ActivityItem {
    /// Stable dedupe key, e.g. `run:<uuid>`.
    pub id: String,
    pub source: String,
    pub title: String,
    /// One of STATUSES.
    pub status: String,
    /// The raw status of the underlying row (e.g. `quarantined`, `expired`).
    pub source_status: String,
    pub sort_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub ended_at: Option<DateTime<Utc>>,
    pub conversation_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
    pub schedule_id: Option<Uuid>,
    pub meeting_id: Option<Uuid>,
    pub capture_id: Option<Uuid>,
    pub mcp_task_id: Option<Uuid>,
    /// Error or short summary; never secrets.
    pub detail: Option<String>,
}

/// Page cursor: strict (sort_at, id) ordering, so paging never repeats an item.
#[derive(Clone, Copy, Debug)]
pub struct Cursor {
    pub sort_at: DateTime<Utc>,
    pub id: Uuid,
}

pub struct ActivityPage {
    pub items: Vec<ActivityItem>,
    pub next: Option<Cursor>,
}

fn clip(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push('…');
    }
    out
}

/// Merge per-source rows, newest first, then page. `per_source` rows per source
/// must already be cursor-filtered and sorted (sort_at DESC, id DESC).
///
/// Callers fetch limit+1 rows per source: merged.len() > limit proves an older
/// row remains (a source that returned fewer rows than asked is exhausted), so
/// a page that is exactly full never falsely claims to be the last.
fn merge(mut items: Vec<ActivityItem>, limit: usize) -> ActivityPage {
    items.sort_by(|a, b| b.sort_at.cmp(&a.sort_at).then_with(|| b.id.cmp(&a.id)));
    let next = (items.len() > limit).then(|| {
        let last = &items[limit - 1];
        Cursor { sort_at: last.sort_at, id: cursor_uuid(&last.id) }
    });
    items.truncate(limit);
    ActivityPage { items, next }
}

fn cursor_uuid(id: &str) -> Uuid {
    id.rsplit_once(':').and_then(|(_, u)| Uuid::parse_str(u).ok()).unwrap_or_default()
}

pub async fn list_activity(
    tx: &mut Tx,
    before: Option<Cursor>,
    limit: i64,
    source: Option<&str>,
    status: Option<&str>,
) -> ApiResult<ActivityPage> {
    if let Some(s) = status {
        if !STATUSES.contains(&s) {
            return Err(ApiError::BadRequest(format!("status must be one of {}", STATUSES.join(", "))));
        }
    }
    if let Some(s) = source {
        if !SOURCES.contains(&s) {
            return Err(ApiError::BadRequest(format!("source must be one of {}", SOURCES.join(", "))));
        }
    }
    let limit = limit.clamp(1, 200);
    // One extra row per source proves whether older rows remain. Status and
    // run-source are derived in Rust, so filtered queries over-fetch further.
    let probe = limit.saturating_add(1);
    let fetch = if status.is_some() || source.is_some() { probe.saturating_mul(4) } else { probe }.clamp(1, 600);
    let want = |s: &str| source.is_none_or(|f| f == s || (s == "run" && ["chat", "remote", "schedule", "subagent"].contains(&f)));
    let mut items = Vec::new();
    if want("run") {
        items.extend(run_items(tx, before, fetch).await?);
    }
    if want("mcp") {
        items.extend(mcp_items(tx, before, fetch).await?);
    }
    if want("capture") {
        items.extend(capture_items(tx, before, fetch).await?);
    }
    if want("meeting") {
        items.extend(meeting_items(tx, before, fetch).await?);
    }
    // The cursor comes from the unfiltered merge, so it strictly advances even
    // when a filter leaves a sparse page.
    let page = merge(items, limit as usize);
    let mut items = page.items;
    if let Some(s) = source {
        items.retain(|i| i.source == s);
    }
    if let Some(s) = status {
        items.retain(|i| i.status == s);
    }
    Ok(ActivityPage { items, next: page.next })
}

/// One item per run. A run linked from schedule_runs is listed once, as
/// `schedule`; parented runs are `subagent`; runs of an agent-session
/// conversation are `remote`; everything else is `chat`.
async fn run_items(tx: &mut Tx, before: Option<Cursor>, limit: i64) -> ApiResult<Vec<ActivityItem>> {
    let rows = sqlx::query(
        "SELECT r.id, r.status, r.error, r.started_at, r.ended_at, r.conversation_id, r.parent_run_id,
                c.title AS conversation_title, c.origin,
                s.id AS schedule_id, s.name AS schedule_name,
                (a.conversation_id IS NOT NULL) AS remote,
                EXISTS (SELECT 1 FROM approvals ap WHERE ap.run_id = r.id AND ap.decision IS NULL) AS waiting_approval
         FROM runs r
         JOIN conversations c ON c.id = r.conversation_id
         LEFT JOIN schedule_runs sr ON sr.run_id = r.id
         LEFT JOIN schedules s ON s.id = sr.schedule_id
         LEFT JOIN agent_sessions a ON a.conversation_id = r.conversation_id
         WHERE ($1::timestamptz IS NULL OR (r.started_at, r.id) < ($1, $2))
         ORDER BY r.started_at DESC, r.id DESC
         LIMIT $3",
    )
    .bind(before.map(|c| c.sort_at))
    .bind(before.map(|c| c.id).unwrap_or_default())
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let id: Uuid = row.get("id");
        let status: String = row.get("status");
        let waiting: bool = row.get("waiting_approval");
        let schedule_name: Option<String> = row.get("schedule_name");
        let remote: bool = row.get("remote");
        let origin: String = row.get("origin");
        let parented: Option<Uuid> = row.get("parent_run_id");
        let source = if schedule_name.is_some() || origin == "job" {
            "schedule"
        } else if parented.is_some() || origin == "subagent" {
            "subagent"
        } else if remote {
            "remote"
        } else {
            "chat"
        };
        let title = schedule_name
            .or_else(|| row.get::<Option<String>, _>("conversation_title"))
            .unwrap_or_else(|| "Untitled conversation".into());
        out.push(ActivityItem {
            id: format!("run:{id}"),
            source: source.into(),
            title,
            status: run_status(&status, waiting).into(),
            source_status: status,
            sort_at: row.get("started_at"),
            started_at: Some(row.get("started_at")),
            ended_at: row.get("ended_at"),
            conversation_id: Some(row.get("conversation_id")),
            run_id: Some(id),
            schedule_id: row.get("schedule_id"),
            meeting_id: None,
            capture_id: None,
            mcp_task_id: None,
            detail: row.get("error"),
        });
    }
    Ok(out)
}

async fn mcp_items(tx: &mut Tx, before: Option<Cursor>, limit: i64) -> ApiResult<Vec<ActivityItem>> {
    let rows = sqlx::query(
        "SELECT id, server_name, tool_name, status, status_message, error, run_id, conversation_id, created_at, updated_at
         FROM mcp_tasks
         WHERE ($1::timestamptz IS NULL OR (created_at, id) < ($1, $2))
         ORDER BY created_at DESC, id DESC
         LIMIT $3",
    )
    .bind(before.map(|c| c.sort_at))
    .bind(before.map(|c| c.id).unwrap_or_default())
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let id: Uuid = row.get("id");
        let status: String = row.get("status");
        let server: String = row.get("server_name");
        let tool: String = row.get("tool_name");
        let detail: Option<String> = row.get::<Option<String>, _>("error").or_else(|| row.get("status_message"));
        out.push(ActivityItem {
            id: format!("mcp:{id}"),
            source: "mcp".into(),
            title: format!("{tool} on {server}"),
            status: mcp_status(&status).into(),
            source_status: status,
            sort_at: row.get("created_at"),
            started_at: Some(row.get("created_at")),
            ended_at: None,
            conversation_id: Some(row.get("conversation_id")),
            run_id: Some(row.get("run_id")),
            schedule_id: None,
            meeting_id: None,
            capture_id: None,
            mcp_task_id: Some(id),
            detail,
        });
    }
    Ok(out)
}

async fn capture_items(tx: &mut Tx, before: Option<Cursor>, limit: i64) -> ApiResult<Vec<ActivityItem>> {
    let rows = sqlx::query(
        "SELECT id, source, state, summary, content, error, captured_at
         FROM lifeos_captures
         WHERE ($1::timestamptz IS NULL OR (captured_at, id) < ($1, $2))
         ORDER BY captured_at DESC, id DESC
         LIMIT $3",
    )
    .bind(before.map(|c| c.sort_at))
    .bind(before.map(|c| c.id).unwrap_or_default())
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let id: Uuid = row.get("id");
        let state: String = row.get("state");
        let title = row
            .get::<Option<String>, _>("summary")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| clip(row.get::<String, _>("content").trim(), 80));
        out.push(ActivityItem {
            id: format!("capture:{id}"),
            source: "capture".into(),
            title: if title.is_empty() { "Capture".into() } else { title },
            status: capture_status(&state).into(),
            source_status: state,
            sort_at: row.get("captured_at"),
            started_at: Some(row.get("captured_at")),
            ended_at: None,
            conversation_id: None,
            run_id: None,
            schedule_id: None,
            meeting_id: None,
            capture_id: Some(id),
            mcp_task_id: None,
            detail: row.get::<Option<String>, _>("error").or_else(|| Some(format!("via {}", row.get::<String, _>("source")))),
        });
    }
    Ok(out)
}

async fn meeting_items(tx: &mut Tx, before: Option<Cursor>, limit: i64) -> ApiResult<Vec<ActivityItem>> {
    let rows = sqlx::query(
        "SELECT id, title, status, created_at, started_at, stopped_at
         FROM meetings
         WHERE ($1::timestamptz IS NULL OR (coalesce(started_at, created_at), id) < ($1, $2))
         ORDER BY coalesce(started_at, created_at) DESC, id DESC
         LIMIT $3",
    )
    .bind(before.map(|c| c.sort_at))
    .bind(before.map(|c| c.id).unwrap_or_default())
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let id: Uuid = row.get("id");
        let status: String = row.get("status");
        let sort_at: DateTime<Utc> = row.get::<Option<DateTime<Utc>>, _>("started_at").unwrap_or_else(|| row.get("created_at"));
        out.push(ActivityItem {
            id: format!("meeting:{id}"),
            source: "meeting".into(),
            title: row.get("title"),
            status: meeting_status(&status).into(),
            source_status: status,
            sort_at,
            started_at: row.get("started_at"),
            ended_at: row.get("stopped_at"),
            conversation_id: None,
            run_id: None,
            schedule_id: None,
            meeting_id: Some(id),
            capture_id: None,
            mcp_task_id: None,
            detail: None,
        });
    }
    Ok(out)
}

// ---------- monthly recap ----------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Period {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub year: i32,
    pub month: u32,
}

impl Period {
    pub fn label(&self) -> String {
        format!("{:04}-{:02}", self.year, self.month)
    }
}

fn first_of(tz: Tz, year: i32, month: u32) -> DateTime<Utc> {
    tz.with_ymd_and_hms(year, month, 1, 0, 0, 0)
        .single()
        .map(|t| t.with_timezone(&Utc))
        .unwrap_or_else(|| Utc.with_ymd_and_hms(year, month, 1, 0, 0, 0).single().unwrap())
}

/// Explicit boundaries for `month` (YYYY-MM) in `tz`, plus the previous month.
/// The previous month of January is December of the year before.
pub fn month_bounds(month: &str, tz: Option<&str>) -> ApiResult<(Period, Period, Tz)> {
    let (year, month_num) = match month.split_once('-') {
        Some((y, m)) if y.len() == 4 && m.len() == 2 => (
            y.parse::<i32>().ok(),
            m.parse::<u32>().ok().filter(|m| (1..=12).contains(m)),
        ),
        _ => (None, None),
    };
    let (Some(year), Some(month_num)) = (year, month_num) else {
        return Err(ApiError::BadRequest("month must be YYYY-MM".into()));
    };
    let tz: Tz = match tz.map(str::trim).filter(|t| !t.is_empty()) {
        None => Tz::UTC,
        Some(name) => name
            .parse()
            .map_err(|_| ApiError::BadRequest(format!("unknown timezone {name:?}; use an IANA name like Europe/Berlin or UTC")))?,
    };
    let (next_year, next_month) = if month_num == 12 { (year + 1, 1) } else { (year, month_num + 1) };
    let (prev_year, prev_month) = if month_num == 1 { (year - 1, 12) } else { (year, month_num - 1) };
    let current = Period { start: first_of(tz, year, month_num), end: first_of(tz, next_year, next_month), year, month: month_num };
    let (py, pm) = (prev_year, prev_month);
    let previous = Period { start: first_of(tz, py, pm), end: current.start, year: py, month: pm };
    Ok((current, previous, tz))
}

/// Split one message's usage JSON into (measured, estimated, unknown) tokens.
/// New snapshots carry explicit measured/estimated splits; legacy JSON with only
/// prompt/completion/total is honestly "unknown"; missing usage counts nothing.
pub fn usage_split(usage: Option<&Value>) -> (u64, u64, u64) {
    let Some(u) = usage else { return (0, 0, 0) };
    if !u.is_object() {
        return (0, 0, 0);
    }
    let has_split = u.get("measured_tokens").is_some() || u.get("estimated_tokens").is_some();
    if has_split {
        let measured = u["measured_tokens"].as_u64().unwrap_or(0);
        let estimated = u["estimated_tokens"].as_u64().unwrap_or(0);
        return (measured, estimated, 0);
    }
    let total = u["total_tokens"].as_u64().or_else(|| {
        let p = u["prompt_tokens"].as_u64()?;
        let c = u["completion_tokens"].as_u64()?;
        Some(p.saturating_add(c))
    });
    (0, 0, total.unwrap_or(0))
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct RecapTotals {
    pub runs: i64,
    pub runs_by_status: std::collections::BTreeMap<String, i64>,
    pub runs_by_source: std::collections::BTreeMap<String, i64>,
    pub messages_user: i64,
    pub messages_assistant: i64,
    pub tool_calls: i64,
    pub tokens_measured: u64,
    pub tokens_estimated: u64,
    pub tokens_unknown: u64,
    pub messages_without_usage: i64,
    pub elapsed_seconds: f64,
    pub runs_without_elapsed: i64,
    pub meetings: i64,
    pub captures: i64,
    pub mcp_tasks: i64,
}

impl RecapTotals {
    fn bump(map: &mut std::collections::BTreeMap<String, i64>, key: &str) {
        *map.entry(key.into()).or_insert(0) += 1;
    }
}

async fn recap_runs(tx: &mut Tx, p: &Period, t: &mut RecapTotals) -> ApiResult<()> {
    let rows = sqlx::query(
        "SELECT r.status, r.started_at, r.ended_at, r.parent_run_id, c.origin,
                (sr.id IS NOT NULL) AS scheduled,
                (a.conversation_id IS NOT NULL) AS remote,
                EXISTS (SELECT 1 FROM approvals ap WHERE ap.run_id = r.id AND ap.decision IS NULL) AS waiting_approval
         FROM runs r
         JOIN conversations c ON c.id = r.conversation_id
         LEFT JOIN schedule_runs sr ON sr.run_id = r.id
         LEFT JOIN agent_sessions a ON a.conversation_id = r.conversation_id
         WHERE r.started_at >= $1 AND r.started_at < $2",
    )
    .bind(p.start)
    .bind(p.end)
    .fetch_all(&mut **tx)
    .await?;
    for row in rows {
        t.runs += 1;
        let status: String = row.get("status");
        RecapTotals::bump(&mut t.runs_by_status, run_status(&status, row.get("waiting_approval")));
        let scheduled: bool = row.get("scheduled");
        let remote: bool = row.get("remote");
        let origin: String = row.get("origin");
        let source = if scheduled || origin == "job" {
            "schedule"
        } else if row.get::<Option<Uuid>, _>("parent_run_id").is_some() || origin == "subagent" {
            "subagent"
        } else if remote {
            "remote"
        } else {
            "chat"
        };
        RecapTotals::bump(&mut t.runs_by_source, source);
        match row.get::<Option<DateTime<Utc>>, _>("ended_at") {
            Some(end) => t.elapsed_seconds += (end - row.get::<DateTime<Utc>, _>("started_at")).num_milliseconds() as f64 / 1000.0,
            None => t.runs_without_elapsed += 1,
        }
    }
    Ok(())
}

async fn recap_messages(tx: &mut Tx, p: &Period, t: &mut RecapTotals) -> ApiResult<()> {
    let rows = sqlx::query(
        "SELECT role, usage,
                CASE WHEN jsonb_typeof(tool_calls) = 'array' THEN jsonb_array_length(tool_calls) ELSE 0 END AS tools
         FROM messages
         WHERE created_at >= $1 AND created_at < $2 AND role <> 'system'",
    )
    .bind(p.start)
    .bind(p.end)
    .fetch_all(&mut **tx)
    .await?;
    for row in rows {
        let role: String = row.get("role");
        match role.as_str() {
            "user" => t.messages_user += 1,
            "assistant" => {
                t.messages_assistant += 1;
                let usage: Option<Value> = row.get("usage");
                let (measured, estimated, unknown) = usage_split(usage.as_ref());
                t.tokens_measured += measured;
                t.tokens_estimated += estimated;
                t.tokens_unknown += unknown;
                if usage.is_none() {
                    t.messages_without_usage += 1;
                }
            }
            _ => {}
        }
        t.tool_calls += row.get::<i32, _>("tools") as i64;
    }
    Ok(())
}

async fn recap_counts(tx: &mut Tx, p: &Period, t: &mut RecapTotals) -> ApiResult<()> {
    t.mcp_tasks = sqlx::query_scalar("SELECT count(*) FROM mcp_tasks WHERE created_at >= $1 AND created_at < $2")
        .bind(p.start)
        .bind(p.end)
        .fetch_one(&mut **tx)
        .await?;
    t.captures = sqlx::query_scalar("SELECT count(*) FROM lifeos_captures WHERE captured_at >= $1 AND captured_at < $2")
        .bind(p.start)
        .bind(p.end)
        .fetch_one(&mut **tx)
        .await?;
    t.meetings =
        sqlx::query_scalar("SELECT count(*) FROM meetings WHERE coalesce(started_at, created_at) >= $1 AND coalesce(started_at, created_at) < $2")
            .bind(p.start)
            .bind(p.end)
            .fetch_one(&mut **tx)
            .await?;
    Ok(())
}

pub async fn recap_period(tx: &mut Tx, p: &Period) -> ApiResult<RecapTotals> {
    let mut t = RecapTotals::default();
    recap_runs(tx, p, &mut t).await?;
    recap_messages(tx, p, &mut t).await?;
    recap_counts(tx, p, &mut t).await?;
    Ok(t)
}

pub const RECAP_METHOD_NOTES: [&str; 4] = [
    "Runs, messages, tool calls, tokens and elapsed time come from database rows in the period; replayed event streams are not counted.",
    "Token usage is provider-measured when reported, byte-estimated otherwise; legacy usage JSON without that split is reported as unknown.",
    "Scheduled and subagent run usage is counted once, via the usage recorded on their runs; ledger and task rows are never added on top.",
    "Elapsed time sums runs with both start and end timestamps; runs still in flight are counted in runs_without_elapsed.",
];

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use serde_json::json;

    fn bounds(month: &str, tz: Option<&str>) -> (Period, Period) {
        let (c, p, _) = month_bounds(month, tz).unwrap();
        (c, p)
    }

    #[test]
    fn month_boundaries_utc() {
        let (c, p) = bounds("2026-11", None);
        assert_eq!(c.start, Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap());
        assert_eq!(c.end, Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap());
        assert_eq!(p.start, Utc.with_ymd_and_hms(2026, 10, 1, 0, 0, 0).unwrap());
        assert_eq!(p.end, c.start);
    }

    #[test]
    fn month_boundaries_year_wrap() {
        let (c, p) = bounds("2026-01", Some("UTC"));
        assert_eq!(c.label(), "2026-01");
        assert_eq!(p.label(), "2025-12");
        assert_eq!(p.start, Utc.with_ymd_and_hms(2025, 12, 1, 0, 0, 0).unwrap());
        assert_eq!(p.end, Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap());
        let (dec, nov) = bounds("2025-12", None);
        assert_eq!(dec.end, Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap());
        assert_eq!(nov.label(), "2025-11");
    }

    #[test]
    fn month_boundaries_timezone() {
        // November in Europe/Istanbul (UTC+3, no DST) starts at Oct 31 21:00 UTC.
        let (c, p) = bounds("2026-11", Some("Europe/Istanbul"));
        assert_eq!(c.start, Utc.with_ymd_and_hms(2026, 10, 31, 21, 0, 0).unwrap());
        assert_eq!(c.end, Utc.with_ymd_and_hms(2026, 11, 30, 21, 0, 0).unwrap());
        assert_eq!(p.end, c.start);
        // DST gap: March in America/New_York still yields ordered, exclusive bounds.
        let (march, _) = bounds("2026-03", Some("America/New_York"));
        assert!(march.start < march.end);
        assert_eq!(march.start, Utc.with_ymd_and_hms(2026, 3, 1, 5, 0, 0).unwrap());
    }

    #[test]
    fn month_boundaries_rejections() {
        for bad in ["", "2026", "2026-1", "2026-13", "2026-00", "ab-cd", "2026-11-01"] {
            assert!(month_bounds(bad, None).is_err(), "{bad}");
        }
        assert!(month_bounds("2026-11", Some("Mars/Olympus")).is_err());
        assert!(month_bounds("2026-11", Some("utc")).is_ok() == false, "IANA names are case-sensitive");
        assert!(month_bounds("2026-11", Some("UTC")).is_ok());
    }

    #[test]
    fn status_mapping() {
        assert_eq!(run_status("queued", false), "queued");
        assert_eq!(run_status("running", false), "running");
        assert_eq!(run_status("running", true), "waiting-approval");
        assert_eq!(run_status("queued", true), "queued", "approval only matters once running");
        assert_eq!(run_status("done", false), "completed");
        assert_eq!(run_status("failed", false), "failed");
        assert_eq!(run_status("cancelled", false), "canceled");
        assert_eq!(run_status("mystery", false), "unknown");
        assert_eq!(mcp_status("working"), "running");
        assert_eq!(mcp_status("input_required"), "waiting-approval");
        assert_eq!(mcp_status("cancel_requested"), "running");
        assert_eq!(mcp_status("expired"), "failed");
        assert_eq!(mcp_status("unknown"), "unknown");
        assert_eq!(capture_status("new"), "queued");
        assert_eq!(capture_status("processing"), "running");
        assert_eq!(capture_status("routed"), "completed");
        assert_eq!(capture_status("quarantined"), "failed");
        assert_eq!(meeting_status("live"), "running");
        assert_eq!(meeting_status("stopped"), "completed");
        assert_eq!(meeting_status("other"), "unknown");
    }

    #[test]
    fn usage_split_buckets() {
        assert_eq!(usage_split(None), (0, 0, 0));
        // Measured only.
        assert_eq!(
            usage_split(Some(&json!({"prompt_tokens":3,"completion_tokens":4,"total_tokens":7,"measured_tokens":7,"estimated_tokens":0,"estimated":false}))),
            (7, 0, 0)
        );
        // Mixed measured + estimated attempts.
        assert_eq!(
            usage_split(Some(&json!({"total_tokens":17,"measured_tokens":7,"estimated_tokens":10,"estimated":true}))),
            (7, 10, 0)
        );
        // Legacy JSON without the split is honestly unknown.
        assert_eq!(usage_split(Some(&json!({"prompt_tokens":3,"completion_tokens":4,"total_tokens":7}))), (0, 0, 7));
        assert_eq!(usage_split(Some(&json!({"prompt_tokens":3,"completion_tokens":4}))), (0, 0, 7));
        // Malformed usage counts nothing rather than inventing a number.
        assert_eq!(usage_split(Some(&json!({}))), (0, 0, 0));
        assert_eq!(usage_split(Some(&json!("bogus"))), (0, 0, 0));
        assert_eq!(usage_split(Some(&json!({"total_tokens":"7"}))), (0, 0, 0));
    }

    #[test]
    fn merge_paginates_without_repeats() {
        let item = |n: u8, secs: i64| ActivityItem {
            id: format!("run:00000000-0000-7000-8000-0000000000{n:02x}"),
            source: "chat".into(),
            title: n.to_string(),
            status: "completed".into(),
            source_status: "done".into(),
            sort_at: Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, secs as u32).unwrap(),
            started_at: None,
            ended_at: None,
            conversation_id: None,
            run_id: None,
            schedule_id: None,
            meeting_id: None,
            capture_id: None,
            mcp_task_id: None,
            detail: None,
        };
        // Same timestamps across sources: the id tie-break keeps a total order.
        let items = vec![item(1, 5), item(2, 5), item(3, 3), item(4, 1)];
        let page = merge(items, 2);
        assert_eq!(page.items.len(), 2);
        let cursor = page.next.expect("page is full");
        assert_eq!(cursor.sort_at, Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 5).unwrap());
        // The next page strictly continues after the cursor row.
        let rest = vec![item(1, 5), item(2, 5), item(3, 3), item(4, 1)]
            .into_iter()
            .filter(|i| (i.sort_at, cursor_uuid(&i.id)) < (cursor.sort_at, cursor.id))
            .collect::<Vec<_>>();
        let page2 = merge(rest, 2);
        assert_eq!(page2.items.len(), 2);
        assert!(page2.next.is_none());
        let first: Vec<_> = page.items.iter().map(|i| i.id.clone()).collect();
        assert!(page2.items.iter().all(|i| !first.contains(&i.id)));
    }
}
