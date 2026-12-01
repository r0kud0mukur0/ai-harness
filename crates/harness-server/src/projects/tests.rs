//! Real owner-RLS PostgreSQL and loopback HTTP; never a provider or VM.
use super::*;
use crate::{AppState, accounts, agent, api, autonomy::tests as at, store};
use std::{sync::Arc, time::Duration};
use axum::{Router, Json, routing::post};
use futures::StreamExt;

struct Server { url:String, task:tokio::task::JoinHandle<()> }
impl Drop for Server {fn drop(&mut self){self.task.abort();}}
async fn serve(app:Router)->Server {
    let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url=format!("http://{}",listener.local_addr().unwrap());
    let task=tokio::spawn(async move {axum::serve(listener,app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await.unwrap()});
    Server {url,task}
}
async fn state(db:&PgPool)->AppState {at::test_state(db.clone(),"127.0.0.1:1".parse().unwrap()).await}
async fn client(db:&PgPool,owner:Uuid)->reqwest::Client {
    let (token,_)=accounts::create_session(db,owner,"project test",1).await.unwrap();
    let mut headers=reqwest::header::HeaderMap::new();headers.insert("authorization",format!("Bearer {token}").parse().unwrap());
    reqwest::Client::builder().default_headers(headers).timeout(Duration::from_secs(15)).build().unwrap()
}
async fn create_project(db:&PgPool,owner:Uuid)->Project {
    let mut tx=db::tenant_tx(db,owner).await.unwrap();let p=create(&mut tx,owner,Create{name:"Project".into(),kind:"sandbox".into(),agent_session_id:None}).await.unwrap();tx.commit().await.unwrap();p
}
async fn load(db:&PgPool,owner:Uuid,id:Uuid)->Map {let mut tx=db::tenant_tx(db,owner).await.unwrap();let m=map(&mut tx,id).await.unwrap();tx.commit().await.unwrap();m}
async fn edit(db:&PgPool,owner:Uuid,id:Uuid,input:Value)->ApiResult<Map> {
    let mut tx=db::tenant_tx(db,owner).await?;let m=edit_map(&mut tx,owner,id,serde_json::from_value(input).unwrap(),&Evidence::human()).await?;tx.commit().await?;Ok(m)
}
async fn rename(db:&PgPool,owner:Uuid,id:Uuid,rev:i64,archive:Option<bool>)->ApiResult<Project> {
    let mut tx=db::tenant_tx(db,owner).await?;let p=patch(&mut tx,id,Patch{instructions:None,expected_revision:rev,name:Some("Renamed".into()),archived:archive}).await?;tx.commit().await?;Ok(p)
}
fn node(id:Uuid,kind:&str)->Value {json!({"id":id,"kind":kind,"label":kind,"path":if kind=="file"{Some(format!("{id}.rs"))}else{None}})}
fn edge(from:Uuid,to:Uuid,kind:&str)->Value {json!({"id":Uuid::now_v7(),"from_id":from,"to_id":to,"kind":kind})}

#[test]
fn project_paths_are_relative_and_bounded() {
    for path in ["../a","a/../b","/etc/passwd","C:/x","a\\b","a//b","a/./b","a\0b",""] {assert!(relative_path(path,false).is_err(),"{path:?}");}
    assert_eq!(relative_path("src/main.rs",false).unwrap(),"src/main.rs");assert_eq!(relative_path(".",true).unwrap(),"");
    assert!(relative_path(&"a/".repeat(33),false).is_err());assert!(relative_path(&"x".repeat(513),false).is_err());
}

#[tokio::test]
async fn http_owner_isolation_conversations_and_archive_matrix() {
    let _guard=db::TEST_FIXTURES.read().await;let Some(db)=at::pool().await else{return};
    let a=at::user(&db,"projects-http").await;let b=at::user(&db,"projects-foreign").await;
    let server=serve(api::router(state(&db).await)).await;let ca=client(&db,a).await;let cb=client(&db,b).await;
    let base=format!("{}/v1/projects",server.url);
    let response=ca.post(&base).json(&json!({"name":"Fresh","kind":"sandbox"})).send().await.unwrap();assert_eq!(response.status(),201);
    let p:Value=response.json().await.unwrap();let id=p["id"].as_str().unwrap();let item=format!("{base}/{id}");
    assert_eq!(p["execution"]["state"],"unavailable");assert_eq!(p["workspace_root"],format!("/workspace/projects/{id}"));
    let list:Value=ca.get(&base).send().await.unwrap().json().await.unwrap();assert_eq!(list["capabilities"]["sandbox"]["available"],false);
    let m:Value=ca.get(format!("{item}/map")).send().await.unwrap().json().await.unwrap();assert_eq!(m["nodes"].as_array().unwrap().len(),1);assert_eq!(m["nodes"][0]["kind"],"core");
    for suffix in ["","/map","/conversations"] {assert_eq!(cb.get(format!("{item}{suffix}")).send().await.unwrap().status(),404);}
    assert_eq!(cb.get(format!("{item}/impact?node_id={}",m["nodes"][0]["id"].as_str().unwrap())).send().await.unwrap().status(),404);
    assert_eq!(cb.patch(&item).json(&json!({"expected_revision":1,"name":"foreign"})).send().await.unwrap().status(),404);
    assert_eq!(cb.patch(format!("{item}/map")).json(&json!({"expected_revision":1,"delete_node_ids":[Uuid::now_v7()]})).send().await.unwrap().status(),404);
    let chats=format!("{}/v1/conversations",server.url);let mut chat_ids=vec![];
    for _ in 0..2 {let response=ca.post(&chats).json(&json!({"model":"mock","title":"Project chat","project_id":id})).send().await.unwrap();assert!(response.status().is_success());let c:Value=response.json().await.unwrap();chat_ids.push(c["id"].as_str().unwrap().to_string());assert_eq!(c["project_id"],id);}
    let listed:Value=ca.get(format!("{chats}?project_id={id}")).send().await.unwrap().json().await.unwrap();assert_eq!(listed["data"].as_array().unwrap().len(),2);
    for suffix in ["files", "changes", "terminals"] {
        let endpoint=format!("{chats}/{}/workspace/{suffix}",chat_ids[0]);
        assert_eq!(cb.get(&endpoint).send().await.unwrap().status(),404);
        // A project without a configured VM must never execute on the API host.
        assert_eq!(ca.get(&endpoint).send().await.unwrap().status(),403);
    }
    for suffix in ["browser", "terminals"] {
        let endpoint=format!("{chats}/{}/workspace/{suffix}",chat_ids[0]);
        assert_eq!(cb.post(&endpoint).json(&json!({"action":"snapshot"})).send().await.unwrap().status(),404);
        assert_eq!(ca.post(&endpoint).json(&json!({"action":"snapshot"})).send().await.unwrap().status(),403);
    }
    assert_eq!(cb.post(&chats).json(&json!({"model":"mock","project_id":id})).send().await.unwrap().status(),404);
    let response=ca.patch(&item).json(&json!({"expected_revision":1,"archived":true})).send().await.unwrap();assert_eq!(response.status(),200);
    assert_eq!(ca.post(&chats).json(&json!({"model":"mock","project_id":id})).send().await.unwrap().status(),409);
    assert_eq!(ca.post(format!("{chats}/{}/messages",chat_ids[0])).json(&json!({"content":"blocked","stream":false})).send().await.unwrap().status(),409);
    assert_eq!(ca.patch(format!("{item}/map")).json(&json!({"expected_revision":2,"upsert_nodes":[node(Uuid::now_v7(),"feature")]})).send().await.unwrap().status(),409);
    for path in [format!("{item}/map"),format!("{item}/conversations"),format!("{chats}/{}",chat_ids[0])] {assert_eq!(ca.get(path).send().await.unwrap().status(),200);}
    let mut tx=db::tenant_tx(&db,a).await.unwrap();let session_conv=store::create_conversation(&mut tx,a,None,"mock",None).await.unwrap();let session=agent::upsert(&mut tx,a,session_conv.id,"qa","C:/repo","windows","cmd",Some("ask")).await.unwrap();tx.commit().await.unwrap();
    assert_eq!(cb.post(&base).json(&json!({"name":"stolen","kind":"agent","agent_session_id":session.id})).send().await.unwrap().status(),404);
    let bound:Value=ca.post(&base).json(&json!({"name":"Existing","kind":"agent","agent_session_id":session.id})).send().await.unwrap().json().await.unwrap();assert_eq!(bound["execution"]["state"],"offline");
}

#[tokio::test]
async fn map_shared_revision_atomic_rollback_scope_and_impact() {
    let _guard=db::TEST_FIXTURES.read().await;let Some(db)=at::pool().await else{return};let owner=at::user(&db,"projects-map").await;
    let p=create_project(&db,owner).await;let other=create_project(&db,owner).await;let core=load(&db,owner,p.id).await.nodes[0].id;
    let (a,b,file,test)=(Uuid::now_v7(),Uuid::now_v7(),Uuid::now_v7(),Uuid::now_v7());
    let m=edit(&db,owner,p.id,json!({"expected_revision":1,"upsert_nodes":[node(a,"feature"),node(b,"feature"),node(file,"file"),node(test,"file")],"upsert_edges":[edge(core,a,"contains"),edge(a,b,"depends_on"),edge(b,a,"depends_on"),edge(file,a,"implements"),edge(test,file,"tests")]})).await.unwrap();
    assert_eq!(m.project.revision,2);let impact=impact(&m,b,3).unwrap();assert_eq!(impact["node_ids"].as_array().unwrap().len(),3);assert_eq!(impact["truncated"],true);assert_eq!(impact["incomplete"],true);
    let impact=super::impact(&m,b,200).unwrap();assert_eq!(impact["node_ids"].as_array().unwrap().len(),4);assert!(!impact["node_ids"].as_array().unwrap().contains(&json!(core)));assert_eq!(impact["truncated"],false);
    // A delete followed by an invalid edge must leave both data and revision intact.
    assert!(edit(&db,owner,p.id,json!({"expected_revision":2,"delete_node_ids":[file],"upsert_edges":[edge(a,Uuid::now_v7(),"depends_on")]})).await.is_err());
    let intact=load(&db,owner,p.id).await;assert_eq!(intact.project.revision,2);assert_eq!(intact.nodes.len(),5);assert_eq!(intact.edges.len(),5);
    let foreign=load(&db,owner,other.id).await.nodes[0].id;
    assert!(matches!(edit(&db,owner,p.id,json!({"expected_revision":2,"upsert_edges":[edge(a,foreign,"depends_on")]})).await,Err(ApiError::NotFound)));
    let mut fake=node(Uuid::now_v7(),"feature");fake["basis"]=json!("observed");assert!(matches!(edit(&db,owner,p.id,json!({"expected_revision":2,"upsert_nodes":[fake]})).await,Err(ApiError::BadRequest(_))));
    assert!(edit(&db,owner,p.id,json!({"expected_revision":2,"delete_node_ids":[core]})).await.is_err());
    let (rename,map)=tokio::join!(rename(&db,owner,p.id,2,None),edit(&db,owner,p.id,json!({"expected_revision":2,"upsert_nodes":[node(Uuid::now_v7(),"feature")]})));
    assert_ne!(rename.is_ok(),map.is_ok());assert_eq!(load(&db,owner,p.id).await.project.revision,3);
}

#[tokio::test]
async fn execution_lease_serializes_archive_and_observations_are_honest() {
    let _guard=db::TEST_FIXTURES.read().await;let Some(db)=at::pool().await else{return};let owner=at::user(&db,"projects-lease").await;let other=at::user(&db,"projects-lease-other").await;
    let p=create_project(&db,owner).await;let ctx=execution::Context::from(&p);assert!(execution::lease(&db,other,&ctx).await.is_err());
    let call=execution::Call{context:&ctx,pool:&db,message:Uuid::now_v7(),run:Uuid::now_v7()};let args=json!({"path":"src/main.rs"});
    let lease=call.begin(owner,"write_file",&args).await.unwrap();let before=load(&db,owner,p.id).await;assert_eq!(before.nodes.iter().find(|n|n.kind=="file").unwrap().freshness,"stale");
    let db2=db.clone();let archive=tokio::spawn(async move {rename(&db2,owner,p.id,2,Some(true)).await});
    // A separate connection observes the actual lock waiter, not a sleep-based assumption.
    tokio::time::timeout(Duration::from_secs(5),async {loop {let waiting:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND wait_event='advisory' AND query LIKE '%hashtextextended%')").fetch_one(&db).await.unwrap();if waiting {break;}tokio::task::yield_now().await;}}).await.unwrap();
    assert!(!archive.is_finished());call.finish(owner,"write_file",&args,"written").await.unwrap();drop(lease);
    assert!(matches!(archive.await.unwrap(),Err(ApiError::Conflict(_))),"observation advanced shared revision");
    let m=load(&db,owner,p.id).await;let file=m.nodes.iter().find(|n|n.kind=="file").unwrap();assert_eq!(file.basis,"observed");assert_eq!(file.evidence["run_id"],json!(call.run));assert_eq!(file.evidence["hash_scope"],"tool_output");assert!(m.edges.is_empty(),"no invented feature ownership");
    let lease=call.begin(owner,"run_shell",&json!({"command":"arbitrary changes"})).await.unwrap();drop(lease);let m=load(&db,owner,p.id).await;assert_eq!(m.project.map_freshness,"unknown");assert_eq!(m.nodes.iter().find(|n|n.kind=="file").unwrap().freshness,"stale");
    rename(&db,owner,p.id,m.project.revision,Some(true)).await.unwrap();assert!(call.begin(owner,"read_file",&args).await.is_err());assert!(tool(&db,owner,&ctx,call.message,call.run,&json!({"action":"get"})).await.is_err());
    assert!(tool(&db,owner,&ctx,call.message,call.run,&json!({"action":"get","project_id":Uuid::now_v7()})).await.unwrap_err().to_string().contains("server-controlled"));
}

#[tokio::test]
async fn concurrent_clients_admit_once_and_replay_before_busy_for_all_chat_kinds() {
    let _guard=db::TEST_FIXTURES.read().await;let Some(db)=at::pool().await else{return};let owner=at::user(&db,"projects-admission").await;
    let engine=serve(Router::new().route("/v1/chat/completions",post(||async {std::future::pending::<Json<Value>>().await}))).await;
    let st=at::test_state(db.clone(),engine.url.trim_start_matches("http://").parse().unwrap()).await;
    let server=serve(api::router(st.clone())).await;let client=client(&db,owner).await;
    for kind in ["ordinary","sandbox","agent"] {
        let mut tx=db::tenant_tx(&db,owner).await.unwrap();let conv=store::create_conversation(&mut tx,owner,Some(kind),"mock",None).await.unwrap();
        if kind=="agent" {agent::upsert(&mut tx,owner,conv.id,"qa","C:/repo","windows","cmd",Some("ask")).await.unwrap();}
        if kind=="sandbox" {let p=create(&mut tx,owner,Create{name:kind.into(),kind:kind.into(),agent_session_id:None}).await.unwrap();sqlx::query("UPDATE conversations SET project_id=$2 WHERE id=$1").bind(conv.id).bind(p.id).execute(&mut *tx).await.unwrap();}
        tx.commit().await.unwrap();let url=format!("{}/v1/conversations/{}/messages",server.url,conv.id);let key=Uuid::now_v7().to_string();
        let first=client.post(&url).header("idempotency-key",&key).json(&json!({"content":"first","stream":false}));
        let second=client.post(&url).header("idempotency-key",&key).json(&json!({"content":"first","stream":false}));
        let (a,b)=tokio::join!(first.send(),second.send());let a=a.unwrap();let b=b.unwrap();assert_eq!(a.status(),202,"{kind}");assert_eq!(b.status(),202,"{kind}");let a:Value=a.json().await.unwrap();let b:Value=b.json().await.unwrap();assert_eq!(a["run_id"],b["run_id"]);
        let id:Uuid=a["run_id"].as_str().unwrap().parse().unwrap();let asst=a["assistant_message_id"].as_str().unwrap();
        let response=client.post(&url).json(&json!({"content":"different","stream":false})).send().await.unwrap();assert_eq!(response.status(),409,"{kind}");
        let mut tx=db::tenant_tx(&db,owner).await.unwrap();let msgs=store::all_messages(&mut tx,conv.id).await.unwrap();assert_eq!(msgs.len(),2);tx.commit().await.unwrap();let user=msgs.iter().find(|m|m.role=="user").unwrap();
        assert_eq!(client.post(format!("{}/v1/messages/{asst}/regenerate",server.url)).json(&json!({"stream":false})).send().await.unwrap().status(),409);
        assert_eq!(client.post(format!("{}/v1/messages/{}/edit",server.url,user.id)).json(&json!({"content":"changed","stream":false})).send().await.unwrap().status(),409);
        let replay:Value=client.post(&url).header("idempotency-key",&key).json(&json!({"content":"first","stream":false})).send().await.unwrap().json().await.unwrap();assert_eq!(replay["run_id"],a["run_id"]);assert_eq!(replay["replayed"],true);
        let run=st.runs.get(id,owner).unwrap();st.runs.cancel(id,owner);tokio::time::timeout(Duration::from_secs(5),async {let stream=run.subscribe(0);futures::pin_mut!(stream);while let Some(e)=stream.next().await {if e.is_end(){break;}}}).await.unwrap();
        let first=client.post(&url).header("idempotency-key",Uuid::now_v7().to_string()).json(&json!({"content":"one client","stream":false}));
        let second=client.post(&url).header("idempotency-key",Uuid::now_v7().to_string()).json(&json!({"content":"another client","stream":false}));
        let (a,b)=tokio::join!(first.send(),second.send());let (a,b)=(a.unwrap(),b.unwrap());let mut statuses=[a.status().as_u16(),b.status().as_u16()];statuses.sort();assert_eq!(statuses,[202,409],"{kind}");
        let admitted=if a.status()==202 {a}else{b};let admitted:Value=admitted.json().await.unwrap();let id=admitted["run_id"].as_str().unwrap().parse().unwrap();let run=st.runs.get(id,owner).unwrap();st.runs.cancel(id,owner);
        tokio::time::timeout(Duration::from_secs(5),async {let stream=run.subscribe(0);futures::pin_mut!(stream);while let Some(e)=stream.next().await {if e.is_end(){break;}}}).await.unwrap();
        let mut tx=db::tenant_tx(&db,owner).await.unwrap();assert_eq!(store::all_messages(&mut tx,conv.id).await.unwrap().len(),4);tx.commit().await.unwrap();
    }
}

#[tokio::test]
async fn shared_agent_projects_use_actual_chat_approvals_and_durable_context() {
    let _guard=db::TEST_FIXTURES.read().await;let Some(db)=at::pool().await else{return};let owner=at::user(&db,"projects-agent").await;
    let requests=Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));let log=requests.clone();
    let engine=serve(Router::new().route("/v1/chat/completions",post(move |Json(request):Json<Value>|{let log=log.clone();async move {
        log.lock().unwrap().push(request.clone());
        if request["messages"].as_array().unwrap().iter().any(|m|m["role"]=="tool") {return at::sse(at::content_chunks("Finished",20));}
        at::sse(vec![json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"project_write","type":"function","function":{"name":"write_file","arguments":json!({"path":"src/main.rs","content":"fn main() {}"}).to_string()}}]},"finish_reason":"tool_calls"}]})])
    }}))).await;
    let st=at::test_state(db.clone(),engine.url.trim_start_matches("http://").parse().unwrap()).await;
    let mut tx=db::tenant_tx(&db,owner).await.unwrap();let anchor=store::create_conversation(&mut tx,owner,Some("Executor"),"mock",None).await.unwrap();let session=agent::upsert(&mut tx,owner,anchor.id,"qa","C:/repo","windows","cmd",Some("ask")).await.unwrap();
    let p=create(&mut tx,owner,Create{name:"Shared executor".into(),kind:"agent".into(),agent_session_id:Some(session.id)}).await.unwrap();tx.commit().await.unwrap();
    let mut feature=node(Uuid::now_v7(),"feature");feature["description"]=json!("User project <private>private project context</private>");edit(&db,owner,p.id,json!({"expected_revision":1,"upsert_nodes":[feature]})).await.unwrap();
    let stream=agent::connect(st.clone(),owner,session.clone());let st2=st.clone();let (ready_tx,ready_rx)=tokio::sync::oneshot::channel();
    let agent_task=tokio::spawn(async move {futures::pin_mut!(stream);let mut ready=Some(ready_tx);while let Some((kind,data))=stream.next().await {
        if kind=="hello" {if let Some(ready)=ready.take(){let _=ready.send(());}}
        if kind=="tool.request" {assert_eq!(data["arguments"]["path"],"src/main.rs");st2.agents.complete(owner,data["request_id"].as_str().unwrap().parse().unwrap(),true,"written".into());}
    }});ready_rx.await.unwrap();
    let server=serve(api::router(st.clone())).await;let client=client(&db,owner).await;
    for _ in 0..2 {
        let conv:Value=client.post(format!("{}/v1/conversations",server.url)).json(&json!({"title":"Feature work","model":"mock","project_id":p.id})).send().await.unwrap().json().await.unwrap();let conversation:Uuid=conv["id"].as_str().unwrap().parse().unwrap();
        let response=client.post(format!("{}/v1/conversations/{conversation}/messages",server.url)).json(&json!({"content":"Implement this feature","stream":false})).send().await.unwrap();assert_eq!(response.status(),202);let started:Value=response.json().await.unwrap();let run_id=started["run_id"].as_str().unwrap().parse().unwrap();let run=st.runs.get(run_id,owner).unwrap();
        tokio::time::timeout(Duration::from_secs(15),async {let events=run.subscribe(0);futures::pin_mut!(events);let mut approved=false;while let Some(event)=events.next().await {
            if event.kind=="approval.requested" {assert_eq!(event.data["conversation_id"],json!(conversation));assert_ne!(event.data["conversation_id"],json!(anchor.id));approved=true;let id=event.data["approval_id"].as_str().unwrap().parse().unwrap();st.approvals.answer(owner,run_id,id,crate::approvals::Decision{approved:true,always:None,outcome:"approved",by:Some("QA".into()),reason:None}).unwrap();}
            if event.is_end(){assert_eq!(event.data["status"],"done","{event:?}");break;}
        }assert!(approved);}).await.unwrap();
        let mut tx=db::tenant_tx(&db,owner).await.unwrap();assert!(crate::learning::private_context(&mut tx,conversation).await.unwrap());assert!(!crate::learning::conversation_taint(&mut tx,conversation).await.unwrap().is_empty());tx.commit().await.unwrap();
        let m=load(&db,owner,p.id).await;let file=m.nodes.iter().find(|n|n.path.as_deref()==Some("src/main.rs")).unwrap();assert_eq!(file.basis,"observed");assert_eq!(file.evidence["run_id"],json!(run_id));assert_eq!(file.evidence["message_id"],started["assistant_message_id"]);
        let detail:Value=client.get(format!("{}/v1/conversations/{conversation}",server.url)).send().await.unwrap().json().await.unwrap();assert_eq!(detail["remote"]["conversation_id"],json!(conversation));
    }
    assert!(requests.lock().unwrap()[0]["tools"].as_array().unwrap().iter().any(|d|d["function"]["name"]=="project_map"));
    assert!(requests.lock().unwrap()[0]["messages"].to_string().contains("map is incomplete"));agent_task.abort();
}

#[tokio::test]
async fn map_tool_cannot_select_project_or_run_without_one() {
    let _guard=db::TEST_FIXTURES.read().await;let Some(db)=at::pool().await else{return};let owner=at::user(&db,"projects-tool").await;let st=state(&db).await;
    let p=create_project(&db,owner).await;let mut tx=db::tenant_tx(&db,owner).await.unwrap();let conv=store::create_conversation(&mut tx,owner,Some("Tool scope"),"mock",None).await.unwrap();let user=store::insert_user_message(&mut tx,owner,conv.id,None,"scope").await.unwrap();let run_id=Uuid::now_v7();let asst=store::begin_assistant(&mut tx,owner,conv.id,user.id,"mock",run_id,None).await.unwrap();tx.commit().await.unwrap();
    for with_project in [false,true] {
        let spec=crate::runs::RunSpec{owner,run_id,conversation_id:conv.id,assistant_message_id:asst,model:"mock".into(),history:vec![],branch_ids:vec![],needs_title:false,tools:false,sandbox:false,created:json!({}),remote:None,project:with_project.then(||execution::Context::from(&p)),rag_scope:None,autonomy:Default::default()};
        let run=st.runs.insert_detached(run_id,owner,conv.id);let definitions=if with_project {json!([tool_definition()])}else{json!([])};
        let dispatch=crate::tool_dispatch::Dispatch::new(st.clone(),Arc::new(spec),run,Default::default(),Some(&definitions),None,Default::default());
        let args=if with_project {json!({"action":"get","project_id":Uuid::now_v7()})}else{json!({"action":"get"})};let record=dispatch.call("scope".into(),"project_map".into(),args,None,Default::default()).await;
        assert_eq!(record.status,"failed");assert!(record.text.contains(if with_project {"server-controlled"}else{"not advertised"}));
    }
    assert_eq!(load(&db,owner,p.id).await.project.revision,1);
}

#[tokio::test]
async fn connection_probe_requires_network_gate_but_no_account() {
    let _guard=db::TEST_FIXTURES.read().await;let Some(db)=at::pool().await else{return};
    let direct=serve(api::router(state(&db).await)).await;let client=reqwest::Client::new();
    let probe:Value=client.get(format!("{}/v1/connection",direct.url)).send().await.unwrap().json().await.unwrap();assert_eq!(probe["connection_probe"],1);assert_eq!(probe["name"],"AI Harness");assert_eq!(client.get(format!("{}/v1/me",direct.url)).send().await.unwrap().status(),401);
    let mut st=state(&db).await;Arc::get_mut(&mut st.0).unwrap().access=Some(crate::access::AccessVerifier::new(crate::config::AccessConfig{team_domain:"http://127.0.0.1:1".into(),audience:"fixture".into()},reqwest::Client::new()));
    let access=serve(api::router(st)).await;assert_eq!(client.get(format!("{}/v1/info",access.url)).send().await.unwrap().status(),200);assert_eq!(client.get(format!("{}/v1/connection",access.url)).send().await.unwrap().status(),401);
    let mut st=state(&db).await;Arc::get_mut(&mut st.0).unwrap().access=Some(crate::access::AccessVerifier::new(crate::config::AccessConfig{team_domain:"http://127.0.0.1:1".into(),audience:"fixture".into()},reqwest::Client::new()));
    Arc::get_mut(&mut st.0).unwrap().tailscale=Some(crate::tailscale::TailscaleConfig{users:vec!["qa@example.test".into()]});
    let tailscale=serve(api::router(st.clone())).await;assert_eq!(client.get(format!("{}/v1/connection",tailscale.url)).send().await.unwrap().status(),401);
    let probe:Value=client.get(format!("{}/v1/connection",tailscale.url)).header("tailscale-user-login","qa@example.test").send().await.unwrap().json().await.unwrap();assert_eq!(probe["connection_probe"],1);assert_eq!(probe["tailscale"],true);assert_eq!(client.get(format!("{}/v1/me",tailscale.url)).header("tailscale-user-login","qa@example.test").send().await.unwrap().status(),401);
    let lan=serve(api::lan_router(st.clone(),Arc::new(vec!["192.168.0.0/16".parse().unwrap()]))).await;assert_eq!(client.get(format!("{}/v1/connection",lan.url)).send().await.unwrap().status(),403);
    let lan=serve(api::lan_router(st,Arc::new(vec!["127.0.0.0/8".parse().unwrap()]))).await;let probe:Value=client.get(format!("{}/v1/connection",lan.url)).send().await.unwrap().json().await.unwrap();assert_eq!(probe["connection_probe"],1);assert_eq!(client.get(format!("{}/v1/me",lan.url)).send().await.unwrap().status(),401);
}
