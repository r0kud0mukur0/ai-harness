//! Private project routing and a bounded, explicitly incomplete evidence map.
use std::collections::{HashSet, VecDeque};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{FromRow, PgPool};
use uuid::Uuid;
use crate::{agent, db::{self, Tx}, error::{ApiError, ApiResult}};

pub mod execution;
#[cfg(test)] mod tests;
pub const MAX_NODES: usize = 500;
pub const MAX_EDGES: usize = 2000;
const COLS: &str = "id,name,kind,workspace_root,agent_session_id,agent_host,archived,revision,map_freshness,instructions,created_at,updated_at";

#[derive(Clone, Debug, Serialize, FromRow)]
pub struct Project {
    pub id: Uuid, pub name: String, pub kind: String, pub workspace_root: String,
    pub agent_session_id: Option<Uuid>, #[serde(skip)] pub agent_host: Option<String>,
    pub archived: bool, pub revision: i64, pub map_freshness: String,
    /// Custom instructions added to every chat in this project.
    pub instructions: String,
    pub created_at: DateTime<Utc>, pub updated_at: DateTime<Utc>,
}
#[derive(Clone, Debug, Serialize, FromRow)]
pub struct Node {
    pub id: Uuid, pub project_id: Uuid, pub kind: String, pub label: String,
    pub description: String, pub path: Option<String>, pub basis: String,
    pub evidence: Value, pub freshness: String, pub updated_at: DateTime<Utc>,
}
#[derive(Clone, Debug, Serialize, FromRow)]
pub struct Edge {
    pub id: Uuid, pub project_id: Uuid, pub from_id: Uuid, pub to_id: Uuid,
    pub kind: String, pub basis: String, pub note: String, pub evidence: Value,
    pub freshness: String, pub updated_at: DateTime<Utc>,
}
#[derive(Serialize)]
pub struct Map { pub project: Project, pub nodes: Vec<Node>, pub edges: Vec<Edge>, pub complete: bool }
#[derive(Clone)]
pub struct Evidence { pub source: &'static str, pub message_id: Option<Uuid>, pub run_id: Option<Uuid> }
impl Evidence {
    pub fn human() -> Self { Self { source: "human", message_id: None, run_id: None } }
    pub fn json(&self) -> Value { json!({"source":self.source,"message_id":self.message_id,"run_id":self.run_id,"observed_at":Utc::now()}) }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Create { pub name: String, pub kind: String, pub agent_session_id: Option<Uuid> }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Patch { pub expected_revision: i64, pub name: Option<String>, pub archived: Option<bool>, #[serde(default)] pub instructions: Option<String> }
fn declared() -> String { "declared".into() }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeInput {
    pub id: Uuid, pub kind: String, pub label: String, #[serde(default)] pub description: String,
    pub path: Option<String>, #[serde(default="declared")] pub basis: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeInput {
    pub id: Uuid, pub from_id: Uuid, pub to_id: Uuid, pub kind: String,
    #[serde(default="declared")] pub basis: String, #[serde(default)] pub note: String,
}
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct MapPatch {
    pub expected_revision: i64,
    #[serde(default)] pub upsert_nodes: Vec<NodeInput>, #[serde(default)] pub delete_node_ids: Vec<Uuid>,
    #[serde(default)] pub upsert_edges: Vec<EdgeInput>, #[serde(default)] pub delete_edge_ids: Vec<Uuid>,
}
fn bad(s: impl Into<String>) -> ApiError { ApiError::BadRequest(s.into()) }
fn conflict(s: impl Into<String>) -> ApiError { ApiError::Conflict(s.into()) }
fn name(s: &str) -> ApiResult<String> {
    let s = s.trim();
    if s.is_empty() || s.chars().count() > 120 || s.chars().any(char::is_control) { return Err(bad("name/label must contain 1–120 printable characters")); }
    Ok(s.into())
}
pub fn relative_path(path: &str, allow_root: bool) -> ApiResult<String> {
    if allow_root && matches!(path, "" | ".") { return Ok(String::new()); }
    if path.is_empty() || path.len() > 512 || path.starts_with('/') || path.contains(['\\', ':']) || path.chars().any(char::is_control) {
        return Err(bad("file paths must be relative to this project (maximum 512 bytes)"));
    }
    let parts: Vec<_> = path.split('/').collect();
    if parts.len() > 32 || parts.iter().any(|p| p.is_empty() || matches!(*p, "." | "..")) { return Err(bad("file paths cannot contain empty, . or .. components")); }
    Ok(path.into())
}
pub async fn get(tx: &mut Tx, id: Uuid) -> ApiResult<Project> {
    Ok(sqlx::query_as(&format!("SELECT {COLS} FROM projects WHERE id=$1")).bind(id).fetch_one(&mut **tx).await?)
}
async fn locked(tx: &mut Tx, id: Uuid) -> ApiResult<Project> {
    Ok(sqlx::query_as(&format!("SELECT {COLS} FROM projects WHERE id=$1 FOR UPDATE")).bind(id).fetch_one(&mut **tx).await?)
}
pub fn active(p: &Project) -> ApiResult<()> { if p.archived { Err(conflict("this project is archived; restore it before starting work")) } else { Ok(()) } }
fn revision(p: &Project, expected: i64) -> ApiResult<()> {
    if p.revision != expected { Err(conflict("the project changed; reload and review it while retaining your draft")) } else { Ok(()) }
}
pub async fn list(tx: &mut Tx, before: Option<Uuid>, limit: i64, archived: bool) -> ApiResult<Vec<Project>> {
    Ok(sqlx::query_as(&format!("SELECT {COLS} FROM projects WHERE archived=$1 AND ($2::uuid IS NULL OR id<$2) ORDER BY id DESC LIMIT $3"))
        .bind(archived).bind(before).bind(limit).fetch_all(&mut **tx).await?)
}
pub async fn create(tx: &mut Tx, owner: Uuid, input: Create) -> ApiResult<Project> {
    let label = name(&input.name)?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,160))").bind(owner.to_string()).execute(&mut **tx).await?;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM projects").fetch_one(&mut **tx).await?;
    if count >= 200 { return Err(conflict("project limit reached (200 per account)")); }
    let id = db::new_id();
    let (root, host) = match input.kind.as_str() {
        "sandbox" if input.agent_session_id.is_none() => (format!("/workspace/projects/{id}"), None),
        "agent" => {
            let session = agent::get(tx, input.agent_session_id.ok_or_else(|| bad("agent_session_id is required for an agent project"))?).await?;
            (session.cwd, Some(session.host))
        }
        _ => return Err(bad("kind must be sandbox or agent; sandbox projects cannot specify an agent session")),
    };
    let p: Project = sqlx::query_as(&format!("INSERT INTO projects(id,owner_id,name,kind,workspace_root,agent_session_id,agent_host) VALUES($1,$2,$3,$4,$5,$6,$7) RETURNING {COLS}"))
        .bind(id).bind(owner).bind(label).bind(input.kind).bind(root).bind(input.agent_session_id).bind(host).fetch_one(&mut **tx).await?;
    sqlx::query("INSERT INTO project_map_nodes(id,owner_id,project_id,kind,label,basis,evidence) VALUES($1,$2,$3,'core','Core','declared',$4)")
        .bind(db::new_id()).bind(owner).bind(id).bind(Evidence::human().json()).execute(&mut **tx).await?;
    Ok(p)
}
pub async fn patch(tx: &mut Tx, id: Uuid, input: Patch) -> ApiResult<Project> {
    // Archive waits for calls already admitted under the shared execution lease.
    execution::lock(tx,id,false).await?;
    let p = locked(tx,id).await?; revision(&p,input.expected_revision)?;
    let label = input.name.as_deref().map(name).transpose()?;
    let instructions = input.instructions.map(|t| crate::context::instructions_text(&t)).transpose()?;
    Ok(sqlx::query_as(&format!("UPDATE projects SET name=COALESCE($2,name),archived=COALESCE($3,archived),instructions=COALESCE($4,instructions),revision=revision+1,updated_at=now() WHERE id=$1 RETURNING {COLS}"))
        .bind(id).bind(label).bind(input.archived).bind(instructions).fetch_one(&mut **tx).await?)
}
pub async fn map(tx: &mut Tx, id: Uuid) -> ApiResult<Map> {
    let project = sqlx::query_as(&format!("SELECT {COLS} FROM projects WHERE id=$1 FOR SHARE")).bind(id).fetch_one(&mut **tx).await?;
    let nodes = sqlx::query_as("SELECT id,project_id,kind,label,description,path,basis,evidence,freshness,updated_at FROM project_map_nodes WHERE project_id=$1 ORDER BY kind,id LIMIT 501")
        .bind(id).fetch_all(&mut **tx).await?;
    let edges = sqlx::query_as("SELECT id,project_id,from_id,to_id,kind,basis,note,evidence,freshness,updated_at FROM project_map_edges WHERE project_id=$1 ORDER BY id LIMIT 2001")
        .bind(id).fetch_all(&mut **tx).await?;
    Ok(Map { project,nodes,edges,complete:false })
}
fn basis(value: &str) -> ApiResult<()> { if matches!(value,"declared"|"inferred") { Ok(()) } else { Err(bad("basis must be declared or inferred; observations are recorded only by executed tools")) } }
fn edge_valid(kind: &str, from: &str, to: &str) -> bool {
    match kind { "contains" => from=="core" && to=="feature", "implements" => from=="file" && matches!(to,"core"|"feature"),
        "depends_on" => matches!(from,"feature"|"file") && matches!(to,"core"|"feature"|"file"), "tests" => from=="file", _ => false }
}
pub async fn edit_map(tx: &mut Tx, owner: Uuid, id: Uuid, input: MapPatch, evidence: &Evidence) -> ApiResult<Map> {
    execution::lock(tx,id,true).await?;
    let p=locked(tx,id).await?; active(&p)?; revision(&p,input.expected_revision)?;
    let total=input.upsert_nodes.len()+input.delete_node_ids.len()+input.upsert_edges.len()+input.delete_edge_ids.len();
    if total==0 || total>100 { return Err(bad("map edits require 1–100 operations")); }
    let mut node_ids=HashSet::new(); let mut edge_ids=HashSet::new();
    for id in input.upsert_nodes.iter().map(|n|n.id).chain(input.delete_node_ids.iter().copied()) { if !node_ids.insert(id) { return Err(bad("duplicate node operation")); } }
    for id in input.upsert_edges.iter().map(|e|e.id).chain(input.delete_edge_ids.iter().copied()) { if !edge_ids.insert(id) { return Err(bad("duplicate edge operation")); } }
    for node in input.delete_node_ids {
        let kind: String=sqlx::query_scalar("SELECT kind FROM project_map_nodes WHERE id=$1 AND project_id=$2").bind(node).bind(id).fetch_one(&mut **tx).await?;
        if kind=="core" { return Err(bad("the project's core cannot be deleted")); }
        sqlx::query("DELETE FROM project_map_nodes WHERE id=$1 AND project_id=$2").bind(node).bind(id).execute(&mut **tx).await?;
    }
    for n in input.upsert_nodes {
        let label=name(&n.label)?; basis(&n.basis)?;
        if n.description.chars().count()>5000 || !matches!(n.kind.as_str(),"core"|"feature"|"file") { return Err(bad("invalid node kind or description exceeds 5000 characters")); }
        let path=match (n.kind.as_str(),n.path.as_deref()) { ("file",Some(s))=>Some(relative_path(s,false)?), ("file",None)=>return Err(bad("file nodes require path")), (_,None)=>None, _=>return Err(bad("only file nodes have paths")) };
        let old: Option<(Uuid,String)>=sqlx::query_as("SELECT project_id,kind FROM project_map_nodes WHERE id=$1").bind(n.id).fetch_optional(&mut **tx).await?;
        if old.as_ref().is_some_and(|(project,_)|*project!=id) { return Err(ApiError::NotFound); }
        if old.as_ref().is_some_and(|(_,kind)|kind!=&n.kind) { return Err(bad("node kind is immutable")); }
        sqlx::query("INSERT INTO project_map_nodes(id,owner_id,project_id,kind,label,description,path,basis,evidence) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9) ON CONFLICT(id) DO UPDATE SET label=$5,description=$6,path=$7,basis=$8,evidence=$9,freshness='declared',updated_at=now() WHERE project_map_nodes.project_id=$3")
            .bind(n.id).bind(owner).bind(id).bind(n.kind).bind(label).bind(n.description).bind(path).bind(n.basis).bind(evidence.json()).execute(&mut **tx).await.map_err(map_error)?;
    }
    for edge in input.delete_edge_ids {
        let result=sqlx::query("DELETE FROM project_map_edges WHERE id=$1 AND project_id=$2").bind(edge).bind(id).execute(&mut **tx).await?;
        if result.rows_affected()==0 { return Err(ApiError::NotFound); }
    }
    for e in input.upsert_edges {
        basis(&e.basis)?;
        if e.from_id==e.to_id || e.note.chars().count()>5000 { return Err(bad("self edges are forbidden; notes are limited to 5000 characters")); }
        let from:String=sqlx::query_scalar("SELECT kind FROM project_map_nodes WHERE id=$1 AND project_id=$2").bind(e.from_id).bind(id).fetch_one(&mut **tx).await?;
        let to:String=sqlx::query_scalar("SELECT kind FROM project_map_nodes WHERE id=$1 AND project_id=$2").bind(e.to_id).bind(id).fetch_one(&mut **tx).await?;
        if !edge_valid(&e.kind,&from,&to) { return Err(bad("edge kind does not match these node kinds")); }
        let old:Option<Uuid>=sqlx::query_scalar("SELECT project_id FROM project_map_edges WHERE id=$1").bind(e.id).fetch_optional(&mut **tx).await?;
        if old.is_some_and(|project|project!=id) { return Err(ApiError::NotFound); }
        sqlx::query("INSERT INTO project_map_edges(id,owner_id,project_id,from_id,to_id,kind,basis,note,evidence) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9) ON CONFLICT(id) DO UPDATE SET from_id=$4,to_id=$5,kind=$6,basis=$7,note=$8,evidence=$9,freshness='declared',updated_at=now() WHERE project_map_edges.project_id=$3")
            .bind(e.id).bind(owner).bind(id).bind(e.from_id).bind(e.to_id).bind(e.kind).bind(e.basis).bind(e.note).bind(evidence.json()).execute(&mut **tx).await.map_err(map_error)?;
    }
    let count:(i64,i64)=sqlx::query_as("SELECT (SELECT count(*) FROM project_map_nodes WHERE project_id=$1),(SELECT count(*) FROM project_map_edges WHERE project_id=$1)").bind(id).fetch_one(&mut **tx).await?;
    if count.0>MAX_NODES as i64 || count.1>MAX_EDGES as i64 { return Err(conflict("map limit reached (500 nodes, 2000 edges)")); }
    sqlx::query("UPDATE projects SET revision=revision+1,updated_at=now() WHERE id=$1").bind(id).execute(&mut **tx).await?;
    map(tx,id).await
}
fn map_error(e:sqlx::Error)->ApiError {
    if let sqlx::Error::Database(ref d)=e { if d.is_unique_violation() || d.is_check_violation() { return bad("duplicate core, file path, edge, or invalid map value"); } }
    e.into()
}
pub fn impact(map:&Map, start:Uuid, limit:usize)->ApiResult<Value> {
    if !map.nodes.iter().any(|n|n.id==start) { return Err(ApiError::NotFound); }
    let limit=limit.clamp(1,200); let mut found=HashSet::from([start]); let mut queue=VecDeque::from([start]); let mut truncated=false;
    while let Some(current)=queue.pop_front() {
        for e in &map.edges {
            let next=match e.kind.as_str() {
                "depends_on" if e.to_id==current=>Some(e.from_id),
                "implements"|"tests" if e.from_id==current=>Some(e.to_id),
                "implements"|"tests" if e.to_id==current=>Some(e.from_id),
                "contains" if e.from_id==current=>Some(e.to_id), _=>None,
            };
            if let Some(next)=next { if !found.contains(&next) { if found.len()>=limit { truncated=true; } else { found.insert(next);queue.push_back(next); } } }
        }
    }
    let mut ids:Vec<_>=found.iter().copied().collect();ids.sort();
    let edges:Vec<_>=map.edges.iter().filter(|e|found.contains(&e.from_id)&&found.contains(&e.to_id)).collect();
    Ok(json!({"project_id":map.project.id,"revision":map.project.revision,"node_ids":ids,"edges":edges,"truncated":truncated,"incomplete":true,"freshness":map.project.map_freshness}))
}

pub fn tool_definition()->Value { json!({"type":"function","function":{"name":"project_map","description":"Read or edit the current project's incomplete feature/file map. Register designed features under Core; connect actual files using implements, tests and depends_on edges. Dependencies are declared or inferred, never fabricated observations. Get first for IDs and expected_revision; preserve drafts and review conflicts. Project identity and evidence are server-controlled.","parameters":{"type":"object","properties":{"action":{"type":"string","enum":["get","edit","impact"]},"patch":{"type":"object"},"node_id":{"type":"string"},"limit":{"type":"integer"}},"required":["action"],"additionalProperties":false}}}) }
pub async fn tool(pool:&PgPool,owner:Uuid,ctx:&execution::Context,message:Uuid,run:Uuid,args:&Value)->anyhow::Result<Value> {
    anyhow::ensure!(args.as_object().is_some_and(|args|args.keys().all(|k|matches!(k.as_str(),"action"|"patch"|"node_id"|"limit"))),"project_map accepts only action, patch, node_id and limit; project identity is server-controlled");
    let mut tx=db::tenant_tx(pool,owner).await?;
    execution::lock(&mut tx,ctx.id,true).await?;
    anyhow::ensure!(execution::resolve(&mut tx,ctx.id).await? == *ctx,"project execution binding changed");
    let out=match args["action"].as_str() {
        Some("get")=> model_map(map(&mut tx,ctx.id).await?),
        Some("edit")=> { let patch:MapPatch=serde_json::from_value(args["patch"].clone())?; let evidence=Evidence {source:"model",message_id:Some(message),run_id:Some(run)}; model_map(edit_map(&mut tx,owner,ctx.id,patch,&evidence).await?) },
        Some("impact")=> { let start=args["node_id"].as_str().ok_or_else(||bad("node_id required"))?.parse()?; impact(&map(&mut tx,ctx.id).await?,start,args["limit"].as_u64().unwrap_or(100) as usize)? },
        _=>return Err(bad("action must be get, edit or impact").into()),
    };tx.commit().await?;Ok(out)
}
pub fn model_map(mut map:Map)->Value {
    let total_nodes=map.nodes.len();let total_edges=map.edges.len();map.nodes.truncate(50);map.edges.truncate(100);
    // Keep structured output bounded; full descriptions remain available to clients.
    for n in &mut map.nodes { n.description=n.description.chars().take(300).collect(); }
    for e in &mut map.edges { e.note=e.note.chars().take(200).collect(); }
    json!({"project":map.project,"nodes":map.nodes,"edges":map.edges,"complete":false,"truncated":total_nodes>50||total_edges>100,"total_nodes":total_nodes,"total_edges":total_edges})
}
