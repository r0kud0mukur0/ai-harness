use super::*;
use crate::{accounts,api,autonomy::tests as at,projects,store};
use axum::{Router,routing::post};
use sqlx::PgPool;
use std::time::Duration;

struct Server {url:String,task:tokio::task::JoinHandle<()>}
impl Drop for Server {fn drop(&mut self){self.task.abort();}}
async fn serve(router:Router)->Server {
    let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url=format!("http://{}",listener.local_addr().unwrap());
    let task=tokio::spawn(async move{axum::serve(listener,router.into_make_service_with_connect_info::<std::net::SocketAddr>()).await.unwrap()});Server{url,task}
}
async fn client(db:&PgPool,user:Uuid)->reqwest::Client {
    let (token,_)=accounts::create_session(db,user,"sharing fixture",1).await.unwrap();
    let mut headers=reqwest::header::HeaderMap::new();headers.insert("authorization",format!("Bearer {token}").parse().unwrap());
    reqwest::Client::builder().default_headers(headers).timeout(Duration::from_secs(10)).build().unwrap()
}
#[tokio::test]
async fn project_membership_selected_all_reply_and_revocation() {
    let _guard=db::TEST_FIXTURES.read().await;let Some(db)=at::pool().await else{return};
    let owner=at::user(&db,"sharing-owner").await;let member=at::user(&db,"sharing-member").await;let stranger=at::user(&db,"sharing-stranger").await;
    let email:String=sqlx::query_scalar("SELECT email FROM users WHERE id=$1").bind(member).fetch_one(&db).await.unwrap();
    let mut tx=db::tenant_tx(&db,owner).await.unwrap();
    let p=projects::create(&mut tx,owner,projects::Create{name:"Shared".into(),kind:"sandbox".into(),agent_session_id:None}).await.unwrap();
    let mut chats=vec![];
    for n in 0..3 {
        let c=store::create_conversation(&mut tx,owner,Some(&format!("Chat {n}")),"mock",None).await.unwrap();
        if n<2 {sqlx::query("UPDATE conversations SET project_id=$2 WHERE id=$1").bind(c.id).bind(p.id).execute(&mut *tx).await.unwrap();}
        chats.push(c.id);
    }
    tx.commit().await.unwrap();
    let engine=serve(Router::new().route("/v1/chat/completions",post(||async {std::future::pending::<Json<Value>>().await}))).await;
    let st=at::test_state(db.clone(),engine.url.trim_start_matches("http://").parse().unwrap()).await;
    let server=serve(api::router(st.clone())).await;
    let a=client(&db,owner).await;let b=client(&db,member).await;let c=client(&db,stranger).await;
    let project=format!("{}/v1/projects/{}",server.url,p.id);let members=format!("{project}/members");
    let chat=|id|format!("{}/v1/conversations/{id}",server.url);
    assert_eq!(b.get(&project).send().await.unwrap().status(),404);
    assert_eq!(a.post(&members).json(&json!({"email":email,"visibility":"selected","conversation_ids":[chats[2]]})).send().await.unwrap().status(),400);
    assert_eq!(a.post(&members).json(&json!({"email":email,"visibility":"selected","conversation_ids":[chats[0]]})).send().await.unwrap().status(),200);
    let pvalue:Value=b.get(&project).send().await.unwrap().json().await.unwrap();
    assert_eq!(pvalue["access"]["role"],"member");assert_eq!(pvalue["access"]["can_execute"],false);assert_eq!(pvalue["access"]["can_create_chat"],false);
    assert_eq!(b.get(chat(chats[0])).send().await.unwrap().status(),200);
    assert_eq!(b.get(format!("{}/mode",chat(chats[0]))).send().await.unwrap().status(),200);
    assert_eq!(b.put(format!("{}/mode",chat(chats[0]))).json(&json!({"mode":"plan"})).send().await.unwrap().status(),404);
    for id in [chats[1],chats[2]] {assert_eq!(b.get(chat(id)).send().await.unwrap().status(),404);}
    assert_eq!(c.get(chat(chats[0])).send().await.unwrap().status(),404);
    assert_eq!(b.post(&members).json(&json!({"email":email,"visibility":"all"})).send().await.unwrap().status(),404);
    assert_eq!(b.delete(chat(chats[0])).send().await.unwrap().status(),404);
    assert_eq!(b.patch(chat(chats[0])).json(&json!({"title":"Takeover"})).send().await.unwrap().status(),404);
    assert_eq!(b.get(format!("{}/workspace/files",chat(chats[0]))).send().await.unwrap().status(),403);
    let create=format!("{}/v1/conversations",server.url);
    assert_eq!(b.post(&create).json(&json!({"project_id":p.id,"model":"mock"})).send().await.unwrap().status(),403);
    let response=b.post(format!("{}/messages",chat(chats[0]))).json(&json!({"content":"Member contribution","model":"different","stream":false})).send().await.unwrap();
    assert_eq!(response.status(),202,"{}",response.text().await.unwrap());
    let run=st.runs.active_in(member,chats[0]).unwrap();
    let visible:Value=a.get(chat(chats[0])).send().await.unwrap().json().await.unwrap();
    assert!(visible["messages"].as_array().unwrap().iter().any(|m|m["content"]=="Member contribution"));
    assert_eq!(visible["conversation"]["model"],"mock");
    // All grants include future chats; selected grants never inherit those.
    assert_eq!(a.post(&members).json(&json!({"email":email,"visibility":"all"})).send().await.unwrap().status(),200);
    assert_eq!(b.get(chat(chats[1])).send().await.unwrap().status(),200);
    let response=b.post(&create).json(&json!({"project_id":p.id,"model":"mock","title":"By member"})).send().await.unwrap();
    assert_eq!(response.status(),201);let created:Value=response.json().await.unwrap();
    assert_eq!(created["owner_id"],owner.to_string());
    assert_eq!(a.get(format!("{create}/{}",created["id"].as_str().unwrap())).send().await.unwrap().status(),200);
    // Direct RLS queries also reject tenant escape, not just HTTP guards.
    let mut tx=db::tenant_tx(&db,member).await.unwrap();
    let denied=sqlx::query("UPDATE conversations SET deleted_at=now() WHERE id=$1").bind(chats[0]).execute(&mut *tx).await;assert!(denied.is_err());tx.rollback().await.unwrap();
    assert_eq!(a.delete(format!("{members}/{member}")).send().await.unwrap().status(),204);
    assert_eq!(b.get(chat(chats[0])).send().await.unwrap().status(),404);
    assert_eq!(b.get(format!("{}/v1/runs/{run}/events",server.url)).send().await.unwrap().status(),404);
    let mut tx=db::tenant_tx(&db,member).await.unwrap();
    assert!(store::all_messages(&mut tx,chats[0]).await.unwrap().is_empty());
    assert!(store::get_run(&mut tx,run).await.is_err());tx.rollback().await.unwrap();
    sqlx::query("DELETE FROM users WHERE id=ANY($1)").bind(vec![owner,member,stranger]).execute(&db).await.unwrap();
}

#[test]
fn sharing_input_is_bounded_and_explicit() {
    for mode in ["", "public", "owner"] {assert!(validate(&Grant{email:"a@example.test".into(),visibility:mode.into(),conversation_ids:vec![]}).is_err());}
    assert!(validate(&Grant{email:"a@example.test".into(),visibility:"all".into(),conversation_ids:vec![Uuid::now_v7()]}).is_err());
    assert!(validate(&Grant{email:"a@example.test".into(),visibility:"selected".into(),conversation_ids:vec![]}).is_ok());
}
