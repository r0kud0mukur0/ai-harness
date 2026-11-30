//! Autonomy API: schedules, inbox, push devices, subagent listing, ESTOP and budgets.

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    AppState,
    auth::{AdminUser, AuthUser},
    autonomy::{
        self,
        inbox::{self, NewItem},
        scheduler,
        store::{self as astore, NewSchedule, Schedule},
        when::{Kind, When},
    },
    db,
    error::{ApiError, ApiResult},
};

/// `Some(None)` for an explicit `null`, `None` when the field is absent.
fn some<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

fn bad(e: anyhow::Error) -> ApiError {
    ApiError::BadRequest(format!("{e:#}"))
}

fn check_budget(steps: Option<i32>, tokens: Option<i32>, seconds: Option<i32>) -> ApiResult<()> {
    if steps.is_some_and(|v| !(1..=50).contains(&v)) {
        return Err(ApiError::BadRequest("max_steps must be 1-50".into()));
    }
    if tokens.is_some_and(|v| !(100..=2_000_000).contains(&v)) {
        return Err(ApiError::BadRequest("max_tokens must be 100-2000000".into()));
    }
    if seconds.is_some_and(|v| !(10..=86_400).contains(&v)) {
        return Err(ApiError::BadRequest("max_seconds must be 10-86400".into()));
    }
    Ok(())
}

fn schedule_json(s: &Schedule) -> Value {
    let mut v = json!(s);
    let upcoming = s.when().map(|w| w.upcoming(Utc::now(), 5)).unwrap_or_default();
    v["upcoming"] = json!(if s.enabled { upcoming } else { vec![] });
    v
}

// ---------- schedules ----------

pub async fn list_schedules(State(st): State<AppState>, u: AuthUser) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let all = astore::list_schedules(&mut tx).await?;
    tx.commit().await?;
    Ok(Json(json!({ "data": all.iter().map(schedule_json).collect::<Vec<_>>() })))
}

#[derive(Deserialize)]
pub struct CreateSchedule {
    name: String,
    kind: String,
    expr: String,
    tz: Option<String>,
    prompt: String,
    model: Option<String>,
    #[serde(default = "yes")]
    notify: bool,
    #[serde(default = "yes")]
    enabled: bool,
    max_steps: Option<i32>,
    max_tokens: Option<i32>,
    max_seconds: Option<i32>,
}
fn yes() -> bool {
    true
}

pub async fn create_schedule(
    State(st): State<AppState>,
    u: AuthUser,
    Json(b): Json<CreateSchedule>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let name = b.name.trim();
    if name.is_empty() || name.chars().count() > 120 {
        return Err(ApiError::BadRequest("name must be 1-120 characters".into()));
    }
    if b.prompt.trim().is_empty() || b.prompt.len() > 20_000 {
        return Err(ApiError::BadRequest("prompt must be 1-20000 characters".into()));
    }
    check_budget(b.max_steps, b.max_tokens, b.max_seconds)?;
    let kind: Kind = b.kind.parse().map_err(bad)?;
    let tz = b.tz.as_deref().filter(|t| !t.trim().is_empty()).unwrap_or(&st.autonomy.settings.default_tz);
    let when = When::new(kind, &b.expr, tz, Utc::now()).map_err(bad)?;
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let ua = autonomy::user_autonomy(&st.autonomy, &mut tx).await?;
    if astore::count_schedules(&mut tx).await? >= ua.max_schedules as i64 {
        return Err(ApiError::Conflict(format!("you already have the maximum of {} jobs", ua.max_schedules)));
    }
    let mut s = astore::create_schedule(
        &mut tx,
        u.user.id,
        NewSchedule {
            name,
            when: &when,
            prompt: b.prompt.trim(),
            model: b.model.as_deref().filter(|m| !m.is_empty()),
            notify: b.notify,
            max_steps: b.max_steps,
            max_tokens: b.max_tokens,
            max_seconds: b.max_seconds,
            created_via: "user",
        },
    )
    .await?;
    if s.next_run_at.is_none() {
        return Err(ApiError::BadRequest("that schedule never fires in the future".into()));
    }
    if !b.enabled {
        s.enabled = false;
        s = astore::save_schedule(&mut tx, &s).await?;
    }
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(schedule_json(&s))))
}

pub async fn get_schedule(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let s = astore::get_schedule(&mut tx, id).await?;
    let runs = astore::list_schedule_runs(&mut tx, id, 20).await?;
    tx.commit().await?;
    Ok(Json(json!({ "schedule": schedule_json(&s), "runs": runs })))
}

#[derive(Deserialize)]
pub struct PatchSchedule {
    name: Option<String>,
    kind: Option<String>,
    expr: Option<String>,
    tz: Option<String>,
    prompt: Option<String>,
    #[serde(default, deserialize_with = "some")]
    model: Option<Option<String>>,
    enabled: Option<bool>,
    notify: Option<bool>,
    #[serde(default, deserialize_with = "some")]
    max_steps: Option<Option<i32>>,
    #[serde(default, deserialize_with = "some")]
    max_tokens: Option<Option<i32>>,
    #[serde(default, deserialize_with = "some")]
    max_seconds: Option<Option<i32>>,
}

pub async fn patch_schedule(
    State(st): State<AppState>,
    u: AuthUser,
    Path(id): Path<Uuid>,
    Json(b): Json<PatchSchedule>,
) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let mut s = astore::get_schedule(&mut tx, id).await?;
    if let Some(n) = b.name.as_deref().map(str::trim) {
        if n.is_empty() || n.chars().count() > 120 {
            return Err(ApiError::BadRequest("name must be 1-120 characters".into()));
        }
        s.name = n.to_string();
    }
    if let Some(p) = b.prompt.as_deref().map(str::trim) {
        if p.is_empty() || p.len() > 20_000 {
            return Err(ApiError::BadRequest("prompt must be 1-20000 characters".into()));
        }
        s.prompt = p.to_string();
    }
    let timing_changed = b.kind.is_some() || b.expr.is_some() || b.tz.is_some();
    if let Some(k) = b.kind {
        s.kind = k.trim().to_string();
    }
    if let Some(e) = b.expr {
        s.expr = e.trim().to_string();
    }
    if let Some(t) = b.tz {
        s.tz = t.trim().to_string();
    }
    if timing_changed {
        // Re-anchor intervals and RRULEs at the edit.
        let w = When::new(s.kind.parse().map_err(bad)?, &s.expr, &s.tz, Utc::now()).map_err(bad)?;
        s.created_at = w.anchor;
        sqlx::query("UPDATE schedules SET created_at = $2 WHERE id = $1").bind(id).bind(w.anchor).execute(&mut *tx).await?;
    }
    if let Some(m) = b.model {
        s.model = m.filter(|m| !m.is_empty());
    }
    if let Some(e) = b.enabled {
        s.enabled = e;
        if e {
            s.failure_streak = 0;
        }
    }
    if let Some(n) = b.notify {
        s.notify = n;
    }
    if let Some(v) = b.max_steps {
        s.max_steps = v;
    }
    if let Some(v) = b.max_tokens {
        s.max_tokens = v;
    }
    if let Some(v) = b.max_seconds {
        s.max_seconds = v;
    }
    check_budget(s.max_steps, s.max_tokens, s.max_seconds)?;
    let s = astore::save_schedule(&mut tx, &s).await?;
    tx.commit().await?;
    Ok(Json(schedule_json(&s)))
}

pub async fn delete_schedule(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let gone = astore::delete_schedule(&mut tx, id).await?;
    tx.commit().await?;
    if gone { Ok(StatusCode::NO_CONTENT) } else { Err(ApiError::NotFound) }
}

/// Run a job now (outside its schedule). Budgets and ESTOP still apply.
pub async fn run_schedule(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<(StatusCode, Json<Value>)> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let s = astore::get_schedule(&mut tx, id).await?;
    tx.commit().await?;
    let l = scheduler::launch(&st, s, "manual").await?;
    if l.status == "started" {
        return Ok((StatusCode::ACCEPTED, Json(json!(l))));
    }
    // Skipped (paused, over budget, still running): the launch fields plus the usual error
    // envelope, so clients that only read `error.message` show the reason.
    let mut v = json!(l);
    v["error"] = json!({ "code": "skipped", "message": l.reason.clone().unwrap_or_else(|| "skipped".into()) });
    Ok((StatusCode::CONFLICT, Json(v)))
}

#[derive(Deserialize)]
pub struct Limit {
    limit: Option<i64>,
}

pub async fn schedule_runs(
    State(st): State<AppState>,
    u: AuthUser,
    Path(id): Path<Uuid>,
    Query(q): Query<Limit>,
) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    astore::get_schedule(&mut tx, id).await?;
    let runs = astore::list_schedule_runs(&mut tx, id, q.limit.unwrap_or(50).clamp(1, 200)).await?;
    tx.commit().await?;
    Ok(Json(json!({ "data": runs })))
}

#[derive(Deserialize)]
pub struct Preview {
    kind: String,
    expr: String,
    tz: Option<String>,
}

/// Validate a schedule and show its next fire times.
pub async fn preview_schedule(State(st): State<AppState>, _u: AuthUser, Json(b): Json<Preview>) -> ApiResult<Json<Value>> {
    let tz = b.tz.as_deref().filter(|t| !t.trim().is_empty()).unwrap_or(&st.autonomy.settings.default_tz);
    let w = When::new(b.kind.parse().map_err(bad)?, &b.expr, tz, Utc::now()).map_err(bad)?;
    let next = w.upcoming(Utc::now(), 5);
    let local: Vec<String> = next.iter().map(|t| t.with_timezone(&w.tz).format("%a %Y-%m-%d %H:%M %Z").to_string()).collect();
    Ok(Json(json!({ "next": next, "next_local": local, "tz": w.tz.name() })))
}

// ---------- inbox ----------

#[derive(Deserialize)]
pub struct InboxQuery {
    #[serde(default)]
    unread: bool,
    before: Option<DateTime<Utc>>,
    limit: Option<i64>,
}

pub async fn list_inbox(State(st): State<AppState>, u: AuthUser, Query(q): Query<InboxQuery>) -> ApiResult<Json<Value>> {
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let items = inbox::list(&mut tx, q.unread, q.before, limit).await?;
    let unread = inbox::unread_count(&mut tx).await?;
    tx.commit().await?;
    let next = (items.len() as i64 == limit).then(|| items.last().map(|i| i.created_at)).flatten();
    Ok(Json(json!({ "data": items, "unread_count": unread, "next_before": next })))
}

#[derive(Deserialize)]
pub struct PatchInbox {
    read: bool,
}

pub async fn patch_inbox(
    State(st): State<AppState>,
    u: AuthUser,
    Path(id): Path<Uuid>,
    Json(b): Json<PatchInbox>,
) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    if !inbox::mark_read(&mut tx, id, b.read).await? {
        return Err(ApiError::NotFound);
    }
    let item = inbox::get(&mut tx, id).await?;
    let unread = inbox::unread_count(&mut tx).await?;
    tx.commit().await?;
    Ok(Json(json!({ "item": item, "unread_count": unread })))
}

pub async fn read_all_inbox(State(st): State<AppState>, u: AuthUser) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let n = inbox::mark_all_read(&mut tx).await?;
    tx.commit().await?;
    Ok(Json(json!({ "marked": n, "unread_count": 0 })))
}

pub async fn delete_inbox(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let gone = inbox::delete(&mut tx, id).await?;
    tx.commit().await?;
    if gone { Ok(StatusCode::NO_CONTENT) } else { Err(ApiError::NotFound) }
}

// ---------- devices ----------

pub async fn list_devices(State(st): State<AppState>, u: AuthUser) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let d = astore::list_devices(&mut tx).await?;
    tx.commit().await?;
    Ok(Json(json!({ "data": d, "push_configured": st.autonomy.apns.is_some() })))
}

#[derive(Deserialize)]
pub struct RegisterDevice {
    token: String,
    environment: String,
    bundle_id: Option<String>,
    label: Option<String>,
    #[serde(default)]
    platform: Option<String>,
}

pub async fn register_device(
    State(st): State<AppState>,
    u: AuthUser,
    Json(b): Json<RegisterDevice>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let token = b.token.trim().to_ascii_lowercase();
    if token.len() < 32 || token.len() > 200 || !token.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(ApiError::BadRequest("token must be the APNs device token in hex".into()));
    }
    if b.environment != "sandbox" && b.environment != "production" {
        return Err(ApiError::BadRequest("environment must be sandbox or production".into()));
    }
    if b.platform.as_deref().is_some_and(|p| p != "ios") {
        return Err(ApiError::BadRequest("platform must be ios".into()));
    }
    let bundle = b.bundle_id.as_deref().map(str::trim).filter(|v| !v.is_empty()).unwrap_or(autonomy::apns::DEFAULT_TOPIC);
    let label: String = b.label.as_deref().unwrap_or("").trim().chars().take(80).collect();
    // The token may have belonged to another account on this phone before.
    let mut sys = db::system_tx(&st.db).await?;
    astore::system_release_token(&mut sys, &token, u.user.id).await?;
    sys.commit().await?;
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let d = astore::upsert_device(&mut tx, u.user.id, &token, &b.environment, bundle, &label).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(json!(d))))
}

pub async fn delete_device(State(st): State<AppState>, u: AuthUser, Path(key): Path<String>) -> ApiResult<StatusCode> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let gone = astore::delete_device(&mut tx, key.trim()).await?;
    tx.commit().await?;
    if gone { Ok(StatusCode::NO_CONTENT) } else { Err(ApiError::NotFound) }
}

/// Put a test item in the inbox and push it to this user's devices synchronously.
pub async fn test_push(State(st): State<AppState>, u: AuthUser) -> ApiResult<Json<Value>> {
    let item = inbox::deliver(
        &st,
        u.user.id,
        NewItem { kind: "notice", title: "Test notification", body: "Push from Harness works.", conversation_id: None, run_id: None, schedule_id: None },
        false,
    )
    .await?;
    let (sent, failed) = inbox::push_item(&st, u.user.id, &item, None).await?;
    Ok(Json(json!({ "item": item, "sent": sent, "failed": failed, "push_configured": st.autonomy.apns.is_some() })))
}

// ---------- subagents ----------

pub async fn run_children(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let c = astore::child_runs(&mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(json!({ "data": c })))
}

/// Subagents of the run that wrote this assistant message.
pub async fn message_subagents(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let run: Option<Uuid> = sqlx::query_scalar("SELECT id FROM runs WHERE assistant_message_id = $1").bind(id).fetch_optional(&mut *tx).await?;
    let c = match run {
        Some(r) => astore::child_runs(&mut tx, r).await?,
        None => vec![],
    };
    tx.commit().await?;
    Ok(Json(json!({ "run_id": run, "data": c })))
}

// ---------- ESTOP and budgets ----------

async fn status_json(st: &AppState, user: Uuid) -> ApiResult<Value> {
    let mut tx = db::tenant_tx(&st.db, user).await?;
    let ua = autonomy::user_autonomy(&st.autonomy, &mut tx).await?;
    tx.commit().await?;
    let s = &st.autonomy.settings;
    Ok(json!({
        "autonomy": ua,
        "active_runs": st.runs.active_count(user),
        "push_configured": st.autonomy.apns.is_some(),
        "defaults": { "job": { "max_steps": s.job.max_steps, "max_tokens": s.job.max_tokens, "max_seconds": s.job.max_seconds },
                      "subagent": { "max_steps": s.subagent.max_steps, "max_tokens": s.subagent.max_tokens,
                                    "max_seconds": s.subagent.max_seconds, "parallel": s.subagent_parallel },
                      "tz": s.default_tz },
    }))
}

pub async fn autonomy_status(State(st): State<AppState>, u: AuthUser) -> ApiResult<Json<Value>> {
    Ok(Json(status_json(&st, u.user.id).await?))
}

#[derive(Deserialize)]
pub struct Estop {
    action: String,
}

async fn kill_user(st: &AppState, user: Uuid) {
    st.runs.cancel_all(user);
    if let Some(sb) = &st.sandboxes {
        if let Err(e) = sb.stop_for(user).await {
            tracing::warn!(%user, error = format!("{e:#}"), "ESTOP: stopping sandbox failed");
        }
    }
}

/// `pause` blocks new unattended work (jobs, subagents); `resume` lifts it;
/// `kill` pauses, cancels every in-flight run of the user (chat included) and stops the sandbox.
pub async fn estop(State(st): State<AppState>, u: AuthUser, Json(b): Json<Estop>) -> ApiResult<Json<Value>> {
    let paused = match b.action.as_str() {
        "pause" | "kill" => true,
        "resume" => false,
        _ => return Err(ApiError::BadRequest("action must be pause, resume or kill".into())),
    };
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    astore::set_paused(&mut tx, u.user.id, paused).await?;
    tx.commit().await?;
    if b.action == "kill" {
        kill_user(&st, u.user.id).await;
    }
    tracing::warn!(user = %u.user.id, action = %b.action, "user ESTOP");
    Ok(Json(status_json(&st, u.user.id).await?))
}

/// Server-wide ESTOP (admin).
pub async fn admin_estop(State(st): State<AppState>, a: AdminUser, Json(b): Json<Estop>) -> ApiResult<Json<Value>> {
    let paused = match b.action.as_str() {
        "pause" | "kill" => true,
        "resume" => false,
        _ => return Err(ApiError::BadRequest("action must be pause, resume or kill".into())),
    };
    st.autonomy.set_global_pause(&st.db, paused, a.0.user.id).await?;
    let mut cancelled = 0;
    if b.action == "kill" {
        cancelled = st.runs.cancel_everything();
        if let Some(sb) = &st.sandboxes {
            sb.stop_all().await;
        }
    }
    tracing::warn!(admin = %a.0.user.id, action = %b.action, cancelled, "global ESTOP");
    Ok(Json(json!({ "global_paused": paused, "cancelled_runs": cancelled })))
}

pub async fn admin_get_autonomy(State(st): State<AppState>, _a: AdminUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    Ok(Json(status_json(&st, id).await?))
}

#[derive(Deserialize)]
pub struct AdminAutonomy {
    paused: Option<bool>,
    #[serde(default, deserialize_with = "some")]
    daily_tokens: Option<Option<i64>>,
    #[serde(default, deserialize_with = "some")]
    daily_runs: Option<Option<i32>>,
    #[serde(default, deserialize_with = "some")]
    max_schedules: Option<Option<i32>>,
}

pub async fn admin_patch_autonomy(
    State(st): State<AppState>,
    _a: AdminUser,
    Path(id): Path<Uuid>,
    Json(b): Json<AdminAutonomy>,
) -> ApiResult<Json<Value>> {
    let neg = b.daily_tokens.flatten().is_some_and(|v| v < 0)
        || b.daily_runs.flatten().is_some_and(|v| v < 0)
        || b.max_schedules.flatten().is_some_and(|v| v < 0);
    if neg {
        return Err(ApiError::BadRequest("limits cannot be negative".into()));
    }
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users WHERE id = $1)").bind(id).fetch_one(&st.db).await?;
    if !exists {
        return Err(ApiError::NotFound);
    }
    let mut tx = db::system_tx(&st.db).await?;
    astore::system_set_limits(&mut tx, id, b.daily_tokens, b.daily_runs, b.max_schedules).await?;
    if let Some(p) = b.paused {
        astore::system_set_paused(&mut tx, id, p).await?;
    }
    tx.commit().await?;
    Ok(Json(status_json(&st, id).await?))
}
