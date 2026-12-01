//! Project chat collaboration. Execution and private integrations stay with
//! the requesting account; project membership never impersonates its owner.
use axum::{Json, extract::{State, Path}, http::StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;
use crate::{AppState, auth::AuthUser, db::{self, Tx}, error::{ApiError, ApiResult}};

#[derive(Serialize)]
pub struct Access {
    pub role: &'static str,
    pub visibility: String,
    pub can_create_chat: bool,
    pub can_manage_members: bool,
    pub can_execute: bool,
}
pub async fn access(tx: &mut Tx, project: Uuid, actor: Uuid) -> ApiResult<Access> {
    let owner: Uuid = sqlx::query_scalar("SELECT owner_id FROM projects WHERE id=$1").bind(project).fetch_one(&mut **tx).await?;
    let owned = owner == actor;
    let visibility = if owned { "all".to_string() } else {
        sqlx::query_scalar("SELECT visibility FROM project_members WHERE project_id=$1 AND user_id=$2").bind(project).bind(actor).fetch_one(&mut **tx).await?
    };
    Ok(Access {role:if owned {"owner"} else {"member"},can_create_chat:visibility=="all",visibility,can_manage_members:owned,can_execute:owned})
}
pub async fn owner(tx: &mut Tx, project: Uuid, actor: Uuid) -> ApiResult<()> {
    // NotFound also covers unrelated projects, so identifiers cannot be probed.
    sqlx::query_scalar::<_,Uuid>("SELECT id FROM projects WHERE id=$1 AND owner_id=$2").bind(project).bind(actor).fetch_one(&mut **tx).await?;
    Ok(())
}
pub async fn conversation_owner(tx:&mut Tx, conversation:Uuid, actor:Uuid) -> ApiResult<()> {
    sqlx::query_scalar::<_,Uuid>("SELECT id FROM conversations WHERE id=$1 AND owner_id=$2 AND deleted_at IS NULL").bind(conversation).bind(actor).fetch_one(&mut **tx).await?;
    Ok(())
}
pub async fn is_shared(tx:&mut Tx, conversation:Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM conversations c JOIN project_members m ON m.project_id=c.project_id WHERE c.id=$1)").bind(conversation).fetch_one(&mut **tx).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant { email:String, visibility:String, #[serde(default)] conversation_ids:Vec<Uuid> }
fn validate(grant:&Grant)->ApiResult<()> {
    if !matches!(grant.visibility.as_str(),"all"|"selected") {return Err(ApiError::BadRequest("visibility must be all or selected".into()));}
    if grant.conversation_ids.len()>1000 {return Err(ApiError::BadRequest("Select at most 1000 chats".into()));}
    if grant.visibility=="all" && !grant.conversation_ids.is_empty() {return Err(ApiError::BadRequest("All chats does not accept a selected chat list".into()));}
    Ok(())
}
async fn data(tx:&mut Tx, project:Uuid)->ApiResult<Vec<Value>> {
    let rows:Vec<(Uuid,String,String,String,Vec<Uuid>)>=sqlx::query_as("SELECT m.user_id,u.email,u.name,m.visibility,ARRAY(SELECT conversation_id FROM project_member_chats s WHERE s.project_id=m.project_id AND s.user_id=m.user_id ORDER BY conversation_id) FROM project_members m JOIN users u ON u.id=m.user_id WHERE m.project_id=$1 ORDER BY lower(u.name),m.user_id").bind(project).fetch_all(&mut **tx).await?;
    Ok(rows.into_iter().map(|(user_id,email,name,visibility,conversation_ids)|json!({"user_id":user_id,"email":email,"name":name,"visibility":visibility,"conversation_ids":conversation_ids})).collect())
}
pub async fn members(State(st):State<AppState>,u:AuthUser,Path(id):Path<Uuid>)->ApiResult<Json<Value>> {
    let mut tx=db::tenant_tx(&st.db,u.user.id).await?;
    let access=access(&mut tx,id,u.user.id).await?;
    let rows=data(&mut tx,id).await?;tx.commit().await?;
    Ok(Json(json!({"data":rows,"access":access})))
}
pub async fn grant(State(st):State<AppState>,u:AuthUser,Path(id):Path<Uuid>,Json(b):Json<Grant>)->ApiResult<Json<Value>> {
    validate(&b)?;
    let mut tx=db::tenant_tx(&st.db,u.user.id).await?;
    owner(&mut tx,id,u.user.id).await?;
    crate::projects::execution::lock(&mut tx,id,false).await?;
    let member:Option<Uuid>=sqlx::query_scalar("SELECT id FROM users WHERE email=$1 AND NOT disabled AND role IN ('admin','user')").bind(b.email.trim().to_lowercase()).fetch_optional(&mut *tx).await?;
    let member=member.ok_or_else(||ApiError::BadRequest("No active Harness account has that email".into()))?;
    if member==u.user.id {return Err(ApiError::BadRequest("The project owner already has access".into()));}
    let count:i64=sqlx::query_scalar("SELECT count(*) FROM conversations WHERE project_id=$1 AND owner_id=$2 AND deleted_at IS NULL AND id=ANY($3)").bind(id).bind(u.user.id).bind(&b.conversation_ids).fetch_one(&mut *tx).await?;
    let unique:std::collections::HashSet<_>=b.conversation_ids.iter().collect();
    if count!=unique.len() as i64 {return Err(ApiError::BadRequest("Every selected chat must belong to this project".into()));}
    sqlx::query("INSERT INTO project_members(project_id,owner_id,user_id,visibility) VALUES($1,$2,$3,$4) ON CONFLICT(project_id,user_id) DO UPDATE SET visibility=excluded.visibility").bind(id).bind(u.user.id).bind(member).bind(&b.visibility).execute(&mut *tx).await?;
    sqlx::query("DELETE FROM project_member_chats WHERE project_id=$1 AND user_id=$2").bind(id).bind(member).execute(&mut *tx).await?;
    for chat in unique {sqlx::query("INSERT INTO project_member_chats(project_id,user_id,conversation_id) VALUES($1,$2,$3)").bind(id).bind(member).bind(chat).execute(&mut *tx).await?;}
    let rows=data(&mut tx,id).await?;let access=access(&mut tx,id,u.user.id).await?;tx.commit().await?;
    // Changes to scope also stop prior work; the member can resume only an
    // authorized chat under the new grant. Streaming checks each event.
    cancel_member_runs(&st,member,id,u.user.id).await?;
    for actor in [u.user.id,member] {st.events.publish(actor,"project.updated",json!({"project_id":id}));}
    Ok(Json(json!({"data":rows,"access":access})))
}
async fn cancel_member_runs(st:&AppState,member:Uuid,project:Uuid,owner:Uuid)->ApiResult<()> {
    let mut tx=db::tenant_tx(&st.db,owner).await?;
    let ids:Vec<Uuid>=sqlx::query_scalar("SELECT r.id FROM runs r JOIN conversations c ON c.id=r.conversation_id WHERE c.project_id=$1 AND r.owner_id=$2 AND r.status IN ('queued','running')").bind(project).bind(member).fetch_all(&mut *tx).await?;
    // Owner is allowed to close a revoked member's pending run even if its
    // worker can no longer write under the revoked identity.
    for id in ids {
        st.runs.cancel(id,member);
        sqlx::query("UPDATE messages SET status='cancelled' WHERE id=(SELECT assistant_message_id FROM runs WHERE id=$1) AND status='streaming'").bind(id).execute(&mut *tx).await?;
        sqlx::query("UPDATE runs SET status='cancelled',error='Project sharing permissions changed',ended_at=now() WHERE id=$1 AND status IN ('queued','running')").bind(id).execute(&mut *tx).await?;
    }
    tx.commit().await?;Ok(())
}
pub async fn revoke(State(st):State<AppState>,u:AuthUser,Path((id,member)):Path<(Uuid,Uuid)>)->ApiResult<StatusCode> {
    let mut tx=db::tenant_tx(&st.db,u.user.id).await?;owner(&mut tx,id,u.user.id).await?;
    crate::projects::execution::lock(&mut tx,id,false).await?;
    sqlx::query("DELETE FROM project_members WHERE project_id=$1 AND user_id=$2").bind(id).bind(member).execute(&mut *tx).await?;
    tx.commit().await?;cancel_member_runs(&st,member,id,u.user.id).await?;
    for actor in [u.user.id,member] {st.events.publish(actor,"project.updated",json!({"project_id":id}));}
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)] mod tests;
