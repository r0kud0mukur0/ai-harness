//! Production run-loop tests: PostgreSQL, hashing embeddings and loopback SSE only.
use super::*;
use crate::{AppState, autonomy, config, engine, engine_sched, learning, runs, sandbox_cfg, store};
use axum::{Json, Router, response::IntoResponse, routing::post};
use std::sync::Mutex;

struct Mock {
    base: String,
    calls: Arc<Mutex<Vec<Value>>>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Mock {
    fn drop(&mut self) { self.task.abort(); }
}

async fn mock(first_tool: Option<(&str, Value)>) -> Mock {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let log = calls.clone();
    let first_tool = first_tool.map(|(name, args)| (name.to_owned(), args));
    let app = Router::new().route("/v1/chat/completions", post(move |Json(body): Json<Value>| {
        let log = log.clone();
        let first_tool = first_tool.clone();
        async move {
            log.lock().unwrap().push(body.clone());
            let messages = body["messages"].as_array().unwrap();
            let tool_count = messages.iter().filter(|m| m["role"] == "tool").count();
            let next = if tool_count == 0 && first_tool.is_some() {
                first_tool
            } else if tool_count < 1 + usize::from(first_tool.is_some()) {
                Some(("memory".into(), json!({"target":"memory","operations":[{"action":"add","content":"The office is in Springfield."}]})))
            } else { None };
            let (delta, finish) = match next {
                Some((name, args)) => (json!({"tool_calls":[{"index":0,"id":format!("call_{tool_count}"),"type":"function","function":{"name":name,"arguments":args.to_string()}}]}), "tool_calls"),
                None => (json!({"content":"Done."}), "stop"),
            };
            let chunks = [
                json!({"choices":[{"index":0,"delta":delta}]}),
                json!({"choices":[{"index":0,"delta":{},"finish_reason":finish}]}),
                json!({"choices":[],"usage":{"prompt_tokens":40,"completion_tokens":10,"total_tokens":50}}),
            ];
            let mut text: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
            text.push_str("data: [DONE]\n\n");
            ([("content-type", "text/event-stream")], text).into_response()
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Mock { base, calls, task }
}

async fn state(pool: PgPool, rag: Arc<Rag>, base: &str) -> AppState {
    let cfg = config::Config {
        bind: "127.0.0.1:0".parse().unwrap(), database_url: String::new(), engine_base_url: base.into(),
        engine_key_file: None, engine_api_key: None, default_model: Some("mock".into()), title_model: Some("mock".into()),
        access: None, tailscale: None, max_concurrent_runs: 1, session_days: 1, searxng_url: None,
        tools_enabled: true, provisioner_config: None, control_listen: None, sandbox_users: "none".into(), web_dir: None,
    };
    let sbx = sandbox_cfg::SandboxExt {
        settings: sandbox_cfg::SandboxSettings { egress_listen: None, egress_mode: harness_egress::Mode::Allowlist,
            egress_ports: vec![], egress_user_rules: false, egress_proxy_url: String::new(), egress_log_days: 1,
            secrets_key_file: None, mcp_enabled: false, context_tokens: 200_000, compact_at: 0.5, compact_model: "mock".into() },
        sealer: None, egress: None, mcp: Default::default(),
    };
    let mut learning = learning::Hub::default();
    learning.cfg.enabled = true;
    learning.cfg.review_every_turns = 0;
    learning.cfg.review_every_tool_steps = 0;
    let autonomy = autonomy::Hub::new(&pool).await.unwrap();
    AppState(Arc::new(crate::Inner {
        engine: engine::Engine::new(&cfg).unwrap(), cfg, db: pool, http: reqwest::Client::new(),
        access: None, tailscale: None, login_throttle: Default::default(), runs: Default::default(),
        engine_slots: engine_sched::Scheduler::new(1), learning, advisor: Default::default(), autonomy, captures: Default::default(),
        google: None, apple: None, sandboxes: None, rag: Some(rag), sbx, events: Default::default(), approvals: Default::default(), agents: Default::default(),
    }))
}

async fn spec(pool: &PgPool, owner: Uuid, scope: Scope) -> runs::RunSpec {
    let mut tx = db::tenant_tx(pool, owner).await.unwrap();
    let conv = store::create_conversation(&mut tx, owner, None, "mock", None).await.unwrap();
    let user = store::insert_user_message(&mut tx, owner, conv.id, None, "Remember the office location.").await.unwrap();
    let run_id = db::new_id();
    let assistant_message_id = store::begin_assistant(&mut tx, owner, conv.id, user.id, "mock", run_id, None).await.unwrap();
    tx.commit().await.unwrap();
    runs::RunSpec {
        run_id, owner, conversation_id: conv.id, assistant_message_id, model: "mock".into(),
        history: vec![ChatMessage::new("system", "QA"), ChatMessage::new("user", &user.content)],
        branch_ids: vec![user.id], needs_title: false, tools: true, sandbox: false, created: json!({}),
        remote: None, project: None, rag_scope: Some(scope), autonomy: autonomy::RunCtx::default(),
    }
}

async fn run(state: &AppState, mut spec: runs::RunSpec) -> autonomy::Outcome {
    let (done, rx) = tokio::sync::oneshot::channel();
    spec.autonomy.done = Some(done);
    runs::spawn(state.clone(), spec);
    tokio::time::timeout(Duration::from_secs(8), rx).await.expect("run finished").unwrap()
}

async fn flags(pool: &PgPool, owner: Uuid, conv: Uuid) -> (Value, bool) {
    let mut tx = db::tenant_tx(pool, owner).await.unwrap();
    let flags = sqlx::query_as("SELECT learning_context_taint, learning_private_context FROM conversations WHERE id = $1")
        .bind(conv).fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    flags
}

async fn change_status(pool: &PgPool, owner: Uuid, conv: Uuid) -> Vec<String> {
    let mut tx = db::tenant_tx(pool, owner).await.unwrap();
    let statuses = sqlx::query_scalar("SELECT status FROM learning_events WHERE conversation_id = $1 ORDER BY created_at")
        .bind(conv).fetch_all(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    statuses
}

async fn cleanup(pool: &PgPool, rag: &Rag, owner: Uuid, files: &[Uuid]) {
    for id in files { assert!(rag.delete_file(owner, *id).await.unwrap()); }
    sqlx::query("DELETE FROM users WHERE id = $1 AND email LIKE 'rag-run-%@test.invalid'")
        .bind(owner).execute(pool).await.unwrap();
}

#[tokio::test]
async fn automatic_document_context_stages_memory_but_clean_user_applies() {
    let Some((_guard, pool, rag)) = setup().await else { return };
    let owner = user(&pool, "rag-run-clean").await;
    let f = upload_ready(&rag, owner, "office.txt", "The office is in Springfield.", None).await;
    let mock = mock(None).await;
    let state = state(pool.clone(), rag.clone(), &mock.base).await;
    for (scope, expected) in [(Scope::new(vec![f], vec![]), "pending"), (Scope::default(), "applied")] {
        let spec = spec(&pool, owner, scope).await;
        let conv = spec.conversation_id;
        let message = spec.assistant_message_id;
        assert_eq!(run(&state, spec).await.status, "done");
        assert_eq!(change_status(&pool, owner, conv).await, [expected]);
        if expected == "pending" {
            assert!(flags(&pool, owner, conv).await.0.to_string().contains("attached document context"));
            let mut tx = db::tenant_tx(&pool, owner).await.unwrap();
            let sources: Value = sqlx::query_scalar("SELECT sources FROM messages WHERE id = $1").bind(message).fetch_one(&mut *tx).await.unwrap();
            assert_eq!(sources[0]["file_id"], json!(f));
            tx.commit().await.unwrap();
        }
    }
    assert!(mock.calls.lock().unwrap()[0]["messages"].to_string().contains("office.txt"));
    cleanup(&pool, &rag, owner, &[f]).await;
}

#[tokio::test]
async fn private_document_filename_image_and_error_notes_are_durable() {
    let Some((_guard, pool, rag)) = setup().await else { return };
    let owner = user(&pool, "rag-run-private").await;
    let body = upload_ready(&rag, owner, "notes.txt", "public <private>DOC_SECRET</private>", None).await;
    let image = rag.save_upload(owner, "<private>IMAGE_SECRET.png", "text/html", b"\x89PNG\r\n\x1a\n".to_vec(), None).await.unwrap().unwrap().id;
    let failed = upload_ready(&rag, owner, "failed.txt", "public", None).await;
    let mut tx = db::tenant_tx(&pool, owner).await.unwrap();
    sqlx::query("UPDATE files SET status = 'failed', text = NULL, error = '<private>ERROR_SECRET' WHERE id = $1").bind(failed).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let mock = mock(None).await;
    let state = state(pool.clone(), rag.clone(), &mock.base).await;
    for (f, secret) in [(body, "DOC_SECRET"), (image, "IMAGE_SECRET"), (failed, "ERROR_SECRET")] {
        let spec = spec(&pool, owner, Scope::new(vec![f], vec![])).await;
        let conv = spec.conversation_id;
        assert_eq!(run(&state, spec).await.status, "done");
        assert!(flags(&pool, owner, conv).await.1, "{secret}");
        assert!(change_status(&pool, owner, conv).await.is_empty(), "private context must prevent learning writes");
        // A later prepare with no attachments or prior message text still sees the durable boundary.
        let later = learning::prepare(&pool, &state.learning, owner, conv, db::new_id(), &mut vec![]).await;
        assert!(later.private_context && later.tainted);
        assert!(mock.calls.lock().unwrap().iter().any(|r| r["messages"].to_string().contains(secret)), "fixture must reach foreground model");
    }
    cleanup(&pool, &rag, owner, &[body, image, failed]).await;
}

#[tokio::test]
async fn document_tools_persist_private_context_before_next_inference() {
    let Some((_guard, pool, rag)) = setup().await else { return };
    let owner = user(&pool, "rag-run-tools").await;
    let kb = create_kb(&pool, owner, "Office").await;
    let f = upload_ready(&rag, owner, "office.txt", "Springfield office <private>TOOL_SECRET</private>", Some(kb)).await;
    for (name, args) in [("kb_search", json!({"query":"Springfield office"})), ("read_document", json!({"file_id":f}))] {
        let mock = mock(Some((name, args))).await;
        let state = state(pool.clone(), rag.clone(), &mock.base).await;
        let spec = spec(&pool, owner, Scope::default()).await;
        let conv = spec.conversation_id;
        assert_eq!(run(&state, spec).await.status, "done");
        let (taint, private) = flags(&pool, owner, conv).await;
        assert!(private && taint.to_string().contains(name));
        assert!(change_status(&pool, owner, conv).await.is_empty());
        let calls = mock.calls.lock().unwrap();
        assert_eq!(calls.len(), 3);
        assert!(calls[0]["tools"].as_array().unwrap().iter().any(|t| t["function"]["name"] == name));
        assert!(calls[1]["messages"].to_string().contains("TOOL_SECRET"));
    }
    cleanup(&pool, &rag, owner, &[f]).await;
}

#[tokio::test]
async fn attachment_context_persistence_failure_stops_before_inference() {
    let Some((_guard, pool, rag)) = setup().await else { return };
    let owner = user(&pool, "rag-run-failclosed").await;
    let f = upload_ready(&rag, owner, "notes.txt", "<private>SECRET</private>", None).await;
    let spec = spec(&pool, owner, Scope::new(vec![f], vec![])).await;
    let conv = spec.conversation_id;
    let mut lock = db::tenant_tx(&pool, owner).await.unwrap();
    sqlx::query("SELECT id FROM conversations WHERE id = $1 FOR UPDATE").bind(conv).fetch_one(&mut *lock).await.unwrap();
    // Only this test's connection pool times out; no global DB configuration or schema changes.
    let fail_pool = sqlx::postgres::PgPoolOptions::new().max_connections(3).after_connect(|c, _| Box::pin(async move {
        sqlx::query("SET statement_timeout = '150ms'").execute(c).await?;
        Ok(())
    })).connect(&std::env::var("DATABASE_URL").unwrap()).await.unwrap();
    let mock = mock(None).await;
    let state = state(fail_pool.clone(), rag.clone(), &mock.base).await;
    let outcome = run(&state, spec).await;
    assert_eq!(outcome.status, "failed");
    assert!(outcome.error.unwrap().contains("statement timeout"));
    assert!(mock.calls.lock().unwrap().is_empty());
    lock.rollback().await.unwrap();
    fail_pool.close().await;
    cleanup(&pool, &rag, owner, &[f]).await;
}

#[tokio::test]
async fn pending_attachment_setup_obeys_stop_and_run_deadline() {
    use futures::{StreamExt, pin_mut};
    let Some((_guard, pool, rag)) = setup().await else { return };
    let owner = user(&pool, "rag-run-cancel").await;
    let f = upload_ready(&rag, owner, "notes.txt", "Waiting fixture", None).await;
    let mut tx = db::tenant_tx(&pool, owner).await.unwrap();
    sqlx::query("UPDATE files SET status = 'processing' WHERE id = $1").bind(f).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let mock = mock(None).await;
    let state = state(pool.clone(), rag.clone(), &mock.base).await;
    for stop in [true, false] {
        let mut spec = spec(&pool, owner, Scope::new(vec![f], vec![])).await;
        spec.autonomy.budget.max_seconds = Some(1);
        let (done, rx) = tokio::sync::oneshot::channel();
        spec.autonomy.done = Some(done);
        let run = runs::spawn(state.clone(), spec);
        if stop {
            tokio::time::timeout(Duration::from_secs(3), async {
                let events = run.subscribe(0);
                pin_mut!(events);
                while let Some(ev) = events.next().await {
                    if ev.kind == "retrieval.started" {
                        assert_eq!(ev.data["waiting_for"], json!(["notes.txt"]));
                        run.cancel_token().cancel();
                        return;
                    }
                }
                panic!("retrieval did not start");
            }).await.unwrap();
        }
        let outcome = tokio::time::timeout(Duration::from_secs(4), rx).await.unwrap().unwrap();
        assert_eq!(outcome.status, if stop { "cancelled" } else { "failed" });
        if !stop { assert!(outcome.error.unwrap().contains("budget exceeded: time (1 s)")); }
        assert!(mock.calls.lock().unwrap().is_empty());
        assert_eq!(state.engine_slots.available_permits(), 1);
    }
    cleanup(&pool, &rag, owner, &[f]).await;
}
