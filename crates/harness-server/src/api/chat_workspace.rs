//! Conversation-scoped VM workspace panels. Every operation resolves the
//! owned conversation and project before touching an execution source.
use axum::{Json, extract::{Path, Query, State}};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;
use harness_provisioner::SandboxHandle;
use harness_provisioner::proto::ExecRequest;
use crate::{AppState, auth::AuthUser, db, error::{ApiError, ApiResult}, projects::{self, execution::Context}, store};

async fn context(st: &AppState, u: &AuthUser, conversation: Uuid) -> ApiResult<Context> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let chat = store::get_conversation(&mut tx, conversation).await?;
    if chat.owner_id != u.user.id { return Err(ApiError::Forbidden("Shared project membership permits chat collaboration, not workspace execution.".into())); }
    let id = chat.project_id.ok_or_else(|| ApiError::Conflict("Open a project chat to use workspace files and terminals.".into()))?;
    let ctx = projects::execution::resolve(&mut tx, id).await?;
    tx.commit().await?;
    if !st.cfg.tools_enabled || !crate::sandbox_cfg::sandbox_allowed(st, &u.user).await {
        return Err(ApiError::Forbidden("VM tools are not enabled for this account.".into()));
    }
    if ctx.kind != "sandbox" { return Err(ApiError::Conflict("This workspace uses a connected agent. Its interactive panels are not available yet.".into())); }
    Ok(ctx)
}
async fn sandbox(st: &AppState, u: &AuthUser) -> ApiResult<SandboxHandle> {
    let manager = st.sandboxes.as_ref().ok_or_else(|| ApiError::Conflict("The server has no VM workspace runtime configured.".into()))?;
    manager.ensure(u.user.id).await.map_err(ApiError::Internal)
}
#[derive(Deserialize)] pub struct FileQuery { #[serde(default)] path: String, #[serde(default)] content: bool }
pub async fn files(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>, Query(q): Query<FileQuery>) -> ApiResult<Json<Value>> {
    let ctx = context(&st, &u, id).await?;
    let path = projects::relative_path(&q.path, !q.content)?;
    let _lease = projects::execution::lease(&st.db, u.user.id, &ctx).await?;
    let h = sandbox(&st, &u).await?;
    let files = h.scoped_files(&ctx.workspace_root).map_err(anyhow::Error::from)?;
    if q.content {
        let bytes = files.read(&path, 512 * 1024).await.map_err(anyhow::Error::from)?;
        let content = String::from_utf8(bytes).map_err(|_| ApiError::Unsupported("This file is binary. Text preview is unavailable.".into()))?;
        Ok(Json(json!({"path":path,"content":content})))
    } else {
        let entries = files.list(&path).await.map_err(anyhow::Error::from)?;
        Ok(Json(json!({"path":path,"data":entries})))
    }
}
pub async fn changes(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let ctx = context(&st, &u, id).await?;
    let _lease = projects::execution::lease(&st.db, u.user.id, &ctx).await?;
    let h = sandbox(&st, &u).await?;
    h.scoped_files(&ctx.workspace_root).map_err(anyhow::Error::from)?.list("").await.map_err(anyhow::Error::from)?;
    // No paths or shell fragments are supplied by the caller. Disable external
    // diff commands and text converters in repositories controlled by agents.
    let mut req = ExecRequest::shell("git -c core.fsmonitor=false status --short && printf '\\n--- Unstaged changes ---\\n' && git --no-pager -c core.fsmonitor=false diff --no-ext-diff --no-textconv && printf '\\n--- Staged changes ---\\n' && git --no-pager -c core.fsmonitor=false diff --cached --no-ext-diff --no-textconv").timeout_ms(15000);
    req.cwd = Some(ctx.workspace_root); req.max_output_bytes = Some(256 * 1024);
    let result = h.exec_collect(req).await.map_err(anyhow::Error::from)?;
    Ok(Json(json!({"output":result.stdout_lossy(),"error":result.stderr_lossy(),"status":result.status})))
}

use std::{collections::{HashMap, VecDeque}, sync::{Arc, Mutex, OnceLock}, time::{Duration, Instant}};
use tokio::sync::mpsc;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use harness_provisioner::control::PtyEvent;
use harness_provisioner::proto::PtyOpenRequest;

struct Terminal {
    owner: Uuid, conversation: Uuid,
    input: mpsc::Sender<TerminalInput>,
    output: Mutex<TerminalOutput>,
}
#[derive(Default)] struct TerminalOutput { chunks: VecDeque<(u64, String)>, sequence: u64, bytes: usize, ended: bool }
#[derive(Deserialize)] pub struct TerminalInput { #[serde(default)] data: String, cols: Option<u16>, rows: Option<u16>, #[serde(default)] close: bool }
#[derive(Deserialize)] pub struct TerminalQuery { #[serde(default)] after: u64 }
static TERMINALS: OnceLock<Mutex<HashMap<Uuid, Arc<Terminal>>>> = OnceLock::new();
fn terminals() -> &'static Mutex<HashMap<Uuid, Arc<Terminal>>> { TERMINALS.get_or_init(Default::default) }
// Release quota even when the HTTP request is cancelled during provisioning.
struct Reservation(Option<Uuid>);
impl Drop for Reservation { fn drop(&mut self) { if let Some(id)=self.0 { terminals().lock().unwrap().remove(&id); } } }

pub async fn terminal_open(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let ctx = context(&st, &u, id).await?;
    let session = Uuid::now_v7();
    let (input, mut receiver) = mpsc::channel::<TerminalInput>(32);
    let terminal = Arc::new(Terminal { owner: u.user.id, conversation: id, input, output: Mutex::new(TerminalOutput::default()) });
    {
        let mut all = terminals().lock().unwrap();
        if all.len() >= 128 || all.values().filter(|t| t.owner == u.user.id).count() >= 4 { return Err(ApiError::TooManyRequests); }
        all.insert(session, terminal.clone());
    }
    let mut reservation=Reservation(Some(session));
    let opened = async {
        let _lease = projects::execution::lease(&st.db, u.user.id, &ctx).await?;
        let h = sandbox(&st, &u).await?;
        crate::provider_bridge::configure(&st,u.user.id,u.session_id,&h).await?;
        h.scoped_files(&ctx.workspace_root).map_err(anyhow::Error::from)?.list("").await.map_err(anyhow::Error::from)?;
        // A shell may change any account-owned file: invalidate inferred maps.
        let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
        sqlx::query("UPDATE projects SET map_freshness='unknown',revision=revision+1 WHERE id=$1").bind(ctx.id).execute(&mut *tx).await?;
        tx.commit().await?;
        let req = PtyOpenRequest { cwd: Some(ctx.workspace_root), env: st.sbx.exec_env().into_iter().collect(), ..Default::default() };
        h.pty(req).await.map_err(anyhow::Error::from).map_err(ApiError::from)
    }.await;
    let mut pty = match opened { Ok(p) => p, Err(e) => { terminals().lock().unwrap().remove(&session); return Err(e); } };
    tokio::spawn(async move {
        let mut last_input = Instant::now();
        let mut timeout = tokio::time::interval(Duration::from_secs(15));
        loop {
            tokio::select! {
                _ = timeout.tick() => { if last_input.elapsed() > Duration::from_secs(1800) { break; } }
                message = receiver.recv() => {
                    let Some(message) = message else { break };
                    if message.close { break; }
                    last_input = Instant::now();
                    if let (Some(cols), Some(rows)) = (message.cols, message.rows) {
                        if pty.resize(cols.clamp(20,400), rows.clamp(5,200)).await.is_err() { break; }
                    }
                    if !message.data.is_empty() && pty.write(message.data.as_bytes()).await.is_err() { break; }
                }
                event = pty.next() => match event {
                    Some(Ok(PtyEvent::Output(bytes))) => {
                        let data = STANDARD.encode(&bytes);
                        let mut out = terminal.output.lock().unwrap(); out.sequence += 1;
                        let seq = out.sequence; out.bytes += data.len(); out.chunks.push_back((seq,data));
                        while out.bytes > 512 * 1024 { if let Some((_,data)) = out.chunks.pop_front() { out.bytes -= data.len(); } else { break; } }
                    }
                    _ => break,
                }
            }
        }
        let _ = pty.close().await;
        terminal.output.lock().unwrap().ended = true;
        // Keep the exit/output visible briefly; then release the account quota.
        tokio::time::sleep(Duration::from_secs(30)).await;
        terminals().lock().unwrap().remove(&session);
    });
    reservation.0=None;
    Ok(Json(json!({"id":session,"conversation_id":id})))
}
fn terminal_for(owner: Uuid, conversation: Uuid, session: Uuid) -> ApiResult<Arc<Terminal>> {
    terminals().lock().unwrap().get(&session).filter(|t|t.owner == owner && t.conversation == conversation).cloned().ok_or(ApiError::NotFound)
}
pub async fn terminal_read(State(st): State<AppState>, u: AuthUser, Path((id,session)): Path<(Uuid,Uuid)>, Query(q): Query<TerminalQuery>) -> ApiResult<Json<Value>> {
    context(&st, &u, id).await?;
    let terminal = terminal_for(u.user.id,id,session)?;
    let out = terminal.output.lock().unwrap();
    let truncated = out.chunks.front().is_some_and(|(seq,_)|q.after.saturating_add(1) < *seq);
    Ok(Json(json!({"chunks":out.chunks.iter().filter(|(seq,_)|*seq>q.after).collect::<Vec<_>>(),"sequence":out.sequence,"ended":out.ended,"truncated":truncated})))
}
pub async fn terminal_input(State(st): State<AppState>, u: AuthUser, Path((id,session)): Path<(Uuid,Uuid)>, Json(message): Json<TerminalInput>) -> ApiResult<Json<Value>> {
    // Closing an owned PTY must remain possible even after project archive.
    if !message.close { context(&st, &u, id).await?; }
    if message.data.len() > 16 * 1024 { return Err(ApiError::BadRequest("Terminal input is too large.".into())); }
    let terminal = terminal_for(u.user.id,id,session)?;
    if !message.close {
        // Active typing must keep the account VM alive, without one DB write per key.
        sqlx::query("UPDATE user_sandboxes SET last_used_at=now() WHERE user_id=$1 AND last_used_at < now() - interval '30 seconds'")
            .bind(u.user.id).execute(&st.db).await?;
    }
    terminal.input.try_send(message).map_err(|_|ApiError::Conflict("Terminal is busy or closed.".into()))?;
    Ok(Json(json!({"ok":true})))
}



pub async fn browser(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>, Json(input): Json<Value>) -> ApiResult<Json<Value>> {
    let ctx=context(&st,&u,id).await?;
    let _lease=projects::execution::lease(&st.db,u.user.id,&ctx).await?;
    let h=sandbox(&st,&u).await?;
    crate::browser::execute(&h,&ctx.workspace_root,&st.sbx.exec_env(),&input).await.map(Json).map_err(|e|ApiError::Upstream(e.to_string()))
}

pub async fn terminal_list(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    context(&st,&u,id).await?;
    let data=terminals().lock().unwrap().iter().filter(|(_,t)|t.owner==u.user.id&&t.conversation==id)
        .map(|(session,t)|json!({"id":session,"ended":t.output.lock().unwrap().ended})).collect::<Vec<_>>();
    Ok(Json(json!({"data":data})))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn terminal_sessions_require_both_owner_and_conversation() {
        let owner=Uuid::now_v7(); let chat=Uuid::now_v7(); let session=Uuid::now_v7();
        let (input,_)=mpsc::channel(1);
        terminals().lock().unwrap().insert(session,Arc::new(Terminal {owner,conversation:chat,input,output:Mutex::new(TerminalOutput::default())}));
        let reservation=Reservation(Some(session));
        assert!(terminal_for(owner,chat,session).is_ok());
        assert!(matches!(terminal_for(Uuid::now_v7(),chat,session),Err(ApiError::NotFound)));
        assert!(matches!(terminal_for(owner,Uuid::now_v7(),session),Err(ApiError::NotFound)));
        drop(reservation);
        assert!(matches!(terminal_for(owner,chat,session),Err(ApiError::NotFound)));
    }
}
