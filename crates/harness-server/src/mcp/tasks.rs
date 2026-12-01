use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, anyhow, bail};
use chrono::{DateTime, Utc};
use rmcp::{
    RoleClient,
    model::{
        CancelTaskParams, CreateTaskResult, DetailedTask, ErrorCode, GetTaskParams, InputRequest,
        InputResponses, ProgressNotificationParam, TaskPayload, TaskStatus, UpdateTaskParams,
    },
    service::{RunningService, ServiceError},
};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{AppState, accounts, db, sandbox_cfg::sandbox_allowed};

use super::{CallContext, ServerRow, elicitation, skills};

const MAX_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);
const POLL_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RESULT_BYTES: usize = 64 * 1024;
const MAX_PREVIEW_CHARS: usize = 4_000;
const MAX_INPUT_ROUNDS: usize = 8;
const MAX_POLLERS: usize = 32;
const RECOVERY_BATCH: i64 = 64;

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct TaskRow {
    pub id: Uuid,
    pub owner_id: Uuid,
    pub server_id: Uuid,
    pub server_name: String,
    pub run_id: Uuid,
    pub conversation_id: Uuid,
    pub provider_task_id: String,
    pub tool_name: String,
    pub status: String,
    pub status_message: Option<String>,
    pub progress: Option<Value>,
    pub result: Option<Value>,
    pub result_preview: Option<String>,
    pub result_truncated: bool,
    pub files_enabled: bool,
    pub files_download_started: bool,
    pub error: Option<String>,
    pub poll_interval_ms: i32,
    pub provider_created_at: Option<String>,
    pub provider_updated_at: Option<String>,
    pub expires_at: DateTime<Utc>,
    pub cancel_requested_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const COLS: &str = "id, owner_id, server_id, server_name, run_id, conversation_id, provider_task_id, tool_name, status, status_message, progress, result, result_preview, result_truncated, files_enabled, files_download_started, error, poll_interval_ms, provider_created_at, provider_updated_at, expires_at, cancel_requested_at, created_at, updated_at";
const ACTIVE: &str = "('working', 'input_required', 'cancel_requested')";

impl TaskRow {
    pub fn view(&self) -> Value {
        json!({
            "id": self.id,
            "task_id": self.provider_task_id,
            "owner_id": self.owner_id,
            "server_id": self.server_id,
            "server_name": self.server_name,
            "origin": { "kind": "remote_mcp", "server_id": self.server_id, "name": self.server_name },
            "untrusted": true,
            "authority": "external_untrusted_guidance",
            "run_id": self.run_id,
            "conversation_id": self.conversation_id,
            "tool_name": self.tool_name,
            "status": self.status,
            "status_message": self.status_message,
            "progress": self.progress,
            "result_preview": self.result_preview,
            "result_truncated": self.result_truncated,
            "error": self.error,
            "poll_interval_ms": self.poll_interval_ms,
            "provider_created_at": self.provider_created_at,
            "provider_updated_at": self.provider_updated_at,
            "expires_at": self.expires_at,
            "cancel_requested": self.cancel_requested_at.is_some(),
            "created_at": self.created_at,
            "updated_at": self.updated_at,
        })
    }

    pub fn result_view(&self) -> Value {
        json!({
            "id": self.id,
            "task_id": self.provider_task_id,
            "status": self.status,
            "origin": { "kind": "remote_mcp", "server_id": self.server_id, "name": self.server_name },
            "untrusted": true,
            "authority": "external_untrusted_guidance",
            "result": self.result,
            "result_preview": self.result_preview,
            "result_truncated": self.result_truncated,
            "error": self.error,
            "updated_at": self.updated_at,
        })
    }

    fn active(&self) -> bool {
        matches!(
            self.status.as_str(),
            "working" | "input_required" | "cancel_requested"
        )
    }

    fn context(&self, cancel: CancellationToken) -> CallContext {
        CallContext {
            owner: self.owner_id,
            run_id: self.run_id,
            conversation_id: self.conversation_id,
            cancel,
        }
    }
}

#[derive(Default)]
pub struct Pollers {
    tokens: Mutex<HashMap<Uuid, Arc<PollerControl>>>,
    recovering: AtomicBool,
    #[cfg(test)]
    recovery_owner: Mutex<Option<Uuid>>,
}

#[derive(Default)]
struct PollerControl {
    stop: CancellationToken,
    wake: Notify,
}

struct PollerSlot {
    state: AppState,
    id: Uuid,
}

impl Drop for PollerSlot {
    fn drop(&mut self) {
        self.state.sbx.mcp.tasks.remove(self.id);
    }
}

impl Pollers {
    #[cfg(test)]
    pub(super) fn restrict_recovery_to(&self, owner: Uuid) {
        *self.recovery_owner.lock().unwrap() = Some(owner);
    }

    fn insert(&self, id: Uuid) -> Option<Arc<PollerControl>> {
        let mut tokens = self.tokens.lock().unwrap();
        if tokens.contains_key(&id) || tokens.len() >= MAX_POLLERS {
            return None;
        }
        let token = Arc::new(PollerControl::default());
        tokens.insert(id, token.clone());
        Some(token)
    }

    fn remove(&self, id: Uuid) {
        self.tokens.lock().unwrap().remove(&id);
    }

    fn cancel(&self, id: Uuid) {
        if let Some(token) = self.tokens.lock().unwrap().get(&id) {
            token.wake.notify_one();
        }
    }

    fn stop(&self, id: Uuid) {
        if let Some(token) = self.tokens.lock().unwrap().get(&id) {
            token.stop.cancel();
        }
    }
}

pub async fn get(st: &AppState, owner: Uuid, id: Uuid) -> Result<TaskRow, sqlx::Error> {
    let mut tx = db::tenant_tx(&st.db, owner).await?;
    let row = sqlx::query_as(&format!("SELECT {COLS} FROM mcp_tasks WHERE id = $1"))
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
    tx.commit().await?;
    row.ok_or(sqlx::Error::RowNotFound)
}

pub async fn list(
    st: &AppState,
    owner: Uuid,
    limit: i64,
    before: Option<DateTime<Utc>>,
    before_id: Option<Uuid>,
) -> Result<Vec<TaskRow>, sqlx::Error> {
    let mut tx = db::tenant_tx(&st.db, owner).await?;
    let rows = sqlx::query_as(&format!(
        "SELECT {COLS} FROM mcp_tasks WHERE ($1::timestamptz IS NULL OR updated_at < $1 OR (updated_at = $1 AND id < $3::uuid)) ORDER BY updated_at DESC, id DESC LIMIT $2"
    ))
    .bind(before)
    .bind(limit.clamp(1, 100))
    .bind(before_id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(rows)
}

pub fn next_cursor(rows: &[TaskRow]) -> Value {
    rows.last()
        .map(|row| json!({"before":row.updated_at,"before_id":row.id}))
        .unwrap_or(Value::Null)
}

/// The task row is durable before its id is returned to the model or any client.
pub async fn start(
    st: &AppState,
    call: &CallContext,
    server: &ServerRow,
    created: CreateTaskResult,
    tool_name: &str,
    svc: RunningService<RoleClient, super::CallHandler>,
    files_enabled: bool,
) -> anyhow::Result<TaskRow> {
    let task = created.task;
    if task.task_id.is_empty()
        || task.task_id.len() > 512
        || task.task_id.chars().any(char::is_control)
    {
        bail!("provider returned an invalid task id");
    }
    let now = Utc::now();
    let provider_created = DateTime::parse_from_rfc3339(&task.created_at)
        .ok()
        .map(|v| v.with_timezone(&Utc))
        .unwrap_or(now);
    let provider_expiry = task.ttl_ms.and_then(|ttl| {
        provider_created.checked_add_signed(chrono::Duration::milliseconds(
            ttl.min(i64::MAX as u64) as i64,
        ))
    });
    let local_expiry = now + chrono::Duration::from_std(MAX_LIFETIME).unwrap();
    let expires = provider_expiry
        .map(|v| v.min(local_expiry))
        .unwrap_or(local_expiry);
    let id = db::new_id();
    // The creation response has no payload; fetch even an already-finished task.
    let status = if task.status.is_terminal() {
        "working"
    } else {
        local_status(task.status, false)
    };
    let mut tx = db::tenant_tx(&st.db, call.owner).await?;
    let row: TaskRow = sqlx::query_as(&format!(
        "INSERT INTO mcp_tasks
         (id, owner_id, server_id, server_name, run_id, conversation_id, provider_task_id, tool_name, status, status_message,
          poll_interval_ms, provider_created_at, provider_updated_at, expires_at, files_enabled)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)
         RETURNING {COLS}"
    ))
    .bind(id)
    .bind(call.owner)
    .bind(server.id)
    .bind(&server.name)
    .bind(call.run_id)
    .bind(call.conversation_id)
    .bind(&task.task_id)
    .bind(tool_name)
    .bind(status)
    .bind((!files_enabled).then_some(task.status_message.as_deref()).flatten().map(|s| s.chars().take(MAX_PREVIEW_CHARS).collect::<String>()))
    .bind(poll_ms(task.poll_interval_ms) as i32)
    .bind(task.created_at.chars().take(128).collect::<String>())
    .bind(task.last_updated_at.chars().take(128).collect::<String>())
    .bind(expires)
    .bind(files_enabled)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    publish(st, &row);
    spawn(st.clone(), row.clone(), Some(svc));
    recover(st.clone()).await;
    Ok(row)
}

fn spawn(st: AppState, row: TaskRow, svc: Option<RunningService<RoleClient, super::CallHandler>>) {
    if !row.active() {
        return;
    }
    let Some(control) = st.sbx.mcp.tasks.insert(row.id) else {
        return;
    };
    if let Some(svc) = &svc {
        svc.service().bind_task(row.id);
        svc.service()
            .file_call
            .store(row.files_enabled, Ordering::Relaxed);
    }
    let id = row.id;
    tokio::spawn(async move {
        let _slot = PollerSlot {
            state: st.clone(),
            id,
        };
        poll(st.clone(), row, svc, control).await;
    });
}

/// One bounded, resumable scan also admits rows persisted while all slots were full.
pub async fn recover(st: AppState) {
    if st.sbx.mcp.tasks.recovering.swap(true, Ordering::AcqRel) {
        return;
    }
    tokio::spawn(async move {
        let mut after = None;
        loop {
            match tokio::time::timeout(POLL_TIMEOUT, recovery_page(&st, after)).await {
                Ok(Ok(rows)) => {
                    after = rows.last().map(|row| row.id);
                    for row in rows {
                        if row.expires_at <= Utc::now() {
                            let _ = tokio::time::timeout(
                                Duration::from_secs(5),
                                mark(
                                    &st,
                                    &row,
                                    "expired",
                                    Some("task lifetime expired before admission"),
                                    None,
                                    None,
                                ),
                            )
                            .await;
                            let _ = tokio::time::timeout(
                                Duration::from_secs(5),
                                elicitation::cancel_task(&st, &row),
                            )
                            .await;
                        } else {
                            spawn(st.clone(), row, None);
                        }
                    }
                }
                Ok(Err(error)) => tracing::error!(%error, "recovering MCP task pollers failed"),
                Err(_) => tracing::warn!("MCP recovery query timed out"),
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    });
}

pub(super) async fn recovery_page(
    st: &AppState,
    after: Option<Uuid>,
) -> sqlx::Result<Vec<TaskRow>> {
    #[cfg(test)]
    let mut tx = {
        let owner = *st.sbx.mcp.tasks.recovery_owner.lock().unwrap();
        match owner {
            Some(owner) => db::tenant_tx(&st.db, owner).await?,
            None => db::system_tx(&st.db).await?,
        }
    };
    #[cfg(not(test))]
    let mut tx = db::system_tx(&st.db).await?;
    let rows = sqlx::query_as(&format!(
        "SELECT {COLS} FROM mcp_tasks WHERE status IN {ACTIVE} AND ($1::uuid IS NULL OR id > $1) ORDER BY id LIMIT $2"
    )).bind(after).bind(RECOVERY_BATCH).fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(rows)
}

fn remaining(row: &TaskRow) -> Duration {
    (row.expires_at - Utc::now()).to_std().unwrap_or_default()
}

async fn poll(
    st: AppState,
    mut row: TaskRow,
    mut svc: Option<RunningService<RoleClient, super::CallHandler>>,
    control: Arc<PollerControl>,
) {
    let mut cancel_sent = false;
    loop {
        // Cancellation requests are durable state; a wakeup never means terminal.
        let fresh = tokio::select! {
            biased;
            _ = control.stop.cancelled() => break,
            result = tokio::time::timeout(POLL_TIMEOUT.min(remaining(&row)), get(&st, row.owner_id, row.id)) => result,
        };
        row = match fresh {
            Ok(Ok(row)) => row,
            _ => break,
        };
        if !row.active() {
            break;
        }
        if remaining(&row).is_zero() {
            let _ = tokio::time::timeout(
                Duration::from_secs(5),
                mark(
                    &st,
                    &row,
                    "expired",
                    Some("task lifetime expired"),
                    None,
                    None,
                ),
            )
            .await;
            break;
        }
        let lifetime = remaining(&row);
        let step = tokio::select! {
            biased;
            _ = control.stop.cancelled() => break,
            _ = control.wake.notified() => continue,
            _ = tokio::time::sleep(lifetime) => {
                let _ = tokio::time::timeout(Duration::from_secs(5), mark(&st, &row, "expired", Some("task lifetime expired"), None, None)).await;
                break;
            }
            result = poll_step(&st, &mut row, &mut svc, &control.stop, &mut cancel_sent) => result,
        };
        match step {
            Ok(true) => break,
            Ok(false) => {}
            Err(_) => {
                if svc.as_ref().is_some_and(|s| s.is_closed()) {
                    svc = None;
                }
                if !matches!(
                    tokio::time::timeout(
                        POLL_TIMEOUT.min(remaining(&row)),
                        record_error(
                            &st,
                            &row,
                            "task polling failed; response unavailable or invalid; checking again"
                                .into()
                        )
                    )
                    .await,
                    Ok(Ok(_))
                ) {
                    break;
                }
            }
        }
        tokio::select! {
            _ = control.stop.cancelled() => break,
            _ = control.wake.notified() => {},
            _ = tokio::time::sleep(Duration::from_millis(row.poll_interval_ms.clamp(1_000, 30_000) as u64).min(remaining(&row))) => {},
        }
    }
    let _ = tokio::time::timeout(Duration::from_secs(5), elicitation::cancel_task(&st, &row)).await;
    if let Some(mut svc) = svc {
        // No new connection on revocation, and no wait beyond the remaining lifetime.
        if control.stop.is_cancelled() && !remaining(&row).is_zero() {
            let _ = tokio::time::timeout(
                remaining(&row).min(Duration::from_secs(10)),
                cancel_remote(&svc, &row),
            )
            .await;
        }
        let _ = svc.close_with_timeout(Duration::from_secs(1)).await;
    }
}

async fn poll_step(
    st: &AppState,
    row: &mut TaskRow,
    svc: &mut Option<RunningService<RoleClient, super::CallHandler>>,
    stop: &CancellationToken,
    cancel_sent: &mut bool,
) -> anyhow::Result<bool> {
    let server = match access(st, row).await {
        Ok(server) => server,
        Err(reason) => {
            if let Some(service) = svc.as_ref() {
                let _ = tokio::time::timeout(Duration::from_secs(10), cancel_remote(service, row))
                    .await;
            }
            *row = mark(st, row, "unknown", Some(&reason.to_string()), None, None).await?;
            return Ok(true);
        }
    };
    if svc.as_ref().is_none_or(|service| service.is_closed()) {
        *svc = None;
        *cancel_sent = false;
        let connected = tokio::time::timeout(
            POLL_TIMEOUT,
            super::connect_for_call(st, &row.context(stop.clone()), &server),
        )
        .await??;
        connected.service().bind_task(row.id);
        connected
            .service()
            .file_call
            .store(row.files_enabled, Ordering::Relaxed);
        *svc = Some(connected);
    }
    let service = svc.as_ref().expect("connected above");
    if row.files_enabled && super::files::negotiated(st, service.peer_info().as_deref()).is_none() {
        *row = mark(
            st,
            row,
            "unknown",
            Some("file capability is no longer available; local handling stopped"),
            None,
            None,
        )
        .await?;
        return Ok(true);
    }
    if row.cancel_requested_at.is_some() && !*cancel_sent {
        if !matches!(
            tokio::time::timeout(Duration::from_secs(10), cancel_remote(service, row)).await,
            Ok(Ok(()))
        ) {
            record_error(
                st,
                row,
                "remote cancellation was not acknowledged; still checking task status".into(),
            )
            .await?;
        }
        *cancel_sent = true;
    }
    let mut detailed = match tokio::time::timeout(POLL_TIMEOUT, async {
        let request = rmcp::model::ClientRequest::GetTaskRequest(rmcp::model::GetTaskRequest::new(
            GetTaskParams::new(&row.provider_task_id),
        ));
        let response = service
            .send_request_with_option(
                request,
                rmcp::service::PeerRequestOptions::no_options()
                    .with_meta(super::files::metadata(row.files_enabled)),
            )
            .await?
            .await_response()
            .await?;
        match response {
            rmcp::model::ServerResult::GetTaskResult(result) => Ok(result),
            _ => Err(ServiceError::UnexpectedResponse),
        }
    })
    .await?
    {
        Ok(result) => result.task,
        Err(ServiceError::McpError(error))
            if matches!(
                error.code,
                ErrorCode::METHOD_NOT_FOUND | ErrorCode::INVALID_PARAMS
            ) =>
        {
            *row = mark(
                st,
                row,
                "unknown",
                Some("provider no longer has this task or does not support tasks"),
                None,
                None,
            )
            .await?;
            return Ok(true);
        }
        Err(error) => return Err(error.into()),
    };
    if detailed.task.task_id != row.provider_task_id {
        *row = mark(
            st,
            row,
            "unknown",
            Some("provider returned a mismatched task id"),
            None,
            None,
        )
        .await?;
        return Ok(true);
    }
    if let TaskPayload::Completed { result } = &mut detailed.payload {
        let raw = Value::Object(result.clone());
        if row.files_enabled || raw["_meta"].get(super::files::EXTENSION).is_some() {
            if row.cancel_requested_at.is_some() {
                *row = mark(
                    st,
                    row,
                    "cancelled",
                    Some("task was cancelled before file delivery"),
                    None,
                    None,
                )
                .await?;
                return Ok(true);
            }
            // A transfer is attempted once, including after crash/reconnect. Unknown completion
            // never causes a new download (or a fresh tools/call).
            let mut tx = db::tenant_tx(&st.db, row.owner_id).await?;
            let claimed=sqlx::query("UPDATE mcp_tasks SET files_download_started=true WHERE id=$1 AND NOT files_download_started AND cancel_requested_at IS NULL AND status IN ('working','input_required')")
                .bind(row.id).execute(&mut *tx).await?.rows_affected()==1;
            tx.commit().await?;
            if !claimed || row.files_download_started {
                *row = mark(
                    st,
                    row,
                    "unknown",
                    Some("file delivery was already attempted; it was not retried"),
                    None,
                    None,
                )
                .await?;
                return Ok(true);
            }
            let delivered = tokio::time::timeout(
                remaining(row).min(super::CALL_TIMEOUT),
                super::files::complete(
                    st,
                    &row.context(stop.clone()),
                    &server,
                    row.files_enabled,
                    true,
                    service.service().authorization().as_deref(),
                    raw,
                ),
            )
            .await;
            match delivered {
                Ok(Ok(value)) => *result = value.as_object().unwrap().clone(),
                _ => {
                    *row = mark(
                        st,
                        row,
                        "failed",
                        Some("MCP file delivery failed or was interrupted; it was not retried"),
                        None,
                        None,
                    )
                    .await?;
                    return Ok(true);
                }
            }
        }
    }
    *row = apply(st, row, &detailed).await?;
    if !row.active() {
        return Ok(true);
    }
    if row.cancel_requested_at.is_none() {
        if let TaskPayload::InputRequired { input_requests } = detailed.payload {
            let input = tokio::time::timeout(remaining(row), async {
                admit_inputs(st, row, input_requests.keys().cloned().collect()).await?;
                fulfill(st, &row.context(stop.clone()), &server, row, input_requests).await
            })
            .await?;
            match input {
                Ok(responses) => {
                    tokio::time::timeout(
                        POLL_TIMEOUT.min(remaining(row)),
                        task_ack(
                            service,
                            rmcp::model::ClientRequest::UpdateTaskRequest(
                                rmcp::model::UpdateTaskRequest::new(UpdateTaskParams::new(
                                    &row.provider_task_id,
                                    responses,
                                )),
                            ),
                            row.files_enabled,
                        ),
                    )
                    .await??
                }
                Err(_) => {
                    *row = mark(
                        st,
                        row,
                        "unknown",
                        Some("unsupported or excessive task input"),
                        None,
                        None,
                    )
                    .await?;
                    let _ =
                        tokio::time::timeout(Duration::from_secs(10), cancel_remote(service, row))
                            .await;
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

pub(super) fn input_budget(
    rounds: i16,
    known: &[String],
    keys: &[String],
) -> anyhow::Result<(i16, Vec<String>)> {
    if keys.is_empty()
        || keys.len() > MAX_INPUT_ROUNDS
        || keys
            .iter()
            .any(|key| key.is_empty() || key.len() > 512 || key.chars().any(char::is_control))
    {
        bail!("unsupported task input keys");
    }
    let mut all = known.to_vec();
    for key in keys {
        if !all.contains(key) {
            all.push(key.clone());
        }
    }
    let rounds = rounds + i16::from(all.len() > known.len());
    if rounds as usize > MAX_INPUT_ROUNDS || all.len() > MAX_INPUT_ROUNDS * MAX_INPUT_ROUNDS {
        bail!("task input budget exhausted");
    }
    Ok((rounds, all))
}

async fn admit_inputs(st: &AppState, row: &TaskRow, keys: Vec<String>) -> anyhow::Result<()> {
    let mut tx = db::tenant_tx(&st.db, row.owner_id).await?;
    let (status, rounds, known): (String, i16, Vec<String>) = sqlx::query_as(
        "SELECT status, input_rounds, input_keys FROM mcp_tasks WHERE id = $1 FOR UPDATE",
    )
    .bind(row.id)
    .fetch_one(&mut *tx)
    .await?;
    if !matches!(status.as_str(), "working" | "input_required") {
        bail!("task no longer accepts input");
    }
    let (rounds, all) = input_budget(rounds, &known, &keys)?;
    sqlx::query("UPDATE mcp_tasks SET input_rounds = $2, input_keys = $3 WHERE id = $1")
        .bind(row.id)
        .bind(rounds)
        .bind(all)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}
async fn access(st: &AppState, row: &TaskRow) -> anyhow::Result<ServerRow> {
    crate::integration_scopes::require(st, row.owner_id, "mcp", row.server_id, row.conversation_id).await?;
    let user = accounts::get_user(&st.db, row.owner_id)
        .await
        .context("owner no longer exists")?;
    if user.disabled || user.role == "pending" {
        bail!("owner is disabled; local task handling stopped");
    }
    if !st.sbx.settings.mcp_enabled {
        bail!("MCP is disabled; local task handling stopped");
    }
    if row.files_enabled && (!st.sbx.mcp.files.enabled || st.rag.is_none()) {
        bail!("MCP file transfers are disabled; local task handling stopped");
    }
    let server = skills::server(st, row.owner_id, row.server_id)
        .await
        .map_err(|_| anyhow!("connector was removed; local task handling stopped"))?;
    if !server.enabled {
        bail!("connector is disabled; local task handling stopped");
    }
    if server.transport == "stdio" && !sandbox_allowed(st, &user).await {
        bail!("sandbox access was revoked; local task handling stopped");
    }
    Ok(server)
}

async fn cancel_remote(
    service: &RunningService<RoleClient, super::CallHandler>,
    row: &TaskRow,
) -> anyhow::Result<()> {
    task_ack(
        service,
        rmcp::model::ClientRequest::CancelTaskRequest(rmcp::model::CancelTaskRequest::new(
            CancelTaskParams::new(&row.provider_task_id),
        )),
        row.files_enabled,
    )
    .await
}

async fn task_ack(
    service: &RunningService<RoleClient, super::CallHandler>,
    request: rmcp::model::ClientRequest,
    files_enabled: bool,
) -> anyhow::Result<()> {
    match super::files::request(service, request, files_enabled).await? {
        rmcp::model::ServerResult::TaskAckResult(_) | rmcp::model::ServerResult::EmptyResult(_) => {
            Ok(())
        }
        _ => bail!("invalid MCP task acknowledgement"),
    }
}

async fn fulfill(
    st: &AppState,
    call: &CallContext,
    server: &ServerRow,
    row: &TaskRow,
    requests: rmcp::model::InputRequests,
) -> anyhow::Result<InputResponses> {
    let mut responses = InputResponses::new();
    for (key, request) in requests {
        let result = match request {
            // ask also verifies the schema/message match before reusing an answer.
            InputRequest::Elicitation(request) => {
                elicitation::ask(st, call, server, Some(row.id), key.clone(), request.params).await
            }
            InputRequest::CreateMessage(_) => {
                bail!("server model sampling is not configured; request was declined")
            }
            InputRequest::ListRoots(_) => {
                bail!("roots/list input is unsupported; request was declined")
            }
            _ => bail!("unknown input request type was declined"),
        };
        responses.insert(key, serde_json::to_value(result)?);
    }
    Ok(responses)
}

async fn apply(
    st: &AppState,
    previous: &TaskRow,
    detailed: &DetailedTask,
) -> anyhow::Result<TaskRow> {
    let mut tx = db::tenant_tx(&st.db, previous.owner_id).await?;
    let previous: TaskRow = sqlx::query_as(&format!(
        "SELECT {COLS} FROM mcp_tasks WHERE id = $1 FOR UPDATE"
    ))
    .bind(previous.id)
    .fetch_one(&mut *tx)
    .await?;
    if !previous.active() {
        tx.commit().await?;
        return Ok(previous);
    }
    let task = &detailed.task;
    let status = local_status(task.status, previous.cancel_requested_at.is_some());
    let (result, preview, truncated, failure) = match &detailed.payload {
        TaskPayload::Completed { result } => stored_result(Value::Object(result.clone()), false)?,
        TaskPayload::Failed { error } => stored_result(
            if previous.files_enabled
                || error
                    .get("_meta")
                    .is_some_and(|m| m.get(super::files::EXTENSION).is_some())
            {
                json!({"message":"MCP file task failed"})
            } else {
                Value::Object(error.clone())
            },
            true,
        )?,
        _ => (None, None, false, None),
    };
    let has_result = matches!(
        &detailed.payload,
        TaskPayload::Completed { .. } | TaskPayload::Failed { .. }
    );
    let provider_created = task.created_at.parse::<DateTime<Utc>>().ok().or_else(|| {
        DateTime::parse_from_rfc3339(&task.created_at)
            .ok()
            .map(|v| v.with_timezone(&Utc))
    });
    let provider_expiry = task.ttl_ms.and_then(|ttl| {
        provider_created.and_then(|created| {
            created.checked_add_signed(chrono::Duration::milliseconds(
                ttl.min(i64::MAX as u64) as i64
            ))
        })
    });
    let local_expiry = previous.created_at + chrono::Duration::from_std(MAX_LIFETIME).unwrap();
    let expires = provider_expiry
        .map(|v| v.min(local_expiry))
        .unwrap_or(local_expiry);
    let row: TaskRow = sqlx::query_as(&format!(
        "UPDATE mcp_tasks SET status = $2, status_message = $3, poll_interval_ms = $4, provider_created_at = $5,
            provider_updated_at = $6, expires_at = $7,
            result = CASE WHEN $12 THEN $8 ELSE result END, result_preview = COALESCE($9, result_preview),
            result_truncated = CASE WHEN $12 THEN $10 ELSE result_truncated END,
            error = COALESCE($11, error), updated_at = now()
         WHERE id = $1 RETURNING {COLS}"
    ))
    .bind(previous.id)
    .bind(status)
    .bind((!previous.files_enabled).then_some(task.status_message.as_deref()).flatten().map(|s| s.chars().take(MAX_PREVIEW_CHARS).collect::<String>()))
    .bind(poll_ms(task.poll_interval_ms) as i32)
    .bind(task.created_at.chars().take(128).collect::<String>())
    .bind(task.last_updated_at.chars().take(128).collect::<String>())
    .bind(expires)
    .bind(result)
    .bind(preview)
    .bind(truncated)
    .bind(failure)
    .bind(has_result)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    publish(st, &row);
    Ok(row)
}

fn stored_result(
    value: Value,
    failed: bool,
) -> anyhow::Result<(Option<Value>, Option<String>, bool, Option<String>)> {
    let encoded = serde_json::to_vec(&value)?;
    let truncated = encoded.len() > MAX_RESULT_BYTES;
    let text = if failed {
        String::from_utf8(encoded)?
    } else {
        super::result_text(&value)
    };
    let preview = super::clip(&text, MAX_PREVIEW_CHARS);
    Ok((
        (!truncated).then_some(value),
        Some(preview.clone()),
        truncated,
        failed.then_some(preview),
    ))
}

async fn mark(
    st: &AppState,
    previous: &TaskRow,
    status: &str,
    error: Option<&str>,
    result: Option<Value>,
    preview: Option<String>,
) -> anyhow::Result<TaskRow> {
    let mut tx = db::tenant_tx(&st.db, previous.owner_id).await?;
    let row: Option<TaskRow> = sqlx::query_as(&format!(
        "UPDATE mcp_tasks SET status = $2, error = COALESCE($3, error), result = COALESCE($4, result),
            result_preview = COALESCE($5, result_preview), updated_at = now() WHERE id = $1 AND status IN {ACTIVE} RETURNING {COLS}"
    ))
    .bind(previous.id)
    .bind(status)
    .bind(error.map(|e| e.chars().take(MAX_PREVIEW_CHARS).collect::<String>()))
    .bind(result)
    .bind(preview)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    let row = match row {
        Some(row) => row,
        None => get(st, previous.owner_id, previous.id).await?,
    };
    publish(st, &row);
    Ok(row)
}

async fn record_error(st: &AppState, previous: &TaskRow, error: String) -> anyhow::Result<TaskRow> {
    let mut tx = db::tenant_tx(&st.db, previous.owner_id).await?;
    let row: Option<TaskRow> = sqlx::query_as(&format!("UPDATE mcp_tasks SET error = $2, updated_at = now() WHERE id = $1 AND status IN {ACTIVE} RETURNING {COLS}"))
        .bind(previous.id)
        .bind(error.chars().take(MAX_PREVIEW_CHARS).collect::<String>())
        .fetch_optional(&mut *tx)
        .await?;
    tx.commit().await?;
    let row = match row {
        Some(row) => row,
        None => get(st, previous.owner_id, previous.id).await?,
    };
    publish(st, &row);
    Ok(row)
}

pub async fn progress(st: &AppState, owner: Uuid, id: Uuid, params: ProgressNotificationParam) {
    let value = serde_json::to_value(params).unwrap_or(Value::Null);
    if value.to_string().len() > MAX_RESULT_BYTES {
        return;
    }
    let updated = async {
        let mut tx = db::tenant_tx(&st.db, owner).await?;
        let row: TaskRow = sqlx::query_as(&format!("UPDATE mcp_tasks SET progress = $2, updated_at = now() WHERE id = $1 AND NOT files_enabled AND status IN {ACTIVE} RETURNING {COLS}"))
            .bind(id)
            .bind(value)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(row)
    }
    .await;
    if let Ok(row) = updated {
        publish(st, &row);
    }
}

pub async fn notification(st: &AppState, owner: Uuid, server_id: Uuid, detailed: DetailedTask) {
    let existing = async {
        let mut tx = db::tenant_tx(&st.db, owner).await?;
        let row: Option<TaskRow> = sqlx::query_as(&format!(
            "SELECT {COLS} FROM mcp_tasks WHERE server_id = $1 AND provider_task_id = $2"
        ))
        .bind(server_id)
        .bind(&detailed.task.task_id)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(row)
    }
    .await;
    if let Ok(Some(row)) = existing {
        // File payloads are consumed only by the bounded poll worker, never a callback.
        let has_files = match &detailed.payload {
            TaskPayload::Completed { result } => result
                .get("_meta")
                .is_some_and(|m| m.get(super::files::EXTENSION).is_some()),
            _ => false,
        };
        if !row.files_enabled && !has_files {
            let _ = apply(st, &row, &detailed).await;
        }
        st.sbx.mcp.tasks.cancel(row.id);
    }
}

pub async fn request_cancel(st: &AppState, owner: Uuid, id: Uuid) -> anyhow::Result<TaskRow> {
    let mut tx = db::tenant_tx(&st.db, owner).await?;
    let row: TaskRow = sqlx::query_as(&format!(
        "UPDATE mcp_tasks SET status = 'cancel_requested', cancel_requested_at = COALESCE(cancel_requested_at, now()), updated_at = now()
         WHERE id = $1 AND status IN {ACTIVE} RETURNING {COLS}"
    ))
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    st.sbx.mcp.tasks.cancel(id);
    elicitation::cancel_task(st, &row).await;
    publish(st, &row);
    Ok(row)
}

pub async fn stop_server(st: &AppState, server: &ServerRow) {
    let rows = stop_where(
        st,
        "server_id",
        server.id,
        "connector changed or removed; cancellation is best-effort",
        false,
    )
    .await;
    elicitation::cancel_server(st, server.id).await;
    for row in rows {
        st.sbx.mcp.tasks.stop(row.id);
    }
}

pub async fn stop_owner(st: &AppState, owner: Uuid) {
    let rows = stop_where(
        st,
        "owner_id",
        owner,
        "owner access was disabled or revoked; cancellation is best-effort",
        false,
    )
    .await;
    elicitation::cancel_owner(st, owner).await;
    for row in rows {
        st.sbx.mcp.tasks.stop(row.id);
    }
}

pub async fn stop_sandbox(st: &AppState, owner: Uuid) {
    stop_where(
        st,
        "owner_id",
        owner,
        "sandbox access was revoked; cancellation is best-effort",
        true,
    )
    .await;
}

async fn stop_where(
    st: &AppState,
    column: &str,
    id: Uuid,
    reason: &str,
    stdio_only: bool,
) -> Vec<TaskRow> {
    let rows = async {
        let mut tx = db::system_tx(&st.db).await?;
        let rows: Vec<TaskRow> = sqlx::query_as(&format!(
            "UPDATE mcp_tasks SET status = 'unknown', error = $2, updated_at = now() WHERE {column} = $1 AND status IN {ACTIVE}
             AND (NOT $3 OR EXISTS (SELECT 1 FROM mcp_servers WHERE id = mcp_tasks.server_id AND transport = 'stdio')) RETURNING {COLS}"
        ))
        .bind(id)
        .bind(reason)
        .bind(stdio_only)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(rows)
    }
    .await
    .unwrap_or_default();
    for row in &rows {
        st.sbx.mcp.tasks.stop(row.id);
        publish(st, row);
        elicitation::cancel_task(st, row).await;
    }
    rows
}

fn publish(st: &AppState, row: &TaskRow) {
    let data = row.view();
    if let Some(run) = st.runs.get(row.run_id, row.owner_id) {
        run.emit("mcp.task.updated", data.clone());
    }
    st.events.publish(row.owner_id, "mcp.task.updated", data);
}

fn poll_ms(hint: Option<u64>) -> u64 {
    hint.unwrap_or(1_000).clamp(1_000, 30_000)
}

fn local_status(status: TaskStatus, cancel_requested: bool) -> &'static str {
    if cancel_requested && !status.is_terminal() {
        return "cancel_requested";
    }
    match status {
        TaskStatus::Working => "working",
        TaskStatus::InputRequired => "input_required",
        TaskStatus::Completed => "completed",
        TaskStatus::Failed => "failed",
        TaskStatus::Cancelled => "cancelled",
        _ => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancellation_wakes_once_and_admission_is_bounded() {
        let pollers = Pollers::default();
        let ids: Vec<_> = (0..MAX_POLLERS).map(|_| db::new_id()).collect();
        for id in &ids {
            assert!(pollers.insert(*id).is_some());
        }
        assert!(pollers.insert(db::new_id()).is_none());
        assert!(pollers.insert(ids[0]).is_none());
        let control = pollers.tokens.lock().unwrap().get(&ids[0]).unwrap().clone();
        pollers.cancel(ids[0]);
        tokio::time::timeout(Duration::from_millis(50), control.wake.notified())
            .await
            .unwrap();
        assert!(!control.stop.is_cancelled());
        assert!(
            tokio::time::timeout(Duration::from_millis(20), control.wake.notified())
                .await
                .is_err(),
            "cancel requests must not busy-spin every sleep"
        );
        pollers.stop(ids[0]);
        assert!(control.stop.is_cancelled());
        pollers.remove(ids[0]);
        assert!(pollers.insert(db::new_id()).is_some());
    }

    #[test]
    fn durable_input_budget_does_not_charge_repeated_outstanding_keys() {
        let (mut rounds, mut keys) = (0, Vec::new());
        for i in 0..MAX_INPUT_ROUNDS {
            (rounds, keys) = input_budget(rounds, &keys, &[format!("key-{i}")]).unwrap();
            assert_eq!(
                input_budget(rounds, &keys, &[format!("key-{i}")]).unwrap(),
                (rounds, keys.clone())
            );
        }
        assert!(input_budget(rounds, &keys, &["new-after-restart".into()]).is_err());
        assert!(input_budget(0, &[], &["x".repeat(513)]).is_err());
        assert!(input_budget(0, &[], &vec!["x".into(); 9]).is_err());
    }

    #[test]
    fn success_and_failure_payloads_share_storage_bound() {
        for failed in [false, true] {
            let huge = json!({"content":[{"type":"text","text":"x".repeat(MAX_RESULT_BYTES + 1)}]});
            let (value, preview, truncated, error) = stored_result(huge, failed).unwrap();
            assert!(value.is_none() && truncated);
            assert!(preview.unwrap().chars().count() <= MAX_PREVIEW_CHARS + 20);
            assert_eq!(error.is_some(), failed);
            let small = json!({"ok":true});
            let (value, _, truncated, _) = stored_result(small.clone(), failed).unwrap();
            assert_eq!(value, Some(small));
            assert!(!truncated);
        }
    }

    #[test]
    fn polling_and_status_rules_match_protocol() {
        assert_eq!(poll_ms(Some(1)), 1_000);
        assert_eq!(poll_ms(Some(60_000)), 30_000);
        assert_eq!(local_status(TaskStatus::Working, true), "cancel_requested");
        assert_eq!(local_status(TaskStatus::Cancelled, true), "cancelled");
        assert_eq!(local_status(TaskStatus::Completed, false), "completed");
    }
}
