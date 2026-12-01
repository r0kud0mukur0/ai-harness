//! Real routed HTTP + Postgres tests, with a deterministic local MCP peer.
use super::*;
use crate::{
    accounts,
    config::Config,
    sandbox_cfg::{SandboxExt, SandboxSettings},
};
use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use std::sync::atomic::AtomicBool;

#[path = "integration_tests.rs"]
mod integration;

struct Fixture {
    st: AppState,
    owner: Uuid,
    conversation: Uuid,
    other: Uuid,
    admin: Uuid,
    token: String,
    other_token: String,
    admin_token: String,
    base: String,
    http: reqwest::Client,
    app: tokio::task::JoinHandle<()>,
    _fixtures: tokio::sync::RwLockReadGuard<'static, ()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.app.abort();
    }
}

impl Fixture {
    async fn new() -> Option<Self> {
        Self::with_engine("http://127.0.0.1:1/v1").await
    }

    async fn with_engine(engine_base: &str) -> Option<Self> {
        Self::with_config(engine_base, None).await
    }

    async fn configured(file_origins: Option<Vec<String>>) -> Option<Self> {
        Self::with_config("http://127.0.0.1:1/v1", file_origins).await
    }

    async fn with_config(engine_base: &str, file_origins: Option<Vec<String>>) -> Option<Self> {
        let fixtures = db::TEST_FIXTURES.read().await;
        let _ = rustls::crypto::ring::default_provider().install_default();
        let url = match std::env::var("HARNESS_TEST_DATABASE_URL") {
            Ok(url) => url,
            Err(_) => {
                eprintln!("HARNESS_TEST_DATABASE_URL not set; skipping MCP HTTP/DB test");
                return None;
            }
        };
        let db = db::connect(&url).await.expect("test database");
        let rag = file_origins.as_ref().map(|_| {
            crate::rag::Rag::new(
                crate::rag::RagConfig {
                    data_dir: std::env::temp_dir()
                        .join(format!("harness-mcp-files-{}", db::new_id())),
                    max_upload_bytes: 1024 * 1024,
                    top_k: 4,
                    full_context_chars: 2000,
                    chunk_chars: 300,
                    chunk_overlap: 40,
                },
                crate::rag::Embedder::hashing(),
                db.clone(),
            )
        });
        let manager = Manager {
            files: files::Policy {
                enabled: file_origins.is_some(),
                loopback_origins: file_origins.unwrap_or_default(),
            },
            ..Default::default()
        };
        let cfg = Config {
            bind: "127.0.0.1:0".parse().unwrap(),
            database_url: url,
            engine_base_url: engine_base.into(),
            engine_key_file: None,
            engine_api_key: None,
            default_model: Some("unused".into()),
            access: None,
            tailscale: None,
            max_concurrent_runs: 1,
            title_model: None,
            session_days: 1,
            searxng_url: None,
            tools_enabled: true,
            provisioner_config: None,
            control_listen: None,
            sandbox_users: "none".into(),
            web_dir: (std::env::var("HARNESS_MCP_CLIENT_QA").as_deref() == Ok("1"))
                .then(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web")),
        };
        let settings = SandboxSettings {
            egress_listen: None,
            egress_mode: harness_egress::Mode::Allowlist,
            egress_ports: vec![443],
            egress_user_rules: false,
            egress_proxy_url: String::new(),
            egress_log_days: 1,
            secrets_key_file: None,
            mcp_enabled: true,
            context_tokens: 200_000,
            compact_at: 0.5,
            compact_model: "unused".into(),
        };
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let autonomy = crate::autonomy::Hub::new(&db).await.unwrap();
        let mut learning = crate::learning::Hub::default();
        learning.cfg.enabled = true;
        learning.cfg.review_every_turns = 0;
        learning.cfg.review_every_tool_steps = 0;
        let st = AppState(Arc::new(crate::Inner {
            engine: crate::engine::Engine::new(&cfg).unwrap(),
            cfg,
            db,
            http: http.clone(),
            access: None,
            tailscale: None,
            login_throttle: Default::default(),
            runs: Default::default(),
            engine_slots: crate::engine_sched::Scheduler::new(1),
            learning,
            advisor: Default::default(),
            captures: Default::default(),
            autonomy,
            rag,
            google: None,
            apple: None,
            sandboxes: None,
            sbx: SandboxExt {
                settings,
                sealer: None,
                egress: None,
                mcp: manager,
            },
            events: Default::default(),
            approvals: Default::default(),
            agents: Default::default(),
        }));
        async fn user(st: &AppState, role: &str) -> (Uuid, String) {
            let user = accounts::create_user(
                &st.db,
                &format!("mcp-{}@example.test", db::new_id()),
                "MCP test",
                role,
                None,
            )
            .await
            .unwrap();
            let (token, _) = accounts::create_session(&st.db, user.id, "MCP test", 1)
                .await
                .unwrap();
            (user.id, token)
        }
        let (owner, token) = user(&st, "user").await;
        let (other, other_token) = user(&st, "user").await;
        let (admin, admin_token) = user(&st, "admin").await;
        let mut tx = db::tenant_tx(&st.db, owner).await.unwrap();
        let conversation = crate::store::create_conversation(&mut tx, owner, None, "mock", None).await.unwrap().id;
        tx.commit().await.unwrap();
        st.sbx.mcp.tasks.restrict_recovery_to(owner);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let router = crate::api::router(st.clone());
        let app = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        Some(Self {
            st,
            owner,
            conversation,
            other,
            admin,
            token,
            other_token,
            admin_token,
            base,
            http,
            app,
            _fixtures: fixtures,
        })
    }

    async fn request(
        &self,
        token: &str,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = self
            .http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(token);
        if let Some(body) = body {
            req = req.json(&body);
        }
        let res = req.send().await.unwrap();
        let status = res.status();
        let bytes = res.bytes().await.unwrap();
        let json = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("API JSON")
        };
        (status, json)
    }

    async fn server(&self, endpoint: &str, global: bool) -> ServerRow {
        let mut tx = db::system_tx(&self.st.db).await.unwrap();
        let row = sqlx::query_as(&format!("INSERT INTO mcp_servers (id, owner_id, name, transport, url, created_by, tools) VALUES ($1,$2,$3,'http',$4,$5,'[]') RETURNING {SERVER_COLS}"))
            .bind(db::new_id()).bind((!global).then_some(self.owner)).bind(format!("m{}", db::new_id().simple()).chars().take(32).collect::<String>())
            .bind(endpoint).bind(self.admin).fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        row
    }

    fn call_context(&self) -> CallContext {
        CallContext {
            owner: self.owner,
            run_id: db::new_id(),
            conversation_id: self.conversation,
            cancel: CancellationToken::new(),
        }
    }

    async fn seed_task(&self, server: &ServerRow, ctx: &CallContext, ttl: i64) -> tasks::TaskRow {
        let id = db::new_id();
        let mut tx = db::tenant_tx(&self.st.db, self.owner).await.unwrap();
        sqlx::query("INSERT INTO mcp_tasks (id,owner_id,server_id,server_name,run_id,conversation_id,provider_task_id,tool_name,status,expires_at) VALUES ($1,$2,$3,$4,$5,$6,$7,'echo','working',now()+make_interval(secs=>$8))")
            .bind(id).bind(self.owner).bind(server.id).bind(&server.name).bind(ctx.run_id).bind(ctx.conversation_id).bind(id.to_string()).bind(ttl as f64)
            .execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        tasks::get(&self.st, self.owner, id).await.unwrap()
    }

    async fn cleanup(&self) {
        self.st.sbx.mcp.stop_calls_owner(self.owner);
        tasks::stop_owner(&self.st, self.owner).await;
        let mut tx = db::system_tx(&self.st.db).await.unwrap();
        sqlx::query("DELETE FROM mcp_servers WHERE created_by = $1")
            .bind(self.admin)
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("DELETE FROM users WHERE id = ANY($1)")
            .bind(vec![self.owner, self.other, self.admin])
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        if let Some(rag) = &self.st.rag {
            let _ = tokio::fs::remove_dir_all(&rag.cfg.data_dir).await;
        }
    }
}

#[path = "file_tests.rs"]
mod file_tests;

struct Mock {
    mode: &'static str,
    calls: Mutex<Vec<Value>>,
    cancelled: AtomicBool,
    cancellation_polls: AtomicUsize,
    updated: AtomicBool,
    created: String,
    callbacks: Mutex<HashMap<String, tokio::sync::oneshot::Sender<Value>>>,
}

struct MockServer {
    base: String,
    state: Arc<Mock>,
    handle: tokio::task::JoinHandle<()>,
}
impl Drop for MockServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl MockServer {
    async fn start(mode: &'static str) -> Self {
        let state = Arc::new(Mock {
            mode,
            calls: Default::default(),
            cancelled: AtomicBool::new(false),
            cancellation_polls: AtomicUsize::new(0),
            updated: AtomicBool::new(false),
            created: Utc::now().to_rfc3339(),
            callbacks: Default::default(),
        });
        let app = Router::new()
            .route(
                "/",
                post(mock_request)
                    .get(|| async { StatusCode::METHOD_NOT_ALLOWED })
                    .delete(|| async { StatusCode::OK }),
            )
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            base,
            state,
            handle,
        }
    }
    fn count(&self, method: &str) -> usize {
        self.state
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|v| v["method"] == method)
            .count()
    }
}

fn form_request() -> Value {
    json!({"method":"elicitation/create","params":{"mode":"form","message":"Confirm this test action","requestedSchema":{"type":"object","properties":{"confirm":{"type":"boolean","default":false}},"required":["confirm"]}}})
}

async fn mock_request(State(mock): State<Arc<Mock>>, Json(request): Json<Value>) -> Response {
    mock.calls.lock().unwrap().push(request.clone());
    let Some(id) = request.get("id") else {
        return StatusCode::ACCEPTED.into_response();
    };
    let method = request["method"].as_str().unwrap_or_default();
    if method.is_empty() {
        if let Some(sender) = id
            .as_str()
            .and_then(|id| mock.callbacks.lock().unwrap().remove(id))
        {
            let _ = sender.send(request.clone());
        }
        return StatusCode::ACCEPTED.into_response();
    }
    if method == "tools/call" && mock.mode == "callback" {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let callback = db::new_id().to_string();
        mock.callbacks
            .lock()
            .unwrap()
            .insert(callback.clone(), sender);
        let mut elicitation = form_request();
        elicitation["jsonrpc"] = json!("2.0");
        elicitation["id"] = json!(callback);
        let id = id.clone();
        let events = async_stream::stream! {
            yield Ok::<_,std::convert::Infallible>(axum::response::sse::Event::default().event("message").data(elicitation.to_string()));
            if receiver.await.is_ok() {
                yield Ok(axum::response::sse::Event::default().event("message").data(json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":"callback complete"}]}}).to_string()));
            }
        };
        return axum::response::Sse::new(events).into_response();
    }
    let mut task = json!({"taskId":"provider-task","status":"working","createdAt":mock.created,"lastUpdatedAt":Utc::now().to_rfc3339(),"ttlMs":60000,"pollIntervalMs":1000});
    if mock.mode == "task_expiry" || mock.mode.starts_with("task_hanging") {
        task["ttlMs"] = json!(2000);
    }
    let result = match method {
        "server/discover" => return Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"legacy test peer"}})).into_response(),
        "initialize" => {
            let mut info = json!({"protocolVersion":"2025-11-25","capabilities":{"tools":{},"extensions":{"io.modelcontextprotocol/tasks":{}}},"serverInfo":{"name":"fixture","version":"1"}});
            if mock.mode.starts_with("task") || matches!(mock.mode,"skills" | "tampered") { info["protocolVersion"] = json!("2026-07-28"); }
            if matches!(mock.mode,"skills" | "tampered") { info["capabilities"]["extensions"]["io.modelcontextprotocol/skills"] = json!({}); }
            info
        }
        "tools/list" => json!({"tools":[{"name":"echo","description":"Test tool","inputSchema":{"type":"object"}}]}),
        "tools/call" if mock.mode == "uncertain" => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        "tools/call" if mock.mode.starts_with("task") => { task["resultType"] = json!("task"); task },
        "tools/call" if mock.mode == "input" && request["params"]["inputResponses"].is_null() => json!({"resultType":"input_required","requestState":"opaque-state","inputRequests":{"confirm":form_request()}}),
        "tools/call" => json!({"content":[{"type":"text","text":"done"}],"isError":false}),
        "tasks/get" => {
            task["taskId"] = request["params"]["taskId"].clone();
            if mock.cancelled.load(Ordering::Relaxed) {
                if mock.cancellation_polls.fetch_add(1,Ordering::Relaxed)>0 { task["status"] = json!("cancelled"); }
            }
            else if mock.mode == "task_large" {
                task["status"] = json!("completed"); task["result"] = json!({"content":[{"type":"text","text":"x".repeat(70_000)}]});
            }
            else if mock.updated.load(Ordering::Relaxed) {
                task["status"] = json!("completed");
                task["result"] = json!({"content":[{"type":"text","text":"completed"}]});
            } else if matches!(mock.mode,"task_input" | "task_expiry" | "task_hanging_update") {
                task["status"] = json!("input_required"); task["inputRequests"] = json!({"confirm":form_request()});
            }
            task["resultType"] = json!("complete"); task
        }
        "tasks/cancel" if mock.mode == "task_hanging_cancel" => std::future::pending::<Value>().await,
        "tasks/update" if mock.mode == "task_hanging_update" => std::future::pending::<Value>().await,
        "tasks/cancel" => { mock.cancelled.store(true,Ordering::Relaxed); json!({"resultType":"complete"}) }
        "tasks/update" => { mock.updated.store(true,Ordering::Relaxed); json!({"resultType":"complete"}) }
        "skills/list" => json!({"skills":[test_skill()]}),
        "skills/get" => json!({"skill":test_skill()}),
        "resources/read" => json!({"contents":[{"uri":"skill://fixture/demo/SKILL.md","mimeType":"text/markdown","text":if mock.mode == "tampered" {"tampered"} else {"expected"}}]}),
        _ => return Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"unsupported test method"}})).into_response(),
    };
    Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response()
}

fn test_skill() -> rmcp::model::Skill {
    use rmcp::model::{Skill, SkillFrontmatter, SkillResource, SkillResources};
    let uri = "skill://fixture/demo/SKILL.md";
    Skill::new(
        uri,
        SkillFrontmatter::new("demo", "Fixture skill"),
        SkillResources::Files(vec![SkillResource::from_bytes(uri, b"expected")]),
    )
}

fn tool_set(server: &ServerRow) -> RunTools {
    let mut tools = RunTools::default();
    tools.routes.insert(
        "echo".into(),
        Route {
            server: server.clone(),
            tool: "echo".into(),
            schema: json!({"type":"object"}),
        },
    );
    tools
}

async fn pending_for(f: &Fixture, run_id: Uuid) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (_, list) = f
                .request(&f.token, reqwest::Method::GET, "/v1/mcp/elicitations", None)
                .await;
            if let Some(row) = list["data"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["run_id"] == run_id.to_string())
            {
                return row.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("pending human input")
}

#[tokio::test]
async fn routed_owner_isolation_and_legacy_configuration_redaction() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let mock = MockServer::start("complete").await;
    let global = f
        .server(&format!("{}?token=SENTINEL", mock.base), true)
        .await;
    let private = f.server(&mock.base, false).await;
    let command = f.server(&mock.base, true).await;
    let mut tx = db::system_tx(&f.st.db).await.unwrap();
    sqlx::query("UPDATE mcp_servers SET transport='stdio',url=NULL,command='fixture --key SENTINEL_CMD' WHERE id=$1")
        .bind(command.id).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let (_, body) = f
        .request(&f.token, reqwest::Method::GET, "/v1/mcp/servers", None)
        .await;
    let global_view = body["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == global.id.to_string())
        .unwrap();
    assert!(global_view["url"].is_null() && global_view["command"].is_null());
    assert!(!global_view.to_string().contains("SENTINEL"));
    assert!(!body.to_string().contains("SENTINEL_CMD"));
    assert_eq!(f.request(&f.admin_token,reqwest::Method::POST,"/v1/mcp/servers",Some(json!({"name":"rejected","transport":"http","url":"https://user:password@example.test/mcp"}))).await.0,StatusCode::BAD_REQUEST);
    let (_, admin) = f
        .request(
            &f.admin_token,
            reqwest::Method::GET,
            "/v1/mcp/servers",
            None,
        )
        .await;
    assert!(admin.to_string().contains("SENTINEL"));
    assert!(admin.to_string().contains("SENTINEL_CMD"));
    let (status, refreshed) = f
        .request(
            &f.token,
            reqwest::Method::POST,
            &format!("/v1/mcp/servers/{}/refresh", global.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!refreshed.to_string().contains("SENTINEL"));
    let (status, skills) = f
        .request(
            &f.token,
            reqwest::Method::GET,
            &format!("/v1/mcp/servers/{}/skills", global.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(skills["supported"], false);
    assert!(skills["origin"].get("url").is_none() && skills["origin"].get("command").is_none());
    for suffix in ["skills", "skills/read?uri=skill%3A%2F%2Fexample"] {
        assert_eq!(
            f.request(
                &f.other_token,
                reqwest::Method::GET,
                &format!("/v1/mcp/servers/{}/{suffix}", private.id),
                None
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
    }
    let task = f.seed_task(&private, &f.call_context(), 60).await;
    for suffix in ["", "/result"] {
        assert_eq!(
            f.request(
                &f.other_token,
                reqwest::Method::GET,
                &format!("/v1/mcp/tasks/{}{suffix}", task.id),
                None
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
    }
    assert_eq!(
        f.request(
            &f.other_token,
            reqwest::Method::POST,
            &format!("/v1/mcp/tasks/{}/cancel", task.id),
            None
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        f.request("invalid", reqwest::Method::GET, "/v1/mcp/tasks", None)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    sqlx::query("UPDATE users SET must_change_password=true WHERE id=$1")
        .bind(f.owner)
        .execute(&f.st.db)
        .await
        .unwrap();
    for path in ["/v1/mcp/tasks", "/v1/mcp/elicitations"] {
        let (status, body) = f.request(&f.token, reqwest::Method::GET, path, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"]["code"], "password_change_required");
    }
    f.cleanup().await;
}

#[tokio::test]
async fn calls_keep_human_input_scoped_and_never_replay_uncertain_execution() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let peer = MockServer::start("input").await;
    let server = f.server(&peer.base, true).await;
    let (a, b) = (f.call_context(), f.call_context());
    let invoke = |ctx: CallContext| {
        let st = f.st.clone();
        let tools = tool_set(&server);
        tokio::spawn(async move { call(&st, &ctx, &tools, "echo", "{}").await })
    };
    let (ha, hb) = (invoke(a.clone()), invoke(b.clone()));
    let (qa, qb) = (
        pending_for(&f, a.run_id).await,
        pending_for(&f, b.run_id).await,
    );
    assert_ne!(qa["elicitation_id"], qb["elicitation_id"]);
    let path = |q: &Value| {
        format!(
            "/v1/mcp/elicitations/{}/answer",
            q["elicitation_id"].as_str().unwrap()
        )
    };
    assert_eq!(
        f.request(
            &f.other_token,
            reqwest::Method::POST,
            &path(&qa),
            Some(json!({"action":"accept","content":{"confirm":true}}))
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        f.request(
            &f.token,
            reqwest::Method::POST,
            &path(&qa),
            Some(json!({"action":"accept","content":{"confirm":"true"}}))
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        f.request(
            &f.token,
            reqwest::Method::POST,
            &path(&qa),
            Some(json!({"action":"accept","content":{"confirm":false}}))
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(ha.await.unwrap().unwrap().text, "done");
    assert!(!hb.is_finished());
    assert_eq!(
        f.request(
            &f.token,
            reqwest::Method::POST,
            &path(&qa),
            Some(json!({"action":"decline"}))
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        f.request(
            &f.token,
            reqwest::Method::POST,
            &path(&qb),
            Some(json!({"action":"decline"}))
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    hb.await.unwrap().unwrap();
    let requests = peer.state.calls.lock().unwrap().clone();
    for request in requests
        .iter()
        .filter(|request| !request["params"]["inputResponses"].is_null())
    {
        assert_eq!(request["params"]["requestState"], "opaque-state");
    }
    let peer = MockServer::start("uncertain").await;
    let server = f.server(&peer.base, true).await;
    let error = call(&f.st, &f.call_context(), &tool_set(&server), "echo", "{}")
        .await
        .err()
        .unwrap();
    assert!(error.to_string().contains("may have executed"));
    assert_eq!(peer.count("tools/call"), 1);
    f.cleanup().await;
}

#[tokio::test]
async fn task_cancellation_reconciles_and_task_input_completes() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    for mode in ["task_cancel", "task_input"] {
        let peer = MockServer::start(mode).await;
        let server = f.server(&peer.base, true).await;
        let ctx = f.call_context();
        let out = call(&f.st, &ctx, &tool_set(&server), "echo", "{}")
            .await
            .unwrap();
        let id: Uuid = serde_json::from_str::<Value>(&out.text).unwrap()["mcp_task"]["id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        if mode == "task_cancel" {
            let (status, row) = f
                .request(
                    &f.token,
                    reqwest::Method::POST,
                    &format!("/v1/mcp/tasks/{id}/cancel"),
                    None,
                )
                .await;
            assert_eq!(status, StatusCode::ACCEPTED);
            assert_eq!(row["status"], "cancel_requested");
            tokio::time::timeout(Duration::from_secs(3), async {
                while peer.state.cancellation_polls.load(Ordering::Relaxed) == 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(
                f.request(
                    &f.token,
                    reqwest::Method::GET,
                    &format!("/v1/mcp/tasks/{id}"),
                    None
                )
                .await
                .1["status"],
                "cancel_requested"
            );
        } else {
            let q = pending_for(&f, ctx.run_id).await;
            assert_eq!(
                f.request(
                    &f.token,
                    reqwest::Method::POST,
                    &format!(
                        "/v1/mcp/elicitations/{}/answer",
                        q["elicitation_id"].as_str().unwrap()
                    ),
                    Some(json!({"action":"accept","content":{"confirm":false}}))
                )
                .await
                .0,
                StatusCode::NO_CONTENT
            );
        }
        let expected = if mode == "task_cancel" {
            "cancelled"
        } else {
            "completed"
        };
        tokio::time::timeout(Duration::from_secs(6), async {
            loop {
                let (_, row) = f
                    .request(
                        &f.token,
                        reqwest::Method::GET,
                        &format!("/v1/mcp/tasks/{id}"),
                        None,
                    )
                    .await;
                if row["status"] == expected {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("task reached provider terminal state");
        assert_eq!(peer.count("tools/call"), 1);
        assert!(peer.count("tasks/get") < 10, "polls must stay paced");
        assert_eq!(
            f.request(
                &f.token,
                reqwest::Method::POST,
                &format!("/v1/mcp/tasks/{id}/cancel"),
                None
            )
            .await
            .0,
            StatusCode::CONFLICT
        );
    }
    f.cleanup().await;
}

async fn task_status(f: &Fixture, id: Uuid, expected: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let (status, row) = f
                .request(
                    &f.token,
                    reqwest::Method::GET,
                    &format!("/v1/mcp/tasks/{id}"),
                    None,
                )
                .await;
            assert_eq!(status, StatusCode::OK);
            if row["status"] == expected {
                return row;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("task status deadline")
}

fn ask(
    f: &Fixture,
    server: &ServerRow,
    ctx: &CallContext,
    task: Option<Uuid>,
    key: &str,
) -> tokio::task::JoinHandle<ElicitResult> {
    let (st, server, ctx, key) = (f.st.clone(), server.clone(), ctx.clone(), key.to_owned());
    tokio::spawn(async move {
        elicitation::ask(
            &st,
            &ctx,
            &server,
            task,
            key,
            serde_json::from_value(form_request()["params"].clone()).unwrap(),
        )
        .await
    })
}

#[tokio::test]
async fn skill_routes_verify_content_and_redact_origins() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    for mode in ["skills", "tampered"] {
        let peer = MockServer::start(mode).await;
        let server = f
            .server(&format!("{}?token=SENTINEL", peer.base), true)
            .await;
        let (status, list) = f
            .request(
                &f.token,
                reqwest::Method::GET,
                &format!("/v1/mcp/servers/{}/skills?limit=1", server.id),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(list["data"][0]["name"], "demo");
        assert_eq!(list["untrusted"], true);
        assert!(!list.to_string().contains("SENTINEL"));
        let (status, read) = f
            .request(
                &f.token,
                reqwest::Method::GET,
                &format!(
                    "/v1/mcp/servers/{}/skills/read?uri=skill%3A%2F%2Ffixture%2Fdemo%2FSKILL.md",
                    server.id
                ),
                None,
            )
            .await;
        assert!(!read.to_string().contains("SENTINEL"));
        if mode == "skills" {
            assert_eq!(status, StatusCode::OK);
            assert_eq!(read["content"], "expected");
            assert_eq!(read["untrusted"], true);
            assert_eq!(read["authority"], "external_untrusted_guidance");
        } else {
            assert_eq!(status, StatusCode::BAD_GATEWAY);
        }
    }
    f.cleanup().await;
}

#[tokio::test]
async fn task_expiry_bounds_human_wait_and_large_result_is_explicitly_truncated() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    for mode in ["task_expiry", "task_large"] {
        let peer = MockServer::start(mode).await;
        let server = f.server(&peer.base, true).await;
        let ctx = f.call_context();
        let out = call(&f.st, &ctx, &tool_set(&server), "echo", "{}")
            .await
            .unwrap();
        let id = serde_json::from_str::<Value>(&out.text).unwrap()["mcp_task"]["id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        if mode == "task_expiry" {
            let q = pending_for(&f, ctx.run_id).await;
            task_status(&f, id, "expired").await;
            let path = format!(
                "/v1/mcp/elicitations/{}",
                q["elicitation_id"].as_str().unwrap()
            );
            let (status, detail) = f.request(&f.token, reqwest::Method::GET, &path, None).await;
            assert_eq!(status, StatusCode::OK);
            assert_ne!(detail["status"], "pending");
            assert_eq!(
                f.request(&f.other_token, reqwest::Method::GET, &path, None)
                    .await
                    .0,
                StatusCode::NOT_FOUND
            );
            assert_eq!(
                f.request(
                    &f.token,
                    reqwest::Method::POST,
                    &format!("{path}/answer"),
                    Some(json!({"action":"accept","content":{"confirm":false}}))
                )
                .await
                .0,
                StatusCode::CONFLICT
            );
            assert_eq!(peer.count("tasks/update"), 0);
        } else {
            task_status(&f, id, "completed").await;
            let (status, result) = f
                .request(
                    &f.token,
                    reqwest::Method::GET,
                    &format!("/v1/mcp/tasks/{id}/result"),
                    None,
                )
                .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(result["result_truncated"], true);
            assert!(result["result"].is_null());
            let preview = result["result_preview"].as_str().unwrap();
            assert!(preview.chars().count() <= 4020 && preview.ends_with("[truncated]"));
        }
    }
    f.cleanup().await;
}

#[tokio::test]
async fn dropped_caller_and_persisted_answers_have_single_durable_outcome() {
    use rmcp::model::ElicitationAction;
    let Some(f) = Fixture::new().await else {
        return;
    };
    let peer = MockServer::start("complete").await;
    let server = f.server(&peer.base, false).await;
    let ctx = f.call_context();
    let handle = ask(&f, &server, &ctx, None, "drop");
    let q = pending_for(&f, ctx.run_id).await;
    handle.abort();
    let _ = handle.await;
    let path = format!(
        "/v1/mcp/elicitations/{}",
        q["elicitation_id"].as_str().unwrap()
    );
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if f.request(&f.token, reqwest::Method::GET, &path, None)
                .await
                .1["status"]
                == "cancelled"
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let ctx = f.call_context();
    let task = f.seed_task(&server, &ctx, 60).await;
    let (committed, resume) = f.st.sbx.mcp.elicit.pause_next_registration();
    let handle = ask(&f, &server, &ctx, Some(task.id), "persisted");
    let committed_id = tokio::time::timeout(Duration::from_secs(3), committed)
        .await
        .unwrap()
        .unwrap();
    let q = pending_for(&f, ctx.run_id).await;
    assert_eq!(q["elicitation_id"], committed_id.to_string());
    let path = format!(
        "/v1/mcp/elicitations/{}/answer",
        q["elicitation_id"].as_str().unwrap()
    );
    let body = Some(json!({"action":"accept","content":{"confirm":false}}));
    let (a, b) = tokio::join!(
        f.request(&f.token, reqwest::Method::POST, &path, body.clone()),
        f.request(&f.token, reqwest::Method::POST, &path, body)
    );
    assert!(
        (a.0 == StatusCode::NO_CONTENT && b.0 == StatusCode::CONFLICT)
            || (b.0 == StatusCode::NO_CONTENT && a.0 == StatusCode::CONFLICT)
    );
    resume.send(()).unwrap();
    assert_eq!(handle.await.unwrap().action, ElicitationAction::Accept);
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        ask(&f, &server, &ctx, Some(task.id), "persisted"),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.content, Some(json!({"confirm":false})));
    assert!(
        elicitation::existing_response(&f.st, f.other, task.id, "persisted")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        elicitation::existing_response(&f.st, f.owner, task.id, "persisted")
            .await
            .unwrap()
            .unwrap()
            .action,
        ElicitationAction::Accept
    );
    let mut changed = form_request()["params"].clone();
    changed["message"] = json!("A different action");
    let result = elicitation::ask(
        &f.st,
        &ctx,
        &server,
        Some(task.id),
        "persisted".into(),
        serde_json::from_value(changed).unwrap(),
    )
    .await;
    assert_eq!(result.action, ElicitationAction::Cancel);
    assert!(
        f.request(&f.token, reqwest::Method::GET, "/v1/mcp/elicitations", None)
            .await
            .1["data"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    f.cleanup().await;
}

#[tokio::test]
async fn concurrent_admission_never_exceeds_owner_pending_cap() {
    use rmcp::model::ElicitationAction;
    let Some(f) = Fixture::new().await else {
        return;
    };
    let peer = MockServer::start("complete").await;
    let server = f.server(&peer.base, false).await;
    let handles: Vec<_> = (0..40)
        .map(|i| {
            ask(
                &f,
                &server,
                &f.call_context(),
                None,
                &format!("request-{i}"),
            )
        })
        .collect();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if handles.iter().filter(|h| h.is_finished()).count() == 8 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("eight over-cap requests declined");
    let (_, list) = f
        .request(&f.token, reqwest::Method::GET, "/v1/mcp/elicitations", None)
        .await;
    assert_eq!(list["data"].as_array().unwrap().len(), 32);
    assert!(
        f.request(
            &f.other_token,
            reqwest::Method::GET,
            "/v1/mcp/elicitations",
            None
        )
        .await
        .1["data"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    for q in list["data"].as_array().unwrap() {
        assert_eq!(
            f.request(
                &f.token,
                reqwest::Method::POST,
                &format!(
                    "/v1/mcp/elicitations/{}/answer",
                    q["elicitation_id"].as_str().unwrap()
                ),
                Some(json!({"action":"decline"}))
            )
            .await
            .0,
            StatusCode::NO_CONTENT
        );
    }
    let mut cancelled = 0;
    for handle in handles {
        if handle.await.unwrap().action == ElicitationAction::Cancel {
            cancelled += 1;
        }
    }
    assert_eq!(cancelled, 8);
    f.cleanup().await;
}

#[tokio::test]
async fn recovery_pages_beyond_one_thousand_and_never_replays_creation() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let peer = MockServer::start("task_cancel").await;
    let server = f.server(&peer.base, false).await;
    let ctx = f.call_context();
    let ids: Vec<Uuid> = (0..1001).map(|_| db::new_id()).collect();
    let mut tx = db::tenant_tx(&f.st.db, f.owner).await.unwrap();
    sqlx::query("INSERT INTO mcp_tasks (id,owner_id,server_id,server_name,run_id,conversation_id,provider_task_id,tool_name,status,expires_at) SELECT id,$2,$3,$4,$5,$6,id::text,'echo','working',now()-interval '1 second' FROM unnest($1::uuid[]) id")
        .bind(&ids).bind(f.owner).bind(server.id).bind(&server.name).bind(ctx.run_id).bind(ctx.conversation_id).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let (mut after, mut count) = (None, 0);
    loop {
        let page = tasks::recovery_page(&f.st, after).await.unwrap();
        if page.is_empty() {
            break;
        }
        assert!(page.len() <= 64);
        assert!(page.iter().all(|r| r.owner_id == f.owner));
        count += page.len();
        after = page.last().map(|r| r.id);
    }
    assert_eq!(count, 1001);
    let (_, first) = f
        .request(
            &f.token,
            reqwest::Method::GET,
            "/v1/mcp/tasks?limit=10",
            None,
        )
        .await;
    let cursor = &first["next_cursor"];
    let params = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("limit", "10")
        .append_pair("before", cursor["before"].as_str().unwrap())
        .append_pair("before_id", cursor["before_id"].as_str().unwrap())
        .finish();
    let (_, second) = f
        .request(
            &f.token,
            reqwest::Method::GET,
            &format!("/v1/mcp/tasks?{params}"),
            None,
        )
        .await;
    assert_eq!(first["data"].as_array().unwrap().len(), 10);
    assert_eq!(second["data"].as_array().unwrap().len(), 10);
    assert!(second["data"].as_array().unwrap().iter().all(|r| {
        !first["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["id"] == r["id"])
    }));
    let mut tx = db::tenant_tx(&f.st.db, f.owner).await.unwrap();
    sqlx::query("UPDATE mcp_tasks SET status='expired' WHERE id=ANY($1)")
        .bind(&ids)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let task = f.seed_task(&server, &ctx, 60).await;
    tasks::request_cancel(&f.st, f.owner, task.id)
        .await
        .unwrap();
    tasks::recover(f.st.clone()).await;
    task_status(&f, task.id, "cancelled").await;
    assert_eq!(peer.count("tools/call"), 0);
    assert_eq!(peer.count("tasks/cancel"), 1);
    f.cleanup().await;
}

#[tokio::test]
async fn sandbox_revocation_preserves_http_tasks() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let peer = MockServer::start("complete").await;
    let http = f.server(&peer.base, false).await;
    let mut stdio = f.server(&peer.base, false).await;
    let mut tx = db::tenant_tx(&f.st.db, f.owner).await.unwrap();
    sqlx::query("UPDATE mcp_servers SET transport='stdio',url=NULL,command='fixture' WHERE id=$1")
        .bind(stdio.id)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    stdio.transport = "stdio".into();
    let http_task = f.seed_task(&http, &f.call_context(), 60).await;
    let stdio_task = f.seed_task(&stdio, &f.call_context(), 60).await;
    assert_eq!(
        f.request(
            &f.admin_token,
            reqwest::Method::PUT,
            &format!("/v1/admin/users/{}/sandbox", f.owner),
            Some(json!({"enabled":false}))
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        tasks::get(&f.st, f.owner, http_task.id)
            .await
            .unwrap()
            .status,
        "working"
    );
    assert_eq!(
        tasks::get(&f.st, f.owner, stdio_task.id)
            .await
            .unwrap()
            .status,
        "unknown"
    );
    f.cleanup().await;
}

#[tokio::test]
async fn server_callbacks_keep_call_identity_and_connector_revocation_interrupts_waits() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let peer = MockServer::start("callback").await;
    let server = f.server(&peer.base, true).await;
    let invoke = |ctx: CallContext| {
        let st = f.st.clone();
        let tools = tool_set(&server);
        tokio::spawn(async move { call(&st, &ctx, &tools, "echo", "{}").await })
    };
    let (a, b) = (f.call_context(), f.call_context());
    let (ha, hb) = (invoke(a.clone()), invoke(b.clone()));
    let (qa, qb) = (
        pending_for(&f, a.run_id).await,
        pending_for(&f, b.run_id).await,
    );
    assert_ne!(qa["request_key"], qb["request_key"]);
    assert_eq!(
        f.request(
            &f.token,
            reqwest::Method::POST,
            &format!(
                "/v1/mcp/elicitations/{}/answer",
                qa["elicitation_id"].as_str().unwrap()
            ),
            Some(json!({"action":"accept","content":{"confirm":false}}))
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), ha)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .text,
        "callback complete"
    );
    assert!(!hb.is_finished());
    assert_eq!(
        f.request(
            &f.admin_token,
            reqwest::Method::PATCH,
            &format!("/v1/mcp/servers/{}", server.id),
            Some(json!({"enabled":false}))
        )
        .await
        .0,
        StatusCode::OK
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(3), hb)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    assert_eq!(
        f.request(
            &f.token,
            reqwest::Method::GET,
            &format!(
                "/v1/mcp/elicitations/{}",
                qb["elicitation_id"].as_str().unwrap()
            ),
            None
        )
        .await
        .1["status"],
        "cancelled"
    );
    let count = peer.count("tools/call");
    assert!(
        call(&f.st, &f.call_context(), &tool_set(&server), "echo", "{}")
            .await
            .is_err()
    );
    assert_eq!(peer.count("tools/call"), count);
    f.cleanup().await;
}

#[tokio::test]
async fn model_read_tools_keep_owner_scope_and_external_authority() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let peer = MockServer::start("skills").await;
    let server = f
        .server(&format!("{}?token=SENTINEL", peer.base), true)
        .await;
    let ctx = f.call_context();
    let task = f.seed_task(&server, &ctx, 60).await;
    let registry = run_tools(&f.st, f.owner, false, f.conversation).await;
    assert!(!registry.handles("mcp_answer_elicitation"));
    assert!(!registry.handles("mcp_cancel_task"));
    for (name, args) in [
        ("mcp_list_servers", json!({})),
        ("mcp_list_skills", json!({"server_id":server.id})),
        (
            "mcp_read_skill",
            json!({"server_id":server.id,"uri":"skill://fixture/demo/SKILL.md"}),
        ),
        ("mcp_list_tasks", json!({"limit":1})),
        ("mcp_read_task", json!({"id":task.id})),
    ] {
        assert!(registry.handles(name));
        let result = call(&f.st, &ctx, &registry, name, &args.to_string())
            .await
            .unwrap();
        assert!(!result.text.contains("SENTINEL"));
        let result: Value = serde_json::from_str(&result.text).unwrap();
        assert_eq!(result["untrusted"], true);
        assert_eq!(result["authority"], "external_untrusted_guidance");
    }
    let other = CallContext {
        owner: f.other,
        ..ctx.clone()
    };
    assert!(
        call(
            &f.st,
            &other,
            &registry,
            "mcp_read_task",
            &json!({"id":task.id}).to_string()
        )
        .await
        .is_err()
    );
    ctx.cancel.cancel();
    assert!(
        call(&f.st, &ctx, &registry, "mcp_list_servers", "{}")
            .await
            .is_err()
    );
    f.cleanup().await;
}

#[tokio::test]
async fn absolute_task_lifetime_interrupts_hung_update_and_cancel() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    for mode in ["task_hanging_update", "task_hanging_cancel"] {
        let peer = MockServer::start(mode).await;
        let server = f.server(&peer.base, false).await;
        let ctx = f.call_context();
        let out = call(&f.st, &ctx, &tool_set(&server), "echo", "{}")
            .await
            .unwrap();
        let id = serde_json::from_str::<Value>(&out.text).unwrap()["mcp_task"]["id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        if mode == "task_hanging_update" {
            let q = pending_for(&f, ctx.run_id).await;
            assert_eq!(
                f.request(
                    &f.token,
                    reqwest::Method::POST,
                    &format!(
                        "/v1/mcp/elicitations/{}/answer",
                        q["elicitation_id"].as_str().unwrap()
                    ),
                    Some(json!({"action":"accept","content":{"confirm":false}}))
                )
                .await
                .0,
                StatusCode::NO_CONTENT
            );
        } else {
            assert_eq!(
                f.request(
                    &f.token,
                    reqwest::Method::POST,
                    &format!("/v1/mcp/tasks/{id}/cancel"),
                    None
                )
                .await
                .0,
                StatusCode::ACCEPTED
            );
        }
        task_status(&f, id, "expired").await;
        assert_eq!(peer.count("tools/call"), 1);
        assert_eq!(
            peer.count(if mode == "task_hanging_update" {
                "tasks/update"
            } else {
                "tasks/cancel"
            }),
            1
        );
    }
    f.cleanup().await;
}

#[tokio::test]
async fn integration_scope_api_and_mcp_runtime_recheck() {
    let Some(f) = Fixture::new().await else { return; };
    let peer = MockServer::start("skills").await;
    let server = f.server(&peer.base, false).await;
    let path = format!("/v1/integration-scopes/mcp/{}", server.id);
    let ctx = f.call_context();
    let registry = run_tools(&f.st, f.owner, false, f.conversation).await;
    let (status, value) = f.request(&f.token, reqwest::Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::OK); assert_eq!(value["all_projects"], true);
    assert_eq!(f.request(&f.other_token, reqwest::Method::GET, &path, None).await.0, StatusCode::NOT_FOUND);
    let mut tx = db::tenant_tx(&f.st.db, f.owner).await.unwrap();
    let project = crate::projects::create(&mut tx, f.owner, crate::projects::Create{name:"Scoped".into(),kind:"sandbox".into(),agent_session_id:None}).await.unwrap();
    tx.commit().await.unwrap();
    let selected = json!({"all_projects":false,"project_ids":[project.id]});
    assert_eq!(f.request(&f.other_token, reqwest::Method::PUT, &path, Some(selected.clone())).await.0,StatusCode::NOT_FOUND);
    assert_eq!(f.request(&f.token, reqwest::Method::PUT, &path, Some(json!({"all_projects":false,"project_ids":[db::new_id()]}))).await.0,StatusCode::BAD_REQUEST);
    assert_eq!(f.request(&f.token, reqwest::Method::PUT, &path, Some(selected)).await.0,StatusCode::OK);
    // A registry assembled before assignment changed must not bypass fresh reads.
    let args=json!({"server_id":server.id}).to_string();
    assert!(call(&f.st,&ctx,&registry,"mcp_list_skills",&args).await.is_err());
    let listed=call(&f.st,&ctx,&registry,"mcp_list_servers","{}").await.unwrap();
    assert!(!listed.text.contains(&server.id.to_string()));
    assert!(connect_for_call(&f.st,&ctx,&server).await.is_err());
    let mut tx=db::tenant_tx(&f.st.db,f.owner).await.unwrap();
    sqlx::query("UPDATE conversations SET project_id=$1 WHERE id=$2").bind(project.id).bind(f.conversation).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    assert!(call(&f.st,&ctx,&registry,"mcp_list_skills",&args).await.is_ok());
    assert_eq!(f.request(&f.token,reqwest::Method::PUT,&path,Some(json!({"all_projects":true,"project_ids":[]}))).await.0,StatusCode::OK);
    let mut tx=db::tenant_tx(&f.st.db,f.owner).await.unwrap();
    sqlx::query("UPDATE conversations SET project_id=NULL WHERE id=$1").bind(f.conversation).execute(&mut *tx).await.unwrap();tx.commit().await.unwrap();
    assert!(call(&f.st,&ctx,&registry,"mcp_list_skills",&args).await.is_ok());
    f.cleanup().await;
}
