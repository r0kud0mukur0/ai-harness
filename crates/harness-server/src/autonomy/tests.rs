//! Database tests for autonomy: row-level security on every new table, the
//! scheduler's claim, budgets, and an end-to-end job + delegate_task run
//! against a mock OpenAI-compatible engine.
//!
//! They need Postgres: set `HARNESS_TEST_DATABASE_URL` (or `DATABASE_URL`) to a
//! database the role can migrate, connecting as a role WITHOUT `BYPASSRLS`.
//! Without it they print a note and pass.

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    body::Body,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::Utc;
use futures::{StreamExt, pin_mut};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Notify;
use uuid::Uuid;

use super::{
    Outcome,
    inbox::{self, NewItem},
    store::{self as astore, NewSchedule},
    when::{Kind, When},
};
use crate::{AppState, Inner, accounts, db};

fn test_url() -> Option<String> {
    std::env::var("HARNESS_TEST_DATABASE_URL")
        .ok()
        .or_else(|| std::env::var("DATABASE_URL").ok())
        .filter(|u| !u.is_empty())
}

/// One migration run per process, shared by every test.
pub(crate) async fn pool() -> Option<PgPool> {
    static MIGRATED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    let Some(url) = test_url() else {
        eprintln!("skipping: set HARNESS_TEST_DATABASE_URL to run autonomy database tests");
        return None;
    };
    MIGRATED
        .get_or_init(|| async { db::connect(&url).await.expect("migrating test database").close().await })
        .await;
    Some(
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(8)
            .connect(&url)
            .await
            .expect("connect"),
    )
}

pub(crate) async fn user(db: &PgPool, tag: &str) -> Uuid {
    let email = format!("{tag}-{}@autonomy.test", Uuid::now_v7().simple());
    accounts::create_user(db, &email, tag, "user", None).await.expect("create user").id
}

/// Tests that claim due jobs take every due row in the database, so they run one at a time.
static CLAIMS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn when_hourly() -> When {
    When::new(Kind::Interval, "1h", "UTC", Utc::now()).unwrap()
}

async fn make_schedule(db: &PgPool, owner: Uuid, name: &str, w: &When, prompt: &str, max_tokens: Option<i32>) -> astore::Schedule {
    let mut tx = db::tenant_tx(db, owner).await.unwrap();
    let s = astore::create_schedule(
        &mut tx,
        owner,
        NewSchedule {
            name,
            when: w,
            prompt,
            model: Some("mock"),
            notify: true,
            max_steps: None,
            max_tokens,
            max_seconds: Some(60),
            created_via: "user",
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    s
}

#[tokio::test]
async fn rls_isolates_autonomy_tables() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let Some(db) = pool().await else { return };
    let (a, b) = (user(&db, "alice").await, user(&db, "bob").await);
    let s = make_schedule(&db, a, "a-job", &when_hourly(), "hello", None).await;

    let mut tx = db::tenant_tx(&db, a).await.unwrap();
    inbox::insert(
        &mut tx,
        a,
        &NewItem {
            kind: "notice",
            title: "t",
            body: "b",
            conversation_id: None,
            run_id: None,
            schedule_id: Some(s.id),
        },
    )
    .await
    .unwrap();
    astore::upsert_device(
        &mut tx,
        a,
        &format!("{:064x}", Uuid::now_v7().as_u128()),
        "sandbox",
        "com.example",
        "phone",
    )
    .await
    .unwrap();
    astore::set_paused(&mut tx, a, true).await.unwrap();
    let accounted = db::new_id();
    super::reservations::reserve(&mut tx, a, accounted, "schedule", 100).await.unwrap();
    tx.commit().await.unwrap();
    super::reservations::complete(
        &db,
        a,
        accounted,
        &Outcome {
            status: "done",
            content: String::new(),
            error: None,
            tokens: 5,
            estimated: false,
            measured_tokens: 5,
            estimated_tokens: 0,
            steps: 1,
            seconds: 1.0,
        },
    )
    .await
    .unwrap();

    // Bob sees and changes none of it.
    let mut tx = db::tenant_tx(&db, b).await.unwrap();
    assert!(astore::list_schedules(&mut tx).await.unwrap().is_empty());
    assert!(matches!(astore::get_schedule(&mut tx, s.id).await, Err(sqlx::Error::RowNotFound)));
    assert!(!astore::delete_schedule(&mut tx, s.id).await.unwrap());
    let upd = sqlx::query("UPDATE schedules SET prompt = 'pwned' WHERE id = $1")
        .bind(s.id)
        .execute(&mut *tx)
        .await
        .unwrap();
    assert_eq!(upd.rows_affected(), 0);
    assert!(inbox::list(&mut tx, false, None, 50).await.unwrap().is_empty());
    assert!(astore::list_devices(&mut tx).await.unwrap().is_empty());
    for t in [
        "schedule_runs",
        "token_ledger",
        "autonomy_settings",
        "autonomy_reservations",
        "devices",
        "inbox_items",
        "schedules",
    ] {
        let n: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM {t} WHERE owner_id = $1"))
            .bind(a)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(n, 0, "{t} leaks across tenants");
    }
    tx.commit().await.unwrap();

    // Writing a row for someone else is refused by WITH CHECK.
    let mut tx = db::tenant_tx(&db, b).await.unwrap();
    let forged = astore::create_schedule(
        &mut tx,
        a,
        NewSchedule {
            name: "x",
            when: &when_hourly(),
            prompt: "x",
            model: None,
            notify: true,
            max_steps: None,
            max_tokens: None,
            max_seconds: None,
            created_via: "user",
        },
    )
    .await;
    assert!(forged.is_err(), "inserting a schedule owned by another user must fail");
    drop(tx);

    // Outside any tenant (no harness.user_id) nothing is visible.
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM schedules WHERE id = $1")
        .bind(s.id)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(n, 0);

    // Alice sees her own; the system transaction sees everything.
    let mut tx = db::tenant_tx(&db, a).await.unwrap();
    assert_eq!(astore::list_schedules(&mut tx).await.unwrap().len(), 1);
    assert_eq!(inbox::unread_count(&mut tx).await.unwrap(), 1);
    tx.commit().await.unwrap();
    let mut sys = db::system_tx(&db).await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM schedules WHERE id = $1")
        .bind(s.id)
        .fetch_one(&mut *sys)
        .await
        .unwrap();
    assert_eq!(n, 1);
    sys.rollback().await.unwrap();
}

#[tokio::test]
async fn device_token_moves_between_accounts() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let Some(db) = pool().await else { return };
    let (a, b) = (user(&db, "dev-a").await, user(&db, "dev-b").await);
    let token = format!("{:064x}", Uuid::now_v7().as_u128());
    let mut tx = db::tenant_tx(&db, a).await.unwrap();
    astore::upsert_device(&mut tx, a, &token, "production", "com.example", "a")
        .await
        .unwrap();
    tx.commit().await.unwrap();
    // Bob signs in on the same phone: without releasing, the unique token would collide.
    let mut sys = db::system_tx(&db).await.unwrap();
    astore::system_release_token(&mut sys, &token, b).await.unwrap();
    sys.commit().await.unwrap();
    let mut tx = db::tenant_tx(&db, b).await.unwrap();
    astore::upsert_device(&mut tx, b, &token, "production", "com.example", "b")
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let mut tx = db::tenant_tx(&db, a).await.unwrap();
    assert!(astore::list_devices(&mut tx).await.unwrap().is_empty());
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn scheduler_claims_due_jobs_once() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let Some(db) = pool().await else { return };
    let _one = CLAIMS.lock().await;
    let a = user(&db, "claim").await;
    let s = make_schedule(&db, a, "due", &when_hourly(), "x", None).await;
    let once = make_schedule(
        &db,
        a,
        "once",
        &When::new(Kind::Once, "2099-01-01T00:00:00Z", "UTC", Utc::now()).unwrap(),
        "x",
        None,
    )
    .await;
    let mut tx = db::tenant_tx(&db, a).await.unwrap();
    sqlx::query("UPDATE schedules SET next_run_at = now() - interval '1 minute' WHERE id = ANY($1)")
        .bind(vec![s.id, once.id])
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    // While one claimer holds the rows, a second one skips them.
    let mut first = db::system_tx(&db).await.unwrap();
    let got = astore::system_claim_due(&mut first, 100).await.unwrap();
    let mine: Vec<Uuid> = got.iter().map(|s| s.id).filter(|id| *id == s.id || *id == once.id).collect();
    assert_eq!(mine.len(), 2);
    let mut second = db::system_tx(&db).await.unwrap();
    let again = astore::system_claim_due(&mut second, 100).await.unwrap();
    assert!(
        !again.iter().any(|x| x.id == s.id || x.id == once.id),
        "SKIP LOCKED must hide claimed rows"
    );
    second.rollback().await.unwrap();
    first.commit().await.unwrap();

    let mut tx = db::tenant_tx(&db, a).await.unwrap();
    let s2 = astore::get_schedule(&mut tx, s.id).await.unwrap();
    assert!(s2.next_run_at.unwrap() > Utc::now(), "next run advanced");
    let o2 = astore::get_schedule(&mut tx, once.id).await.unwrap();
    assert!(!o2.enabled, "one-shot jobs disable themselves once claimed");
    tx.commit().await.unwrap();
}

// ---------- end to end against a mock engine ----------

#[derive(Default)]
pub(crate) struct MockLog {
    pub requests: Vec<Value>,
}

pub(crate) fn sse(chunks: Vec<Value>) -> axum::response::Response {
    let mut body = String::new();
    for c in chunks {
        body.push_str(&format!("data: {c}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    ([("content-type", "text/event-stream")], body).into_response()
}

pub(crate) fn content_chunks(text: &str, total: u64) -> Vec<Value> {
    vec![
        json!({"choices":[{"index":0,"delta":{"content": text},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
        json!({"choices":[],"usage":{"prompt_tokens": total / 2,"completion_tokens": total - total / 2,"total_tokens": total}}),
    ]
}

fn tool_call(name: &str, args: Value) -> Vec<Value> {
    vec![
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function",
            "function":{"name": name,"arguments": args.to_string()}}]},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":40,"completion_tokens":10,"total_tokens":50}}),
    ]
}

pub(crate) async fn mock_engine(log: Arc<Mutex<MockLog>>) -> SocketAddr {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let log = log.clone();
            async move {
                log.lock().unwrap().requests.push(body.clone());
                let msgs = body["messages"].as_array().cloned().unwrap_or_default();
                let last = msgs.last().cloned().unwrap_or(Value::Null);
                let has_tool = |n: &str| body["tools"].as_array().is_some_and(|t| t.iter().any(|d| d["function"]["name"] == n));
                let text = last["content"].as_str().unwrap_or("").to_string();
                if last["role"] == "tool" {
                    let first: String = text.chars().take(400).collect();
                    return sse(content_chunks(&format!("final after tool: {first}"), 30));
                }
                if text.contains("DELEGATE") && has_tool("delegate_task") {
                    return sse(tool_call("delegate_task", json!({"tasks":[{"goal":"sub one"},{"goal":"sub two","context":"ctx"}]})));
                }
                if text.contains("SCHEDULE") && has_tool("schedule") {
                    return sse(tool_call("schedule", json!({"action":"create","name":"From chat","kind":"cron","expr":"0 7 * * *","prompt":"brief me","tz":"Europe/Berlin"})));
                }
                if text.contains("LONG") {
                    return sse(content_chunks(&"x".repeat(20_000), 9_000));
                }
                sse(content_chunks(&format!("echo: {text}"), 30))
            }
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    addr
}

pub(crate) async fn test_state(db: PgPool, engine: SocketAddr) -> AppState {
    test_state_with(db, engine, 2, None, "none", false).await
}

pub(crate) async fn test_state_with(
    db: PgPool,
    engine: SocketAddr,
    capacity: usize,
    sandboxes: Option<Arc<crate::sandboxes::Sandboxes>>,
    sandbox_users: &str,
    discover_title_model: bool,
) -> AppState {
    let key = std::env::temp_dir().join(format!("harness-autonomy-key-{}", std::process::id()));
    std::fs::write(&key, "test-key").unwrap();
    // Config::from_env picks up new fields' defaults; only what this test needs is set.
    // SAFETY: set before any other thread of this test reads the environment; values are the same in every test.
    unsafe {
        std::env::set_var("DATABASE_URL", test_url().unwrap());
        std::env::set_var("ENGINE_KEY_FILE", &key);
        std::env::set_var("HARNESS_SCHEDULER", "0");
        std::env::set_var("HARNESS_SANDBOX_USERS", "none");
    }
    let mut cfg = crate::config::Config::from_env().unwrap();
    cfg.engine_base_url = format!("http://{engine}/v1");
    cfg.searxng_url = None;
    cfg.sandbox_users = sandbox_users.into();
    cfg.default_model = (!discover_title_model).then(|| "mock".into());
    cfg.title_model = (!discover_title_model).then(|| "mock".into());
    let engine = crate::engine::Engine::new(&cfg).unwrap();
    let autonomy = super::Hub::new(&db).await.unwrap();
    let sbx = crate::start_sandbox_ext(&db, sandboxes.as_deref()).await.unwrap();
    AppState(Arc::new(Inner {
        engine_slots: crate::engine_sched::Scheduler::new(capacity),
        learning: Default::default(),
        advisor: Default::default(),
        captures: Default::default(),
        autonomy,
        login_throttle: Default::default(),
        google: None,
        apple: None,
        sandboxes,
        rag: None,
        sbx,
        runs: Default::default(),
        events: Default::default(),
        approvals: Default::default(),
        agents: Default::default(),
        access: None,
        tailscale: None,
        http: reqwest::Client::new(),
        engine,
        db,
        cfg,
    }))
}

async fn start_run(
    st: &AppState,
    owner: Uuid,
    prompt: &str,
    needs_title: bool,
    autonomy: super::RunCtx,
) -> (Arc<crate::runs::RunState>, Uuid) {
    let mut tx = db::tenant_tx(&st.db, owner).await.unwrap();
    let conv = crate::store::create_conversation(&mut tx, owner, None, "mock", None).await.unwrap();
    let user_msg = crate::store::insert_user_message(&mut tx, owner, conv.id, None, prompt)
        .await
        .unwrap();
    let run_id = db::new_id();
    let asst = crate::store::begin_assistant(&mut tx, owner, conv.id, user_msg.id, "mock", run_id, None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let run = crate::runs::spawn(
        st.clone(),
        crate::runs::RunSpec {
            run_id,
            owner,
            conversation_id: conv.id,
            assistant_message_id: asst,
            model: "mock".into(),
            history: vec![
                crate::engine::ChatMessage::new("system", "test"),
                crate::engine::ChatMessage::new("user", prompt),
            ],
            branch_ids: vec![user_msg.id],
            needs_title,
            tools: true,
            sandbox: false,
            created: json!({ "user_message": user_msg, "run_id": run_id, "conversation_id": conv.id, "assistant_message_id": asst }),
            remote: None, project: None,
            rag_scope: None,
            autonomy,
        },
    );
    (run, run_id)
}

async fn run_ended(run: &Arc<crate::runs::RunState>) -> Value {
    let events = run.subscribe(0);
    pin_mut!(events);
    while let Some(ev) = events.next().await {
        if ev.is_end() {
            return ev.data;
        }
    }
    panic!("run event stream closed before run.ended")
}

async fn assert_persisted_usage(st: &AppState, owner: Uuid, id: Uuid, run: &Arc<crate::runs::RunState>, outcome: &Outcome) -> Value {
    let mut tx = db::tenant_tx(&st.db, owner).await.unwrap();
    let usage: Value = sqlx::query_scalar("SELECT m.usage FROM messages m JOIN runs r ON r.assistant_message_id = m.id WHERE r.id = $1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let events = run.subscribe(0);
    pin_mut!(events);
    let mut last = Value::Null;
    while let Some(event) = events.next().await {
        if event.kind == "usage" {
            last = event.data;
        }
    }
    assert_eq!(usage, last, "persisted and final emitted cumulative usage differ");
    assert_eq!(usage["total_tokens"].as_u64(), Some(outcome.tokens));
    assert_eq!(usage["estimated"], outcome.estimated);
    usage
}

async fn accounting_engine(log: Arc<Mutex<MockLog>>) -> SocketAddr {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let log = log.clone();
            async move {
                log.lock().unwrap().requests.push(body.clone());
                let messages = body["messages"].as_array().unwrap();
                let prompt = messages.iter().find(|m| m["role"] == "user").unwrap()["content"].as_str().unwrap();
                if prompt == "ZERO" {
                    return sse(content_chunks("zero", 0));
                }
                let tools = messages.iter().filter(|m| m["role"] == "tool").count();
                if tools >= 2 {
                    return sse(content_chunks("final", 1)
                        .into_iter()
                        .filter(|v| v.get("usage").is_none())
                        .collect());
                }
                let args = json!({"data": if prompt=="HUGE" { "x".repeat(200_000) } else { "x".repeat(1000) }});
                let mut chunks = tool_call("no_such_tool", args);
                chunks.retain(|v| v.get("usage").is_none());
                if prompt == "INDEX" {
                    chunks[0]["choices"][0]["delta"]["tool_calls"][0]["index"] = json!(1_000_000);
                }
                sse(chunks)
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

#[tokio::test]
async fn cumulative_missing_usage_stops_before_a_second_tool() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let Some(db) = pool().await else { return };
    let owner = user(&db, "cumulative-usage").await;
    let log = Arc::new(Mutex::new(MockLog::default()));
    let addr = accounting_engine(log.clone()).await;
    let st = test_state(db, addr).await;
    let budget = super::Budget {
        max_steps: 4,
        max_tokens: None,
        max_seconds: Some(10),
    };
    let (done, rx) = tokio::sync::oneshot::channel();
    let (run, id) = start_run(
        &st,
        owner,
        "ROUNDS",
        false,
        super::RunCtx {
            budget,
            done: Some(done),
            ..Default::default()
        },
    )
    .await;
    let out = tokio::time::timeout(Duration::from_secs(5), rx).await.unwrap().unwrap();
    assert_eq!(out.status, "done");
    assert!(out.estimated);
    let usage = assert_persisted_usage(&st, owner, id, &run, &out).await;
    assert_eq!(usage["attempts"], 3);
    let requests = std::mem::take(&mut log.lock().unwrap().requests);
    let charge = |body: &Value| -> u64 {
        128 + serde_json::to_vec(&(body["model"].as_str().unwrap(), &body["messages"], body.get("tools")))
            .unwrap()
            .len() as u64
            + "call_1no_such_tool".len() as u64
            + json!({"data":"x".repeat(1000)}).to_string().len() as u64
    };
    let (first, second) = (charge(&requests[0]), charge(&requests[1]));
    let cap = first + second - 1;
    assert!(first < cap && second < cap, "both attempts individually fit");
    let (done, rx) = tokio::sync::oneshot::channel();
    let (run, id) = start_run(
        &st,
        owner,
        "ROUNDS",
        false,
        super::RunCtx {
            budget: super::Budget {
                max_tokens: Some(cap),
                ..budget
            },
            done: Some(done),
            ..Default::default()
        },
    )
    .await;
    let out = tokio::time::timeout(Duration::from_secs(5), rx).await.unwrap().unwrap();
    assert_eq!(out.status, "failed");
    assert!(out.error.as_ref().unwrap().starts_with("budget exceeded"));
    assert!(out.tokens > cap);
    assert!(out.estimated);
    assert_eq!(log.lock().unwrap().requests.len(), 2);
    let events = run.subscribe(0);
    pin_mut!(events);
    let mut dispatched = 0;
    while let Some(event) = events.next().await {
        if event.kind == "tool.started" {
            dispatched += 1;
        }
    }
    assert_eq!(dispatched, 1, "over-cap tool must never execute");
    assert_persisted_usage(&st, owner, id, &run, &out).await;
}

#[tokio::test]
async fn usage_counts_tool_arguments_zero_and_rejects_hostile_indices() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let Some(db) = pool().await else { return };
    let owner = user(&db, "argument-usage").await;
    let log = Arc::new(Mutex::new(MockLog::default()));
    let addr = accounting_engine(log).await;
    let st = test_state(db, addr).await;
    for prompt in ["HUGE", "ZERO", "INDEX"] {
        let (done, rx) = tokio::sync::oneshot::channel();
        let (run, id) = start_run(
            &st,
            owner,
            prompt,
            false,
            super::RunCtx {
                budget: super::Budget {
                    max_steps: 4,
                    max_tokens: Some(100_000),
                    max_seconds: Some(10),
                },
                done: Some(done),
                ..Default::default()
            },
        )
        .await;
        let out = tokio::time::timeout(Duration::from_secs(5), rx).await.unwrap().unwrap();
        let usage = assert_persisted_usage(&st, owner, id, &run, &out).await;
        assert_eq!(usage["attempts"], 1);
        if prompt == "ZERO" {
            assert_eq!(out.tokens, 0);
            assert!(!out.estimated);
            assert_eq!(out.status, "done");
        } else {
            assert_eq!(out.status, "failed");
            assert!(out.estimated);
            assert!(
                out.error
                    .as_ref()
                    .unwrap()
                    .contains(if prompt == "HUGE" { "budget exceeded" } else { "maximum 64" })
            );
            let events = run.subscribe(0);
            pin_mut!(events);
            while let Some(event) = events.next().await {
                assert_ne!(event.kind, "tool.started");
            }
        }
    }
}

#[tokio::test]
async fn canceled_queue_is_free_but_preempted_attempt_is_charged_once() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let Some(db) = pool().await else { return };
    let owner = user(&db, "cancel-usage").await;
    let (addr, control) = title_engine().await;
    let st = test_state_with(db, addr, 1, None, "none", false).await;
    let guard = st.engine_slots.interactive();
    let (done, rx) = tokio::sync::oneshot::channel();
    let (run, id) = start_run(
        &st,
        owner,
        "HOLD_B",
        false,
        super::RunCtx {
            background: Some(super::Priority::Scheduled),
            done: Some(done),
            ..Default::default()
        },
    )
    .await;
    assert!(st.runs.cancel(id, owner));
    let out = tokio::time::timeout(Duration::from_secs(2), rx).await.unwrap().unwrap();
    assert_eq!(out.tokens, 0);
    assert!(!out.estimated);
    assert_eq!(assert_persisted_usage(&st, owner, id, &run, &out).await["attempts"], 0);
    drop(guard);
    let (done, rx) = tokio::sync::oneshot::channel();
    let (run, id) = start_run(
        &st,
        owner,
        "HOLD_B",
        false,
        super::RunCtx {
            background: Some(super::Priority::Scheduled),
            done: Some(done),
            ..Default::default()
        },
    )
    .await;
    tokio::time::timeout(Duration::from_secs(2), control.b_started.notified())
        .await
        .unwrap();
    let guard = st.engine_slots.interactive();
    for _ in 0..100 {
        if st.engine_slots.available_permits() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(st.runs.cancel(id, owner));
    let out = tokio::time::timeout(Duration::from_secs(2), rx).await.unwrap().unwrap();
    assert!(out.tokens > 0);
    assert!(out.estimated);
    assert_eq!(out.status, "cancelled");
    assert_eq!(assert_persisted_usage(&st, owner, id, &run, &out).await["attempts"], 1);
    drop(guard);
}

#[tokio::test]
async fn setup_obeys_stop_and_time_budget_while_context_listing_is_blocked() {
    let _fixtures = db::TEST_FIXTURES.write().await;
    let Some(db) = pool().await else { return };
    let owner = user(&db, "setup-cancel").await;
    let log = Arc::new(Mutex::new(MockLog::default()));
    let addr = mock_engine(log.clone()).await;
    let st = test_state(db.clone(), addr).await;
    for table in ["mcp_servers", "lifeos_profiles"] {
        let mut lock = db.begin().await.unwrap();
        sqlx::query(&format!("LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE"))
            .execute(&mut *lock)
            .await
            .unwrap();
        for stop in [false, true] {
            let (done, rx) = tokio::sync::oneshot::channel();
            let (run, id) = start_run(
                &st,
                owner,
                "setup blocked",
                false,
                super::RunCtx {
                    budget: super::Budget {
                        max_seconds: Some(1),
                        ..Default::default()
                    },
                    done: Some(done),
                    ..Default::default()
                },
            )
            .await;
            if stop {
                tokio::time::sleep(Duration::from_millis(50)).await;
                assert!(st.runs.cancel(id, owner));
            }
            let out = tokio::time::timeout(Duration::from_secs(2), rx)
                .await
                .expect("setup ignored cancellation/deadline")
                .unwrap();
            assert_eq!(out.status, if stop { "cancelled" } else { "failed" });
            assert_eq!(out.tokens, 0);
            assert_persisted_usage(&st, owner, id, &run, &out).await;
        }
        assert!(log.lock().unwrap().requests.is_empty());
        lock.rollback().await.unwrap();
    }
}

#[tokio::test]
async fn lifeos_context_write_obeys_stop_and_time_budget() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let Some(db) = pool().await else { return };
    let owner = user(&db, "lifeos-context-cancel").await;
    let entered = Arc::new(Notify::new());
    let respond = Arc::new(Notify::new());
    let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let app = Router::new().route(
        "/v1/chat/completions",
        post({
            let (entered, respond, requests) = (entered.clone(), respond.clone(), requests.clone());
            move || {
                let (entered, respond, requests) = (entered.clone(), respond.clone(), requests.clone());
                async move {
                    requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    entered.notify_one();
                    respond.notified().await;
                    sse(tool_call("lifeos_read", json!({"section":"captures"})))
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let st = test_state(db.clone(), addr).await;
    for stop in [false, true] {
        let (done, rx) = tokio::sync::oneshot::channel();
        let (run, id) = start_run(
            &st,
            owner,
            "Read capture context",
            false,
            super::RunCtx {
                budget: super::Budget {
                    max_seconds: Some(1),
                    ..Default::default()
                },
                done: Some(done),
                ..Default::default()
            },
        )
        .await;
        tokio::time::timeout(Duration::from_secs(1), entered.notified()).await.unwrap();
        let mut lock = db::tenant_tx(&db, owner).await.unwrap();
        let lock_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *lock).await.unwrap();
        sqlx::query("SELECT id FROM conversations WHERE id=$1 FOR NO KEY UPDATE")
            .bind(run.conversation_id)
            .execute(&mut *lock)
            .await
            .unwrap();
        respond.notify_one();
        let mut blocked = false;
        for _ in 0..100 {
            blocked = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid)) AND query LIKE 'UPDATE conversations SET learning_context_taint%')")
                .bind(lock_pid).fetch_one(&db).await.unwrap();
            if blocked {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(blocked, "the LifeOS result never reached its durable context write");
        assert_eq!(
            st.engine_slots.available_permits(),
            2,
            "no engine slot may be held during the context write"
        );
        if stop {
            assert!(st.runs.cancel(id, owner));
        }
        let out = tokio::time::timeout(Duration::from_secs(2), rx)
            .await
            .expect("context write ignored Stop/deadline")
            .unwrap();
        assert_eq!(out.status, if stop { "cancelled" } else { "failed" });
        assert_eq!(out.tokens, 50);
        assert_persisted_usage(&st, owner, id, &run, &out).await;
        lock.rollback().await.unwrap();
    }
    assert_eq!(
        requests.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "unrecorded context must not reach a second model call"
    );
    server.abort();
    sqlx::query("DELETE FROM users WHERE id=$1").bind(owner).execute(&db).await.unwrap();
}

async fn set_limits(db: &PgPool, owner: Uuid, tokens: i64, runs: i32) {
    let mut tx = db::tenant_tx(db, owner).await.unwrap();
    sqlx::query("INSERT INTO autonomy_settings(owner_id,daily_tokens,daily_runs) VALUES ($1,$2,$3) ON CONFLICT(owner_id) DO UPDATE SET daily_tokens=$2,daily_runs=$3")
        .bind(owner).bind(tokens).bind(runs).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
}

async fn autonomy_view(st: &AppState, owner: Uuid) -> super::UserAutonomy {
    let mut tx = db::tenant_tx(&st.db, owner).await.unwrap();
    let view = super::user_autonomy(&st.autonomy, &mut tx).await.unwrap();
    tx.commit().await.unwrap();
    view
}

fn parent_spec(run: &Arc<crate::runs::RunState>, owner: Uuid, id: Uuid) -> crate::runs::RunSpec {
    crate::runs::RunSpec {
        run_id: id,
        owner,
        conversation_id: run.conversation_id,
        assistant_message_id: Uuid::nil(),
        model: "mock".into(),
        history: vec![],
        branch_ids: vec![],
        needs_title: false,
        tools: true,
        sandbox: false,
        created: Value::Null,
        remote: None, project: None,
        rag_scope: None,
        autonomy: Default::default(),
    }
}

#[tokio::test]
async fn schedule_and_delegate_share_atomic_daily_run_admission() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let Some(db) = pool().await else { return };
    let owner = user(&db, "admission-race").await;
    let (addr, control) = title_engine().await;
    let st = test_state(db.clone(), addr).await;
    set_limits(&db, owner, 200_000, 1).await;
    let (parent, id) = start_run(&st, owner, "HOLD_B", false, Default::default()).await;
    tokio::time::timeout(Duration::from_secs(2), control.b_started.notified())
        .await
        .unwrap();
    let schedule = make_schedule(&db, owner, "race", &when_hourly(), "HOLD_B", None).await;
    let st2 = st.clone();
    let p = parent.clone();
    let delegation = tokio::spawn(async move {
        super::tools::run(
            &st2,
            &parent_spec(&p, owner, id),
            &p,
            "d",
            "delegate_task",
            r#"{"tasks":[{"goal":"HOLD_B"}]}"#,
        )
        .await
    });
    let launched = super::scheduler::launch(&st, schedule, "manual").await.unwrap();
    for _ in 0..100 {
        if autonomy_view(&st, owner).await.reserved_runs_today == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let view = autonomy_view(&st, owner).await;
    assert_eq!(view.reserved_runs_today, 1);
    assert_eq!(view.runs_today, 0);
    assert!(st.runs.cancel(id, owner));
    if let Some(job) = launched.run_id {
        assert!(st.runs.cancel(job, owner));
    }
    let delegated = tokio::time::timeout(Duration::from_secs(3), delegation).await.unwrap().unwrap();
    if launched.status == "started" {
        assert!(
            delegated
                .err()
                .expect("delegation must be rejected")
                .to_string()
                .contains("daily run limit")
        );
    } else {
        assert!(delegated.is_ok());
    }
    for _ in 0..100 {
        if autonomy_view(&st, owner).await.reserved_runs_today == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let view = autonomy_view(&st, owner).await;
    assert_eq!(view.runs_today, 1);
    assert_eq!(view.reserved_runs_today, 0);
}

#[tokio::test]
async fn oversized_delegation_batch_is_atomic_and_rollbacks_release_capacity() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let Some(db) = pool().await else { return };
    let owner = user(&db, "batch-reject").await;
    let (addr, control) = title_engine().await;
    let st = test_state(db.clone(), addr).await;
    set_limits(&db, owner, 1000, 2).await;
    let (parent, id) = start_run(&st, owner, "HOLD_B", false, Default::default()).await;
    tokio::time::timeout(Duration::from_secs(2), control.b_started.notified())
        .await
        .unwrap();
    let result = super::tools::run(
        &st,
        &parent_spec(&parent, owner, id),
        &parent,
        "d",
        "delegate_task",
        r#"{"tasks":[{"goal":"a"},{"goal":"b"},{"goal":"c"}]}"#,
    )
    .await;
    assert!(result.err().expect("batch must be rejected").to_string().contains("all 3"));
    let mut tx = db::tenant_tx(&db, owner).await.unwrap();
    assert!(astore::child_runs(&mut tx, id).await.unwrap().is_empty());
    let limits = super::reservations::admission(&mut tx, &st.autonomy, owner).await.unwrap();
    let cap = limits.batch_cap(1, Some(500)).unwrap();
    super::reservations::reserve(&mut tx, owner, db::new_id(), "subagent", cap)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(autonomy_view(&st, owner).await.reserved_runs_today, 0);
    set_limits(&db, owner, 2, 10).await;
    let mut tx = db::tenant_tx(&db, owner).await.unwrap();
    let limits = super::reservations::admission(&mut tx, &st.autonomy, owner).await.unwrap();
    assert!(limits.batch_cap(3, Some(100)).unwrap_err().contains("token budget"));
    tx.rollback().await.unwrap();
    assert!(st.runs.cancel(id, owner));
    run_ended(&parent).await;
}

#[tokio::test]
async fn scarce_tokens_completion_retries_and_recovery_are_exactly_once() {
    let _fixtures = db::TEST_FIXTURES.write().await;
    let Some(db) = pool().await else { return };
    let owner = user(&db, "tokens-race").await;
    let addr = mock_engine(Default::default()).await;
    let st = test_state(db.clone(), addr).await;
    set_limits(&db, owner, 10, 10).await;
    let admit = || async {
        let mut tx = db::tenant_tx(&db, owner).await.unwrap();
        let limits = super::reservations::admission(&mut tx, &st.autonomy, owner).await.unwrap();
        let cap = match limits.batch_cap(1, Some(10)) {
            Ok(c) => c,
            Err(_) => return None,
        };
        let id = db::new_id();
        super::reservations::reserve(&mut tx, owner, id, "subagent", cap).await.unwrap();
        tx.commit().await.unwrap();
        Some(id)
    };
    let (a, b) = tokio::join!(admit(), admit());
    assert_eq!(usize::from(a.is_some()) + usize::from(b.is_some()), 1);
    let id = a.or(b).unwrap();
    let out = Outcome {
        status: "done",
        content: String::new(),
        error: None,
        tokens: 4,
        measured_tokens: 4,
        estimated_tokens: 0,
        estimated: false,
        steps: 1,
        seconds: 0.1,
    };
    let (a, b) = tokio::join!(
        super::reservations::complete(&db, owner, id, &out),
        super::reservations::complete(&db, owner, id, &out)
    );
    assert_ne!(a.unwrap(), b.unwrap());
    let view = autonomy_view(&st, owner).await;
    assert_eq!(view.used_tokens_today, 4);
    assert_eq!(view.measured_tokens_today, 4);
    assert_eq!(view.runs_today, 1);
    assert_eq!(view.reserved_tokens_today, 0);
    assert_eq!(view.tokens_left(), 6);
    let other = user(&db, "other-owner").await;
    assert!(matches!(
        super::reservations::complete(&db, other, id, &out).await,
        Err(sqlx::Error::RowNotFound)
    ));
    let (done, rx) = tokio::sync::oneshot::channel();
    let (_run, measured_id) = start_run(
        &st,
        owner,
        "persisted recovery",
        false,
        super::RunCtx {
            done: Some(done),
            ..Default::default()
        },
    )
    .await;
    let measured = rx.await.unwrap();
    assert_eq!(measured.tokens, 30);
    let mut tx = db::tenant_tx(&db, owner).await.unwrap();
    super::reservations::reserve(&mut tx, owner, measured_id, "schedule", 100)
        .await
        .unwrap();
    super::reservations::reserve(&mut tx, owner, db::new_id(), "subagent", 7)
        .await
        .unwrap();
    sqlx::query("UPDATE autonomy_reservations SET admission_day=(now() AT TIME ZONE 'UTC')::date-1 WHERE state='active'")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    super::reservations::recover(&db).await.unwrap();
    super::reservations::recover(&db).await.unwrap();
    let mut tx = db::tenant_tx(&db, owner).await.unwrap();
    let previous:(i64,i64,i64,i64)=sqlx::query_as("SELECT sum(tokens)::bigint,sum(runs)::bigint,sum(measured_tokens)::bigint,sum(estimated_tokens)::bigint FROM token_ledger WHERE day=(now() AT TIME ZONE 'UTC')::date-1").fetch_one(&mut *tx).await.unwrap();
    assert_eq!(previous, (37, 2, 30, 7));
    tx.commit().await.unwrap();
    assert_eq!(autonomy_view(&st, owner).await.used_tokens_today, 4);
    let mut tx = db::tenant_tx(&db, owner).await.unwrap();
    let huge = db::new_id();
    super::reservations::reserve(&mut tx, owner, huge, "subagent", u64::MAX)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let huge_out = Outcome {
        tokens: u64::MAX,
        measured_tokens: u64::MAX,
        steps: usize::MAX,
        ..out
    };
    super::reservations::complete(&db, owner, huge, &huge_out).await.unwrap();
    assert_eq!(autonomy_view(&st, owner).await.used_tokens_today, i64::MAX as u64);
}

#[tokio::test]
async fn model_discovery_holds_no_schedule_or_admission_lock() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let Some(db) = pool().await else { return };
    let owner = user(&db, "discover-lock").await;
    let (addr, control) = title_engine().await;
    let st = test_state_with(db.clone(), addr, 1, None, "none", true).await;
    let mut schedule = make_schedule(&db, owner, "discovery", &when_hourly(), "TITLE_A", None).await;
    schedule.model = None;
    let st2 = st.clone();
    let job = schedule.clone();
    let launch = tokio::spawn(async move { super::scheduler::launch(&st2, job, "manual").await });
    tokio::time::timeout(Duration::from_secs(2), control.discovery_started.notified())
        .await
        .unwrap();
    let mut tx = db::tenant_tx(&db, owner).await.unwrap();
    tokio::time::timeout(
        Duration::from_secs(1),
        sqlx::query("SELECT id FROM schedules WHERE id=$1 FOR UPDATE NOWAIT")
            .bind(schedule.id)
            .execute(&mut *tx),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(astore::get_schedule(&mut tx, schedule.id).await.unwrap().running_run_id.is_none());
    tx.commit().await.unwrap();
    assert_eq!(autonomy_view(&st, owner).await.reserved_runs_today, 0);
    // The request deadline returns an error without creating any reservation.
    assert!(
        tokio::time::timeout(Duration::from_secs(12), launch)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    assert_eq!(autonomy_view(&st, owner).await.reserved_runs_today, 0);
}

#[tokio::test]
async fn dropped_schedule_caller_does_not_strand_admission_or_completion() {
    let _fixtures = db::TEST_FIXTURES.write().await;
    let Some(db) = pool().await else { return };
    let owner = user(&db, "launch-drop").await;
    let addr = mock_engine(Default::default()).await;
    let st = test_state(db.clone(), addr).await;
    let schedule = make_schedule(&db, owner, "caller drop", &when_hourly(), "finish after disconnect", None).await;
    let mut block = db.begin().await.unwrap();
    sqlx::query("LOCK TABLE schedule_runs IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *block)
        .await
        .unwrap();
    let st2 = st.clone();
    let caller = tokio::spawn(async move { super::scheduler::launch(&st2, schedule, "manual").await });
    let mut reached = false;
    for _ in 0..100 {
        let waiting:i64=sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE datname=current_database() AND wait_event_type='Lock' AND query LIKE 'INSERT INTO schedule_runs%'")
            .fetch_one(&db).await.unwrap();
        if waiting > 0 {
            reached = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(reached, "launch never reached pre-commit schedule run insert");
    caller.abort();
    let _ = caller.await;
    block.rollback().await.unwrap();
    let items = wait_inbox(&db, owner, 1).await;
    assert_eq!(items[0].kind, "job_result");
    let view = autonomy_view(&st, owner).await;
    assert_eq!(view.runs_today, 1);
    assert_eq!(view.reserved_runs_today, 0);
    assert_eq!(st.runs.active_count(owner), 0);
}

#[tokio::test]
async fn durable_global_pause_blocks_admission_and_resume_restores_it() {
    let _fixtures = db::TEST_FIXTURES.write().await;
    let Some(db) = pool().await else { return };
    let owner = user(&db, "durable-estop").await;
    let addr = mock_engine(Default::default()).await;
    let st = test_state(db.clone(), addr).await;
    st.autonomy.set_global_pause(&db, true, owner).await.unwrap();
    let mut tx = db::tenant_tx(&db, owner).await.unwrap();
    let view = super::reservations::admission(&mut tx, &st.autonomy, owner).await.unwrap();
    let blocked = view.batch_cap(1, Some(100));
    tx.rollback().await.unwrap();
    st.autonomy.set_global_pause(&db, false, owner).await.unwrap();
    assert!(blocked.unwrap_err().contains("server-wide"));
    let mut tx = db::tenant_tx(&db, owner).await.unwrap();
    assert_eq!(
        super::reservations::admission(&mut tx, &st.autonomy, owner)
            .await
            .unwrap()
            .batch_cap(1, Some(100)),
        Ok(100)
    );
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn parent_stop_and_time_budget_cancel_active_child_tools_without_losing_completion() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let Some(db) = pool().await else { return };
    for stop in [false, true] {
        let owner = user(&db, if stop { "child-stop" } else { "child-time" }).await;
        let mut tx = db.begin().await.unwrap(); accounts::update_user(&mut tx, owner, Some("admin"), None, None, None, None).await.unwrap(); tx.commit().await.unwrap();
        let active = Arc::new(Notify::new());
        let tool_active = active.clone();
        let mcp=Router::new().route("/mcp",post(move |Json(request):Json<Value>| {
            let active=tool_active.clone();
            async move {
                match request["method"].as_str().unwrap_or("") {
                    "server/discover"=>Json(json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32601,"message":"legacy fixture"}})).into_response(),
                    "initialize"=>Json(json!({"jsonrpc":"2.0","id":request["id"],"result":{"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"mock","version":"1"}}})).into_response(),
                    "tools/call"=>{active.notify_one();std::future::pending::<Response>().await},
                    _=>axum::http::StatusCode::ACCEPTED.into_response(),
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mcp_addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, mcp).await.unwrap() });
        let mut tx = db::tenant_tx(&db, owner).await.unwrap();
        sqlx::query("INSERT INTO mcp_servers(id,owner_id,name,transport,url,tools,created_by) VALUES ($1,$2,'hold','http',$3,$4,$2)")
            .bind(db::new_id())
            .bind(owner)
            .bind(format!("http://{mcp_addr}/mcp"))
            .bind(json!([{"name":"wait","description":"Mock pending tool","inputSchema":{"type":"object","properties":{}}}]))
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(|Json(body): Json<Value>| async move {
                let messages = body["messages"].as_array().unwrap();
                let text = messages.iter().rev().find(|m| m["role"] == "user").unwrap()["content"]
                    .as_str()
                    .unwrap();
                match text {
                    "PARENT" => sse(tool_call(
                        "delegate_task",
                        json!({"tasks":[{"goal":"done child"},{"goal":"wait child"}]}),
                    )),
                    "done child" => sse(content_chunks("completed child result", 30)),
                    "wait child" => sse(tool_call("mcp_hold__wait", json!({}))),
                    _ => sse(content_chunks("unexpected", 1)),
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let st = test_state(db.clone(), addr).await;
        let (done, rx) = tokio::sync::oneshot::channel();
        let (parent, id) = start_run(
            &st,
            owner,
            "PARENT",
            false,
            super::RunCtx {
                background: Some(super::Priority::Scheduled),
                budget: super::Budget {
                    max_seconds: Some(if stop { 10 } else { 2 }),
                    ..Default::default()
                },
                done: Some(done),
                ..Default::default()
            },
        )
        .await;
        tokio::time::timeout(Duration::from_secs(2), active.notified())
            .await
            .expect("child never entered mock MCP tool");
        for _ in 0..100 {
            if autonomy_view(&st, owner).await.runs_today == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            autonomy_view(&st, owner).await.runs_today,
            1,
            "finished sibling must be accounted before pending sibling ends"
        );
        if stop {
            assert!(st.runs.cancel(id, owner));
        }
        let outcome = tokio::time::timeout(Duration::from_secs(3), rx).await.unwrap().unwrap();
        assert_eq!(outcome.status, if stop { "cancelled" } else { "failed" });
        assert_eq!(outcome.tokens, 50, "parent must not double-charge child generation");
        for _ in 0..100 {
            if autonomy_view(&st, owner).await.runs_today == 2 && st.runs.active_count(owner) == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let view = autonomy_view(&st, owner).await;
        assert_eq!(view.runs_today, 2);
        assert_eq!(view.used_tokens_today, 80);
        assert_eq!(view.measured_tokens_today, 80);
        assert_eq!(view.reserved_runs_today, 0);
        assert_eq!(st.runs.active_count(owner), 0);
        let mut tx = db::tenant_tx(&db, owner).await.unwrap();
        let kids = astore::child_runs(&mut tx, id).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(kids.len(), 2);
        assert_eq!(kids.iter().filter(|k| k.status == "done").count(), 1);
        assert_eq!(kids.iter().filter(|k| k.status == "cancelled").count(), 1);
        for child in &kids {
            assert!(
                !super::reservations::complete(&db, owner, child.id, &super::reservations::abandoned(999))
                    .await
                    .unwrap()
            );
        }
        assert_eq!(autonomy_view(&st, owner).await.used_tokens_today, 80);
        let events = parent.subscribe(0);
        pin_mut!(events);
        let mut completed = 0;
        while let Some(event) = events.next().await {
            if event.kind == "subagent.completed" {
                completed += 1;
            }
        }
        assert_eq!(completed, 1, "only the completion on a live parent stream is emitted");
    }
}

fn pending_sse(text: &str) -> Response {
    let chunk = format!(
        "data: {}\n\n",
        json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]})
    );
    let stream = async_stream::stream! {
        yield Ok::<String, std::convert::Infallible>(chunk);
        std::future::pending::<()>().await;
    };
    ([("content-type", "text/event-stream")], Body::from_stream(stream)).into_response()
}

#[derive(Default)]
struct TitleControl {
    discovery_started: Notify,
    release_discovery: Notify,
    b_started: Notify,
}

async fn title_engine() -> (SocketAddr, Arc<TitleControl>) {
    let control = Arc::new(TitleControl::default());
    let c = control.clone();
    let models = get(move || {
        let c = c.clone();
        async move {
            c.discovery_started.notify_one();
            c.release_discovery.notified().await;
            Json(json!({"data":[{"id":"mock"}]}))
        }
    });
    let c = control.clone();
    let completions = post(move |Json(body): Json<Value>| {
        let c = c.clone();
        async move {
            if body["stream"] != true {
                return Json(json!({"choices":[{"message":{"content":"A title"}}]})).into_response();
            }
            let text = body["messages"]
                .as_array()
                .and_then(|m| m.iter().rev().find(|m| m["role"] == "user"))
                .unwrap()["content"]
                .as_str()
                .unwrap();
            match text {
                "TITLE_A" => sse(content_chunks("A answer", 20)),
                "HOLD_B" => {
                    c.b_started.notify_one();
                    pending_sse("busy")
                }
                _ => sse(content_chunks("unexpected", 20)),
            }
        }
    });
    let app = Router::new().route("/v1/models", models).route("/v1/chat/completions", completions);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, control)
}

#[tokio::test]
async fn stop_cancels_queued_title_without_releasing_other_run() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let Some(db) = pool().await else { return };
    let owner = user(&db, "title-cancel").await;
    let (addr, control) = title_engine().await;
    let st = test_state_with(db.clone(), addr, 1, None, "none", true).await;
    let (a, a_id) = start_run(&st, owner, "TITLE_A", true, Default::default()).await;
    tokio::time::timeout(Duration::from_secs(2), control.discovery_started.notified())
        .await
        .unwrap();

    let (b, b_id) = start_run(&st, owner, "HOLD_B", false, Default::default()).await;
    tokio::time::timeout(Duration::from_secs(2), control.b_started.notified())
        .await
        .unwrap();
    assert_eq!(st.engine_slots.available_permits(), 0);
    control.release_discovery.notify_one();
    for _ in 0..100 {
        if st.engine_slots.waiting_at_or_above(super::Priority::Interactive) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        st.engine_slots.waiting_at_or_above(super::Priority::Interactive),
        1,
        "title request did not queue"
    );

    assert!(st.runs.cancel(a_id, owner));
    let ended = tokio::time::timeout(Duration::from_secs(1), run_ended(&a))
        .await
        .expect("Stop must cancel title admission");
    assert_eq!(ended["status"], "done");
    assert_eq!(st.runs.active_count(owner), 1, "B must remain active");
    assert_eq!(st.engine_slots.available_permits(), 0, "B still owns the only engine permit");
    assert!(st.runs.get(b_id, owner).is_some());

    assert!(st.runs.cancel(b_id, owner));
    let ended = tokio::time::timeout(Duration::from_secs(2), run_ended(&b)).await.unwrap();
    assert_eq!(ended["status"], "cancelled");
    assert_eq!(st.engine_slots.available_permits(), 1, "neither run may leak a permit or guard");
}

#[tokio::test]
async fn stop_during_title_model_discovery_skips_title() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let Some(db) = pool().await else { return };
    let owner = user(&db, "title-discovery-cancel").await;
    let (addr, control) = title_engine().await;
    let st = test_state_with(db.clone(), addr, 1, None, "none", true).await;
    let (a, a_id) = start_run(&st, owner, "TITLE_A", true, Default::default()).await;
    tokio::time::timeout(Duration::from_secs(2), control.discovery_started.notified())
        .await
        .unwrap();
    assert_eq!(st.engine_slots.available_permits(), 1);

    assert!(st.runs.cancel(a_id, owner));
    let ended = tokio::time::timeout(Duration::from_secs(1), run_ended(&a))
        .await
        .expect("Stop must abort title model discovery");
    assert_eq!(ended["status"], "done");
    assert_eq!(st.engine_slots.available_permits(), 1, "discovery must not leak a permit");
    assert_eq!(st.engine_slots.waiting_at_or_above(super::Priority::Interactive), 0);
}

#[tokio::test]
async fn scheduler_account_honors_sandbox_overrides() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let Some(db) = pool().await else { return };
    let log = Arc::new(Mutex::new(MockLog::default()));
    let addr = mock_engine(log).await;
    let sandboxes = crate::sandboxes::Sandboxes::test(db.clone()).await;
    let st = test_state_with(db.clone(), addr, 2, Some(sandboxes), "admins", false).await;
    let denied = user(&db, "denied-admin").await;
    let allowed = user(&db, "allowed-user").await;
    let disabled = user(&db, "disabled-user").await;
    let mut tx = db.begin().await.unwrap(); accounts::update_user(&mut tx, denied, Some("admin"), None, None, None, None).await.unwrap(); tx.commit().await.unwrap();
    sqlx::query("UPDATE users SET settings = jsonb_build_object('sandbox', $2::boolean) WHERE id = $1")
        .bind(denied)
        .bind(false)
        .execute(&db)
        .await
        .unwrap();
    for id in [allowed, disabled] {
        sqlx::query("UPDATE users SET settings = '{\"sandbox\":true}' WHERE id = $1")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
    }
    let mut tx = db.begin().await.unwrap(); accounts::update_user(&mut tx, disabled, None, Some(true), None, None, None).await.unwrap(); tx.commit().await.unwrap();

    assert_eq!(super::scheduler::account(&st, denied).await.unwrap(), Some(false));
    assert_eq!(super::scheduler::account(&st, allowed).await.unwrap(), Some(true));
    assert_eq!(super::scheduler::account(&st, disabled).await.unwrap(), None);
    assert_eq!(super::scheduler::account(&st, Uuid::now_v7()).await.unwrap(), None);
}

async fn wait_inbox(db: &PgPool, owner: Uuid, n: usize) -> Vec<inbox::InboxItem> {
    for _ in 0..200 {
        let mut tx = db::tenant_tx(db, owner).await.unwrap();
        let items = inbox::list(&mut tx, false, None, 50).await.unwrap();
        tx.commit().await.unwrap();
        if items.len() >= n {
            return items;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("inbox never reached {n} items");
}

#[tokio::test]
async fn jobs_run_into_the_inbox_within_budget_and_delegate() {
    // This test claims every due schedule in the database, so no other fixture
    // test may create one while it runs.
    let _fixtures = db::TEST_FIXTURES.write().await;
    let Some(db) = pool().await else { return };
    let _one = CLAIMS.lock().await;
    let log = Arc::new(Mutex::new(MockLog::default()));
    let addr = mock_engine(log.clone()).await;
    let st = test_state(db.clone(), addr).await;
    let a = user(&db, "e2e").await;

    // 1. A due cron job runs as a background run and lands in the inbox.
    let cron = When::new(Kind::Cron, "*/10 * * * *", "Europe/Berlin", Utc::now()).unwrap();
    let job = make_schedule(&db, a, "Morning", &cron, "say hi", None).await;
    let mut tx = db::tenant_tx(&db, a).await.unwrap();
    sqlx::query("UPDATE schedules SET next_run_at = now() - interval '1 second' WHERE id = $1")
        .bind(job.id)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert!(super::scheduler::tick_once(&st).await.unwrap() >= 1);
    let items = wait_inbox(&db, a, 1).await;
    let it = &items[0];
    assert_eq!(it.kind, "job_result");
    assert_eq!(it.title, "Morning");
    assert!(it.body.contains("echo: say hi"), "{}", it.body);
    let conv = it.conversation_id.unwrap();
    let mut tx = db::tenant_tx(&db, a).await.unwrap();
    let (origin, kind): (String, String) =
        sqlx::query_as("SELECT c.origin, r.kind FROM conversations c JOIN runs r ON r.conversation_id = c.id WHERE c.id = $1")
            .bind(conv)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert_eq!((origin.as_str(), kind.as_str()), ("job", "schedule"));
    assert!(
        crate::store::list_conversations(&mut tx, None, 50, None, false, &Default::default())
            .await
            .unwrap()
            .iter()
            .all(|c| c.id != conv),
        "job chats stay out of the sidebar"
    );
    let runs = astore::list_schedule_runs(&mut tx, job.id, 5).await.unwrap();
    assert_eq!(runs[0].status, "done");
    assert_eq!(runs[0].tokens, 30);
    let j = astore::get_schedule(&mut tx, job.id).await.unwrap();
    assert!(j.running_run_id.is_none() && j.next_run_at.unwrap() > Utc::now());
    tx.commit().await.unwrap();
    // Background runs offer delegate_task but never schedule (cron cannot create cron).
    {
        let l = log.lock().unwrap();
        let req = l.requests.iter().find(|r| r["messages"].to_string().contains("say hi")).unwrap();
        let names: Vec<&str> = req["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect();
        assert!(names.contains(&"delegate_task") && !names.contains(&"schedule"), "{names:?}");
    }

    // 2. A job that blows its token budget fails with budget_exceeded.
    let greedy = make_schedule(&db, a, "Greedy", &when_hourly(), "LONG please", Some(1000)).await;
    let l = super::scheduler::launch(&st, greedy.clone(), "manual").await.unwrap();
    assert_eq!(l.status, "started");
    let items = wait_inbox(&db, a, 2).await;
    let failed = items.iter().find(|i| i.schedule_id == Some(greedy.id)).unwrap();
    assert_eq!(failed.kind, "job_failed");
    assert!(failed.body.contains("budget exceeded: tokens"), "{}", failed.body);

    // 3. delegate_task from a job: two subagents run, nested under the parent run.
    let boss = make_schedule(&db, a, "Boss", &when_hourly(), "DELEGATE this", None).await;
    let l = super::scheduler::launch(&st, boss.clone(), "manual").await.unwrap();
    let parent_run = l.run_id.unwrap();
    let items = wait_inbox(&db, a, 3).await;
    let done = items.iter().find(|i| i.schedule_id == Some(boss.id)).unwrap();
    assert_eq!(done.kind, "job_result");
    assert!(done.body.contains("final after tool"), "{}", done.body);
    let mut tx = db::tenant_tx(&db, a).await.unwrap();
    let kids = astore::child_runs(&mut tx, parent_run).await.unwrap();
    assert_eq!(kids.len(), 2);
    assert!(
        kids.iter().all(|k| k.status == "done" && k.content.starts_with("echo: sub")),
        "{kids:?}"
    );
    let origins: Vec<(String, Option<Uuid>)> =
        sqlx::query_as("SELECT origin, parent_conversation_id FROM conversations WHERE id = ANY($1)")
            .bind(kids.iter().map(|k| k.conversation_id).collect::<Vec<_>>())
            .fetch_all(&mut *tx)
            .await
            .unwrap();
    assert!(origins.iter().all(|(o, p)| o == "subagent" && *p == done.conversation_id));
    let ledger: i64 = sqlx::query_scalar("SELECT coalesce(sum(runs), 0)::bigint FROM token_ledger WHERE slot = 'subagent'")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(ledger, 2);
    tx.commit().await.unwrap();
    {
        // Subagents get no delegate_task (depth 1) and no schedule tool.
        let l = log.lock().unwrap();
        let sub = l.requests.iter().find(|r| r["messages"].to_string().contains("sub one")).unwrap();
        let names: Vec<&str> = sub["tools"]
            .as_array()
            .map(|t| t.iter().filter_map(|d| d["function"]["name"].as_str()).collect())
            .unwrap_or_default();
        assert!(!names.contains(&"delegate_task") && !names.contains(&"schedule"), "{names:?}");
    }

    // 4. ESTOP pause: the next launch is skipped and recorded.
    let mut tx = db::tenant_tx(&db, a).await.unwrap();
    astore::set_paused(&mut tx, a, true).await.unwrap();
    tx.commit().await.unwrap();
    let l = super::scheduler::launch(&st, job.clone(), "manual").await.unwrap();
    assert_eq!(l.status, "skipped");
    assert!(l.reason.unwrap().contains("paused"));

    // 5. Daily budget: an exhausted allowance blocks new unattended work.
    let mut tx = db::tenant_tx(&db, a).await.unwrap();
    astore::set_paused(&mut tx, a, false).await.unwrap();
    tx.commit().await.unwrap();
    let mut sys = db::system_tx(&db).await.unwrap();
    astore::system_set_limits(&mut sys, a, Some(Some(10)), None, None).await.unwrap();
    sys.commit().await.unwrap();
    let l = super::scheduler::launch(&st, job.clone(), "manual").await.unwrap();
    assert_eq!(l.status, "skipped");
    assert!(l.reason.unwrap().contains("daily token budget"));
}
