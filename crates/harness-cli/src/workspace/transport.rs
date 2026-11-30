use std::time::Duration;
use anyhow::{Context, bail};
use futures::StreamExt;
use reqwest::Method;
use serde_json::{json, Value};
use tokio::sync::mpsc::Sender;
use crate::{client::Client, store::Config};
use super::state::{Conversation, Detail, Effect, Msg, SendRequest, View};

pub fn account_name(value: &Value) -> String {
    let user = value.get("user").unwrap_or(value);
    user["name"].as_str().or(user["email"].as_str()).unwrap_or("Signed in").to_string()
}
fn auth_error(error: &anyhow::Error) -> bool {
    let text = error.to_string();
    text.starts_with("not signed in or the session expired:") || text.starts_with("your admin set a temporary password:")
}
async fn result<T>(tx: &Sender<Msg>, result: anyhow::Result<T>) -> Result<T, String> {
    match result {
        Ok(value) => Ok(value),
        Err(error) => { if auth_error(&error) { let _ = tx.send(Msg::Fatal(error.to_string())).await; } Err(format!("{error:#}")) }
    }
}
fn rows<T: for<'de> serde::Deserialize<'de>>(value: &Value) -> anyhow::Result<Vec<T>> {
    Ok(serde_json::from_value(value["data"].clone())?)
}
fn detail(value: Value) -> anyhow::Result<Detail> {
    Ok(Detail { conversation: serde_json::from_value(value["conversation"].clone())?, messages: serde_json::from_value(value["messages"].clone())?, active_run_id: value["active_run_id"].as_str().map(str::to_string), remote: if value["remote"].is_null() { None } else { Some(serde_json::from_value(value["remote"].clone())?) } })
}
fn query(path: &str, pairs: &[(&str, Option<&str>)]) -> String {
    let mut serializer = reqwest::Url::parse("http://fixture.invalid").unwrap();
    serializer.set_path(path);
    for (key, value) in pairs { if let Some(value) = value { serializer.query_pairs_mut().append_pair(key, value); } }
    format!("{}{}", serializer.path(), serializer.query().map(|q| format!("?{q}")).unwrap_or_default())
}

pub async fn effect(client: Client, mut cfg: Config, tx: Sender<Msg>, effect: Effect) {
    let msg = match effect {
        Effect::Bootstrap => Msg::AccountName(result(&tx, client.get("/v1/me").await.map(|v| account_name(&v))).await),
        Effect::ResolveInitial(id) => Msg::Initial(result(&tx, resolve(&client, &id).await).await),
        Effect::LoadChats { generation, query: search, before } => {
            let path = query("/v1/conversations", &[("limit", Some("50")), ("q", search.as_deref()), ("before", before.as_deref())]);
            let loaded = async { let v = client.get(&path).await?; Ok((rows(&v)?, v["next_before"].as_str().map(str::to_string))) }.await;
            Msg::Chats { generation, before, result: result(&tx, loaded).await }
        }
        Effect::LoadConversation { id, generation } => {
            let loaded = async { detail(client.get(&format!("/v1/conversations/{id}")).await?) }.await;
            Msg::Detail { id, generation, result: result(&tx, loaded).await }
        }
        Effect::LoadView(view) => match view {
            View::Models => Msg::Models(result(&tx, async { let v = client.get("/v1/models").await?; Ok((rows(&v)?, v["default"].as_str().map(str::to_string))) }.await).await),
            View::Workspaces => Msg::Workspaces(result(&tx, async { rows(&client.get("/v1/agent/sessions").await?) }.await).await),
            View::Sessions => Msg::Runs(result(&tx, async { rows(&client.get("/v1/runs").await?) }.await).await),
            View::Approvals => Msg::Approvals(result(&tx, async { rows(&client.get("/v1/approvals").await?) }.await).await),
            View::Connectors => Msg::Connectors(result(&tx, async { let servers = client.get("/v1/mcp/servers").await?; let tasks = client.get("/v1/mcp/tasks?limit=50").await?; Ok((rows(&servers)?, rows(&tasks)?)) }.await).await),
            View::Projects => Msg::Projects(result(&tx, async {
                let mut all = Vec::new(); let mut before = None;
                loop {
                    let v = client.get(&query("/v1/projects", &[("limit", Some("200")), ("before", before.as_deref())])).await?;
                    all.extend(rows::<Value>(&v)?);
                    let next = v["next_before"].as_str().map(str::to_string);
                    if next.is_none() || next == before { break; } before = next;
                }
                Ok(all)
            }.await).await),
            View::ProjectChats | View::ProjectMap => return,
            View::Files => Msg::Files(result(&tx, async { rows(&client.get("/v1/files?limit=200").await?) }.await).await),
            View::Chat | View::Chats | View::Help => return,
        },
        Effect::ProjectRead { id, map, before } => {
            let route = format!("/v1/projects/{id}/{}", if map { "map" } else { "conversations" });
            let loaded = client.get(&query(&route, &[("before", before.as_deref())])).await;
            Msg::ProjectData { id, map, result: result(&tx, loaded).await }
        }
        Effect::ProjectCreate { name, agent } => Msg::ProjectCreated(result(&tx, client.post("/v1/projects", &json!({"name":name,"kind":if agent.is_some(){"agent"}else{"sandbox"},"agent_session_id":agent})).await).await),
        Effect::ProjectChat(id) => Msg::ProjectChatCreated(result(&tx, client.post("/v1/conversations", &json!({"project_id":id,"model":cfg.model})).await).await),
        Effect::Attach { run_id, after } => { follow(&client, &tx, run_id, after).await; return; }
        Effect::Detach(_) => return,
        Effect::Send(request) => { send(&client, &tx, request).await; return; }
        Effect::Cancel(run_id) => {
            let cancelled = client.post(&format!("/v1/runs/{run_id}/cancel"), &json!({})).await.map(|_| ());
            Msg::Cancelled { run_id, result: result(&tx, cancelled).await }
        }
        Effect::Answer { run_id, approval_id, decision } => {
            let answer = client.post(&format!("/v1/runs/{run_id}/approvals/{approval_id}"), &json!({ "decision": decision })).await.map(|_| ());
            Msg::Answered { approval_id, result: result(&tx, answer).await }
        }
        Effect::SaveModel { conversation, model } => {
            let saved = if let Some(id) = &conversation { client.call(Method::PATCH, &format!("/v1/conversations/{id}"), Some(&json!({"model": model}))).await.map(|_| ()) }
                else { cfg.model = Some(model.clone()); cfg.save() };
            Msg::ModelSaved { conversation, model, result: result(&tx, saved).await }
        }
    };
    let _ = tx.send(msg).await;
}

async fn resolve(client: &Client, id: &str) -> anyhow::Result<String> {
    if uuid::Uuid::parse_str(id).is_ok() { return Ok(id.to_string()); }
    let mut before = None; let mut found = None;
    loop {
        let value = client.get(&query("/v1/conversations", &[("limit", Some("200")), ("before", before.as_deref())])).await?;
        for row in rows::<Conversation>(&value)? {
            if row.id.starts_with(id) || row.id.ends_with(id) {
                if found.is_some() { bail!("More than one chat matches; use its full ID"); }
                found = Some(row.id);
            }
        }
        let next = value["next_before"].as_str().map(str::to_string);
        if next.is_none() || next == before { break; }
        before = next;
    }
    found.context("No conversation matches that ID")
}

async fn send(client: &Client, tx: &Sender<Msg>, mut request: SendRequest) {
    let response = async {
        if request.conversation.is_none() {
            request.creation_uncertain = true;
            let created = client.post("/v1/conversations", &json!({"model": request.model})).await?;
            let conversation: Conversation = serde_json::from_value(created)?;
            anyhow::ensure!(!conversation.id.is_empty(), "created conversation has no ID");
            request.conversation = Some(conversation.id.clone()); request.creation_uncertain = false;
            tx.send(Msg::Prepared { operation: request.operation, conversation }).await?;
        }
        let conversation = request.conversation.clone().unwrap();
        let snapshot = client.get(&format!("/v1/conversations/{conversation}")).await?;
        // Attach active work first. Retry after it ends still uses the original key.
        if let Some(active) = snapshot["active_run_id"].as_str() {
            tx.send(Msg::SendBusy { request: request.clone(), conversation, active: Some(active.to_string()), error: "A run is already active".into() }).await?;
            return Ok(None);
        }
        let response = client.call_with_headers(Method::POST, &format!("/v1/conversations/{conversation}/messages"), Some(&json!({"content": request.text, "model": request.model, "stream": false})), &[("Idempotency-Key", request.key.clone())]).await?;
        let run_id = response["run_id"].as_str().context("message response did not identify its run; retry keeps the same key")?.to_string();
        Ok::<_, anyhow::Error>(Some((conversation, run_id)))
    }.await;
    match result(tx, response).await {
        Ok(Some((conversation, run_id))) => { let _ = tx.send(Msg::Sent { request, conversation, run_id }).await; }
        Ok(None) => {}
        Err(error) => { let _ = tx.send(Msg::SendFailed { request, error }).await; }
    }
}

async fn follow(client: &Client, tx: &Sender<Msg>, run_id: String, mut after: u64) {
    let mut last_error = None;
    for attempt in 0..4 {
        let stream = client.stream(Method::GET, &format!("/v1/runs/{run_id}/events"), None, &[("Last-Event-ID", after.to_string())]).await;
        match result(tx, stream).await {
            Ok(mut stream) => while let Some(event) = stream.next().await {
                match result(tx, event).await {
                    Ok(event) => {
                        if let Some(id) = event.id { after = after.max(id); }
                        let ended = event.kind == "run.ended";
                        if tx.send(Msg::Run { run_id: run_id.clone(), event }).await.is_err() { return; }
                        if ended { return; }
                    }
                    Err(error) => { last_error = Some(error); break; }
                }
            },
            Err(error) => last_error = Some(error),
        }
        tokio::time::sleep(Duration::from_millis(500 * (attempt + 1))).await;
    }
    let _ = tx.send(Msg::RunClosed { run_id, error: last_error }).await;
}

pub async fn account_events(client: Client, tx: Sender<Msg>) {
    let mut attempt = 0;
    loop {
        let response = client.stream(Method::GET, "/v1/events", None, &[]).await;
        let mut error = None;
        match result(&tx, response).await {
            Ok(mut stream) => {
                let _ = tx.send(Msg::Connection { online: true, error: None }).await;
                while let Some(event) = stream.next().await {
                    match result(&tx, event).await {
                        Ok(event) => { attempt = 0; if tx.send(Msg::Account(event)).await.is_err() { return; } }
                        Err(failure) => { error = Some(failure); break; }
                    }
                }
            }
            Err(failure) => error = Some(failure),
        }
        if tx.send(Msg::Connection { online: false, error }).await.is_err() { return; }
        attempt = (attempt + 1).min(10);
        tokio::time::sleep(Duration::from_secs(attempt)).await;
    }
}
