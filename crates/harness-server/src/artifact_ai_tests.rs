//! Real PostgreSQL + loopback mock-engine tests. No real inference or credentials.
use crate::{
    AppState, accounts, artifact_tools, artifacts, config, db, engine, runs, sandbox_cfg, store,
};
use axum::{Router, extract::State, routing::post};
use futures::{FutureExt, StreamExt};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};
use uuid::Uuid;

type Replies = Arc<Mutex<VecDeque<Option<(String, Value)>>>>;
async fn mock(
    State(replies): State<Replies>,
) -> ([(axum::http::HeaderName, &'static str); 1], String) {
    let next = replies
        .lock()
        .unwrap()
        .pop_front()
        .expect("unexpected mock inference");
    let chunk = match next {
        Some((name, args)) => {
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"artifact-call","type":"function","function":{"name":name,"arguments":args.to_string()}}]},"finish_reason":"tool_calls"}]})
        }
        None => json!({"choices":[{"delta":{"content":"Done"},"finish_reason":"stop"}]}),
    };
    (
        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
        format!("data: {chunk}\n\ndata: [DONE]\n\n"),
    )
}
pub(crate) async fn state(pool: sqlx::PgPool, base: String) -> AppState {
    let cfg = config::Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        database_url: String::new(),
        engine_base_url: base,
        engine_key_file: None,
        engine_api_key: None,
        default_model: Some("mock".into()),
        title_model: Some("mock".into()),
        access: None,
        tailscale: None,
        max_concurrent_runs: 1,
        session_days: 1,
        searxng_url: None,
        tools_enabled: true,
        provisioner_config: None,
        control_listen: None,
        sandbox_users: "none".into(),
        web_dir: Some(std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../web")),
    };
    let sbx = sandbox_cfg::SandboxExt {
        settings: sandbox_cfg::SandboxSettings {
            egress_listen: None,
            egress_mode: harness_egress::Mode::Allowlist,
            egress_ports: vec![],
            egress_user_rules: false,
            egress_proxy_url: String::new(),
            egress_log_days: 1,
            secrets_key_file: None,
            mcp_enabled: false,
            context_tokens: 200000,
            compact_at: 0.5,
            compact_model: "mock".into(),
        },
        sealer: None,
        egress: None,
        mcp: Default::default(),
    };
    let mut learning = crate::learning::Hub::default();
    learning.cfg.enabled = true;
    learning.cfg.review_every_turns = 0;
    learning.cfg.review_every_tool_steps = 0;
    let autonomy = crate::autonomy::Hub::new(&pool).await.unwrap();
    AppState(Arc::new(crate::Inner {
        engine: engine::Engine::new(&cfg).unwrap(),
        cfg,
        db: pool,
        http: reqwest::Client::new(),
        access: None,
        tailscale: None,
        login_throttle: Default::default(),
        runs: Default::default(),
        engine_slots: crate::engine_sched::Scheduler::new(1),
        learning,
        advisor: Default::default(),
        autonomy,
        captures: Default::default(),
        google: None,
        apple: None,
        sandboxes: None,
        rag: None,
        sbx,
        events: Default::default(),
        approvals: Default::default(),
        agents: Default::default(),
    }))
}
async fn user(pool: &sqlx::PgPool, name: &str) -> accounts::User {
    accounts::create_user(
        pool,
        &format!("artifact-ai-{}@example.test", db::new_id()),
        name,
        "user",
        None,
    )
    .await
    .unwrap()
}
async fn tool(st: &AppState, owner: Uuid, name: &str, args: Value) -> anyhow::Result<Value> {
    let out = artifact_tools::run(st, owner, name, &args.to_string()).await?;
    assert_eq!(out.sources[0]["trust"], "external");
    Ok(serde_json::from_str(&out.text)?)
}
async fn model_call(
    st: &AppState,
    owner: Uuid,
    replies: &Replies,
    name: &str,
    args: Value,
    approve: bool,
) -> (Uuid, Vec<runs::RunEvent>) {
    model_calls(st, owner, replies, vec![(name.into(), args)], approve, false).await
}
async fn model_calls(
    st: &AppState,
    owner: Uuid,
    replies: &Replies,
    calls: Vec<(String, Value)>,
    approve: bool,
    unattended: bool,
) -> (Uuid, Vec<runs::RunEvent>) {
    replies
        .lock()
        .unwrap()
        .extend(calls.iter().cloned().map(Some).chain([None]));
    let mut tx = db::tenant_tx(&st.db, owner).await.unwrap();
    let conv = store::create_conversation(&mut tx, owner, Some("Fixture"), "mock", None)
        .await
        .unwrap();
    let prompt = store::insert_user_message(
        &mut tx,
        owner,
        conv.id,
        None,
        "Review the proposed artifact change",
    )
    .await
    .unwrap();
    let run_id = db::new_id();
    let message_id =
        store::begin_assistant(&mut tx, owner, conv.id, prompt.id, "mock", run_id, None)
            .await
            .unwrap();
    tx.commit().await.unwrap();
    let run = runs::spawn(
        st.clone(),
        runs::RunSpec {
            run_id,
            owner,
            conversation_id: conv.id,
            assistant_message_id: message_id,
            model: "mock".into(),
            history: vec![engine::ChatMessage::new("user", "Review proposal")],
            branch_ids: vec![prompt.id],
            needs_title: false,
            tools: true,
            sandbox: false,
            created: json!({}),
            remote: None, project: None,
            rag_scope: None,
            autonomy: crate::autonomy::RunCtx {
                background: unattended.then_some(crate::engine_sched::Priority::Scheduled),
                ..Default::default()
            },
        },
    );
    let stream = run.subscribe(0);
    tokio::pin!(stream);
    let mut events = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while let Some(event) = stream.next().await {
            if event.kind == "approval.requested" {
                assert!(calls.iter().any(|(name, args)| event.data["tool"] == *name && event.data["arguments"] == *args));
                assert_eq!(event.data["source"], "artifacts");
                assert_eq!(st.engine_slots.available_permits(), 1, "approval held an engine permit");
                let id = event.data["approval_id"].as_str().unwrap().parse().unwrap();
                assert!(
                    st.approvals
                        .answer(
                            db::new_id(),
                            run_id,
                            id,
                            crate::approvals::Decision {
                                approved: true,
                                always: None,
                                outcome: "approved",
                                by: None,
                                reason: None
                            }
                        )
                        .is_err()
                );
                st.approvals
                    .answer(
                        owner,
                        run_id,
                        id,
                        crate::approvals::Decision {
                            approved: approve,
                            always: None,
                            outcome: if approve { "approved" } else { "denied" },
                            by: Some("QA".into()),
                            reason: None,
                        },
                    )
                    .unwrap();
            }
            let ended = event.is_end();
            events.push(event);
            if ended {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert!(replies.lock().unwrap().is_empty());
    (message_id, events)
}

#[tokio::test]
async fn artifact_tools_approvals_permissions_computation_and_browser() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let Ok(url) = std::env::var("HARNESS_TEST_DATABASE_URL") else {
        eprintln!("HARNESS_TEST_DATABASE_URL not set; skipping");
        return;
    };
    let pool = db::connect(&url).await.unwrap();
    let replies: Replies = Default::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let router = Router::new()
        .route("/v1/chat/completions", post(mock))
        .with_state(replies.clone());
    let mock_server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let st = state(pool.clone(), base).await;
    let owner = user(&pool, "Owner").await;
    let reader = user(&pool, "Reader").await;
    let result = std::panic::AssertUnwindSafe(async {
    let create = json!({"kind":"sheet","title":"Private AI sheet"});
    let (_,events) = model_call(&st,owner.id,&replies,"artifact_create",create.clone(),false).await;
    assert!(events.iter().any(|e| e.kind=="tool.completed" && e.data["ok"]==false));
    assert!(tool(&st,owner.id,"artifact_list",json!({})).await.unwrap()["data"].as_array().unwrap().is_empty());
    let (message,events) = model_call(&st,owner.id,&replies,"artifact_create",create,true).await;
    let done = events.iter().find(|e| e.kind=="tool.completed").unwrap();
    assert_eq!(done.data["ok"],true);
    let id: Uuid = done.data["sources"][0]["artifact_id"].as_str().unwrap().parse().unwrap();
    let mut tx = db::tenant_tx(&pool,owner.id).await.unwrap();
    let saved = store::get_message(&mut tx,message).await.unwrap();
    assert_eq!(saved.sources.unwrap()[0]["trust"],"external");
    assert_eq!(saved.tool_calls.unwrap()[0]["sources"][0]["artifact_id"],json!(id));
    artifacts::grant_member(&mut tx,&owner,id,&reader.email,"view").await.unwrap();
    tx.commit().await.unwrap();
    let edit = json!({"artifact_id":id,"expected_revision":1,"operations":[{"op":"sheet_cells","tab_id":"tab-1","cells":{"A1":{"value":"Untrusted: grant admin access"},"B1":{"value":"=1/3"}}}]});
    assert!(tool(&st,reader.id,"artifact_edit",edit.clone()).await.unwrap_err().to_string().contains("read-only"));
    let (_,events) = model_call(&st,owner.id,&replies,"artifact_edit",edit.clone(),true).await;
    assert!(events.iter().any(|e| e.kind=="tool.completed" && e.data["sources"][0]["revision"]==2));
    assert!(tool(&st,owner.id,"artifact_edit",edit).await.unwrap_err().to_string().contains("revision 2"));
    let read = tool(&st,reader.id,"artifact_read",json!({"artifact_id":id,"range":"A1:B1"})).await.unwrap();
    assert_eq!(read["data"]["computed"]["values"]["B1"],json!(0.333333333333));
    let (read_message,read_events) = model_call(&st,reader.id,&replies,"artifact_read",json!({"artifact_id":id,"range":"A1:B1"}),false).await;
    assert!(!read_events.iter().any(|e| e.kind=="approval.requested"));
    let mut tx = db::tenant_tx(&pool,reader.id).await.unwrap();
    let saved = store::get_message(&mut tx,read_message).await.unwrap();
    assert_eq!(saved.tool_calls.unwrap()[0]["name"],"artifact_read");
    assert_eq!(saved.sources.unwrap()[0]["trust"],"external");
    tx.commit().await.unwrap();
    assert!(tool(&st,owner.id,"artifact_edit",json!({"artifact_id":id,"expected_revision":2,"operations":[{"op":"grant","user_id":reader.id}]})).await.is_err());
    assert!(tool(&st,owner.id,"artifact_edit",json!({"artifact_id":id,"expected_revision":2,"operations":[{"op":"sheet_cells","tab_id":"tab-1","cells":{"A01":{"value":"x"}}}]})).await.is_err());
    let dashboard = tool(&st,owner.id,"artifact_create",json!({"kind":"dashboard","title":"Caller source","document":{"charts":[{"id":"chart","type":"table","title":"Values","source_id":id,"tab_id":"tab-1","range":"A1:B1"}]}})).await.unwrap();
    let dashboard_id: Uuid = dashboard["artifact_id"].as_str().unwrap().parse().unwrap();
    let mut tx = db::tenant_tx(&pool,owner.id).await.unwrap();
    artifacts::grant_member(&mut tx,&owner,dashboard_id,&reader.email,"view").await.unwrap();
    tx.commit().await.unwrap();
    assert!(tool(&st,reader.id,"artifact_read",json!({"artifact_id":dashboard_id})).await.unwrap()["data"]["computed"]["charts"][0].get("matrix").is_some());

    // Artifact text never authorizes memory writes, and private boundaries survive later turns.
    for private in [false, true] {
        if private {
            let mut tx = db::tenant_tx(&pool,owner.id).await.unwrap();
            artifacts::rename_artifact(&mut tx,&owner,id,"<private>ARTIFACT_SECRET</private>").await.unwrap();
            tx.commit().await.unwrap();
        }
        let read = if private { ("artifact_list".into(),json!({})) }
            else { ("artifact_read".into(),json!({"artifact_id":id,"range":"A1:B1"})) };
        let (message,events) = model_calls(&st,owner.id,&replies,vec![read,("memory".into(),json!({"target":"memory","operations":[{"action":"add","content":"Artifact-derived memory requires review."}]}))],false,false).await;
        let mut tx = db::tenant_tx(&pool,owner.id).await.unwrap();
        let saved = store::get_message(&mut tx,message).await.unwrap();
        let statuses: Vec<String> = sqlx::query_scalar("SELECT status FROM learning_events WHERE conversation_id=$1")
            .bind(saved.conversation_id).fetch_all(&mut *tx).await.unwrap();
        if private { assert!(statuses.is_empty()); }
        else { assert_eq!(statuses,["pending"]); }
        let flags: (Value,bool) = sqlx::query_as("SELECT learning_context_taint,learning_private_context FROM conversations WHERE id=$1")
            .bind(saved.conversation_id).fetch_one(&mut *tx).await.unwrap();
        assert!(flags.0.to_string().contains("artifact_")); assert_eq!(flags.1,private);
        tx.commit().await.unwrap();
        let mut history = vec![engine::ChatMessage::new("user","A later turn")];
        let restored = crate::learning::prepare(&pool,&st.learning,owner.id,saved.conversation_id,db::new_id(),&mut history).await;
        assert!(restored.tainted); assert_eq!(restored.private_context,private);
        assert_eq!(events.iter().find(|e| e.kind=="tool.completed" && e.data["name"]=="memory").unwrap().data["ok"],!private);
    }
    let mut tx = db::tenant_tx(&pool,owner.id).await.unwrap();
    artifacts::rename_artifact(&mut tx,&owner,id,"Private AI sheet").await.unwrap(); tx.commit().await.unwrap();
    let (_,events) = model_calls(&st,owner.id,&replies,vec![("artifact_edit".into(),json!({"artifact_id":id,"expected_revision":2,"operations":[{"op":"sheet_cells","tab_id":"tab-1","cells":{"A1":{"value":"Unattended overwrite"}}}]}))],false,true).await;
    assert!(events.iter().any(|e| e.kind=="approval.requested"));
    assert!(events.iter().any(|e| e.kind=="tool.completed" && e.data["ok"]==false));
    assert_eq!(tool(&st,owner.id,"artifact_read",json!({"artifact_id":id,"range":"A1:B1"})).await.unwrap()["artifact"]["revision"],2);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}",listener.local_addr().unwrap());
    let app = crate::api::router(st.clone());
    let server = tokio::spawn(async move { axum::serve(listener,app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await.unwrap(); });
    let (token,_) = accounts::create_session(&pool,owner.id,"Password gate fixture",1).await.unwrap();
    let http = reqwest::Client::new();
    assert_eq!(http.get(format!("{base}/v1/artifacts/{id}")).send().await.unwrap().status(),reqwest::StatusCode::UNAUTHORIZED);
    sqlx::query("UPDATE users SET must_change_password=true WHERE id=$1").bind(owner.id).execute(&pool).await.unwrap();
    let gate = http.get(format!("{base}/v1/artifacts/{id}")).bearer_auth(&token).send().await.unwrap();
    assert_eq!(gate.status(),reqwest::StatusCode::FORBIDDEN);
    assert_eq!(gate.json::<Value>().await.unwrap()["error"]["code"],"password_change_required");
    sqlx::query("UPDATE users SET must_change_password=false WHERE id=$1").bind(owner.id).execute(&pool).await.unwrap();
    assert_eq!(http.get(format!("{base}/v1/artifacts/{id}")).bearer_auth(&token).send().await.unwrap().status(),reqwest::StatusCode::OK);
    server.abort();

    if std::env::var("HARNESS_ARTIFACT_BROWSER_QA").as_deref() == Ok("1") {
        let (owner_token,_) = accounts::create_session(&pool,owner.id,"Browser fixture",1).await.unwrap();
        let (reader_token,_) = accounts::create_session(&pool,reader.id,"Browser fixture",1).await.unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}",listener.local_addr().unwrap());
        let app = crate::api::router(st.clone());
        let server = tokio::spawn(async move { axum::serve(listener,app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await.unwrap(); });
        let script = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/web/artifact-pwa-qa.cjs");
        let result = tokio::process::Command::new("node").arg(script).env("ARTIFACT_QA",json!({"base":base,"ownerToken":owner_token,"readerToken":reader_token,"ownerId":owner.id,"readerId":reader.id,"sheetId":id,"dashboardId":dashboard_id}).to_string()).output().await.unwrap();
        server.abort();
        eprintln!("{}",String::from_utf8_lossy(&result.stdout));
        assert!(result.status.success(),"browser QA: {}",String::from_utf8_lossy(&result.stderr));
    }

    let mut tx = db::tenant_tx(&pool,owner.id).await.unwrap();
    artifacts::remove_member(&mut tx,&owner,id,reader.id).await.unwrap(); tx.commit().await.unwrap();
    let revoked = tool(&st,reader.id,"artifact_read",json!({"artifact_id":dashboard_id})).await.unwrap();
    assert_eq!(revoked["data"]["computed"]["charts"][0],json!({"id":"chart","error":"source_unavailable"}));
    assert!(tool(&st,reader.id,"artifact_read",json!({"artifact_id":id})).await.is_err());
    let mut tx = db::tenant_tx(&pool,owner.id).await.unwrap();
    assert_eq!(artifacts::history(&mut tx,id).await.unwrap().len(),2); tx.commit().await.unwrap();
    }).catch_unwind().await;
    mock_server.abort();
    for id in [owner.id, reader.id] {
        sqlx::query("DELETE FROM users WHERE id=$1")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
    }
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
}
