//! MCP client: tools from users' and admins' MCP servers join the agent's tool registry.
//!
//! * `http` servers (Streamable HTTP) are called from the Harness server. For a
//!   server registered by a non-admin, every resolved address must be public and
//!   the connection is pinned to the checked address (no SSRF into the LAN);
//!   redirects are not followed. Header values may hold `{{secret:NAME}}`
//!   placeholders, filled from the creator's secrets for matching hosts only.
//! * `stdio` servers run inside the calling user's own sandbox, as the
//!   unprivileged `agent` user, with the egress proxy as their only way out.
//!   The byte stream rides a sandboxd PTY switched to raw mode (no echo, no
//!   line editing), so no protocol change to the sandbox daemon is needed;
//!   the server's stderr goes to `/tmp/mcp-<name>.log` in the sandbox.
//!
//! Connections are kept per (server, user) and closed after 10 idle minutes.
//! MCP output is untrusted text, like web pages.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, anyhow, bail};
use chrono::{DateTime, Utc};
use harness_provisioner::{
    control::{PtyEvent, PtySession},
    proto::PtyOpenRequest,
};
use rmcp::{
    ClientHandler, RoleClient,
    model::{
        CallToolRequestParams, ClientConfig, ElicitRequestParams, ElicitResult, ElicitationAction,
        ElicitationCapability, FormElicitationCapability, InputRequest, InputResponses,
        ProgressNotificationParam, ServerResult, TASKS_EXTENSION_ID, TaskStatusNotificationParams,
        UrlElicitationCapability,
    },
    service::{NotificationContext, RequestContext, RunningService},
};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{AppState, db, tools::ToolOutput};

const IDLE_CLOSE: Duration = Duration::from_secs(600);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(90);
const CALL_TIMEOUT: Duration = Duration::from_secs(180);
const MAX_RESULT_CHARS: usize = 16_000;
const READY: &[u8] = harness_provisioner::control::RAW_PTY_READY;
const MAX_INPUT_ROUNDS: usize = 8;

pub mod elicitation;
mod file_store;
pub mod files;
mod read_tools;
pub mod tasks;

#[derive(Clone)]
pub struct CallContext {
    pub owner: Uuid,
    pub run_id: Uuid,
    pub conversation_id: Uuid,
    pub cancel: CancellationToken,
}

pub struct CallHandler {
    st: AppState,
    call: CallContext,
    server: ServerRow,
    task: Mutex<Option<Uuid>>,
    inputs: AtomicUsize,
    connection_id: Uuid,
    file_call: std::sync::atomic::AtomicBool,
    authorization: Arc<Mutex<Option<String>>>,
}

impl CallHandler {
    fn new(st: AppState, call: CallContext, server: ServerRow) -> Self {
        Self {
            st,
            call,
            server,
            task: Mutex::new(None),
            inputs: AtomicUsize::new(0),
            connection_id: db::new_id(),
            file_call: Default::default(),
            authorization: Default::default(),
        }
    }

    pub fn bind_task(&self, id: Uuid) {
        *self.task.lock().unwrap() = Some(id);
    }

    fn authorization(&self) -> Option<String> {
        self.authorization.lock().unwrap().clone()
    }
}

impl ClientHandler for CallHandler {
    fn get_info(&self) -> ClientConfig {
        let mut config = ClientConfig::default();
        config
            .capabilities
            .extensions
            .get_or_insert_with(Default::default)
            .insert(TASKS_EXTENSION_ID.into(), Default::default());
        config.capabilities.elicitation = Some(
            ElicitationCapability::new()
                .with_form(FormElicitationCapability::new())
                .with_url(UrlElicitationCapability::new()),
        );
        config
    }

    async fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        context: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, rmcp::ErrorData> {
        if self.inputs.fetch_add(1, Ordering::Relaxed) >= MAX_INPUT_ROUNDS {
            return Ok(ElicitResult::new(ElicitationAction::Decline));
        }
        let task_id = *self.task.lock().unwrap();
        let key = format!("callback:{}:{}", self.connection_id, context.id);
        tokio::select! {
            biased;
            _ = self.call.cancel.cancelled() => Ok(ElicitResult::new(ElicitationAction::Cancel)),
            _ = context.ct.cancelled() => Ok(ElicitResult::new(ElicitationAction::Cancel)),
            result = elicitation::ask(&self.st, &self.call, &self.server, task_id, key, request) => Ok(result),
        }
    }

    async fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _: NotificationContext<RoleClient>,
    ) {
        if self.file_call.load(Ordering::Relaxed) {
            return;
        }
        let task_id = *self.task.lock().unwrap();
        if let Some(id) = task_id {
            tasks::progress(&self.st, self.call.owner, id, params).await;
        } else {
            let data = json!({"run_id": self.call.run_id, "server_id": self.server.id, "progress": params});
            if data.to_string().len() <= 64 * 1024 {
                if let Some(run) = self.st.runs.get(self.call.run_id, self.call.owner) {
                    run.emit("mcp.progress", data);
                }
            }
        }
    }

    async fn on_task_status(
        &self,
        params: TaskStatusNotificationParams,
        _: NotificationContext<RoleClient>,
    ) {
        let task_id = *self.task.lock().unwrap();
        if let Some(id) = task_id {
            if let Ok(row) = tasks::get(&self.st, self.call.owner, id).await {
                if row.server_id == self.server.id
                    && row.provider_task_id == params.task.task.task_id
                {
                    tasks::notification(&self.st, self.call.owner, self.server.id, params.task)
                        .await;
                }
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
pub struct ServerRow {
    pub id: Uuid,
    pub owner_id: Option<Uuid>,
    pub name: String,
    pub transport: String,
    pub url: Option<String>,
    pub command: Option<String>,
    #[serde(skip)]
    pub headers: Value,
    pub enabled: bool,
    pub trusted: bool,
    pub tools: Value,
    pub last_error: Option<String>,
    pub checked_at: Option<DateTime<Utc>>,
    #[serde(skip)]
    pub created_by: Option<Uuid>,
    #[serde(skip)]
    pub files_capability: Option<Value>,
}

pub const SERVER_COLS: &str = "id, owner_id, name, transport, url, command, headers, enabled, trusted, tools, last_error, checked_at, created_by, files_capability";

impl ServerRow {
    /// API view: tool summaries, header names only (values may embed placeholders).
    pub fn view(&self, viewer: Uuid, admin: bool) -> Value {
        let configuration = admin || self.owner_id == Some(viewer);
        let tools: Vec<Value> = self
            .tools
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|t| json!({ "name": t["name"], "description": t["description"] }))
                    .collect()
            })
            .unwrap_or_default();
        let header_names: Vec<&str> = self
            .headers
            .as_object()
            .map(|o| o.keys().map(String::as_str).collect())
            .unwrap_or_default();
        json!({
            "id": self.id, "name": self.name, "scope": if self.owner_id.is_none() { "global" } else { "mine" },
            "transport": self.transport, "url": if configuration { self.url.as_deref() } else { None }, "command": if configuration { self.command.as_deref() } else { None }, "enabled": self.enabled,
            "trusted": self.trusted, "tools": tools, "headers": header_names,
            "last_error": if configuration { self.last_error.clone() } else { self.last_error.as_ref().map(|_| "Connector connection failed; contact an administrator".into()) }, "checked_at": self.checked_at,
        })
    }
}

struct Conn {
    svc: RunningService<RoleClient, ()>,
    last: Mutex<Instant>,
}

#[derive(Default)]
pub struct Manager {
    pub files: files::Policy,
    pub tasks: tasks::Pollers,
    pub elicit: elicitation::Registry,
    conns: Mutex<HashMap<(Uuid, Uuid), Arc<Conn>>>,
    /// One connect at a time per (server, user).
    connecting: Mutex<HashMap<(Uuid, Uuid), Arc<tokio::sync::Mutex<()>>>>,
    calls: Mutex<HashMap<Uuid, (Uuid, Uuid, CancellationToken)>>,
}

impl Manager {
    pub fn from_env() -> anyhow::Result<Self> {
        Ok(Self {
            files: files::Policy::from_env()?,
            ..Self::default()
        })
    }
    pub fn stop_calls_owner(&self, owner: Uuid) {
        for (who, _, token) in self.calls.lock().unwrap().values() {
            if *who == owner {
                token.cancel();
            }
        }
        self.conns
            .lock()
            .unwrap()
            .retain(|(_, who), _| *who != owner);
    }

    pub fn stop_calls_server(&self, server: Uuid) {
        for (_, which, token) in self.calls.lock().unwrap().values() {
            if *which == server {
                token.cancel();
            }
        }
    }

    pub fn stop_calls_sandbox(&self, owner: Uuid, servers: &[Uuid]) {
        for (who, server, token) in self.calls.lock().unwrap().values() {
            if *who == owner && servers.contains(server) {
                token.cancel();
            }
        }
        self.conns
            .lock()
            .unwrap()
            .retain(|(server, who), _| *who != owner || !servers.contains(server));
    }
    /// Close connections idle for 10 minutes. Call periodically.
    pub fn sweep(&self) {
        self.conns
            .lock()
            .unwrap()
            .retain(|_, c| c.last.lock().unwrap().elapsed() < IDLE_CLOSE);
    }

    /// Drop every connection to a server (after an edit or delete).
    pub fn forget_server(&self, server: Uuid) {
        self.conns.lock().unwrap().retain(|(s, _), _| *s != server);
    }

    fn get(&self, key: (Uuid, Uuid)) -> Option<Arc<Conn>> {
        let c = self.conns.lock().unwrap().get(&key).cloned()?;
        if c.svc.is_closed() {
            self.conns.lock().unwrap().remove(&key);
            return None;
        }
        *c.last.lock().unwrap() = Instant::now();
        Some(c)
    }
}

struct ActiveCall {
    state: AppState,
    id: Uuid,
}

impl Drop for ActiveCall {
    fn drop(&mut self) {
        self.state.sbx.mcp.calls.lock().unwrap().remove(&self.id);
    }
}

/// Tools offered to one run, and where each one goes.
#[derive(Default)]
pub struct RunTools {
    pub defs: Vec<Value>,
    routes: HashMap<String, Route>,
    readers: bool,
    sandbox: bool,
}

#[derive(Clone)]
struct Route {
    server: ServerRow,
    tool: String,
    schema: Value,
}

impl RunTools {
    pub fn handles(&self, name: &str) -> bool {
        (self.readers && read_tools::is_tool(name)) || self.routes.contains_key(name)
    }
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The enabled servers `owner` can use (theirs and global ones), with their cached tools.
pub async fn run_tools(st: &AppState, owner: Uuid, sandbox: bool, conversation: Uuid) -> RunTools {
    let mut out = RunTools::default();
    if !st.sbx.settings.mcp_enabled {
        return out;
    }
    out.readers = true;
    out.sandbox = sandbox;
    out.defs.extend(read_tools::definitions());
    let rows = async {
        let mut tx = db::tenant_tx(&st.db, owner).await?;
        let r: Vec<ServerRow> = sqlx::query_as(&format!("SELECT {SERVER_COLS} FROM mcp_servers WHERE enabled ORDER BY owner_id NULLS FIRST, name"))
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(r)
    }
    .await;
    let rows = match rows {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(%owner, error = %e, "listing MCP servers failed");
            return out;
        }
    };
    for s in rows {
        if crate::integration_scopes::require(st, owner, "mcp", s.id, conversation).await.is_err() {
            continue;
        }
        // stdio servers live in the user's sandbox.
        if s.transport == "stdio" && !sandbox {
            continue;
        }
        let Some(tools) = s.tools.as_array() else {
            continue;
        };
        for t in tools {
            let Some(tname) = t["name"].as_str() else {
                continue;
            };
            let mut name = format!("mcp_{}__{}", s.name, sanitize(tname));
            name.truncate(64);
            if out.routes.contains_key(&name) {
                continue; // a user's server with the same name as a global one: first wins
            }
            let desc = t["description"].as_str().unwrap_or("");
            let mut params = t["inputSchema"].clone();
            if !params.is_object() {
                params = json!({ "type": "object", "properties": {} });
            }
            let schema = params.clone();
            if files::model_schema(
                &mut params,
                st.sbx.mcp.files.enabled && st.rag.is_some() && s.files_capability.is_some(),
            )
            .is_err()
            {
                continue;
            }
            out.defs.push(json!({ "type": "function", "function": {
                "name": name,
                "description": format!("[MCP server \"{}\"] {}", s.name, desc.chars().take(1000).collect::<String>()),
                "parameters": params,
            }}));
            out.routes.insert(
                name,
                Route {
                    server: s.clone(),
                    tool: tname.to_string(),
                    schema,
                },
            );
        }
    }
    out
}

/// Run one logical call. Transport uncertainty never causes fresh execution.
pub async fn call(
    st: &AppState,
    call: &CallContext,
    tools: &RunTools,
    name: &str,
    args: &str,
) -> anyhow::Result<ToolOutput> {
    if tools.readers && read_tools::is_tool(name) {
        return read_tools::run(st, call, tools.sandbox, name, args).await;
    }
    let route = tools.routes.get(name).context("unknown MCP tool")?;
    crate::integration_scopes::require(st, call.owner, "mcp", route.server.id, call.conversation_id).await?;
    if args.len() > 128 * 1024 {
        bail!("MCP arguments exceed limit");
    }
    let arguments: Value = if args.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(args).context("tool arguments are not valid JSON")?
    };
    let arguments = arguments
        .as_object()
        .cloned()
        .context("tool arguments must be a JSON object")?;
    let lifetime = CancellationToken::new();
    let mut guard = Some(lifetime.clone().drop_guard());
    let id = db::new_id();
    {
        let mut calls = st.sbx.mcp.calls.lock().unwrap();
        if calls.len() >= 64 {
            bail!("too many active MCP calls");
        }
        calls.insert(id, (call.owner, route.server.id, lifetime.clone()));
    }
    let _registration = ActiveCall {
        state: st.clone(),
        id,
    };
    let scoped = CallContext {
        cancel: lifetime.clone(),
        ..call.clone()
    };
    let execution = async {
        let current = files::active(st, &scoped, &route.server).await?;
        let mut svc = connect_for_call(st, &scoped, &current).await?;
        let capability = files::negotiated(st, svc.peer_info().as_deref());
        let mut arguments = Value::Object(arguments);
        let mut transfer = files::Session::prepare(
            st,
            &scoped,
            &current,
            capability,
            svc.service().authorization(),
            &route.schema,
            &mut arguments,
        )
        .await?;
        svc.service()
            .file_call
            .store(transfer.enabled, Ordering::Relaxed);
        let mut params = CallToolRequestParams::new(route.tool.clone())
            .with_arguments(arguments.as_object().unwrap().clone());
        params.meta = Some(rmcp::model::RequestMetaObject::with_progress_token(
            rmcp::model::ProgressToken(rmcp::model::NumberOrString::String(id.to_string().into())),
        ));
        let mut rounds = 0;
        loop {
            transfer.validate(st, &scoped, &current).await?;
            let response = files::request(
                &svc,
                rmcp::model::ClientRequest::CallToolRequest(rmcp::model::CallToolRequest::new(
                    params.clone(),
                )),
                transfer.enabled,
            )
            .await?;
            match response {
                ServerResult::CallToolResult(result) => {
                    let value = transfer
                        .complete(st, &scoped, &current, serde_json::to_value(result)?)
                        .await?;
                    let text = clip(&result_text(&value), MAX_RESULT_CHARS);
                    let _ = svc.close_with_timeout(Duration::from_secs(1)).await;
                    if value["isError"].as_bool() == Some(true) {
                        bail!("{text}");
                    }
                    return Ok(ToolOutput {
                        text,
                        sources: vec![],
                    });
                }
                ServerResult::InputRequiredResult(input) => {
                    if rounds >= MAX_INPUT_ROUNDS {
                        bail!("MCP input round limit reached");
                    }
                    rounds += 1;
                    if input
                        .request_state
                        .as_ref()
                        .is_some_and(|state| state.len() > 64 * 1024)
                    {
                        bail!("MCP request state exceeds the supported bound");
                    }
                    params.request_state = input.request_state;
                    params.input_responses = match input.input_requests {
                        None => None,
                        Some(requests) => {
                            if requests.len() > MAX_INPUT_ROUNDS {
                                bail!("too many MCP input requests");
                            }
                            let mut responses = InputResponses::new();
                            for (key, request) in requests {
                                if key.is_empty()
                                    || key.len() > 512
                                    || key.chars().any(char::is_control)
                                {
                                    bail!("invalid MCP input key");
                                }
                                let answer = match request {
                                    InputRequest::Elicitation(request) => {
                                        elicitation::ask(
                                            st,
                                            &scoped,
                                            &route.server,
                                            None,
                                            key.clone(),
                                            request.params,
                                        )
                                        .await
                                    }
                                    _ => bail!(
                                        "unsupported MCP input request; model sampling and filesystem roots are disabled"
                                    ),
                                };
                                responses.insert(key, serde_json::to_value(answer)?);
                            }
                            Some(responses)
                        }
                    };
                }
                ServerResult::CustomResult(result) => {
                    params.request_state =
                        Some(transfer.upload(st, &scoped, &current, result.0).await?);
                    params.input_responses = None;
                }
                ServerResult::CreateTaskResult(created) => {
                    let row = tasks::start(
                        st,
                        &scoped,
                        &current,
                        created,
                        &route.tool,
                        svc,
                        transfer.enabled,
                    )
                    .await?;
                    if let Some(guard) = guard.take() {
                        guard.disarm();
                    }
                    return Ok(ToolOutput { text: json!({"mcp_task": row.view(), "message":"Task accepted; completion is pending"}).to_string(), sources: vec![] });
                }
                _ => bail!("unsupported MCP response"),
            }
        }
    };
    tokio::select! {
        biased;
        _ = call.cancel.cancelled() => bail!("MCP call cancelled; any remote operation may still be running"),
        _ = lifetime.cancelled() => bail!("MCP access was revoked; any remote operation may still be running"),
        result = tokio::time::timeout(CALL_TIMEOUT, execution) => result.map_err(|_| anyhow!("MCP call timed out; the operation may have executed and was not retried"))?,
    }
}
fn result_text(v: &Value) -> String {
    let mut parts = Vec::new();
    for c in v["content"].as_array().into_iter().flatten() {
        match c["type"].as_str() {
            Some("text") => parts.push(c["text"].as_str().unwrap_or("").to_string()),
            Some("image") => {
                parts.push(format!("[image {}]", c["mimeType"].as_str().unwrap_or("")))
            }
            Some("audio") => parts.push("[audio]".into()),
            Some("resource") => {
                let r = &c["resource"];
                parts.push(
                    r["text"].as_str().map(str::to_string).unwrap_or_else(|| {
                        format!("[resource {}]", r["uri"].as_str().unwrap_or(""))
                    }),
                );
            }
            Some("resource_link") => {
                parts.push(format!("[link {}]", c["uri"].as_str().unwrap_or("")))
            }
            _ => {}
        }
    }
    if parts.is_empty() {
        if let Some(sc) = v.get("structuredContent").filter(|s| !s.is_null()) {
            return sc.to_string();
        }
        return "(no output)".into();
    }
    parts.join("\n")
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let mut out: String = s.chars().take(n).collect();
    out.push_str("\n…[truncated]");
    out
}

async fn connection(st: &AppState, owner: Uuid, s: &ServerRow) -> anyhow::Result<Arc<Conn>> {
    let user = crate::accounts::get_user(&st.db, owner).await?;
    let current = skills::server(st, owner, s.id).await?;
    if user.disabled || user.role == "pending" || !st.sbx.settings.mcp_enabled || !current.enabled {
        bail!("MCP access is disabled");
    }
    if current.transport == "stdio" && !crate::sandbox_cfg::sandbox_allowed(st, &user).await {
        bail!("sandbox access is disabled");
    }
    let s = &current;
    let key = (s.id, owner);
    if let Some(c) = st.sbx.mcp.get(key) {
        return Ok(c);
    }
    let lock = st
        .sbx
        .mcp
        .connecting
        .lock()
        .unwrap()
        .entry(key)
        .or_default()
        .clone();
    let _g = tokio::time::timeout(CONNECT_TIMEOUT, lock.lock())
        .await
        .map_err(|_| anyhow!("MCP discovery is busy; try again"))?;
    if let Some(c) = st.sbx.mcp.get(key) {
        return Ok(c);
    }
    let svc = tokio::time::timeout(CONNECT_TIMEOUT, connect(st, owner, s))
        .await
        .map_err(|_| anyhow!("connecting to MCP server {:?} timed out", s.name))??;
    let c = Arc::new(Conn {
        svc,
        last: Mutex::new(Instant::now()),
    });
    st.sbx.mcp.conns.lock().unwrap().insert(key, c.clone());
    Ok(c)
}

async fn connect(
    st: &AppState,
    owner: Uuid,
    s: &ServerRow,
) -> anyhow::Result<RunningService<RoleClient, ()>> {
    let cancel = CancellationToken::new();
    let guard = cancel.clone().drop_guard();
    let service = connect_using(st, owner, s, (), cancel, None).await?;
    guard.disarm();
    Ok(service)
}

pub async fn connect_for_call(
    st: &AppState,
    call: &CallContext,
    s: &ServerRow,
) -> anyhow::Result<RunningService<RoleClient, CallHandler>> {
    let connect = async {
        let user = crate::accounts::get_user(&st.db, call.owner).await?;
        if user.disabled || user.role == "pending" || !st.sbx.settings.mcp_enabled {
            bail!("MCP access is disabled");
        }
        let server = skills::server(st, call.owner, s.id).await?;
        crate::integration_scopes::require(st, call.owner, "mcp", server.id, call.conversation_id).await?;
        if !server.enabled {
            bail!("MCP connector is disabled");
        }
        if server.transport == "stdio" && !crate::sandbox_cfg::sandbox_allowed(st, &user).await {
            bail!("sandbox access is disabled");
        }
        let handler = CallHandler::new(st.clone(), call.clone(), server.clone());
        let authorization = handler.authorization.clone();
        let cancel = call.cancel.child_token();
        let guard = cancel.clone().drop_guard();
        let service = connect_using(
            st,
            call.owner,
            &server,
            handler,
            cancel,
            Some(&authorization),
        )
        .await
        .map_err(|_| anyhow!("MCP connection failed; inspect the connector configuration"))?;
        guard.disarm();
        Ok(service)
    };
    tokio::select! {
        biased;
        _ = call.cancel.cancelled() => bail!("MCP connection cancelled"),
        result = tokio::time::timeout(CONNECT_TIMEOUT, connect) => result.map_err(|_| anyhow!("MCP connection timed out"))?,
    }
}

async fn connect_using<H: ClientHandler>(
    st: &AppState,
    owner: Uuid,
    s: &ServerRow,
    handler: H,
    cancel: CancellationToken,
    authorization: Option<&Mutex<Option<String>>>,
) -> anyhow::Result<RunningService<RoleClient, H>> {
    match s.transport.as_str() {
        "http" => connect_http(st, s, handler, cancel, authorization).await,
        "stdio" => connect_stdio(st, owner, s, handler, cancel).await,
        other => bail!("unknown transport {other:?}"),
    }
}

async fn connect_http<H: ClientHandler>(
    st: &AppState,
    s: &ServerRow,
    handler: H,
    cancel: CancellationToken,
    authorization: Option<&Mutex<Option<String>>>,
) -> anyhow::Result<RunningService<RoleClient, H>> {
    use rmcp::transport::{
        StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
    };

    let raw = s.url.as_deref().context("server has no URL")?;
    let url = url::Url::parse(raw).context("not a valid URL")?;
    if url.scheme() != "https" && url.scheme() != "http" {
        bail!("MCP URLs must be http or https");
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("MCP URLs cannot contain userinfo; use a secret Authorization header reference");
    }
    let host = url.host_str().context("URL has no host")?.to_string();
    let port = url.port_or_known_default().context("URL has no port")?;
    let creator = s.created_by.or(s.owner_id);
    let creator_admin = match creator {
        Some(c) => crate::accounts::get_user(&st.db, c)
            .await
            .map(|u| u.is_admin())
            .unwrap_or(false),
        None => false,
    };

    let mut b = reqwest13::Client::builder()
        .retry(reqwest13::retry::never())
        .redirect(reqwest13::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .user_agent("harness-mcp/0.1");
    if !creator_admin {
        // Only admins may point Harness at private addresses.
        let addr = harness_egress::net::resolve_public(&host, port)
            .await
            .map_err(anyhow::Error::msg)?;
        b = b.resolve(&host, addr);
    }
    let client = b.build()?;

    crate::mcp_oauth::ensure_fresh(st, s).await;
    let mut headers = HashMap::new();
    if let Some(obj) = s.headers.as_object().filter(|o| !o.is_empty()) {
        let secrets = match (creator, &st.sbx.sealer) {
            (Some(c), Some(sealer)) => {
                let mut tx = db::tenant_tx(&st.db, c).await?;
                let b = crate::secrets::bindings(&mut tx, sealer, c).await?;
                tx.commit().await?;
                b
            }
            _ => Vec::new(),
        };
        for (k, v) in obj {
            let v = v.as_str().unwrap_or_default();
            let (filled, _) = harness_egress::policy::fill_placeholders(v, &secrets, &host)
                .map_err(anyhow::Error::msg)?;
            headers.insert(
                axum::http::HeaderName::from_bytes(k.as_bytes())
                    .with_context(|| format!("bad header name {k:?}"))?,
                axum::http::HeaderValue::from_str(&filled).context("bad header value")?,
            );
        }
    }
    if let Some(slot) = authorization {
        // Capture exactly the resolved header installed on this connection, including
        // duplicate-case normalization. Rotation cannot swap credentials mid-call.
        *slot.lock().unwrap() = headers
            .get(&axum::http::header::AUTHORIZATION)
            .map(|value| value.to_str().map(str::to_owned))
            .transpose()?;
    }
    let cfg = StreamableHttpClientTransportConfig::with_uri(url.as_str().to_string())
        .reinit_on_expired_session(false)
        .max_json_response_size(2 * 1024 * 1024)
        .max_sse_event_size(2 * 1024 * 1024)
        .max_error_response_size(0)
        .custom_headers(headers);
    let transport = StreamableHttpClientTransport::with_client(client, cfg);
    Ok(
        rmcp::service::serve_client_with_lifecycle_and_ct(handler, transport, lifecycle(), cancel)
            .await
            .map_err(|_| anyhow!("MCP handshake failed"))?,
    )
}

async fn connect_stdio<H: ClientHandler>(
    st: &AppState,
    owner: Uuid,
    s: &ServerRow,
    handler: H,
    cancel: CancellationToken,
) -> anyhow::Result<RunningService<RoleClient, H>> {
    let sb = st
        .sandboxes
        .as_deref()
        .context("sandboxes are not available on this server")?;
    let cmd = s.command.as_deref().context("server has no command")?;
    let h = sb.ensure(owner).await?;
    let argv = harness_provisioner::control::raw_pty_argv(cmd, &format!("/tmp/mcp-{}.log", s.name));
    let mut env = std::collections::BTreeMap::new();
    if st.sbx.egress.is_some() {
        env.extend(harness_egress::proxy_env(&st.sbx.settings.egress_proxy_url));
    }
    let pty = h
        .pty(PtyOpenRequest {
            argv: Some(argv),
            cols: 400,
            rows: 50,
            env,
            cwd: None,
        })
        .await
        .context("starting the MCP server in the sandbox")?;
    let (ours, theirs) = tokio::io::duplex(256 * 1024);
    tokio::spawn(bridge(pty, ours));
    let (r, w) = tokio::io::split(theirs);
    let transport = rmcp::transport::async_rw::AsyncRwTransport::<RoleClient, _, _>::new(r, w)
        .with_max_line_length(2 * 1024 * 1024);
    Ok(
        rmcp::service::serve_client_with_lifecycle_and_ct(handler, transport, lifecycle(), cancel)
            .await
            .map_err(|_| {
                anyhow!(
                    "MCP handshake failed (see /tmp/mcp-{}.log in the sandbox)",
                    s.name
                )
            })?,
    )
}

fn lifecycle() -> rmcp::service::ClientLifecycleMode {
    rmcp::service::ClientLifecycleMode::Auto {
        preferred_versions: vec![rmcp::model::ProtocolVersion::V_2026_07_28],
        legacy_version: Some(rmcp::model::ProtocolVersion::V_2025_11_25),
    }
}

/// Shuttle bytes between the rmcp transport and the sandbox PTY. Nothing is
/// written to the PTY until the shell has switched it to raw mode and printed
/// the ready marker; everything before the marker is discarded.
async fn bridge(mut pty: PtySession, io: DuplexStream) {
    let writer = pty.writer();
    let (mut rd, mut wr) = tokio::io::split(io);
    let ready = Arc::new(tokio::sync::Notify::new());
    let ready_rx = ready.clone();
    let to_pty = async move {
        ready_rx.notified().await;
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            match rd.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if writer.write(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = writer.close().await;
    };
    let from_pty = async move {
        let mut pre: Vec<u8> = Vec::new();
        let mut open = false;
        while let Some(ev) = pty.next().await {
            match ev {
                Ok(PtyEvent::Output(d)) => {
                    if open {
                        if wr.write_all(&d).await.is_err() {
                            break;
                        }
                        continue;
                    }
                    pre.extend_from_slice(&d);
                    if let Some(p) = pre.windows(READY.len()).position(|w| w == READY) {
                        let mut rest = &pre[p + READY.len()..];
                        // Skip the marker's line end (raw mode: "\n"; if stty failed: "\r\n").
                        while let [b'\r' | b'\n', tail @ ..] = rest {
                            rest = tail;
                        }
                        if wr.write_all(rest).await.is_err() {
                            break;
                        }
                        open = true;
                        ready.notify_one();
                    } else if pre.len() > 64 * 1024 {
                        break;
                    }
                }
                Ok(PtyEvent::Exited(_)) | Err(_) => break,
            }
        }
        let _ = wr.shutdown().await;
    };
    tokio::select! {
        _ = to_pty => {},
        _ = from_pty => {},
    }
}

/// Connect afresh, list the server's tools and store them (and any error) on the row.
pub async fn refresh(st: &AppState, owner: Uuid, s: &ServerRow) -> anyhow::Result<ServerRow> {
    st.sbx.mcp.forget_server(s.id);
    let listed = async {
        let conn = connection(st, owner, s).await?;
        let capability = files::negotiated(st, conn.svc.peer_info().as_deref());
        let tools = tokio::time::timeout(Duration::from_secs(60), async {
            let mut tools = Vec::new();
            let mut cursor = None;
            let mut seen = std::collections::HashSet::new();
            for _ in 0..50 {
                let mut params = rmcp::model::PaginatedRequestParams::default();
                params.cursor = cursor;
                let result = files::request(
                    &conn.svc,
                    rmcp::model::ClientRequest::ListToolsRequest(rmcp::model::ListToolsRequest {
                        method: Default::default(),
                        params: Some(params),
                        extensions: Default::default(),
                    }),
                    capability.is_some(),
                )
                .await?;
                let ServerResult::ListToolsResult(page) = result else {
                    bail!("invalid MCP tools page");
                };
                tools.extend(page.tools);
                if tools.len() > 512 {
                    bail!("too many MCP tools");
                }
                cursor = page.next_cursor;
                if cursor.is_none() {
                    return anyhow::Ok(tools);
                }
                if !seen.insert(cursor.clone()) {
                    bail!("repeated MCP tools cursor");
                }
            }
            bail!("too many MCP tools pages")
        })
        .await
        .map_err(|_| anyhow!("listing tools timed out"))??;
        anyhow::Ok((serde_json::to_value(&tools)?, capability))
    }
    .await;
    let (tools, capability, err) = match listed {
        Ok((t, c)) => (Some(t), c, None),
        Err(e) => (None, None, Some(format!("{e:#}"))),
    };
    // Global rows are written in a system transaction (the caller checked admin rights).
    let mut tx = if s.owner_id.is_none() {
        db::system_tx(&st.db).await?
    } else {
        db::tenant_tx(&st.db, owner).await?
    };
    let row: ServerRow = sqlx::query_as(&format!(
        "UPDATE mcp_servers SET tools = COALESCE($2, tools), last_error = $3, files_capability=$4, checked_at = now() WHERE id = $1 RETURNING {SERVER_COLS}"
    ))
    .bind(s.id)
    .bind(tools)
    .bind(err)
    .bind(capability)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row)
}

pub mod skills;

#[cfg(test)]
mod workflow_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn result_text_handles_blocks() {
        let v = json!({ "content": [ { "type": "text", "text": "a" }, { "type": "image", "mimeType": "image/png", "data": "" } ] });
        assert_eq!(result_text(&v), "a\n[image image/png]");
        assert_eq!(
            result_text(&json!({ "content": [], "structuredContent": { "x": 1 } })),
            "{\"x\":1}"
        );
        assert_eq!(result_text(&json!({ "content": [] })), "(no output)");
    }

    #[test]
    fn names_are_sanitized() {
        assert_eq!(sanitize("get.weather now"), "get_weather_now");
    }
}
