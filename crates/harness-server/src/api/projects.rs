use axum::{Json,extract::{State,Path,Query},http::StatusCode};
use serde::Deserialize;
use serde_json::{Value,json};
use uuid::Uuid;
use crate::{AppState,auth::AuthUser,db,error::{ApiResult,ApiError},projects::{self,execution::Context},store};
fn input<T>(value:Result<Json<T>,axum::extract::rejection::JsonRejection>)->ApiResult<T> {
    value.map(|Json(value)|value).map_err(|e|ApiError::BadRequest(e.body_text()))
}

async fn sandbox_capability(st:&AppState,u:&AuthUser)->Value {
    let available=st.cfg.tools_enabled && st.sandboxes.is_some() && crate::sandbox_cfg::sandbox_allowed(st,&u.user).await;
    json!({"available":available,"reason":if available {None} else {Some("Private VM tools are not enabled for this account on this server.")}})
}
async fn value(st:&AppState,u:&AuthUser,p:&projects::Project)->Value {
    let access=match db::tenant_tx(&st.db,u.user.id).await {
        Ok(mut tx)=>{let access=crate::project_sharing::access(&mut tx,p.id,u.user.id).await.ok();let _=tx.commit().await;access},
        Err(_)=>None,
    };
    let (state,reason)=if access.as_ref().is_some_and(|a| !a.can_execute) {("chat_only",Some("Shared members can chat. Workspace execution and private integrations remain with the project owner.".into()))}
    else if p.archived {("archived",Some("Restore this project to start work.".to_string()))}
    else if p.kind=="sandbox" {
        let capability=sandbox_capability(st,u).await;
        if capability["available"]==true {("ready",None)} else {("unavailable",capability["reason"].as_str().map(str::to_string))}
    } else {
        let source=match db::tenant_tx(&st.db,u.user.id).await {
            Ok(mut tx)=>{let source=projects::execution::source(&mut tx,&Context::from(p)).await;let _=tx.commit().await;source},
            Err(e)=>Err(e.into()),
        };
        match source {Ok(Some(s)) if st.agents.online(s.id)=>("ready",None),Ok(Some(_))=>("offline",Some("Connect the existing workspace agent to run tools.".into())),_=>("unavailable",Some("The original agent workspace is no longer available.".into()))}
    };
    let mut value=json!(p);value["execution"]=json!({"state":state,"reason":reason});value["access"]=json!(access);value
}
async fn map_value(st:&AppState,u:&AuthUser,map:projects::Map)->Value {
    let project=value(st,u,&map.project).await;json!({"project":project,"nodes":map.nodes,"edges":map.edges,"complete":false})
}
#[derive(Deserialize)] pub struct List {before:Option<Uuid>,limit:Option<i64>,#[serde(default)]archived:bool}
pub async fn list(State(st):State<AppState>,u:AuthUser,Query(q):Query<List>)->ApiResult<Json<Value>> {
    let limit=q.limit.unwrap_or(50).clamp(1,200);let mut tx=db::tenant_tx(&st.db,u.user.id).await?;
    let rows=projects::list(&mut tx,q.before,limit,q.archived).await?;tx.commit().await?;
    let next=(rows.len() as i64==limit).then(||rows.last().map(|p|p.id)).flatten();
    let mut data=Vec::new();for row in &rows {data.push(value(&st,&u,row).await);}
    Ok(Json(json!({"data":data,"next_before":next,"capabilities":{"sandbox":sandbox_capability(&st,&u).await,"agent":{"available":true}}})))
}
pub async fn create(State(st):State<AppState>,u:AuthUser,body:Result<Json<projects::Create>,axum::extract::rejection::JsonRejection>)->ApiResult<(StatusCode,Json<Value>)> {
    let input=input(body)?;
    let mut tx=db::tenant_tx(&st.db,u.user.id).await?;let row=projects::create(&mut tx,u.user.id,input).await?;tx.commit().await?;
    st.events.publish(u.user.id,"project.updated",json!({"project_id":row.id,"revision":row.revision}));
    Ok((StatusCode::CREATED,Json(value(&st,&u,&row).await)))
}
pub async fn get(State(st):State<AppState>,u:AuthUser,Path(id):Path<Uuid>)->ApiResult<Json<Value>> {
    let mut tx=db::tenant_tx(&st.db,u.user.id).await?;let row=projects::get(&mut tx,id).await?;tx.commit().await?;Ok(Json(value(&st,&u,&row).await))
}
pub async fn patch(State(st):State<AppState>,u:AuthUser,Path(id):Path<Uuid>,body:Result<Json<projects::Patch>,axum::extract::rejection::JsonRejection>)->ApiResult<Json<Value>> {
    let input=input(body)?;
    let mut tx=db::tenant_tx(&st.db,u.user.id).await?;let row=projects::patch(&mut tx,id,input).await?;tx.commit().await?;
    st.events.publish(u.user.id,"project.updated",json!({"project_id":id,"revision":row.revision}));Ok(Json(value(&st,&u,&row).await))
}
pub async fn map(State(st):State<AppState>,u:AuthUser,Path(id):Path<Uuid>)->ApiResult<Json<Value>> {
    let mut tx=db::tenant_tx(&st.db,u.user.id).await?;let map=projects::map(&mut tx,id).await?;tx.commit().await?;Ok(Json(map_value(&st,&u,map).await))
}
pub async fn edit_map(State(st):State<AppState>,u:AuthUser,Path(id):Path<Uuid>,body:Result<Json<projects::MapPatch>,axum::extract::rejection::JsonRejection>)->ApiResult<Json<Value>> {
    let input=input(body)?;
    let mut tx=db::tenant_tx(&st.db,u.user.id).await?;let map=projects::edit_map(&mut tx,u.user.id,id,input,&projects::Evidence::human()).await?;tx.commit().await?;
    st.events.publish(u.user.id,"project.updated",json!({"project_id":id,"revision":map.project.revision}));Ok(Json(map_value(&st,&u,map).await))
}
#[derive(Deserialize)]pub struct Impact{node_id:Uuid,limit:Option<usize>}
pub async fn impact(State(st):State<AppState>,u:AuthUser,Path(id):Path<Uuid>,Query(q):Query<Impact>)->ApiResult<Json<Value>> {
    let mut tx=db::tenant_tx(&st.db,u.user.id).await?;let map=projects::map(&mut tx,id).await?;tx.commit().await?;
    Ok(Json(projects::impact(&map,q.node_id,q.limit.unwrap_or(100))?))
}
#[derive(Deserialize)]pub struct Chats{before:Option<chrono::DateTime<chrono::Utc>>,limit:Option<i64>,#[serde(default)]archived:bool}
pub async fn conversations(State(st):State<AppState>,u:AuthUser,Path(id):Path<Uuid>,Query(q):Query<Chats>)->ApiResult<Json<Value>> {
    let limit=q.limit.unwrap_or(50).clamp(1,200);let mut tx=db::tenant_tx(&st.db,u.user.id).await?;projects::get(&mut tx,id).await?;
    let rows=store::list_conversations(&mut tx,q.before,limit,None,q.archived,&store::ListFilter{project:Some(Some(id)),..Default::default()}).await?;tx.commit().await?;
    let next=(rows.len() as i64==limit).then(||rows.last().map(|r|r.updated_at)).flatten();Ok(Json(json!({"data":rows,"next_before":next})))
}
