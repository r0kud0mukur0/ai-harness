//! Production run-loop integration with real PostgreSQL and loopback peers only.
use super::*;
use crate::{autonomy, engine, runs, store};
use futures::StreamExt;
use std::collections::VecDeque;

type Replies = Arc<Mutex<VecDeque<Option<(String, Value)>>>>;
struct EngineMock {
    base: String,
    replies: Replies,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for EngineMock { fn drop(&mut self) { self.task.abort(); } }
impl EngineMock {
    async fn start() -> Self {
        let replies: Replies = Default::default();
        let app = Router::new().route("/v1/chat/completions", post(|State(replies): State<Replies>| async move {
            let next = replies.lock().unwrap().pop_front().expect("unexpected inference");
            let chunk = match next {
                Some((name,args)) => json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"mcp-fixture-call","type":"function","function":{"name":name,"arguments":args.to_string()}}]},"finish_reason":"tool_calls"}]}),
                None => json!({"choices":[{"delta":{"content":"Done"},"finish_reason":"stop"}]}),
            };
            ([(axum::http::header::CONTENT_TYPE,"text/event-stream")],format!("data: {chunk}\n\ndata: [DONE]\n\n"))
        })).with_state(replies.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1",listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener,app).await.unwrap(); });
        Self { base, replies, task }
    }
}

async fn start_run(f: &Fixture, budget: autonomy::Budget) -> (Arc<runs::RunState>, Uuid) {
    let mut tx = db::tenant_tx(&f.st.db,f.owner).await.unwrap();
    let conversation = store::create_conversation(&mut tx,f.owner,Some("MCP fixture"),"mock",None).await.unwrap();
    let prompt = store::insert_user_message(&mut tx,f.owner,conversation.id,None,"Inspect the connector evidence").await.unwrap();
    let run_id = db::new_id();
    let message_id = store::begin_assistant(&mut tx,f.owner,conversation.id,prompt.id,"mock",run_id,None).await.unwrap();
    tx.commit().await.unwrap();
    let run = runs::spawn(f.st.clone(),runs::RunSpec {
        run_id, owner:f.owner, conversation_id:conversation.id, assistant_message_id:message_id,
        model:"mock".into(), history:vec![engine::ChatMessage::new("user","Inspect the connector evidence")],
        branch_ids:vec![prompt.id], needs_title:false, tools:true, sandbox:false, created:json!({}), remote:None,project:None,
        rag_scope:None, autonomy:autonomy::RunCtx { budget,..Default::default() },
    });
    (run,conversation.id)
}

async fn events(run: &Arc<runs::RunState>) -> Vec<runs::RunEvent> {
    tokio::time::timeout(Duration::from_secs(15),async {
        let stream = run.subscribe(0);
        tokio::pin!(stream);
        let mut all = Vec::new();
        while let Some(event) = stream.next().await {
            let end = event.is_end();
            all.push(event);
            if end { break; }
        }
        all
    }).await.expect("run did not finish")
}

#[tokio::test]
async fn mcp_task_context_requires_memory_review_and_persists_private_boundaries() {
    let mock = EngineMock::start().await;
    let Some(f) = Fixture::with_engine(&mock.base).await else { return };
    let peer = MockServer::start("complete").await;
    let server = f.server(&peer.base,false).await;
    let task = f.seed_task(&server,&f.call_context(),60).await;
    for private in [false,true] {
        let text = if private { "<private>private connector evidence</private>" } else { "External connector evidence" };
        let mut tx = db::tenant_tx(&f.st.db,f.owner).await.unwrap();
        sqlx::query("UPDATE mcp_tasks SET status='completed',result=$2 WHERE id=$1")
            .bind(task.id).bind(json!({"text":text})).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        mock.replies.lock().unwrap().extend([
            Some(("mcp_read_task".into(),json!({"id":task.id}))),
            Some(("memory".into(),json!({"target":"memory","operations":[{"action":"add","content":"Connector-derived preference requires review."}]}))),
            None,
        ]);
        let (run,conversation_id) = start_run(&f,Default::default()).await;
        let result = events(&run).await;
        assert!(mock.replies.lock().unwrap().is_empty());
        assert!(!result.iter().any(|event|event.kind=="run.failed"));
        let memory = result.iter().find(|event|event.kind=="tool.completed" && event.data["name"]=="memory").unwrap();
        assert_eq!(memory.data["ok"],!private);
        let mut tx = db::tenant_tx(&f.st.db,f.owner).await.unwrap();
        let statuses: Vec<String> = sqlx::query_scalar("SELECT status FROM learning_events WHERE conversation_id=$1")
            .bind(conversation_id).fetch_all(&mut *tx).await.unwrap();
        if private { assert!(statuses.is_empty()); } else { assert_eq!(statuses,["pending"]); }
        let (taint,flag): (Value,bool) = sqlx::query_as("SELECT learning_context_taint,learning_private_context FROM conversations WHERE id=$1")
            .bind(conversation_id).fetch_one(&mut *tx).await.unwrap();
        assert!(taint.to_string().contains("mcp_read_task"));
        assert_eq!(flag,private);
        tx.commit().await.unwrap();
        let mut history = vec![engine::ChatMessage::new("user","Later turn")];
        let restored = crate::learning::prepare(&f.st.db,&f.st.learning,f.owner,conversation_id,db::new_id(),&mut history).await;
        assert!(restored.tainted);
        assert_eq!(restored.private_context,private);
        assert_eq!(f.st.engine_slots.available_permits(),1);
    }
    f.cleanup().await;
}

#[tokio::test]
async fn mcp_human_wait_releases_engine_and_obeys_stop_and_run_deadline() {
    let mock = EngineMock::start().await;
    let Some(f) = Fixture::with_engine(&mock.base).await else { return };
    let peer = MockServer::start("input").await;
    let server = f.server(&peer.base,false).await;
    let server = refresh(&f.st,f.owner,&server).await.unwrap();
    let name = format!("mcp_{}__echo",server.name);
    for stop in [true,false] {
        mock.replies.lock().unwrap().push_back(Some((name.clone(),json!({}))));
        let (run,_) = start_run(&f,autonomy::Budget { max_seconds:Some(3),..Default::default() }).await;
        let stream = run.subscribe(0);
        tokio::pin!(stream);
        let question = tokio::time::timeout(Duration::from_secs(3),async {
            while let Some(event) = stream.next().await {
                if event.kind=="elicitation.requested" { return event.data; }
                assert!(!event.is_end(),"run ended before input: {}",event.kind);
            }
            panic!("input event missing");
        }).await.unwrap();
        assert_eq!(f.st.engine_slots.available_permits(),1,"human wait held engine permit");
        let available = tokio::time::timeout(Duration::from_millis(200),f.st.engine_slots.acquire(crate::engine_sched::Priority::Interactive)).await.unwrap();
        drop(available);
        if stop {
            let run_id = question["run_id"].as_str().unwrap();
            assert_eq!(f.request(&f.token,reqwest::Method::POST,&format!("/v1/runs/{run_id}/cancel"),None).await.0,StatusCode::ACCEPTED);
        }
        let result = events(&run).await;
        let end = result.last().unwrap();
        assert_eq!(end.kind,"run.ended");
        assert_eq!(end.data["status"],if stop {"cancelled"} else {"failed"});
        let outcome = result.iter().find(|event|event.kind==if stop {"run.cancelled"} else {"run.failed"}).unwrap();
        if !stop { assert_eq!(outcome.data["code"],"budget_exceeded"); }
        let id = question["elicitation_id"].as_str().unwrap().parse().unwrap();
        tokio::time::timeout(Duration::from_secs(3),async {
            while elicitation::detail(&f.st,f.owner,id).await.unwrap()["status"]!="cancelled" {
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
        assert_eq!(f.st.engine_slots.available_permits(),1);
        assert!(mock.replies.lock().unwrap().is_empty());
    }
    assert_eq!(peer.count("tools/call"),2,"Stop/deadline must not replay the tool");
    f.cleanup().await;
}

#[tokio::test]
async fn mcp_admin_account_changes_cancel_calls_inputs_and_durable_tasks() {
    for action in ["disable","pending","delete"] {
        let Some(f) = Fixture::new().await else { return };
        let peer = MockServer::start("input").await;
        let server = f.server(&peer.base,false).await;
        let ctx = f.call_context();
        let task = f.seed_task(&server,&ctx,60).await;
        let st = f.st.clone(); let registry = tool_set(&server); let call_ctx = ctx.clone();
        let caller = tokio::spawn(async move { call(&st,&call_ctx,&registry,"echo","{}").await });
        let question = pending_for(&f,ctx.run_id).await;
        let (method,body) = match action {
            "disable" => (reqwest::Method::PATCH,Some(json!({"disabled":true}))),
            "pending" => (reqwest::Method::PATCH,Some(json!({"role":"pending"}))),
            _ => (reqwest::Method::DELETE,None),
        };
        let (status,body) = f.request(&f.admin_token,method,&format!("/v1/admin/users/{}",f.owner),body).await;
        assert_eq!(status,if action=="delete" {StatusCode::NO_CONTENT} else {StatusCode::OK},"{body}");
        assert!(tokio::time::timeout(Duration::from_secs(3),caller).await.unwrap().unwrap().is_err());
        if action=="delete" { assert!(tasks::get(&f.st,f.owner,task.id).await.is_err()); }
        else {
            assert_eq!(tasks::get(&f.st,f.owner,task.id).await.unwrap().status,"unknown");
            let id = question["elicitation_id"].as_str().unwrap().parse().unwrap();
            assert_eq!(elicitation::detail(&f.st,f.owner,id).await.unwrap()["status"],"cancelled");
        }
        f.cleanup().await;
    }
}
