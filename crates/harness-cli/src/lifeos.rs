//! Account-scoped Plan, Captures and Learning commands over the existing authenticated transport.
use std::{io::{IsTerminal, Read, Write}, path::PathBuf};
use anyhow::{Context, bail};
use clap::{Args, Subcommand};
use reqwest::Method;
use serde_json::{Value, json};
use crate::client::Client;

const MAX_BODY: u64 = 2 * 1024 * 1024;
pub const FORGET_SCOPE: &str = "Permanently forget this memory and its learning copies. Original chats, feedback, capture sources, independent skill history and backups remain.";

#[derive(Args, Debug, Default)]
pub struct Body {
    /// JSON object file, or - for stdin (maximum 2 MiB).
    #[arg(long, conflicts_with = "body")]
    file: Option<PathBuf>,
    /// Literal JSON object. Omitted PATCH fields stay unchanged; null clears nullable fields.
    #[arg(long)]
    body: Option<String>,
}
impl Body {
    pub(crate) fn read(&self) -> anyhow::Result<Value> {
        let mut bytes = Vec::new();
        if let Some(path) = &self.file {
            if path.as_os_str() == "-" { std::io::stdin().take(MAX_BODY + 1).read_to_end(&mut bytes)?; }
            else { std::fs::File::open(path).with_context(|| format!("can't open {}", path.display()))?.take(MAX_BODY + 1).read_to_end(&mut bytes)?; }
        } else if let Some(body) = &self.body { bytes.extend_from_slice(body.as_bytes()); }
        else { return Ok(json!({})); }
        if bytes.len() as u64 > MAX_BODY { bail!("JSON body exceeds 2 MiB"); }
        let value: Value = serde_json::from_slice(&bytes).context("expected a JSON object; use --file PATH or --file -")?;
        if !value.is_object() { bail!("body must be a JSON object"); }
        Ok(value)
    }
}

#[derive(Args, Debug, Default)]
pub struct ItemFields {
    #[command(flatten)] input: Body,
    #[arg(long)] title: Option<String>,
    #[arg(long, value_parser=["goal","project","work_item"])] kind: Option<String>,
    #[arg(long)] current_state: Option<String>,
    #[arg(long)] desired_state: Option<String>,
    #[arg(long, allow_negative_numbers=true)] actual_value: Option<f64>,
    #[arg(long, allow_negative_numbers=true)] target_value: Option<f64>,
    #[arg(long)] unit: Option<String>,
    /// Calendar date YYYY-MM-DD.
    #[arg(long)] due_date: Option<String>,
    #[arg(long)] parent_id: Option<String>,
    /// Bind this goal to one coding project.
    #[arg(long)] project: Option<uuid::Uuid>,
    #[arg(long, value_parser=["active","in_progress","completed","archived"])] status: Option<String>,
    /// Explicit opt-in; omitted on create means false.
    #[arg(long, action=clap::ArgAction::Set)] include_in_chat: Option<bool>,
    /// Repeat to clear a nullable field. Never coerces unknown measurements to zero.
    #[arg(long, value_parser=["actual_value","target_value","due_date","parent_id","project_id"])] clear: Vec<String>,
}
impl ItemFields {
    fn body(&self) -> anyhow::Result<Value> {
        let mut b = self.input.read()?;
        for (key,value) in [("title",&self.title),("kind",&self.kind),("current_state",&self.current_state),("desired_state",&self.desired_state),("unit",&self.unit),("due_date",&self.due_date),("parent_id",&self.parent_id),("status",&self.status)] {
            if let Some(v)=value { b[key]=json!(v); }
        }
        for (key,value) in [("actual_value",self.actual_value),("target_value",self.target_value)] {
            if let Some(v)=value { if !v.is_finite() { bail!("{key} must be finite"); } b[key]=json!(v); }
        }
        if let Some(v)=self.project {b["project_id"]=json!(v);}
        if let Some(v)=self.include_in_chat { b["include_in_chat"]=json!(v); }
        for key in &self.clear { if b.get(key).is_some_and(|v| !v.is_null()) { bail!("{key}: cannot set and clear together"); } b[key]=Value::Null; }
        Ok(b)
    }
}

#[derive(Subcommand)]
pub enum Profile {
    /// Show your profile (mission, values, situation).
    Get,
    /// Replace your whole profile from JSON.
    ///
    /// Replace every profile field. JSON: mission, values, current_situation, desired_state, constraints, include_in_chat. Omitted text becomes empty; omitted opt-in becomes false.
    Set { #[command(flatten)] input: Body, #[arg(long)] yes: bool },
}
#[derive(Subcommand)]
pub enum Plan {
    /// Your mission, values and situation, used when planning.
    #[command(subcommand)] Profile(Profile),
    /// List your goals, or one project's goals.
    ///
    /// List personal goals, or goals in one project, including archived items.
    List { #[arg(long)] project: Option<uuid::Uuid> },
    /// Add a goal or plan item.
    Create { #[command(flatten)] fields: ItemFields },
    /// Change a goal or plan item.
    Update { id: String, #[command(flatten)] fields: ItemFields },
    /// Archive a goal (kept, hidden from the plan).
    Archive { id: String },
    /// Delete a goal with its sub-items and criteria.
    ///
    /// Delete item, its descendants and criteria. Prefer archive for retention.
    Delete { id: String, #[arg(long)] yes: bool },
    /// Print your whole plan as JSON.
    Export,
    /// Import a plan from JSON as new items.
    ///
    /// Atomic import creates fresh items, resets item opt-ins/evidence, preserves existing profile opt-in.
    Import { #[command(flatten)] input: Body, #[arg(long)] yes: bool },
}
#[derive(Subcommand)]
pub enum Criteria {
    /// List the criteria of a goal or chat.
    List { #[arg(long, required_unless_present="conversation", conflicts_with="conversation")] item: Option<String>, #[arg(long)] conversation: Option<String> },
    /// Add a criterion from JSON.
    ///
    /// JSON body: text, kind (criterion|constraint), optional conversation_id.
    Create { item: String, #[command(flatten)] input: Body },
    /// Change a criterion from JSON.
    ///
    /// JSON body: text?, kind?, conversation_id?; null unlinks the conversation.
    Update { id: String, #[command(flatten)] input: Body },
    /// Record whether a criterion passed, with evidence.
    ///
    /// Explicit review: JSON status(pass|fail), evidence, observed_at(ISO UTC), source_kind and exact message_id/run_id when required.
    Review { id: String, #[command(flatten)] input: Body },
    /// Clear the review result of a criterion.
    Reset { id: String, #[arg(long)] yes: bool },
    /// Delete a criterion.
    Delete { id: String, #[arg(long)] yes: bool },
}
#[derive(Subcommand)]
pub enum Capture {
    /// List your quick notes.
    List { #[arg(long)] state: Option<String>, #[arg(long, default_value_t=50, value_parser=clap::value_parser!(u16).range(1..=100))] limit: u16 },
    /// Save a quick note (text or a link).
    ///
    /// Store stripped public text or URL reference (URL is not fetched). JSON also accepts source/source_timestamp/valid_from/valid_until.
    Add { #[command(flatten)] input: Body, #[arg(long)] text: Option<String>, #[arg(long)] url: Option<String> },
    /// Show one quick note.
    Get { id: String },
    /// Try processing a failed note again.
    ///
    /// Retry a failed capture only. Quarantined content cannot be released or routed.
    Retry { id: String },
    /// File a note into a goal or into memory.
    ///
    /// Route a ready capture once. Memory destination creates a pending approval card.
    Route { id: String, #[arg(long, conflicts_with="memory", required_unless_present="memory")] item: Option<String>, #[arg(long)] memory: bool, #[arg(long, requires="memory", value_parser=["memory","user"], default_value="memory")] store: String, #[arg(long, requires="memory")] memory_text: Option<String> },
    /// Delete a quick note.
    Delete { id: String, #[arg(long)] yes: bool },
}
#[derive(Subcommand)]
pub enum Feedback {
    /// List feedback you gave.
    List { #[arg(long)] message_id: Option<String> },
    /// Rate or correct a reply.
    ///
    /// Rating or correction on a completed assistant response; does not invoke a model.
    Add { message_id: String, #[arg(long, allow_negative_numbers=true, value_parser=clap::value_parser!(i8).range(-1..=1))] rating: Option<i8>, #[arg(long)] correction: Option<String> },
    /// Turn feedback into a memory suggestion for you to approve.
    ///
    /// Propose intended memory deterministically with --memory-text; otherwise --model-draft explicitly invokes the review model. Both need later card approval.
    Improve { id: String, #[arg(long, conflicts_with="model_draft", required_unless_present="model_draft")] memory_text: Option<String>, #[arg(long)] model_draft: bool, #[arg(long,default_value="memory",value_parser=["memory","user"])] store: String },
}
#[derive(Subcommand)]
pub enum Memory {
    /// List memories, optionally searching or filtering.
    List { #[arg(long)] query: Option<String>, #[arg(long,value_parser=["active","archived","removed"])] status: Option<String>, #[arg(long,value_parser=["memory","user"])] store: Option<String>, #[arg(long)] compact: bool },
    /// Show one memory.
    Get { id: String },
    /// Add a memory from JSON.
    ///
    /// JSON: content, store, valid_from?, valid_until?. Validity start inclusive/end exclusive.
    Create { #[command(flatten)] input: Body },
    /// Change a memory from JSON.
    ///
    /// JSON: content?, store?, status?, valid_from?, valid_until?. null clears a validity bound.
    Update { id: String, #[command(flatten)] input: Body },
    /// Set when a memory starts or stops being true.
    Validity { id: String, #[arg(long,conflicts_with="clear_from")] from: Option<String>, #[arg(long,conflicts_with="clear_until")] until: Option<String>, #[arg(long)] clear_from: bool, #[arg(long)] clear_until: bool },
    /// Archive a memory (kept, not used in chats).
    Archive { id: String },
    /// Bring back an archived or removed memory.
    Restore { id: String },
    /// Remove a memory (can be undone with restore).
    ///
    /// Remove (undoable); does not erase original source records.
    Remove { id: String, #[arg(long)] yes: bool },
    /// Permanently forget a memory (cannot be undone).
    ///
    /// Permanently forget this memory and learning copies; chats, feedback, capture sources and backups remain.
    Forget { id: String, #[arg(long)] yes: bool },
    /// Print all memories as JSON.
    Export,
}
#[derive(Subcommand)]
pub enum Card {
    /// List suggestions waiting for review.
    List { #[arg(long)] status: Option<String> },
    /// Accept a suggestion.
    Approve { id: String },
    /// Decline a suggestion.
    Reject { id: String },
    /// Undo an applied suggestion.
    Undo { id: String },
}
#[derive(Subcommand)]
pub enum Learning {
    /// Suggestions waiting for review.
    #[command(subcommand)] Card(Card),
    /// Show the learning options.
    Settings,
    /// Change the learning options from JSON.
    ///
    /// JSON: memory_enabled?, review_enabled?, auto_apply?.
    Configure { #[command(flatten)] input: Body },
}
#[derive(Subcommand)]
pub enum Skill {
    /// List your skills.
    List { #[arg(long)] archived: bool },
    /// Show one skill.
    Get { name: String },
    /// Create a skill from JSON or a SKILL.md.
    ///
    /// JSON: name, description?, category?, triggers?, body?; or skill_md.
    Create { #[command(flatten)] input: Body },
    /// Read one of a skill's supporting files.
    ///
    /// Read one declared supporting file, for example references/checks.md.
    File { name: String, path: String },
    /// Change a skill (text, pinned, locked, state).
    ///
    /// JSON: skill_md?, pinned?, locked?, state?.
    Update { name: String, #[command(flatten)] input: Body },
    /// Delete a skill.
    Delete { name: String, #[arg(long)] yes: bool },
    /// Change history of one skill, or of all skills.
    #[command(alias = "history")]
    Ledger { name: Option<String> },
    /// Show the before and after of one change.
    ///
    /// Read before/after text for one ledger entry.
    Change { id: String },
    /// Undo one change to a skill.
    Rollback { id: String, #[arg(long)] yes: bool },
}

pub enum Command { Plan(Plan), Criteria(Criteria), Capture(Capture), Feedback(Feedback), Memory(Memory), Learning(Learning), Skill(Skill) }
fn segment(id: &str) -> anyhow::Result<String> {
    if id.is_empty() || matches!(id,"."|"..") { bail!("identifier must not be empty, . or .."); }
    Ok(crate::urlencode(id))
}
fn query(path: &str, fields: &[(&str,Option<String>)]) -> String {
    let parts: Vec<_>=fields.iter().filter_map(|(k,v)|v.as_ref().map(|v|format!("{k}={}",crate::urlencode(v)))).collect();
    if parts.is_empty() { path.into() } else { format!("{path}?{}",parts.join("&")) }
}
fn confirm(message: &str, yes: bool) -> anyhow::Result<()> {
    if yes { return Ok(()); }
    if !std::io::stdin().is_terminal() { bail!("{message} Noninteractive use requires --yes; nothing changed."); }
    eprint!("{message}\nType yes to continue: "); std::io::stderr().flush()?;
    let mut answer=String::new(); std::io::stdin().read_line(&mut answer)?;
    if answer.trim()!="yes" { bail!("cancelled; nothing changed"); } Ok(())
}
fn body_required(input: &Body) -> anyhow::Result<Value> {
    let b=input.read()?; if b.as_object().is_none_or(|o|o.is_empty()) { bail!("provide a JSON object with --file PATH, --file -, or --body JSON; see --help"); } Ok(b)
}
async fn mutate(c:&Client,method:Method,path:&str,b:Option<&Value>)->anyhow::Result<Value>{c.call(method,path,b).await}

pub async fn run(c: &Client, command: Command, machine: bool) -> anyhow::Result<()> {
    let result = match command {
        Command::Plan(cmd) => match cmd {
            Plan::Profile(Profile::Get) => c.get("/v1/plan").await?["profile"].clone(),
            Plan::Profile(Profile::Set{input,yes}) => { let b=body_required(&input)?; confirm("Replace all profile fields? Omitted opt-in is false.",yes)?; mutate(c,Method::PUT,"/v1/plan/profile",Some(&b)).await? },
            Plan::List {project} => c.get(&project.map(|id|format!("/v1/plan?project_id={id}")).unwrap_or_else(||"/v1/plan".into())).await?,
            Plan::Create{fields} => c.post("/v1/plan/items",&fields.body()?).await?,
            Plan::Update{id,fields} => mutate(c,Method::PATCH,&format!("/v1/plan/items/{}",segment(&id)?),Some(&fields.body()?)).await?,
            Plan::Archive{id} => mutate(c,Method::PATCH,&format!("/v1/plan/items/{}",segment(&id)?),Some(&json!({"status":"archived"}))).await?,
            Plan::Delete{id,yes} => {
                let plan=c.get("/v1/plan/export").await?;
                let rows=plan["items"].as_array().context("server returned invalid plan")?;
                let target=rows.iter().find(|r|r["id"].as_str()==Some(&id)).context("plan item not found; use its full ID")?;
                let mut ids=vec![id.clone()];
                loop { let before=ids.len(); for r in rows { if r["parent_id"].as_str().is_some_and(|p|ids.iter().any(|i|i==p)) { if let Some(rid)=r["id"].as_str() { if !ids.iter().any(|i|i==rid) { ids.push(rid.into()); } } } } if ids.len()==before { break; } }
                let descendants:Vec<_>=rows.iter().filter(|r|ids.iter().any(|id|r["id"].as_str()==Some(id))).collect();
                let names=descendants.iter().map(|r|r["title"].as_str().unwrap_or("Untitled")).collect::<Vec<_>>().join(", ");
                let criteria:usize=descendants.iter().map(|r|r["criteria"].as_array().map(Vec::len).unwrap_or(0)).sum();
                confirm(&format!("Delete {} and cascade through {} item(s) ({names}) and {criteria} criteria? Archive retains them.",target["title"],ids.len()),yes)?;
                c.delete(&format!("/v1/plan/items/{}",segment(&id)?),None).await?
            },
            Plan::Export => c.get("/v1/plan/export").await?,
            Plan::Import{input,yes} => {let b=body_required(&input)?;confirm("Import new items? Imported opt-ins and evidence reset; existing profile opt-in stays.",yes)?;c.post("/v1/plan/import",&b).await?},
        },
        Command::Criteria(cmd)=>match cmd {
            Criteria::List{item,conversation}=>c.get(&if let Some(id)=item {format!("/v1/plan/items/{}/criteria",segment(&id)?)}else{format!("/v1/conversations/{}/criteria",segment(&conversation.context("item or conversation required")?)?)}).await?,
            Criteria::Create{item,input}=>c.post(&format!("/v1/plan/items/{}/criteria",segment(&item)?),&body_required(&input)?).await?,
            Criteria::Update{id,input}=>mutate(c,Method::PATCH,&format!("/v1/plan/criteria/{}",segment(&id)?),Some(&body_required(&input)?)).await?,
            Criteria::Review{id,input}=>c.post(&format!("/v1/plan/criteria/{}/review",segment(&id)?),&body_required(&input)?).await?,
            Criteria::Reset{id,yes}=>{confirm("Reset criterion status and clear evidence/references?",yes)?;c.post(&format!("/v1/plan/criteria/{}/reset",segment(&id)?),&json!({})).await?},
            Criteria::Delete{id,yes}=>{confirm("Delete this criterion and its evidence?",yes)?;c.delete(&format!("/v1/plan/criteria/{}",segment(&id)?),None).await?},
        },
        Command::Capture(cmd)=>match cmd {
            Capture::List{state,limit}=>c.get(&query("/v1/captures",&[("state",state),("limit",Some(limit.to_string()))])).await?,
            Capture::Add{input,text,url}=>{let mut b=input.read()?;if let Some(t)=text{b["content"]=json!(t);}if let Some(u)=url{b["source_url"]=json!(u);}c.post("/v1/captures",&b).await?},
            Capture::Get{id}=>c.get(&format!("/v1/captures/{}",segment(&id)?)).await?,
            Capture::Retry{id}=>c.post(&format!("/v1/captures/{}/retry",segment(&id)?),&json!({})).await?,
            Capture::Route{id,item,memory:_,store,memory_text}=>{let b=if let Some(id)=item{json!({"kind":"item","item_id":id})}else{json!({"kind":"memory","store":store,"memory_text":memory_text})};c.post(&format!("/v1/captures/{}/route",segment(&id)?),&b).await?},
            Capture::Delete{id,yes}=>{confirm("Delete this capture? Routed evidence is retained and cannot be deleted.",yes)?;c.delete(&format!("/v1/captures/{}",segment(&id)?),None).await?},
        },
        Command::Feedback(cmd)=>match cmd {
            Feedback::List{message_id}=>c.get(&query("/v1/learning/feedback",&[("message_id",message_id)])).await?,
            Feedback::Add{message_id,rating,correction}=>c.post("/v1/learning/feedback",&json!({"message_id":message_id,"rating":rating,"correction":correction})).await?,
            Feedback::Improve{id,memory_text,store,model_draft:_}=>c.post(&format!("/v1/learning/feedback/{}/improvement",segment(&id)?),&json!({"store":store,"memory_text":memory_text})).await?,
        },
        Command::Memory(cmd)=>match cmd {
            Memory::List{query:q,status,store,compact}=>c.get(&query("/v1/memory",&[("q",q),("status",status),("store",store),("compact",Some(compact.to_string())),("limit",Some("30".into()))])).await?,
            Memory::Get{id}=>c.get(&format!("/v1/memory/{}",segment(&id)?)).await?,
            Memory::Create{input}=>c.post("/v1/memory",&body_required(&input)?).await?,
            Memory::Update{id,input}=>mutate(c,Method::PATCH,&format!("/v1/memory/{}",segment(&id)?),Some(&body_required(&input)?)).await?,
            Memory::Validity{id,from,until,clear_from,clear_until}=>{let mut b=json!({});if let Some(v)=from{b["valid_from"]=json!(v);}if let Some(v)=until{b["valid_until"]=json!(v);}if clear_from{b["valid_from"]=Value::Null;}if clear_until{b["valid_until"]=Value::Null;}if b==json!({}){bail!("set --from/--until or --clear-from/--clear-until; start inclusive, end exclusive");}mutate(c,Method::PATCH,&format!("/v1/memory/{}",segment(&id)?),Some(&b)).await?},
            Memory::Archive{id}=>mutate(c,Method::PATCH,&format!("/v1/memory/{}",segment(&id)?),Some(&json!({"status":"archived"}))).await?,
            Memory::Restore{id}=>mutate(c,Method::PATCH,&format!("/v1/memory/{}",segment(&id)?),Some(&json!({"status":"active"}))).await?,
            Memory::Remove{id,yes}=>{confirm("Remove this memory (undoable through its learning card)? Original sources remain.",yes)?;c.delete(&format!("/v1/memory/{}",segment(&id)?),None).await?},
            Memory::Forget{id,yes}=>{confirm(FORGET_SCOPE,yes)?;c.delete(&format!("/v1/memory/{}?permanent=true",segment(&id)?),None).await?},
            Memory::Export=>c.get("/v1/memory/export").await?,
        },
        Command::Learning(cmd)=>match cmd {
            Learning::Card(Card::List{status})=>c.get(&query("/v1/learning/cards",&[("status",status)])).await?,
            Learning::Card(Card::Approve{id})=>c.post(&format!("/v1/learning/cards/{}/approve",segment(&id)?),&json!({})).await?,
            Learning::Card(Card::Reject{id})=>c.post(&format!("/v1/learning/cards/{}/reject",segment(&id)?),&json!({})).await?,
            Learning::Card(Card::Undo{id})=>c.post(&format!("/v1/learning/cards/{}/undo",segment(&id)?),&json!({})).await?,
            Learning::Settings=>c.get("/v1/learning/settings").await?,
            Learning::Configure{input}=>mutate(c,Method::PATCH,"/v1/learning/settings",Some(&body_required(&input)?)).await?,
        },
        Command::Skill(cmd)=>match cmd {
            Skill::List{archived}=>c.get(&format!("/v1/skills?archived={archived}")).await?,
            Skill::Get{name}=>c.get(&format!("/v1/skills/{}",segment(&name)?)).await?,
            Skill::Create{input}=>c.post("/v1/skills",&body_required(&input)?).await?,
            Skill::File{name,path}=>c.get(&query(&format!("/v1/skills/{}/file",segment(&name)?),&[("path",Some(path))])).await?,
            Skill::Update{name,input}=>mutate(c,Method::PATCH,&format!("/v1/skills/{}",segment(&name)?),Some(&body_required(&input)?)).await?,
            Skill::Delete{name,yes}=>{confirm("Delete this skill?",yes)?;c.delete(&format!("/v1/skills/{}",segment(&name)?),None).await?},
            Skill::Ledger{name}=>c.get(&if let Some(name)=name{format!("/v1/skills/{}/ledger",segment(&name)?)}else{"/v1/skills/ledger".into()}).await?,
            Skill::Change{id}=>c.get(&format!("/v1/skills/ledger/{}",segment(&id)?)).await?,
            Skill::Rollback{id,yes}=>{confirm("Roll back this skill change? A reverted create removes the skill.",yes)?;c.post(&format!("/v1/skills/ledger/{}/rollback",segment(&id)?),&json!({})).await?},
        },
    };
    if machine { println!("{}",serde_json::to_string(&result)?); }
    else { crate::output::human(&result); }
    Ok(())
}
