//! Real PostgreSQL, mock inference, packaged JS worker and loopback agent fixtures.
use std::{collections::VecDeque, sync::{Arc, Mutex}, time::Duration};
use axum::{Json, Router, extract::State, routing::post};
use futures::{FutureExt, StreamExt};
use serde_json::{Value, json};
use uuid::Uuid;
use crate::{AppState, accounts, agent, approvals, artifact_tools, db, engine, learning, runs, store, tool_dispatch};

#[derive(Clone, Default)]
struct Mock { replies: Arc<Mutex<VecDeque<Option<String>>>>, requests: Arc<Mutex<Vec<Value>>> }
async fn engine_reply(State(mock): State<Mock>, Json(request): Json<Value>) -> ([(axum::http::HeaderName, &'static str); 1], String) {
    mock.requests.lock().unwrap().push(request);
    let next = mock.replies.lock().unwrap().pop_front().expect("unexpected inference request");
    let chunk = match next {
        Some(code) => json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"model-id","type":"function","function":{"name":"code_mode","arguments":json!({"code":code}).to_string()}}]},"finish_reason":"tool_calls"}]}),
        None => json!({"choices":[{"delta":{"content":"Final answer"},"finish_reason":"stop"}]}),
    };
    ([(axum::http::header::CONTENT_TYPE,"text/event-stream")],format!("data: {chunk}\n\ndata: [DONE]\n\n"))
}

async fn spec(st: &AppState, owner: Uuid) -> runs::RunSpec {
    let mut tx = db::tenant_tx(&st.db, owner).await.unwrap();
    let conversation = store::create_conversation(&mut tx,owner,Some("CodeMode QA"),"mock",None).await.unwrap();
    let user = store::insert_user_message(&mut tx,owner,conversation.id,None,"Use the requested tools").await.unwrap();
    let run_id = db::new_id();
    let message = store::begin_assistant(&mut tx,owner,conversation.id,user.id,"mock",run_id,None).await.unwrap();
    tx.commit().await.unwrap();
    runs::RunSpec { owner, run_id, conversation_id:conversation.id,assistant_message_id:message,model:"mock".into(),
        history:vec![engine::ChatMessage::new("user","Use the requested tools")], branch_ids:vec![user.id], needs_title:false,
        tools:true,sandbox:false,created:json!({}),remote:None,project:None,rag_scope:None,autonomy:Default::default() }
}

#[derive(Clone, Copy)]
enum Decision { Approve, Deny, Stop, Ignore }
async fn model_run(st: &AppState, mock: &Mock, mut spec: runs::RunSpec, source: &str, decision: Decision, seconds: u64) -> (Uuid, Vec<runs::RunEvent>) {
    mock.replies.lock().unwrap().clear();
    mock.replies.lock().unwrap().extend([Some(source.into()),None]);
    spec.autonomy.budget.max_seconds = Some(seconds);
    let owner = spec.owner;
    let run_id = spec.run_id;
    let message = spec.assistant_message_id;
    let run = runs::spawn(st.clone(),spec);
    let stream = run.subscribe(0); tokio::pin!(stream);
    let events = tokio::time::timeout(Duration::from_secs(seconds+10),async {
        let mut events = vec![];
        while let Some(event) = stream.next().await {
            if event.kind == "approval.requested" {
                assert_eq!(st.engine_slots.available_permits(),1,"approval held engine permit");
                assert!(event.data["tool_call_id"].as_str().unwrap().starts_with("call_0_0:"));
                assert_eq!(event.data["parent_call_id"],"call_0_0");
                let id = event.data["approval_id"].as_str().unwrap().parse().unwrap();
                if matches!(decision,Decision::Stop) { run.cancel_token().cancel(); }
                else if !matches!(decision,Decision::Ignore) {
                    let approved = matches!(decision,Decision::Approve);
                    assert!(st.approvals.answer(db::new_id(),run_id,id,approvals::Decision { approved,always:None,outcome:"approved",by:None,reason:None }).is_err());
                    st.approvals.answer(owner,run_id,id,approvals::Decision { approved,always:None,outcome:if approved {"approved"} else {"denied"},by:Some("QA".into()),reason:None }).unwrap();
                }
            }
            let end = event.is_end(); events.push(event); if end { break; }
        }
        events
    }).await.expect("run did not end");
    assert!(st.approvals.pending_for(owner).is_empty());
    let mut tx = db::tenant_tx(&st.db,owner).await.unwrap();
    let pending: i64 = sqlx::query_scalar("SELECT count(*) FROM approvals WHERE run_id=$1 AND decision IS NULL").bind(run_id).fetch_one(&mut *tx).await.unwrap();
    assert_eq!(pending,0,"run ended before audit cleanup"); tx.commit().await.unwrap();
    (message,events)
}

fn assert_valid_history(request: &Value) {
    let mut expected = std::collections::HashSet::<String>::new();
    for message in request["messages"].as_array().unwrap() {
        if message["role"] == "tool" { assert!(expected.remove(message["tool_call_id"].as_str().unwrap())); }
        else {
            assert!(expected.is_empty(),"interleaved unmatched tool responses");
            for call in message["tool_calls"].as_array().into_iter().flatten() { assert!(expected.insert(call["id"].as_str().unwrap().into())); }
        }
    }
    assert!(expected.is_empty());
}

#[tokio::test]
async fn code_mode_model_approvals_history_taint_and_deadlines() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let Ok(url) = std::env::var("HARNESS_TEST_DATABASE_URL") else { eprintln!("HARNESS_TEST_DATABASE_URL not set; skipping"); return; };
    let pool = db::connect(&url).await.unwrap();
    let mock = Mock::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1",listener.local_addr().unwrap());
    let router = Router::new().route("/v1/chat/completions",post(engine_reply)).with_state(mock.clone());
    let server = tokio::spawn(async move { axum::serve(listener,router).await.unwrap(); });
    let st = crate::artifact_ai_tests::state(pool.clone(),base).await;
    let owner = accounts::create_user(&pool,&format!("code-{}@example.test",db::new_id()),"Code QA","user",None).await.unwrap();
    let other = accounts::create_user(&pool,&format!("code-{}@example.test",db::new_id()),"Other QA","user",None).await.unwrap();
    let result = std::panic::AssertUnwindSafe(async {
        let program = r#"
const a = JSON.parse((await tools.call('artifact_create',{kind:'sheet',title:'CodeMode sheet'})).text);
await tools.call('artifact_edit',{artifact_id:a.artifact_id,expected_revision:a.revision,operations:[{op:'sheet_cells',tab_id:'tab-1',cells:{A1:{value:'proof'},B1:{value:'=2+3'}}}]});
await Promise.all([tools.call('artifact_read',{artifact_id:a.artifact_id,range:'A1:B1'}),tools.call('artifact_list',{})]);
return 'filtered';"#;
        let (message,events) = model_run(&st,&mock,spec(&st,owner.id).await,program,Decision::Approve,20).await;
        assert_eq!(events.iter().filter(|e|e.kind=="approval.requested").count(),2);
        assert_eq!(events.iter().filter(|e|e.kind=="tool.started" && e.data["parent_call_id"].is_string()).count(),4);
        assert!(!events.iter().any(|e|e.kind=="tool.failed" || e.kind=="run.failed"),"{events:?}");
        let mut tx=db::tenant_tx(&pool,owner.id).await.unwrap();
        let saved=store::get_message(&mut tx,message).await.unwrap();
        let calls=saved.tool_calls.unwrap(); assert_eq!(calls.as_array().unwrap().len(),5);
        assert!(calls.as_array().unwrap().iter().any(|c|c["name"]=="artifact_edit" && c["parent_call_id"]=="call_0_0"));
        assert!(!saved.sources.unwrap().as_array().unwrap().is_empty()); tx.commit().await.unwrap();
        let requests=mock.requests.lock().unwrap().clone();
        assert!(requests[0]["tools"].as_array().unwrap().iter().any(|t|t["function"]["name"]=="code_mode"));
        assert_valid_history(requests.last().unwrap());
        assert!(requests.last().unwrap()["messages"].to_string().contains("artifact_edit"));

        let denied="try { await tools.call('artifact_create',{kind:'sheet',title:'Never created'}); } catch (_) {} return 'filtered denial';";
        let (_,events)=model_run(&st,&mock,spec(&st,owner.id).await,denied,Decision::Deny,20).await;
        assert!(events.iter().any(|e|e.kind=="tool.failed" && e.data["preview"].as_str().unwrap().contains("denied")));
        let listing=artifact_tools::run(&st,owner.id,"artifact_list","{}").await.unwrap(); assert!(!listing.text.contains("Never created"));
        for decision in [Decision::Stop,Decision::Ignore] {
            let (_,events)=model_run(&st,&mock,spec(&st,owner.id).await,denied,decision,1).await;
            assert!(events.iter().any(|e|e.kind=="tool.cancelled"));
            assert!(!artifact_tools::run(&st,owner.id,"artifact_list","{}").await.unwrap().text.contains("Never created"));
        }
        let mut disabled=spec(&st,owner.id).await; disabled.tools=false;
        let (_,events)=model_run(&st,&mock,disabled,"return await tools.call('artifact_list',{});",Decision::Ignore,10).await;
        assert_eq!(events.iter().filter(|e|e.kind=="tool.started").count(),1);
        assert!(events.iter().any(|e|e.data["preview"].as_str().is_some_and(|s|s.contains("not advertised"))));
        let requests=mock.requests.lock().unwrap();
        assert!(!requests[requests.len()-2]["tools"].as_array().unwrap().iter().any(|t|t["function"]["name"]=="code_mode")); drop(requests);

        let other_id=serde_json::from_str::<Value>(&artifact_tools::run(&st,other.id,"artifact_create",r#"{"kind":"sheet","title":"Other private"}"#).await.unwrap().text).unwrap()["artifact_id"].as_str().unwrap().to_owned();
        let source=format!("for (const [n,a] of [['artifact_read',{{artifact_id:'{other_id}'}}],['artifact_list',{{owner_id:'{}'}}],['code_mode',{{code:'return 1'}}],['unknown',{{}}]]) {{ try {{ await tools.call(n,a); }} catch (_) {{}} }} return 'filtered';",other.id);
        let (_,events)=model_run(&st,&mock,spec(&st,owner.id).await,&source,Decision::Ignore,10).await;
        assert_eq!(events.iter().filter(|e|e.kind=="tool.failed").count(),2); // unknown/recursive rejected by executor before dispatch
        assert!(events.iter().any(|e|e.data["preview"].as_str().is_some_and(|s|s.contains("server-controlled"))));

        for private in [false,true] {
            let title=if private {"<private>CODE_SECRET</private>"} else {"External reference"};
            artifact_tools::run(&st,owner.id,"artifact_create",&json!({"kind":"sheet","title":title}).to_string()).await.unwrap();
            let source="await tools.call('artifact_list',{}); try { await tools.call('memory',{target:'memory',operations:[{action:'add',content:'Derived context preference'}]}); } catch (_) {} return 'filtered';";
            let (message,events)=model_run(&st,&mock,spec(&st,owner.id).await,source,Decision::Ignore,10).await;
            let mut tx=db::tenant_tx(&pool,owner.id).await.unwrap();
            let saved=store::get_message(&mut tx,message).await.unwrap();
            let statuses:Vec<String>=sqlx::query_scalar("SELECT status FROM learning_events WHERE conversation_id=$1").bind(saved.conversation_id).fetch_all(&mut *tx).await.unwrap();
            assert_eq!(statuses,if private {vec![]} else {vec!["pending".to_string()]}); tx.commit().await.unwrap();
            let mut history=vec![]; let restored=learning::prepare(&pool,&st.learning,owner.id,saved.conversation_id,db::new_id(),&mut history).await;
            assert!(restored.tainted); assert_eq!(restored.private_context,private);
            assert!(events.iter().any(|e|e.data["name"]=="memory" && e.kind==if private {"tool.failed"} else {"tool.completed"}));
        }
        let (_,events)=model_run(&st,&mock,spec(&st,owner.id).await,"while(true) {}",Decision::Ignore,1).await;
        assert!(events.iter().any(|e|e.kind=="run.failed"));
        remote_overlap_and_caller_drop(&st,owner.id).await;
    }).catch_unwind().await;
    server.abort();
    for user in [owner,other] { let _=sqlx::query("DELETE FROM users WHERE id=$1").bind(user.id).execute(&pool).await; }
    if let Err(error)=result { std::panic::resume_unwind(error); }
}

async fn remote_overlap_and_caller_drop(st: &AppState, owner: Uuid) {
    let mut spec=spec(st,owner).await;
    let mut tx=db::tenant_tx(&st.db,owner).await.unwrap();
    let session=agent::upsert(&mut tx,owner,spec.conversation_id,"QA host","C:/qa-selected-workspace","windows","powershell",Some("ask")).await.unwrap(); tx.commit().await.unwrap();
    spec.remote=Some(agent::RemoteCtx { session_id:session.id,host:session.host.clone() });
    let run=st.runs.insert_test_run(spec.run_id,owner,spec.conversation_id);
    let mut defs=agent::definitions(&session); defs.push(tool_dispatch::definition());
    let learning=learning::RunLearning {enabled:true,owner,conversation_id:spec.conversation_id,run_id:spec.run_id,..Default::default()};
    let context=tool_dispatch::Dispatch::new(st.clone(),Arc::new(spec),run.clone(),Default::default(),Some(&json!(defs)),Some(tokio::time::Instant::now()+Duration::from_secs(20)),learning);
    let connection=agent::connect(st.clone(),owner,session); tokio::pin!(connection);
    let _=connection.next().await;
    let dispatch=context.clone();
    let task=tokio::spawn(async move { dispatch.call("outer".into(),"code_mode".into(),json!({"code":"return await Promise.all([1,2,3,4,5,6].map(i=>tools.call('read_file',{path:'file-'+i})));"}),None,tokio_util::sync::CancellationToken::new()).await });
    let mut pending=vec![];
    for _ in 0..4 {
        let (kind,event)=tokio::time::timeout(Duration::from_secs(5),connection.next()).await.unwrap().unwrap();
        assert_eq!(kind,"tool.request"); assert_eq!(event["name"],"read_file"); pending.push(event);
    }
    assert!(tokio::time::timeout(Duration::from_millis(150),connection.next()).await.is_err(),"more than four concurrent calls");
    for event in pending { assert!(!st.agents.complete(db::new_id(),event["request_id"].as_str().unwrap().parse().unwrap(),true,"spoof".into())); assert!(st.agents.complete(owner,event["request_id"].as_str().unwrap().parse().unwrap(),true,"selected workspace content".into())); }
    for _ in 0..2 { let (_,event)=connection.next().await.unwrap(); assert!(st.agents.complete(owner,event["request_id"].as_str().unwrap().parse().unwrap(),true,"selected workspace content".into())); }
    assert_eq!(task.await.unwrap().status,"completed");
    assert_eq!(context.records().iter().filter(|r|r.parent.is_some()).count(),6);

    // Hold the actual audit row through caller drop: the invocation stays owned until COMMIT/close.
    let dispatch=context.clone();
    let task=tokio::spawn(async move { dispatch.call("approval-outer".into(),"code_mode".into(),json!({"code":"await tools.call('write_file',{path:'never.txt',content:'never'}); return 1;"}),None,tokio_util::sync::CancellationToken::new()).await });
    let events=run.subscribe(0); tokio::pin!(events);
    let ask=tokio::time::timeout(Duration::from_secs(5),async { loop { let e=events.next().await.unwrap(); if e.kind=="approval.requested" { break e; } } }).await.unwrap();
    let id:Uuid=ask.data["approval_id"].as_str().unwrap().parse().unwrap();
    let mut locked=db::tenant_tx(&st.db,owner).await.unwrap();
    sqlx::query("SELECT id FROM approvals WHERE id=$1 FOR UPDATE").bind(id).fetch_one(&mut *locked).await.unwrap();
    task.abort(); let _=task.await;
    let replacement=context.call("replacement".into(),"code_mode".into(),json!({"code":"return 2"}),None,tokio_util::sync::CancellationToken::new()).await;
    assert!(replacement.text.contains("already active"));
    assert!(tokio::time::timeout(Duration::from_millis(150),context.wait_idle()).await.is_err());
    locked.commit().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5),context.wait_idle()).await.unwrap();
    assert!(st.approvals.pending_for(owner).is_empty());
    let mut tx=db::tenant_tx(&st.db,owner).await.unwrap();
    let decision:Option<String>=sqlx::query_scalar("SELECT decision FROM approvals WHERE id=$1").bind(id).fetch_one(&mut *tx).await.unwrap(); assert_eq!(decision.as_deref(),Some("cancelled")); tx.commit().await.unwrap();
    assert!(tokio::time::timeout(Duration::from_millis(150),connection.next()).await.is_err(),"cancelled write reached agent");
}
