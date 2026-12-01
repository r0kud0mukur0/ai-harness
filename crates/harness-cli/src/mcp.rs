//! Explicit human actions over the authenticated MCP API. No model or browser proxy.
use std::{io::{self, IsTerminal, Read, Write}, path::PathBuf};
use anyhow::{Context, bail, ensure};
use clap::{Args, Subcommand, ValueEnum};
use reqwest::Method;
use serde_json::{Value, json};
use uuid::Uuid;
use crate::client::Client;

#[derive(Subcommand)]
pub enum Command {
    /// Background tasks started by connectors.
    #[command(subcommand)] Task(Task),
    /// Questions connectors are waiting for you to answer.
    #[command(subcommand)] Elicitation(Elicitation),
    /// Skills a connector offers.
    #[command(subcommand)] Skill(Skill),
    /// Files shared with connectors.
    #[command(subcommand)] File(File),
    /// Connectors (MCP servers).
    #[command(subcommand)] Server(Server),
    /// Tool actions waiting for your approval.
    #[command(subcommand)] Approval(Approval),
}
#[derive(Subcommand)]
pub enum Task {
    /// List connector tasks, newest first.
    ///
    /// Cursor requires both fields returned by next_cursor.
    List { #[arg(long, default_value_t=50, value_parser=clap::value_parser!(u16).range(1..=100))] limit: u16, #[arg(long, requires="before_id")] before: Option<String>, #[arg(long, requires="before")] before_id: Option<Uuid> },
    /// Show one task.
    Get { id: Uuid },
    /// Show the result of a finished task.
    Result { id: Uuid },
    /// Ask a running task to stop.
    ///
    /// Request cancellation; cancel_requested is not terminal confirmation.
    Cancel { id: Uuid },
}
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq)]
pub enum Action { Accept, Decline, Cancel }
impl Action { fn name(self) -> &'static str { match self { Self::Accept=>"accept",Self::Decline=>"decline",Self::Cancel=>"cancel" } } }
#[derive(Args, Default)]
pub struct Body {
    /// JSON object file; '-' reads bounded stdin. No shell evaluation.
    #[arg(long, conflicts_with="body")] pub(crate) body_file: Option<PathBuf>,
    /// JSON object (prefer --body-file for private content).
    #[arg(long)] pub(crate) body: Option<String>,
}
impl Body {
    fn read(&self) -> anyhow::Result<Option<Value>> {
        let mut bytes = Vec::new();
        if let Some(path) = &self.body_file {
            if path.as_os_str() == "-" { io::stdin().take(65537).read_to_end(&mut bytes)?; }
            else { std::fs::File::open(path)?.take(65537).read_to_end(&mut bytes)?; }
        } else if let Some(body) = &self.body { bytes.extend(body.as_bytes()); } else { return Ok(None); }
        ensure!(bytes.len() <= 65536, "JSON input exceeds 64 KiB");
        let value: Value = serde_json::from_slice(&bytes).context("expected a JSON object")?;
        ensure!(value.is_object(), "expected a JSON object"); Ok(Some(value))
    }
}
#[derive(Subcommand)]
pub enum Elicitation {
    /// List questions waiting for an answer.
    List,
    /// Show one question.
    Get { id: Uuid },
    /// Answer a question from a script (accept, decline or cancel).
    ///
    /// Fetch current schema, then send exactly one explicit action. Accept form content uses typed JSON.
    Answer { id: Uuid, #[arg(long,value_enum)] action: Action, #[command(flatten)] input: Body },
    /// Answer a question step by step in the terminal.
    ///
    /// Human terminal prompts only; EOF and :cancel never submit acceptance.
    Interact { id: Uuid },
}
#[derive(Subcommand)]
pub enum Skill {
    /// List the skills a connector offers.
    List { server: Uuid, #[arg(long)] cursor: Option<String> },
    /// Read a connector skill's text.
    ///
    /// Read verified text from the server; does not install or execute a skill.
    Read { server: Uuid, #[arg(long)] uri: String, #[arg(long)] resource: Option<String> },
}
#[derive(Subcommand)]
pub enum File {
    /// Upload a file to your Burrow storage.
    ///
    /// Import opaque bytes into your Burrow storage; external transfer needs a separate approval.
    Upload { path: PathBuf },
    /// List your files.
    List { #[arg(long)] kind: Option<String> },
    /// Show one file.
    Get { id: Uuid },
    /// Save a file to a new path.
    ///
    /// Save to an explicitly chosen path. Existing destinations are never overwritten.
    Download { id: Uuid, #[arg(long)] output: PathBuf },
    /// Delete a file.
    Delete { id: Uuid },
}
#[derive(Subcommand)]
pub enum Server {
    /// List connectors.
    List,
    /// Configuration is shown only on request, subject to server owner/admin checks.
    Get { id: Uuid, #[arg(long)] configuration: bool },
    /// Add a connector from JSON.
    ///
    /// JSON: name, transport, url or command, optional headers/scope. Headers must use saved secret references.
    Create { #[command(flatten)] input: Body },
    /// Turn a connector on.
    Enable { id: Uuid },
    /// Turn a connector off.
    Disable { id: Uuid },
    /// Reload a connector.
    Refresh { id: Uuid },
    /// Remove a connector.
    Delete { id: Uuid },
}
#[derive(ValueEnum,Clone,Copy)]
pub enum Decision { Approve, Deny }
#[derive(Subcommand)]
pub enum Approval {
    /// List tool actions waiting for approval.
    List,
    /// Approve or deny one waiting action.
    ///
    /// Answer one current approval once. File transfers never offer an always policy.
    Answer { id: Uuid, #[arg(long,value_enum)] decision: Decision },
}

fn query(path: &str, pairs: &[(&str, Option<String>)]) -> String {
    let mut url = reqwest::Url::parse(&format!("http://localhost{path}")).unwrap();
    { let mut q = url.query_pairs_mut(); for (key, value) in pairs { if let Some(value) = value { q.append_pair(key, value); } } }
    format!("{}{}", url.path(), url.query().filter(|s| !s.is_empty()).map(|s|format!("?{s}")).unwrap_or_default())
}
pub fn terminal_safe(value: &str) -> String {
    value.chars().map(|c| if (c.is_control() && c != '\n' && c != '\t') || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') { '\u{fffd}' } else { c }).collect()
}
fn redacted(mut server: Value) -> Value { if let Some(o) = server.as_object_mut() { for key in ["url", "command", "last_error"] { o.remove(key); } } server }
fn choice_values(field: &Value) -> Vec<&str> {
    if let Some(values)=field["enum"].as_array() { return values.iter().filter_map(Value::as_str).collect(); }
    field.get("oneOf").or_else(||field.get("anyOf")).and_then(Value::as_array).map(|v|v.iter().filter_map(|v|v["const"].as_str()).collect()).unwrap_or_default()
}
fn validate_content(schema: &Value, content: &Value) -> anyhow::Result<()> {
    ensure!(schema["type"] == "object", "unsupported form schema");
    let props=schema["properties"].as_object().context("unsupported form properties")?;
    let values=content.as_object().context("content must be an object")?;
    for name in schema["required"].as_array().into_iter().flatten().filter_map(Value::as_str) { ensure!(values.contains_key(name), "{name}: required"); }
    for (name, value) in values {
        let f=props.get(name).with_context(||format!("unknown field: {name}"))?;
        let valid=match f["type"].as_str() {
            Some("boolean")=>value.is_boolean(),
            Some("number"|"integer")=>value.as_f64().is_some_and(|n| n.is_finite() && (f["type"]!="integer" || n.fract()==0.0) && f["minimum"].as_f64().is_none_or(|min|n>=min) && f["maximum"].as_f64().is_none_or(|max|n<=max)),
            Some("string")=>value.as_str().is_some_and(|s| { let n=s.chars().count() as u64; n>=f["minLength"].as_u64().unwrap_or(0) && n<=f["maxLength"].as_u64().unwrap_or(4000).min(4000) && (choice_values(f).is_empty() || choice_values(f).contains(&s)) }),
            Some("array")=>value.as_array().is_some_and(|a| { let choices=choice_values(&f["items"]); let mut seen=std::collections::HashSet::new(); a.len() as u64>=f["minItems"].as_u64().unwrap_or(0) && a.len() as u64<=f["maxItems"].as_u64().unwrap_or(100).min(100) && a.iter().all(|v|v.as_str().is_some_and(|s|choices.contains(&s)&&seen.insert(s))) }),
            _=>false,
        }; ensure!(valid, "{name}: invalid type, choice or bound; see current schema");
    } Ok(())
}
fn prompt(message: &str) -> anyhow::Result<String> {
    eprint!("{}", terminal_safe(message)); io::stderr().flush()?;
    let mut bytes=Vec::new();
    for byte in io::stdin().bytes().take(65537) { let byte=byte?; if byte==b'\n' { break; } bytes.push(byte); }
    ensure!(!bytes.is_empty(), "input ended or blank response; nothing accepted");
    ensure!(bytes.len()<=65536,"answer exceeds 64 KiB");
    let value=String::from_utf8(bytes)?.trim_end_matches('\r').to_owned();
    ensure!(value!=":cancel", "cancelled; nothing accepted"); Ok(value)
}
fn interact(row: &Value) -> anyhow::Result<(Action,Option<Value>)> {
    ensure!(io::stdin().is_terminal() && io::stderr().is_terminal(), "interact requires a real terminal; use answer --action with --body-file for scripts");
    eprintln!("{}", terminal_safe(&format!("{}: {}\nExpires: {}\nType :cancel to exit without answering.",row["server_name"],row["message"],row["expires_at"])));
    let mut content=json!({});
    if row["mode"]=="form" {
        let schema=&row["schema"]; let props=schema["properties"].as_object().context("unsupported schema; use decline or cancel")?;
        for (name, f) in props {
            let required=schema["required"].as_array().is_some_and(|a|a.iter().any(|v|v==name));
            ensure!(matches!(f["type"].as_str(),Some("string"|"boolean"|"number"|"integer"|"array")),"unsupported field type; use decline or cancel");
            eprintln!("{}",terminal_safe(&format!("{name}: {}",serde_json::to_string(f)?)));
            let input=prompt(if required { "Required answer (:default uses shown default; :empty for empty text): " } else { "Answer (:omit for absent; :default uses shown default; :empty for empty text): " })?;
            if input==":omit" { ensure!(!required,"{name} is required"); continue; }
            content[name]=if input==":default" { f.get("default").context("field has no default")?.clone() }
                else if f["type"]=="string" { json!(if input==":empty" {String::new()} else {input}) }
                else { serde_json::from_str(&input).context("use a typed JSON boolean, number, or array of string choices")? };
        }
        validate_content(&row["schema"],&content)?;
    } else if row["mode"]=="url" {
        eprintln!("{}",terminal_safe(&format!("Open manually if you trust this connector: {}\nOpening does not accept or complete this request.",row["url"])));
    } else { bail!("unsupported mode; use decline or cancel"); }
    let action=match prompt("Action (accept / decline / cancel): ")?.as_str() { "accept"=>Action::Accept,"decline"=>Action::Decline,"cancel"=>Action::Cancel,_=>bail!("unknown action; nothing accepted") };
    Ok((action, if action==Action::Accept&&row["mode"]=="form" {Some(content)} else {None}))
}

pub async fn run(c: &Client, command: Command, machine: bool) -> anyhow::Result<()> {
    let result=match command {
        Command::Task(cmd)=>match cmd {
            Task::List{limit,before,before_id}=>c.mcp_call(Method::GET,&query("/v1/mcp/tasks",&[("limit",Some(limit.to_string())),("before",before),("before_id",before_id.map(|i|i.to_string()))]),None).await?,
            Task::Get{id}=>c.mcp_call(Method::GET,&format!("/v1/mcp/tasks/{id}"),None).await?,
            Task::Result{id}=>c.mcp_call(Method::GET,&format!("/v1/mcp/tasks/{id}/result"),None).await?,
            Task::Cancel{id}=>c.mcp_call(Method::POST,&format!("/v1/mcp/tasks/{id}/cancel"),Some(&json!({}))).await?,
        },
        Command::Elicitation(Elicitation::List)=>c.mcp_call(Method::GET,"/v1/mcp/elicitations",None).await?,
        Command::Elicitation(Elicitation::Get{id})=>c.mcp_call(Method::GET,&format!("/v1/mcp/elicitations/{id}"),None).await?,
        Command::Elicitation(cmd)=>{
            let id=match &cmd { Elicitation::Answer{id,..}|Elicitation::Interact{id}=>*id,_=>unreachable!() };
            let row=c.mcp_call(Method::GET,&format!("/v1/mcp/elicitations/{id}"),None).await?;
            ensure!(row["status"]=="pending","request is no longer pending ({})",row["status"]);
            let (action,content)=match cmd { Elicitation::Answer{action,input,..}=>(action,input.read()?),Elicitation::Interact{..}=>interact(&row)?,_=>unreachable!() };
            if action==Action::Accept && row["mode"]=="form" { validate_content(&row["schema"],content.as_ref().unwrap_or(&json!({})))?; }
            else { ensure!(content.is_none(),"content is only allowed when accepting a form"); }
            let mut body=json!({"action":action.name()}); if let Some(content)=content { body["content"]=content; }
            c.mcp_call(Method::POST,&format!("/v1/mcp/elicitations/{id}/answer"),Some(&body)).await?
        },
        Command::Skill(cmd)=>match cmd {
            Skill::List{server,cursor}=>c.mcp_call(Method::GET,&query(&format!("/v1/mcp/servers/{server}/skills"),&[("cursor",cursor)]),None).await?,
            Skill::Read{server,uri,resource}=>c.mcp_call(Method::GET,&query(&format!("/v1/mcp/servers/{server}/skills/read"),&[("uri",Some(uri)),("resource",resource)]),None).await?,
        },
        Command::File(cmd)=>match cmd {
            File::Upload{path}=>c.mcp_upload(&path).await?,
            File::List{kind}=>c.mcp_call(Method::GET,&query("/v1/files",&[("limit",Some("200".into())),("kind",kind)]),None).await?,
            File::Get{id}=>c.mcp_call(Method::GET,&format!("/v1/files/{id}"),None).await?,
            File::Delete{id}=>c.mcp_call(Method::DELETE,&format!("/v1/files/{id}"),None).await?,
            File::Download{id,output}=>json!({"id":id.to_string(),"output":output,"bytes":c.mcp_download(id,&output).await?}),
        },
        Command::Server(cmd)=>match cmd {
            Server::List=>{ let v=c.mcp_call(Method::GET,"/v1/mcp/servers",None).await?; json!({"servers":v["servers"].as_array().context("invalid connector response")?.iter().cloned().map(redacted).collect::<Vec<_>>()}) },
            Server::Get{id,configuration}=>{ let v=c.mcp_call(Method::GET,"/v1/mcp/servers",None).await?; let s=v["servers"].as_array().context("invalid connector response")?.iter().find(|s|s["id"].as_str()==Some(&id.to_string())).context("connector not found")?.clone(); if configuration{s}else{redacted(s)} },
            Server::Create{input}=>{ let b=input.read()?.context("provide --body-file PATH or --body JSON")?; if let Some(headers)=b["headers"].as_object(){for value in headers.values(){ensure!(value.as_str().is_some_and(|v|v.contains("{{secret:")&&v.contains("}}")),"headers must use saved secret references");}} redacted(c.mcp_call(Method::POST,"/v1/mcp/servers",Some(&b)).await?) },
            Server::Enable{id}=>redacted(c.mcp_call(Method::PATCH,&format!("/v1/mcp/servers/{id}"),Some(&json!({"enabled":true}))).await?),
            Server::Disable{id}=>redacted(c.mcp_call(Method::PATCH,&format!("/v1/mcp/servers/{id}"),Some(&json!({"enabled":false}))).await?),
            Server::Refresh{id}=>redacted(c.mcp_call(Method::POST,&format!("/v1/mcp/servers/{id}/refresh"),Some(&json!({}))).await?),
            Server::Delete{id}=>c.mcp_call(Method::DELETE,&format!("/v1/mcp/servers/{id}"),None).await?,
        },
        Command::Approval(Approval::List)=>c.mcp_call(Method::GET,"/v1/approvals",None).await?,
        Command::Approval(Approval::Answer{id,decision})=>{
            let v=c.mcp_call(Method::GET,"/v1/approvals",None).await?;
            let row=v["data"].as_array().context("invalid approval response")?.iter().find(|a|a["approval_id"].as_str()==Some(&id.to_string())).context("approval expired or already answered")?;
            let run=Uuid::parse_str(row["run_id"].as_str().context("invalid approval run")?)?;
            c.mcp_call(Method::POST,&format!("/v1/runs/{run}/approvals/{id}"),Some(&json!({"decision":match decision {Decision::Approve=>"approve",Decision::Deny=>"deny"}}))).await?
        },
    };
    if machine { println!("{}",terminal_safe(&serde_json::to_string(&result)?)); } else { crate::output::human(&result); }
    Ok(())
}

#[cfg(test)] mod tests {
    use super::*;
    #[test] fn optional_false_and_zero_are_not_missing() { let s=json!({"type":"object","properties":{"b":{"type":"boolean","default":false},"n":{"type":"integer","minimum":0}},"required":["b"]}); assert!(validate_content(&s,&json!({"b":false,"n":0})).is_ok()); assert!(validate_content(&s,&json!({"b":false})).is_ok()); assert!(validate_content(&s,&json!({"n":0})).is_err()); assert!(validate_content(&s,&json!({"b":false,"n":""})).is_err()); }
    #[test] fn enum_arrays_and_unknown_fields_rejected() { let s=json!({"type":"object","properties":{"a":{"type":"array","items":{"type":"string","enum":["x"]}}}}); assert!(validate_content(&s,&json!({"a":["x"]})).is_ok()); for bad in [json!({"a":["x","x"]}),json!({"a":["y"]}),json!({"other":false})] { assert!(validate_content(&s,&bad).is_err()); } }
    #[test] fn cursor_and_resource_values_cannot_change_query() { let path=query("/v1/mcp/tasks",&[("before",Some("2026-01-01T00:00:00+03:00".into())),("before_id",Some("id&limit=999".into()))]); assert!(path.contains("%2B03%3A00")); assert!(path.contains("id%26limit%3D999")); }
    #[test] fn control_sequences_and_configuration_are_not_default_output() { assert!(!terminal_safe("\x1b[2J\u{202e}title").contains('\x1b')); let v=redacted(json!({"name":"demo","url":"https://token@host","command":"secret","last_error":"token"})); assert_eq!(v,json!({"name":"demo"})); }
}
