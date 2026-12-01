//! Scoped local-model access for official CLI sessions, and model-to-CLI delegation.
use std::time::Duration;
use anyhow::{Context, ensure};
use axum::{Json, extract::State, http::{HeaderMap, header}};
use harness_provisioner::{SandboxHandle, proto::ExecRequest};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;
use crate::{AppState, accounts, engine::ChatMessage, engine_sched::Priority, error::{ApiError, ApiResult}};

const SCRIPT: &str = include_str!("provider_delegate.py");
const INSTALL: &str = r#"import json,os,pathlib,sys,tempfile
d=json.load(sys.stdin)
home=pathlib.Path.home()
def write(path,content,mode):
 path.parent.mkdir(parents=True,exist_ok=True,mode=0o700)
 fd,tmp=tempfile.mkstemp(dir=path.parent)
 try:
  with os.fdopen(fd,'w') as f:f.write(content)
  os.chmod(tmp,mode);os.replace(tmp,path)
 finally:
  if os.path.exists(tmp):os.unlink(tmp)
write(home/'.local/lib/harness/delegate.py',d['script'],0o700)
write(home/'.local/bin/harness-delegate','#!/bin/sh\nexec python3 "$HOME/.local/lib/harness/delegate.py" "$@"\n',0o700)
if 'token' in d:write(home/'.local/state/harness/bridge.json',json.dumps({'url':d['url'],'token':d['token']}),0o600)
"#;

pub const ROLES: [&str; 5] = ["consultant","planner","coder","reviewer","qa"];

pub fn definition() -> Value {
    json!({"type":"function","function":{"name":"delegate_agent","description":"Ask Claude, Codex or the local model for a second opinion, plan, review, code or QA. Prefer `role` (consultant, planner, coder, reviewer, qa): each role has a configured main model and backup, and falls back to the local model if both fail. Or name a `provider` directly. Supply a self-contained task and context; consult mode returns advice; work mode edits the current project and runs tests (coder and qa default to work in a project). Use work only for an authorized coding task; review the returned results. One worker at a time, no recursive delegation.","parameters":{"type":"object","properties":{"role":{"type":"string","enum":ROLES},"mode":{"type":"string","enum":["consult","work"]},"provider":{"type":"string","enum":["claude","codex","deepseek"]},"prompt":{"type":"string","maxLength":48000}},"required":["prompt"],"additionalProperties":false}}})
}

/// One delegation target: a provider and, for Claude/Codex, an optional model name.
#[derive(Debug, Clone, PartialEq)]
pub struct Target { pub provider: String, pub model: Option<String> }

fn parse_target(raw: &str) -> anyhow::Result<Target> {
    let (provider, model) = match raw.split_once(':') { Some((p, m)) => (p, Some(m)), None => (raw, None) };
    ensure!(matches!(provider,"claude"|"codex"|"deepseek"), "Unknown provider {provider:?} in delegation roles");
    if let Some(m) = model {
        ensure!(!m.is_empty() && m.len() <= 64 && !m.starts_with('-') && m.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)), "Invalid model name {m:?} in delegation roles");
    }
    Ok(Target{provider:provider.to_owned(), model:model.filter(|_| provider!="deepseek").map(str::to_owned)})
}

/// Reads HARNESS_DELEGATE_ROLES, e.g. {"reviewer":["claude:claude-opus-5-5","codex:gpt-5.6-sol"]}.
/// Every chain ends with the local model, so a role still answers when both cloud models fail.
pub fn role_chain(config: Option<&str>, role: &str) -> anyhow::Result<Vec<Target>> {
    ensure!(ROLES.contains(&role), "Choose a role: consultant, planner, coder, reviewer or qa");
    let mut chain = Vec::new();
    if let Some(raw) = config.filter(|c| !c.trim().is_empty()) {
        let map: std::collections::HashMap<String, Vec<String>> = serde_json::from_str(raw).context("HARNESS_DELEGATE_ROLES must map each role to a list of provider:model entries")?;
        for t in map.get(role).into_iter().flatten() { chain.push(parse_target(t)?); }
    }
    let local = Target{provider:"deepseek".into(), model:None};
    if !chain.contains(&local) { chain.push(local); }
    chain.truncate(4);
    Ok(chain)
}

pub fn validate(provider: &str, prompt: &str) -> anyhow::Result<()> {
    ensure!(matches!(provider,"claude"|"codex"|"deepseek"), "Choose claude, codex or deepseek");
    ensure!(!prompt.trim().is_empty() && prompt.len() <= 48000, "Provide a task and context, up to 48 KB");
    Ok(())
}

async fn install(h: &SandboxHandle, payload: Value) -> anyhow::Result<()> {
    let output=h.exec_collect(ExecRequest::new(["python3","-c",INSTALL]).stdin(payload.to_string().into_bytes()).timeout_ms(10000)).await?;
    ensure!(output.status.code==Some(0), "Could not install the account's provider bridge");
    Ok(())
}

/// Called only after owner/runtime authorization. The capability inherits device-session revocation.
pub async fn configure(st: &AppState, owner: Uuid, session: Uuid, h: &SandboxHandle) -> anyhow::Result<()> {
    let Ok(url)=std::env::var("HARNESS_PROVIDER_BRIDGE_URL") else { return Ok(()) };
    let parsed=reqwest::Url::parse(&url)?;
    ensure!(parsed.scheme()=="https" && parsed.username().is_empty() && parsed.password().is_none(), "Provider bridge needs an HTTPS URL without credentials");
    let token=accounts::random_token("hpb_");
    let mut tx=st.db.begin().await?;
    sqlx::query("SELECT id FROM users WHERE id=$1 FOR UPDATE").bind(owner).execute(&mut *tx).await?;
    sqlx::query("DELETE FROM provider_bridge_tokens WHERE owner_id=$1 OR expires_at<now()").bind(owner).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO provider_bridge_tokens(token_hash,owner_id,session_id,expires_at) VALUES($1,$2,$3,now()+interval '7 days')")
        .bind(accounts::hash_token(&token)).bind(owner).bind(session).execute(&mut *tx).await?;
    let endpoint=if std::env::var("HARNESS_PROVIDER_BRIDGE_UPSTREAM").is_ok() {"http://harness-provider.internal/v1/provider-bridge/completions".to_owned()} else {url};
    install(h,json!({"script":SCRIPT,"url":endpoint,"token":token})).await?;
    tx.commit().await?;
    Ok(())
}

async fn local_answer(st: &AppState, prompt: &str) -> anyhow::Result<String> {
    tokio::time::timeout(Duration::from_secs(230), async {
        let _permit=st.engine_slots.acquire(Priority::Interactive).await;
        let model=st.engine.default_model().await?;
        st.engine.complete(&model,&[
            ChatMessage::new("system","You are a bounded consultant to another agent. Answer only the supplied task and context. Return advice, analysis or code as text; do not claim to have executed tests or changed files. You have no tools or access to account history."),
            ChatMessage::new("user",prompt),
        ],4096).await
    }).await.context("Local model delegation timed out")?
}

async fn resolve(pool:&sqlx::PgPool,hash:&[u8])->sqlx::Result<Option<Uuid>> {
    sqlx::query_scalar("SELECT b.owner_id FROM provider_bridge_tokens b JOIN sessions s ON s.id=b.session_id AND s.user_id=b.owner_id JOIN users u ON u.id=b.owner_id WHERE b.token_hash=$1 AND b.expires_at>now() AND s.revoked_at IS NULL AND s.expires_at>now() AND NOT u.disabled AND NOT u.must_change_password AND u.role<>'pending'")
        .bind(hash).fetch_optional(pool).await
}

#[derive(Deserialize)] pub struct Request { prompt: String }
pub async fn complete(State(st): State<AppState>, headers: HeaderMap, Json(input): Json<Request>) -> ApiResult<Json<Value>> {
    validate("deepseek",&input.prompt).map_err(|e|ApiError::BadRequest(e.to_string()))?;
    let token=headers.get(header::AUTHORIZATION).and_then(|h|h.to_str().ok()).and_then(|h|h.strip_prefix("Bearer hpb_")).ok_or(ApiError::Unauthorized)?;
    let hash=accounts::hash_token(&format!("hpb_{token}"));
    let owner=resolve(&st.db,&hash).await?;
    let owner=owner.ok_or(ApiError::Unauthorized)?;
    let user=accounts::get_user(&st.db,owner).await?;
    if !st.cfg.tools_enabled || !crate::sandbox_cfg::sandbox_allowed(&st,&user).await {return Err(ApiError::Forbidden("Workspace access is disabled".into()));}
    let accepted=sqlx::query("UPDATE provider_bridge_tokens SET last_call_at=now() WHERE token_hash=$1 AND (last_call_at IS NULL OR last_call_at<now()-interval '240 seconds')")
        .bind(hash).execute(&st.db).await?.rows_affected();
    if accepted==0 {return Err(ApiError::TooManyRequests);}
    let answer=local_answer(&st,&input.prompt).await;
    sqlx::query("UPDATE provider_bridge_tokens SET last_call_at=NULL WHERE token_hash=$1").bind(accounts::hash_token(&format!("hpb_{token}"))).execute(&st.db).await?;
    let text=answer.map_err(|e|ApiError::Upstream(e.to_string()))?;
    Ok(Json(json!({"text":text})))
}

pub async fn delegate(st: &AppState, spec: &crate::runs::RunSpec, args: &Value) -> anyhow::Result<crate::tools::ToolOutput> {
    ensure!(spec.autonomy.may_delegate() && spec.sandbox && spec.remote.is_none(), "Provider delegation needs an owner-controlled VM chat");
    let prompt=args["prompt"].as_str().unwrap_or("");
    let Some(role)=args["role"].as_str() else {
        let provider=args["provider"].as_str().unwrap_or("");
        let mode=args["mode"].as_str().unwrap_or("consult");
        return attempt(st,spec,&Target{provider:provider.to_owned(),model:None},mode,prompt).await;
    };
    let chain=role_chain(std::env::var("HARNESS_DELEGATE_ROLES").ok().as_deref(),role)?;
    let default_mode=if matches!(role,"coder"|"qa") && spec.project.is_some() {"work"} else {"consult"};
    let mode=args["mode"].as_str().unwrap_or(default_mode);
    let mut failures=Vec::new();
    for target in &chain {
        let label=match &target.model {Some(m)=>format!("{} ({m})",target.provider),None if target.provider=="deepseek"=>"local model".to_owned(),None=>target.provider.clone()};
        match attempt(st,spec,target,mode,prompt).await {
            Ok(mut out)=>{
                let note=if failures.is_empty() {String::new()} else {format!(" after fallback; failed: {}",failures.join("; "))};
                out.text=format!("[{role} answered by {label}{note}]\n{}",out.text);
                return Ok(out);
            }
            Err(e)=>failures.push(format!("{label}: {}",e.to_string().chars().take(300).collect::<String>())),
        }
    }
    anyhow::bail!("Every model for the {role} role failed: {}",failures.join("; "))
}

async fn attempt(st: &AppState, spec: &crate::runs::RunSpec, target: &Target, mode: &str, prompt: &str) -> anyhow::Result<crate::tools::ToolOutput> {
    let provider=target.provider.as_str();
    validate(provider,prompt)?;
    ensure!(matches!(mode,"consult"|"work"),"Choose consult or work mode");
    ensure!(mode!="work" || spec.project.is_some(),"Work mode requires a project chat");
    if provider=="deepseek" && mode=="consult" {return Ok(crate::tools::ToolOutput{text:local_answer(st,prompt).await?,sources:vec![]});}
    let manager=st.sandboxes.as_ref().context("Workspace runtime is unavailable")?;
    let h=manager.ensure(spec.owner).await?;
    install(&h,json!({"script":SCRIPT})).await?;
    // No prompt interpolated into a shell command; arguments and stdin remain data.
    // provider, mode and model are validated above to plain identifiers.
    let model=target.model.as_deref().map(|m|format!(" --model {m}")).unwrap_or_default();
    let mut req=ExecRequest::shell(format!("[ ! -f /etc/harness-provider.env ] || . /etc/harness-provider.env; exec python3 \"$HOME/.local/lib/harness/delegate.py\" {provider} --mode {mode}{model}"))
        .stdin(prompt).timeout_ms(if mode=="work" {620000} else {250000});
    req.max_output_bytes=Some(32768);
    req.env.extend(st.sbx.exec_env());
    if let Some(project)=&spec.project {req.cwd=Some(project.workspace_root.clone());}
    let out=h.exec_collect(req).await?;
    ensure!(out.status.code==Some(0), "{provider} delegation failed: {}",out.stderr_lossy().chars().take(2000).collect::<String>());
    Ok(crate::tools::ToolOutput{text:out.stdout_lossy(),sources:vec![]})
}

#[cfg(test)] mod tests {
    use super::*;
    #[test] fn role_chains_end_with_the_local_model() {
        let cfg=r#"{"reviewer":["claude:claude-opus-5-5","codex:gpt-5.6-sol"],"coder":["deepseek"]}"#;
        let chain=role_chain(Some(cfg),"reviewer").unwrap();
        assert_eq!(chain.iter().map(|t|(t.provider.as_str(),t.model.as_deref())).collect::<Vec<_>>(),
            vec![("claude",Some("claude-opus-5-5")),("codex",Some("gpt-5.6-sol")),("deepseek",None)]);
        assert_eq!(role_chain(Some(cfg),"coder").unwrap().len(),1);
        assert_eq!(role_chain(None,"qa").unwrap(),vec![Target{provider:"deepseek".into(),model:None}]);
        assert!(role_chain(Some(cfg),"boss").is_err());
        assert!(role_chain(Some(r#"{"qa":["claude:x; rm -rf /"]}"#),"qa").is_err());
        assert!(role_chain(Some(r#"{"qa":["claude:--dangerous"]}"#),"qa").is_err());
        assert!(role_chain(Some(r#"{"qa":["shell:x"]}"#),"qa").is_err());
    }
    #[test] fn rejects_invalid_and_oversized_requests() {
        assert!(validate("claude","review this code").is_ok());
        assert!(validate("claude; rm -rf /","task").is_err());
        assert!(validate("codex"," ").is_err());
        assert!(validate("deepseek",&"é".repeat(24001)).is_err());
    }
    #[tokio::test] async fn capability_requires_live_matching_device_session() {
        let Ok(url)=std::env::var("HARNESS_TEST_DATABASE_URL") else {return;};
        let pool=crate::db::connect(&url).await.unwrap();
        let user=accounts::create_user(&pool,&format!("bridge-{}@test.invalid",Uuid::now_v7()),"Bridge test","user",None).await.unwrap();
        let (_,session)=accounts::create_session(&pool,user.id,"bridge test",1).await.unwrap();
        let hash=accounts::hash_token(&accounts::random_token("hpb_"));
        sqlx::query("INSERT INTO provider_bridge_tokens(token_hash,owner_id,session_id,expires_at) VALUES($1,$2,$3,now()+interval '1 day')").bind(&hash).bind(user.id).bind(session).execute(&pool).await.unwrap();
        assert_eq!(resolve(&pool,&hash).await.unwrap(),Some(user.id));
        assert_eq!(resolve(&pool,b"wrong").await.unwrap(),None);
        accounts::revoke_session(&pool,user.id,session).await.unwrap();
        assert_eq!(resolve(&pool,&hash).await.unwrap(),None);
        sqlx::query("DELETE FROM users WHERE id=$1").bind(user.id).execute(&pool).await.unwrap();
        assert_eq!(resolve(&pool,&hash).await.unwrap(),None);
    }

}
