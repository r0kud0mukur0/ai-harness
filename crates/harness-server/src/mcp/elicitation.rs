use std::{collections::HashMap, sync::Mutex, time::Duration};

use chrono::{DateTime, Utc};
use rmcp::model::{ElicitRequestParams, ElicitResult, ElicitationAction};
use serde_json::{Map, Value, json};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{AppState, db};

use super::{CallContext, ServerRow};

pub const EXPIRES_AFTER: Duration = Duration::from_secs(10 * 60);
const MAX_FIELDS: usize = 32;
const MAX_TEXT: usize = 4_000;
const MAX_ENUM: usize = 100;
const MAX_PENDING: i64 = 32;

#[derive(Debug)]
struct Answer {
    action: ElicitationAction,
    content: Option<Value>,
}

struct Pending {
    owner: Uuid,
    run_id: Uuid,
    tx: Vec<oneshot::Sender<Answer>>,
}

#[derive(Default)]
pub struct Registry {
    pending: Mutex<HashMap<Uuid, Pending>>,
    #[cfg(test)]
    before_register: Mutex<Option<(oneshot::Sender<Uuid>, oneshot::Receiver<()>)>>,
}

impl Registry {
    #[cfg(test)]
    pub(super) fn pause_next_registration(&self) -> (oneshot::Receiver<Uuid>, oneshot::Sender<()>) {
        let (entered_tx, entered_rx) = oneshot::channel();
        let (resume_tx, resume_rx) = oneshot::channel();
        *self.before_register.lock().unwrap() = Some((entered_tx, resume_rx));
        (entered_rx, resume_tx)
    }

    fn register(&self, id: Uuid, pending: Pending) -> bool {
        let mut entries = self.pending.lock().unwrap();
        if let Some(existing) = entries.get_mut(&id) {
            if existing.owner == pending.owner
                && existing.run_id == pending.run_id
                && existing.tx.len() < MAX_PENDING as usize
            {
                existing.tx.extend(pending.tx);
            } else {
                return false;
            }
        } else {
            entries.insert(id, pending);
        }
        true
    }

    fn complete(&self, id: Uuid, owner: Uuid, run_id: Uuid, answer: Answer) {
        let mut entries = self.pending.lock().unwrap();
        if entries
            .get(&id)
            .is_some_and(|p| p.owner == owner && p.run_id == run_id)
        {
            let p = entries.remove(&id).unwrap();
            for tx in p.tx {
                let _ = tx.send(Answer {
                    action: answer.action.clone(),
                    content: answer.content.clone(),
                });
            }
        }
    }

    fn forget(&self, id: Uuid) {
        self.pending.lock().unwrap().remove(&id);
    }
}

#[derive(Debug, sqlx::FromRow)]
struct ElicitationRow {
    id: Uuid,
    run_id: Uuid,
    conversation_id: Uuid,
    task_id: Option<Uuid>,
    server_id: Uuid,
    server_name: String,
    request_key: String,
    mode: String,
    message: String,
    schema: Option<Value>,
    url: Option<String>,
    status: String,
    response: Option<Value>,
    created_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
}

fn view(r: &ElicitationRow) -> Value {
    json!({
        "elicitation_id": r.id,
        "run_id": r.run_id,
        "conversation_id": r.conversation_id,
        "task_id": r.task_id,
        "server_id": r.server_id,
        "server_name": r.server_name,
        "origin": { "server_id": r.server_id, "name": r.server_name, "kind": "remote_mcp" },
        "request_key": r.request_key,
        "mode": r.mode,
        "message": r.message,
        "schema": r.schema,
        "url": r.url,
        "status": r.status,
        "created_at": r.created_at,
        "expires_at": r.expires_at,
    })
}

const COLS: &str = "id, run_id, conversation_id, task_id, server_id, server_name, request_key, mode, message, schema, url, status, response, created_at, expires_at";

fn answer(row: &ElicitationRow) -> Option<ElicitResult> {
    let action = match row.status.as_str() {
        "accepted" => ElicitationAction::Accept,
        "declined" | "unsupported" => ElicitationAction::Decline,
        "cancelled" | "expired" => ElicitationAction::Cancel,
        _ => return None,
    };
    let mut result = ElicitResult::new(action);
    if result.action == ElicitationAction::Accept {
        result.content = row.response.clone();
    }
    Some(result)
}

pub async fn existing_response(
    st: &AppState,
    owner: Uuid,
    task_id: Uuid,
    key: &str,
) -> sqlx::Result<Option<ElicitResult>> {
    let mut tx = db::tenant_tx(&st.db, owner).await?;
    let row: Option<ElicitationRow> = sqlx::query_as(&format!(
        "SELECT {COLS} FROM mcp_elicitations WHERE task_id = $1 AND request_key = $2"
    ))
    .bind(task_id)
    .bind(key)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row.as_ref().and_then(answer))
}

pub async fn cancel_task(st: &AppState, task: &super::tasks::TaskRow) {
    for id in pending_ids(st, "task_id", task.id, Some(task.owner_id)).await {
        let _ = resolve(st, task.owner_id, id, "cancelled", None).await;
    }
}

pub async fn pending(st: &AppState, owner: Uuid) -> Result<Vec<Value>, sqlx::Error> {
    let mut tx = db::tenant_tx(&st.db, owner).await?;
    let rows: Vec<ElicitationRow> = sqlx::query_as(&format!(
        "SELECT {COLS} FROM mcp_elicitations WHERE status = 'pending' AND expires_at > now() ORDER BY created_at LIMIT 64"
    ))
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(rows.iter().map(view).collect())
}

pub async fn detail(st: &AppState, owner: Uuid, id: Uuid) -> Result<Value, sqlx::Error> {
    let mut tx = db::tenant_tx(&st.db, owner).await?;
    let row: ElicitationRow = sqlx::query_as(&format!(
        "SELECT {COLS} FROM mcp_elicitations WHERE id = $1"
    ))
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut value = view(&row);
    if row.status == "pending" && row.expires_at <= Utc::now() {
        value["status"] = json!("expired");
    }
    Ok(value)
}

#[derive(Debug)]
pub enum ResolveError {
    NotFound,
    Conflict,
    Invalid(String),
    Db(sqlx::Error),
}

impl From<sqlx::Error> for ResolveError {
    fn from(value: sqlx::Error) -> Self {
        Self::Db(value)
    }
}

/// Commit the one accepted answer before waking the exact waiting logical call.
pub async fn resolve(
    st: &AppState,
    owner: Uuid,
    id: Uuid,
    status: &str,
    content: Option<Value>,
) -> Result<(), ResolveError> {
    if !matches!(
        status,
        "accepted" | "declined" | "cancelled" | "expired" | "unsupported"
    ) {
        return Err(ResolveError::Invalid("invalid elicitation outcome".into()));
    }
    let mut tx = db::tenant_tx(&st.db, owner).await?;
    let row: ElicitationRow = sqlx::query_as(&format!(
        "SELECT {COLS} FROM mcp_elicitations WHERE id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(ResolveError::NotFound)?;
    if row.status != "pending" {
        return Err(ResolveError::Conflict);
    }
    if row.expires_at <= Utc::now() && status != "expired" {
        sqlx::query(
            "UPDATE mcp_elicitations SET status = 'expired', resolved_at = now() WHERE id = $1",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        st.sbx.mcp.elicit.complete(
            id,
            owner,
            row.run_id,
            Answer {
                action: ElicitationAction::Cancel,
                content: None,
            },
        );
        publish(st, owner, &row, "expired");
        return Err(ResolveError::Conflict);
    }
    let response = match status {
        "accepted" => {
            let value = content.unwrap_or_else(|| json!({}));
            if row.mode == "form" {
                let schema = row
                    .schema
                    .as_ref()
                    .ok_or_else(|| ResolveError::Invalid("the form schema is missing".into()))?;
                validate_content(schema, &value).map_err(ResolveError::Invalid)?;
                Some(value)
            } else if value.is_null() || value.as_object().is_some_and(Map::is_empty) {
                None
            } else {
                return Err(ResolveError::Invalid(
                    "URL elicitations do not accept form content".into(),
                ));
            }
        }
        _ => None,
    };
    sqlx::query("UPDATE mcp_elicitations SET status = $2, response = $3, resolved_at = now() WHERE id = $1 AND status = 'pending'")
        .bind(id)
        .bind(status)
        .bind(&response)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let action = match status {
        "accepted" => ElicitationAction::Accept,
        "declined" | "unsupported" => ElicitationAction::Decline,
        _ => ElicitationAction::Cancel,
    };
    let content = if action == ElicitationAction::Accept {
        response
    } else {
        None
    };
    st.sbx
        .mcp
        .elicit
        .complete(id, owner, row.run_id, Answer { action, content });
    publish(st, owner, &row, status);
    Ok(())
}

fn publish(st: &AppState, owner: Uuid, row: &ElicitationRow, status: &str) {
    let data = json!({
        "elicitation_id": row.id,
        "run_id": row.run_id,
        "conversation_id": row.conversation_id,
        "task_id": row.task_id,
        "server_id": row.server_id,
        "server_name": row.server_name,
        "status": status,
    });
    if let Some(run) = st.runs.get(row.run_id, owner) {
        run.emit("elicitation.resolved", data.clone());
    }
    st.events.publish(owner, "elicitation.resolved", data);
}

pub async fn cancel_run(st: &AppState, owner: Uuid, run_id: Uuid) {
    let ids = pending_ids(st, "run_id", run_id, None).await;
    for id in ids {
        let _ = resolve(st, owner, id, "cancelled", None).await;
    }
}

pub async fn cancel_owner(st: &AppState, owner: Uuid) {
    let ids = pending_ids(st, "owner_id", owner, Some(owner)).await;
    for id in ids {
        let _ = resolve(st, owner, id, "cancelled", None).await;
    }
}

pub async fn cancel_server(st: &AppState, server_id: Uuid) {
    let rows = async {
        let mut tx = db::system_tx(&st.db).await?;
        let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT id, owner_id FROM mcp_elicitations WHERE server_id = $1 AND status = 'pending'",
        )
        .bind(server_id)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(rows)
    }
    .await
    .unwrap_or_default();
    for (id, owner) in rows {
        let _ = resolve(st, owner, id, "cancelled", None).await;
    }
}

async fn pending_ids(st: &AppState, column: &str, id: Uuid, tenant: Option<Uuid>) -> Vec<Uuid> {
    async {
        let mut tx = match tenant {
            Some(owner) => db::tenant_tx(&st.db, owner).await?,
            None => db::system_tx(&st.db).await?,
        };
        let rows: Vec<Uuid> = sqlx::query_scalar(&format!(
            "SELECT id FROM mcp_elicitations WHERE {column} = $1 AND status = 'pending'"
        ))
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(rows)
    }
    .await
    .unwrap_or_default()
}

pub async fn close_orphaned(tx: &mut db::Tx) -> sqlx::Result<u64> {
    let result = sqlx::query("UPDATE mcp_elicitations SET status = 'cancelled', resolved_at = now() WHERE status = 'pending'")
        .execute(&mut **tx)
        .await?;
    Ok(result.rows_affected())
}

/// A handler or an MRTR round calls this and waits for a person, never a model.
pub async fn ask(
    st: &AppState,
    call: &CallContext,
    server: &ServerRow,
    task_id: Option<Uuid>,
    key: String,
    params: ElicitRequestParams,
) -> ElicitResult {
    let caller = CancellationToken::new();
    let guard = caller.clone().drop_guard();
    let handle = tokio::spawn(worker(
        st.clone(),
        call.clone(),
        server.clone(),
        task_id,
        key,
        params,
        caller,
    ));
    let answer = handle
        .await
        .unwrap_or(ElicitResult::new(ElicitationAction::Cancel));
    drop(guard);
    answer
}

#[allow(clippy::too_many_arguments)]
async fn worker(
    st: AppState,
    call: CallContext,
    server: ServerRow,
    task_id: Option<Uuid>,
    key: String,
    params: ElicitRequestParams,
    caller: CancellationToken,
) -> ElicitResult {
    let (mode, message, schema, url) = match params {
        ElicitRequestParams::FormElicitationParams {
            message,
            requested_schema,
            ..
        } => {
            let schema = match serde_json::to_value(requested_schema) {
                Ok(v) => v,
                Err(_) => return ElicitResult::new(ElicitationAction::Decline),
            };
            ("form", message, Some(schema), None)
        }
        ElicitRequestParams::UrlElicitationParams { message, url, .. } => {
            ("url", message, None, Some(url))
        }
        _ => return ElicitResult::new(ElicitationAction::Decline),
    };
    if let Err(error) = validate_request(mode, &message, schema.as_ref(), url.as_deref()) {
        tracing::warn!(%server.id, %call.run_id, %error, "declining unsupported MCP elicitation");
        return ElicitResult::new(ElicitationAction::Decline);
    }
    if call.cancel.is_cancelled() || caller.is_cancelled() {
        return ElicitResult::new(ElicitationAction::Cancel);
    }
    if key.is_empty() || key.len() > 512 || key.chars().any(char::is_control) {
        return ElicitResult::new(ElicitationAction::Decline);
    }
    let candidate_id = db::new_id();
    let inserted = async {
        let mut tx = db::tenant_tx(&st.db, call.owner).await?;
        // Serialize admission across all connections for this owner.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("mcp-elicitation:{}", call.owner))
            .execute(&mut *tx)
            .await?;
        let mut expires = Utc::now() + chrono::Duration::from_std(EXPIRES_AFTER).unwrap();
        if let Some(task_id) = task_id {
            let (status, task_expiry, rounds, known): (String, DateTime<Utc>, i16, Vec<String>) = sqlx::query_as(
                "SELECT status, expires_at, input_rounds, input_keys FROM mcp_tasks WHERE id = $1 AND run_id = $2 AND server_id = $3 FOR UPDATE")
                .bind(task_id).bind(call.run_id).bind(server.id).fetch_one(&mut *tx).await?;
            if !matches!(status.as_str(), "working" | "input_required") || task_expiry <= Utc::now()
            {
                anyhow::bail!("task no longer accepts input");
            }
            expires = expires.min(task_expiry);
            let existing: Option<ElicitationRow> = sqlx::query_as(&format!(
                "SELECT {COLS} FROM mcp_elicitations WHERE task_id = $1 AND request_key = $2"
            ))
            .bind(task_id)
            .bind(&key)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(existing) = existing {
                if existing.mode != mode
                    || existing.message != message
                    || existing.schema != schema
                    || existing.url != url
                {
                    anyhow::bail!("provider reused an input key with different content");
                }
                tx.commit().await?;
                return Ok::<_, anyhow::Error>((existing, false));
            }
            let (rounds, keys) = super::tasks::input_budget(rounds, &known, &[key.clone()])?;
            sqlx::query("UPDATE mcp_tasks SET input_rounds = $2, input_keys = $3 WHERE id = $1")
                .bind(task_id)
                .bind(rounds)
                .bind(keys)
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query("UPDATE mcp_elicitations SET status = 'expired', resolved_at = now() WHERE status = 'pending' AND expires_at <= now()")
            .execute(&mut *tx).await?;
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM mcp_elicitations WHERE status = 'pending'")
                .fetch_one(&mut *tx)
                .await?;
        if count >= MAX_PENDING {
            anyhow::bail!("too many pending elicitations");
        }
        let row: ElicitationRow = sqlx::query_as(&format!(
            "INSERT INTO mcp_elicitations
             (id, owner_id, server_id, server_name, run_id, conversation_id, task_id, request_key, mode, message, schema, url, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13) RETURNING {COLS}"
        ))
        .bind(candidate_id)
        .bind(call.owner)
        .bind(server.id)
        .bind(&server.name)
        .bind(call.run_id)
        .bind(call.conversation_id)
        .bind(task_id)
        .bind(&key)
        .bind(mode)
        .bind(&message)
        .bind(&schema)
        .bind(&url)
        .bind(expires)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok((row, true))
    };
    let inserted = tokio::select! {
        biased;
        _ = call.cancel.cancelled() => Err(anyhow::anyhow!("call cancelled")),
        _ = caller.cancelled() => Err(anyhow::anyhow!("caller dropped")),
        result = tokio::time::timeout(Duration::from_secs(30), inserted) => result.unwrap_or_else(|_| Err(anyhow::anyhow!("elicitation admission timed out"))),
    };
    let (row, fresh) = match inserted {
        Ok(row) => row,
        Err(error) => {
            tracing::warn!(%error, "could not open MCP elicitation");
            let _ = tokio::time::timeout(
                Duration::from_secs(5),
                resolve(&st, call.owner, candidate_id, "cancelled", None),
            )
            .await;
            return ElicitResult::new(ElicitationAction::Cancel);
        }
    };
    if let Some(result) = answer(&row) {
        return result;
    }
    let id = row.id;
    #[cfg(test)]
    {
        let pause = st.sbx.mcp.elicit.before_register.lock().unwrap().take();
        if let Some((entered, resume)) = pause {
            let _ = entered.send(id);
            let _ = resume.await;
        }
    }
    let (tx, rx) = oneshot::channel();
    if !st.sbx.mcp.elicit.register(
        id,
        Pending {
            owner: call.owner,
            run_id: call.run_id,
            tx: vec![tx],
        },
    ) {
        return ElicitResult::new(ElicitationAction::Cancel);
    }
    // A person can answer between the INSERT commit and registry registration.
    let reconciled = async {
        if let Some(task_id) = row.task_id {
            return existing_response(&st, call.owner, task_id, &row.request_key).await;
        }
        let mut tx = db::tenant_tx(&st.db, call.owner).await?;
        let current: ElicitationRow = sqlx::query_as(&format!(
            "SELECT {COLS} FROM mcp_elicitations WHERE id = $1"
        ))
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(answer(&current))
    };
    let reconciled = tokio::select! {
        biased;
        _ = call.cancel.cancelled() => Err(sqlx::Error::PoolClosed),
        _ = caller.cancelled() => Err(sqlx::Error::PoolClosed),
        result = tokio::time::timeout((row.expires_at - Utc::now()).to_std().unwrap_or_default().min(Duration::from_secs(5)), reconciled) => result.unwrap_or(Err(sqlx::Error::PoolTimedOut)),
    };
    match reconciled {
        Ok(Some(result)) => st.sbx.mcp.elicit.complete(
            id,
            call.owner,
            call.run_id,
            Answer {
                action: result.action,
                content: result.content,
            },
        ),
        Ok(None) if fresh => {
            let info = view(&row);
            if let Some(run) = st.runs.get(call.run_id, call.owner) {
                run.emit("elicitation.requested", info.clone());
            }
            st.events.publish(call.owner, "elicitation.requested", info);
        }
        Ok(None) => {}
        Err(_) => {
            st.sbx.mcp.elicit.forget(id);
            let _ = tokio::time::timeout(
                Duration::from_secs(5),
                resolve(&st, call.owner, id, "cancelled", None),
            )
            .await;
            return ElicitResult::new(ElicitationAction::Cancel);
        }
    }

    let outcome = tokio::select! {
        answer = rx => {
            match answer {
                Ok(answer) => {
                    let mut result = ElicitResult::new(answer.action);
                    result.content = answer.content;
                    return result;
                }
                Err(_) => "cancelled",
            }
        }
        _ = call.cancel.cancelled() => "cancelled",
        _ = caller.cancelled() => "cancelled",
        _ = tokio::time::sleep((row.expires_at - Utc::now()).to_std().unwrap_or_default()) => "expired",
    };
    let _ = tokio::time::timeout(
        Duration::from_secs(5),
        resolve(&st, call.owner, id, outcome, None),
    )
    .await;
    st.sbx.mcp.elicit.forget(id);
    ElicitResult::new(if outcome == "expired" || outcome == "cancelled" {
        ElicitationAction::Cancel
    } else {
        ElicitationAction::Decline
    })
}

fn validate_request(
    mode: &str,
    message: &str,
    schema: Option<&Value>,
    url: Option<&str>,
) -> Result<(), String> {
    if message.is_empty() || message.chars().count() > 8_000 || message.chars().any(|c| c == '\0') {
        return Err("message must contain 1 to 8000 characters".into());
    }
    if sensitive(message) {
        return Err("credential and payment-card collection is not supported".into());
    }
    match mode {
        "form" => validate_schema(schema.ok_or_else(|| "missing form schema".to_string())?),
        "url" => {
            let raw = url.ok_or_else(|| "missing URL".to_string())?;
            if raw.len() > 2_048 {
                return Err("URL is too long".into());
            }
            let parsed = url::Url::parse(raw).map_err(|_| "invalid URL".to_string())?;
            if parsed.scheme() != "https"
                || parsed.host_str().is_none()
                || !parsed.username().is_empty()
                || parsed.password().is_some()
            {
                return Err("only credential-free HTTPS URLs are supported".into());
            }
            Ok(())
        }
        _ => Err("unsupported elicitation mode".into()),
    }
}

fn sensitive(text: &str) -> bool {
    let lower = text.to_lowercase();
    [
        "password",
        "passwd",
        "passphrase",
        "token",
        "secret",
        "api key",
        "api_key",
        "apikey",
        "access key",
        "private key",
        "credit card",
        "debit card",
        "card number",
        "cvv",
        "cvc",
        "security code",
    ]
    .iter()
    .any(|term| lower.contains(term))
}

fn validate_schema(schema: &Value) -> Result<(), String> {
    if serde_json::to_string(schema)
        .map_err(|e| e.to_string())?
        .len()
        > 64 * 1024
    {
        return Err("schema exceeds 64 KiB".into());
    }
    let root = object(schema, "schema")?;
    allowed(
        root,
        &["$schema", "type", "properties", "required"],
        "schema",
    )?;
    if root.get("type").and_then(Value::as_str) != Some("object") {
        return Err("elicitation schema must be an object".into());
    }
    let properties = root
        .get("properties")
        .and_then(Value::as_object)
        .ok_or_else(|| "schema properties must be an object".to_string())?;
    if properties.len() > MAX_FIELDS {
        return Err(format!("at most {MAX_FIELDS} fields are supported"));
    }
    let required: Vec<&str> = match root.get("required") {
        None => Vec::new(),
        Some(value) => value
            .as_array()
            .ok_or_else(|| "required must be an array".to_string())?
            .iter()
            .map(|v| {
                v.as_str()
                    .ok_or_else(|| "required names must be strings".to_string())
            })
            .collect::<Result<_, _>>()?,
    };
    if required.len() > properties.len()
        || required.iter().any(|name| !properties.contains_key(*name))
    {
        return Err("required contains an unknown field".into());
    }
    for (name, property) in properties {
        if name.is_empty()
            || name.chars().count() > 128
            || name.chars().any(char::is_control)
            || sensitive(name)
        {
            return Err(format!("field {name:?} is not supported"));
        }
        validate_property(property)?;
    }
    Ok(())
}

fn validate_property(schema: &Value) -> Result<(), String> {
    let p = object(schema, "property")?;
    allowed(
        p,
        &[
            "type",
            "title",
            "description",
            "default",
            "format",
            "minLength",
            "maxLength",
            "minimum",
            "maximum",
            "enum",
            "enumNames",
            "oneOf",
            "items",
            "minItems",
            "maxItems",
        ],
        "property",
    )?;
    for key in ["title", "description"] {
        if let Some(text) = p.get(key) {
            let text = text
                .as_str()
                .ok_or_else(|| format!("{key} must be a string"))?;
            if text.chars().count() > 1_000 || sensitive(text) {
                return Err(format!("{key} is not supported"));
            }
        }
    }
    let kind = p
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| "property type is required".to_string())?;
    match kind {
        "string" => {
            check_length(p.get("minLength"), p.get("maxLength"), MAX_TEXT, "string")?;
            if let Some(format) = p.get("format") {
                if !matches!(
                    format.as_str(),
                    Some("email" | "uri" | "date" | "date-time")
                ) {
                    return Err("unsupported string format".into());
                }
            }
            if p.contains_key("enum") {
                enum_values(p.get("enum"), "enum")?;
            }
            if p.contains_key("oneOf") {
                titled_values(p.get("oneOf"), "oneOf")?;
            }
            if let Some(names) = p.get("enumNames") {
                let names = names
                    .as_array()
                    .ok_or_else(|| "enumNames must be an array".to_string())?;
                let values = p
                    .get("enum")
                    .and_then(Value::as_array)
                    .ok_or_else(|| "enumNames requires enum".to_string())?;
                if names.len() != values.len()
                    || names
                        .iter()
                        .any(|v| v.as_str().is_none_or(|s| s.chars().count() > 500))
                {
                    return Err("enumNames must match enum".into());
                }
            }
        }
        "number" | "integer" => {
            let min = p.get("minimum").and_then(Value::as_f64);
            let max = p.get("maximum").and_then(Value::as_f64);
            if p.get("minimum").is_some_and(|v| !v.is_number())
                || p.get("maximum").is_some_and(|v| !v.is_number())
                || min.is_some_and(|v| !v.is_finite())
                || max.is_some_and(|v| !v.is_finite())
                || min.zip(max).is_some_and(|(a, b)| a > b)
            {
                return Err("invalid numeric bounds".into());
            }
            if kind == "integer"
                && [p.get("minimum"), p.get("maximum")]
                    .into_iter()
                    .flatten()
                    .any(|v| v.as_f64().is_some_and(|n| n.fract() != 0.0))
            {
                return Err("integer bounds must be integers".into());
            }
            if p.contains_key("enum") || p.contains_key("oneOf") {
                return Err("numeric enums are not supported".into());
            }
        }
        "boolean" => {
            if p.contains_key("enum") || p.contains_key("oneOf") {
                return Err("boolean enums are not supported".into());
            }
        }
        "array" => {
            check_length(p.get("minItems"), p.get("maxItems"), MAX_ENUM, "array")?;
            let items = object(
                p.get("items")
                    .ok_or_else(|| "array items are required".to_string())?,
                "array items",
            )?;
            allowed(items, &["type", "enum", "oneOf", "anyOf"], "array items")?;
            if items.get("type").and_then(Value::as_str) != Some("string") {
                return Err("only string enum arrays are supported".into());
            }
            if items.contains_key("enum") {
                enum_values(items.get("enum"), "items.enum")?;
            } else {
                titled_values(
                    items.get("anyOf").or_else(|| items.get("oneOf")),
                    "items.anyOf",
                )?;
            }
        }
        other => return Err(format!("unsupported elicitation field type {other:?}")),
    }
    if let Some(default) = p.get("default") {
        validate_value(p, default)?;
    }
    Ok(())
}

fn object<'a>(value: &'a Value, label: &str) -> Result<&'a Map<String, Value>, String> {
    value
        .as_object()
        .ok_or_else(|| format!("{label} must be an object"))
}

fn allowed(object: &Map<String, Value>, keys: &[&str], label: &str) -> Result<(), String> {
    if let Some(key) = object.keys().find(|key| !keys.contains(&key.as_str())) {
        return Err(format!("unsupported {label} keyword {key:?}"));
    }
    Ok(())
}

fn check_length(
    min: Option<&Value>,
    max: Option<&Value>,
    cap: usize,
    label: &str,
) -> Result<(), String> {
    let number = |value: Option<&Value>| -> Result<Option<usize>, String> {
        value
            .map(|v| {
                v.as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or_else(|| format!("invalid {label} length"))
            })
            .transpose()
    };
    let (min, max) = (number(min)?, number(max)?);
    if min.is_some_and(|n| n > cap)
        || max.is_some_and(|n| n > cap)
        || min.zip(max).is_some_and(|(a, b)| a > b)
    {
        return Err(format!(
            "{label} length bounds exceed the supported limit of {cap}"
        ));
    }
    Ok(())
}

fn enum_values(value: Option<&Value>, label: &str) -> Result<Vec<String>, String> {
    let values = value
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{label} must be an array"))?;
    if values.is_empty() || values.len() > MAX_ENUM {
        return Err(format!("{label} must contain 1 to {MAX_ENUM} values"));
    }
    let values = values
        .iter()
        .map(|v| {
            let s = v
                .as_str()
                .filter(|s| s.chars().count() <= 500)
                .ok_or_else(|| format!("invalid {label} value"))?;
            if sensitive(s) {
                return Err("credential-like enum values are not supported".to_string());
            }
            Ok(s.to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut unique = values.clone();
    unique.sort();
    unique.dedup();
    if unique.len() != values.len() {
        return Err(format!("{label} contains duplicates"));
    }
    Ok(values)
}

fn titled_values(value: Option<&Value>, label: &str) -> Result<Vec<String>, String> {
    let values = value
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{label} must be an array"))?;
    if values.is_empty() || values.len() > MAX_ENUM {
        return Err(format!("{label} must contain 1 to {MAX_ENUM} values"));
    }
    let mut out = Vec::new();
    for value in values {
        let item = object(value, label)?;
        allowed(item, &["const", "title"], label)?;
        let const_ = item
            .get("const")
            .and_then(Value::as_str)
            .filter(|s| s.chars().count() <= 500)
            .ok_or_else(|| format!("invalid {label} const"))?;
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| s.chars().count() <= 500)
            .ok_or_else(|| format!("invalid {label} title"))?;
        if sensitive(const_) || sensitive(title) {
            return Err("credential-like enum values are not supported".into());
        }
        out.push(const_.to_string());
    }
    let mut unique = out.clone();
    unique.sort();
    unique.dedup();
    if unique.len() != out.len() {
        return Err(format!("{label} contains duplicates"));
    }
    Ok(out)
}

pub(crate) fn validate_content(schema: &Value, content: &Value) -> Result<(), String> {
    if serde_json::to_string(content)
        .map_err(|e| e.to_string())?
        .len()
        > 64 * 1024
    {
        return Err("response exceeds 64 KiB".into());
    }
    let content = object(content, "response")?;
    let root = object(schema, "schema")?;
    let properties = root
        .get("properties")
        .and_then(Value::as_object)
        .ok_or_else(|| "schema properties are missing".to_string())?;
    if let Some(key) = content.keys().find(|key| !properties.contains_key(*key)) {
        return Err(format!("unknown response field {key:?}"));
    }
    let required: Vec<&str> = root
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    for name in required {
        if !content.contains_key(name) {
            return Err(format!("{name} is required"));
        }
    }
    for (name, value) in content {
        validate_value(
            object(properties.get(name).expect("checked above"), "property")?,
            value,
        )
        .map_err(|e| format!("{name}: {e}"))?;
    }
    Ok(())
}

fn validate_value(schema: &Map<String, Value>, value: &Value) -> Result<(), String> {
    match schema.get("type").and_then(Value::as_str) {
        Some("string") => {
            let text = value
                .as_str()
                .ok_or_else(|| "must be a string".to_string())?;
            let len = text.chars().count();
            let min = schema.get("minLength").and_then(Value::as_u64).unwrap_or(0) as usize;
            let max = schema
                .get("maxLength")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(MAX_TEXT)
                .min(MAX_TEXT);
            if len < min || len > max {
                return Err(format!("length must be between {min} and {max}"));
            }
            match schema.get("format").and_then(Value::as_str) {
                Some("email") if !text.contains('@') || text.chars().any(char::is_whitespace) => {
                    return Err("must be an email address".into());
                }
                Some("uri") if url::Url::parse(text).is_err() => return Err("must be a URI".into()),
                Some("date") if chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d").is_err() => {
                    return Err("must be YYYY-MM-DD".into());
                }
                Some("date-time") if DateTime::parse_from_rfc3339(text).is_err() => {
                    return Err("must be an RFC 3339 date-time".into());
                }
                _ => {}
            }
            if let Some(values) = schema.get("enum") {
                if !enum_values(Some(values), "enum")?.iter().any(|v| v == text) {
                    return Err("is not one of the allowed values".into());
                }
            }
            if let Some(values) = schema.get("oneOf") {
                if !titled_values(Some(values), "oneOf")?
                    .iter()
                    .any(|v| v == text)
                {
                    return Err("is not one of the allowed values".into());
                }
            }
        }
        Some("number") => {
            let number = value
                .as_f64()
                .filter(|n| n.is_finite())
                .ok_or_else(|| "must be a finite number".to_string())?;
            check_number(schema, number)?;
        }
        Some("integer") => {
            let number = value
                .as_f64()
                .filter(|n| n.is_finite() && n.fract() == 0.0)
                .ok_or_else(|| "must be an integer".to_string())?;
            check_number(schema, number)?;
        }
        Some("boolean") => {
            if !value.is_boolean() {
                return Err("must be a boolean".into());
            }
        }
        Some("array") => {
            let values = value
                .as_array()
                .ok_or_else(|| "must be an array".to_string())?;
            let min = schema.get("minItems").and_then(Value::as_u64).unwrap_or(0) as usize;
            let max = schema
                .get("maxItems")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(MAX_ENUM)
                .min(MAX_ENUM);
            if values.len() < min || values.len() > max {
                return Err(format!("must contain {min} to {max} items"));
            }
            let items = object(schema.get("items").expect("validated schema"), "items")?;
            let choices = if let Some(v) = items.get("enum") {
                enum_values(Some(v), "items.enum")?
            } else {
                titled_values(
                    items.get("anyOf").or_else(|| items.get("oneOf")),
                    "items.anyOf",
                )?
            };
            let mut seen = std::collections::HashSet::new();
            for value in values {
                let text = value
                    .as_str()
                    .ok_or_else(|| "items must be strings".to_string())?;
                if !choices.iter().any(|v| v == text) || !seen.insert(text) {
                    return Err("contains an unknown or duplicate choice".into());
                }
            }
        }
        _ => return Err("unsupported field type".into()),
    }
    Ok(())
}

fn check_number(schema: &Map<String, Value>, number: f64) -> Result<(), String> {
    if schema
        .get("minimum")
        .and_then(Value::as_f64)
        .is_some_and(|min| number < min)
        || schema
            .get("maximum")
            .and_then(Value::as_f64)
            .is_some_and(|max| number > max)
    {
        return Err("is outside the allowed range".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boolean_answers_and_defaults_are_typed() {
        for value in [true, false] {
            let schema = json!({"type":"object","properties":{"confirm":{"type":"boolean","default":value}},"required":["confirm"]});
            validate_schema(&schema).unwrap();
            validate_content(&schema, &json!({"confirm":value})).unwrap();
            for bad in [json!(null), json!("true"), json!(1)] {
                assert!(validate_content(&schema, &json!({"confirm":bad})).is_err());
            }
            assert!(validate_content(&schema, &json!({})).is_err());
        }
        assert!(validate_schema(&json!({"type":"object","properties":{"confirm":{"type":"boolean","default":"true"}}})).is_err());
        validate_content(
            &json!({"type":"object","properties":{"confirm":{"type":"boolean"}}}),
            &json!({}),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn registry_keeps_other_owners_waiters_and_completes_duplicates_once() {
        let registry = Registry::default();
        let (id, owner, run_id) = (db::new_id(), db::new_id(), db::new_id());
        let (a, mut ar) = oneshot::channel();
        let (b, br) = oneshot::channel();
        assert!(registry.register(
            id,
            Pending {
                owner,
                run_id,
                tx: vec![a]
            }
        ));
        assert!(registry.register(
            id,
            Pending {
                owner,
                run_id,
                tx: vec![b]
            }
        ));
        registry.complete(
            id,
            db::new_id(),
            run_id,
            Answer {
                action: ElicitationAction::Cancel,
                content: None,
            },
        );
        assert!(matches!(
            ar.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        registry.complete(
            id,
            owner,
            run_id,
            Answer {
                action: ElicitationAction::Accept,
                content: Some(json!({"confirm":false})),
            },
        );
        assert_eq!(ar.await.unwrap().content, Some(json!({"confirm":false})));
        assert_eq!(br.await.unwrap().action, ElicitationAction::Accept);
        registry.complete(
            id,
            owner,
            run_id,
            Answer {
                action: ElicitationAction::Cancel,
                content: None,
            },
        );
        assert!(registry.pending.lock().unwrap().is_empty());
    }

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "minLength": 2, "maxLength": 20},
                "count": {"type": "integer", "minimum": 1, "maximum": 3},
                "choice": {"type": "string", "enum": ["a", "b"]},
                "flags": {"type": "array", "minItems": 1, "maxItems": 2, "items": {"type": "string", "enum": ["x", "y"]}}
            },
            "required": ["name", "choice"]
        })
    }

    #[test]
    fn typed_content_is_checked() {
        validate_schema(&schema()).unwrap();
        validate_content(
            &schema(),
            &json!({"name": "ok", "count": 2, "choice": "a", "flags": ["x"]}),
        )
        .unwrap();
        for bad in [
            json!({"choice": "a"}),
            json!({"name": "x", "choice": "a"}),
            json!({"name": "ok", "choice": "other"}),
            json!({"name": "ok", "choice": "a", "count": 2.5}),
            json!({"name": "ok", "choice": "a", "flags": ["x", "x"]}),
            json!({"name": "ok", "choice": "a", "unknown": true}),
        ] {
            assert!(validate_content(&schema(), &bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn sensitive_and_unsupported_forms_are_refused() {
        assert!(
            validate_schema(
                &json!({"type": "object", "properties": {"password": {"type": "string"}}})
            )
            .is_err()
        );
        assert!(validate_schema(&json!({"type": "object", "properties": {"document": {"type": "object"}}, "required": ["document"]})).is_err());
        assert!(validate_request("url", "Authorize", None, Some("javascript:alert(1)")).is_err());
        assert!(
            validate_request(
                "url",
                "Authorize",
                None,
                Some("https://user:pw@example.com/")
            )
            .is_err()
        );
        assert!(validate_request("url", "Authorize", None, Some("https://example.com/")).is_ok());
    }
}
