//! Database tests for the advisor: opt-in, bounds, attribution, availability,
//! tenant isolation, foreground preemption and the single-call/no-loop rule.
//!
//! They need Postgres: set `HARNESS_TEST_DATABASE_URL` (or `DATABASE_URL`) to a
//! database the role can migrate, connecting as a role WITHOUT `BYPASSRLS`.
//! Without it they print a note and pass.

use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{Json, Router, routing::{get, post}};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Notify;
use uuid::Uuid;

use super::{AdvisorError, review, settings, update_settings, validate_choice};
use crate::{AppState, Inner, accounts, db};

fn test_url() -> Option<String> {
    std::env::var("HARNESS_TEST_DATABASE_URL")
        .ok()
        .or_else(|| std::env::var("DATABASE_URL").ok())
        .filter(|u| !u.is_empty())
}

/// One migration run per process, shared by every test.
async fn pool() -> Option<PgPool> {
    static MIGRATED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    let Some(url) = test_url() else {
        eprintln!("skipping: set HARNESS_TEST_DATABASE_URL to run advisor database tests");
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

async fn user(db: &PgPool, tag: &str) -> Uuid {
    let email = format!("{tag}-{}@advisor.test", Uuid::now_v7().simple());
    accounts::create_user(db, &email, tag, "user", None).await.expect("create user").id
}

#[derive(Default)]
struct MockLog {
    completions: Vec<Value>,
}

/// A gate for the preemption test: the first completion request blocks until released.
#[derive(Default)]
struct Gate {
    started: Notify,
    release: Notify,
}

async fn mock_engine(log: Arc<Mutex<MockLog>>, models: &[&str], gate: Option<Arc<Gate>>) -> SocketAddr {
    let listed: Vec<Value> = models.iter().map(|m| json!({"id": m})).collect();
    let count = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route("/v1/models", get(move || {
            let listed = listed.clone();
            async move { Json(json!({"data": listed})) }
        }))
        .route("/v1/chat/completions", post(move |Json(body): Json<Value>| {
            let (log, gate, count) = (log.clone(), gate.clone(), count.clone());
            async move {
                log.lock().unwrap().completions.push(body.clone());
                let n = count.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    if let Some(g) = &gate {
                        g.started.notify_one();
                        g.release.notified().await;
                    }
                }
                Json(json!({"choices":[{"message":{"content": format!("advice attempt {n}")}}]}))
            }
        }));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    addr
}

async fn test_state(db: PgPool, engine: SocketAddr, capacity: usize) -> AppState {
    let key = std::env::temp_dir().join(format!("harness-advisor-key-{}", std::process::id()));
    std::fs::write(&key, "test-key").unwrap();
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
    cfg.default_model = Some("chat-model".into());
    cfg.title_model = Some("chat-model".into());
    let engine = crate::engine::Engine::new(&cfg).unwrap();
    let autonomy = crate::autonomy::Hub::new(&db).await.unwrap();
    let sbx = crate::start_sandbox_ext(&db, None).await.unwrap();
    AppState(Arc::new(Inner {
        engine_slots: crate::engine_sched::Scheduler::new(capacity),
        learning: Default::default(),
        advisor: Default::default(),
        captures: Default::default(),
        autonomy,
        login_throttle: Default::default(),
        google: None,
        apple: None,
        sandboxes: None,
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

/// A conversation with one user question and one finished assistant reply (+ its run).
/// Returns (conversation_id, question_message_id, assistant_message_id, run_id).
async fn question_and_reply(db: &PgPool, owner: Uuid, question: &str, answer: &str) -> (Uuid, Uuid, Uuid, Uuid) {
    let mut tx = db::tenant_tx(db, owner).await.unwrap();
    let conv = crate::store::create_conversation(&mut tx, owner, None, "chat-model", None).await.unwrap();
    let q = crate::store::insert_user_message(&mut tx, owner, conv.id, None, question).await.unwrap();
    let run_id = db::new_id();
    let asst = crate::store::begin_assistant(&mut tx, owner, conv.id, q.id, "chat-model", run_id, None).await.unwrap();
    crate::store::finish_run(&mut tx, run_id, asst, answer, "", None, "done", None).await.unwrap();
    tx.commit().await.unwrap();
    (conv.id, q.id, asst, run_id)
}

async fn configure(st: &AppState, owner: Uuid, model: Option<&str>, max_tokens: Option<i32>, per_day: Option<i32>) {
    let mut tx = db::tenant_tx(&st.db, owner).await.unwrap();
    update_settings(&mut tx, owner, Some(true), model.map(Some), max_tokens, per_day).await.unwrap();
    tx.commit().await.unwrap();
}

#[test]
fn model_choice_is_checked_against_discovered_models() {
    let available = vec!["chat-model".to_string(), "advisor-model".to_string()];
    assert!(validate_choice(&available, "advisor-model").is_ok());
    assert!(matches!(validate_choice(&available, "gone"), Err(AdvisorError::Unavailable(_))));
    assert!(matches!(validate_choice(&[], "anything"), Err(AdvisorError::Unavailable(_))));
}

#[tokio::test]
async fn opt_in_and_model_choice_are_required() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let Some(db) = pool().await else { return };
    let owner = user(&db, "opt-in").await;
    let log = Arc::new(Mutex::new(MockLog::default()));
    let addr = mock_engine(log.clone(), &["advisor-model"], None).await;
    let st = test_state(db.clone(), addr, 1).await;
    let (_, _, asst, _) = question_and_reply(&db, owner, "q", "a").await;

    assert!(matches!(review(&st, owner, asst).await, Err(AdvisorError::Off)));
    configure(&st, owner, None, None, None).await;
    assert!(matches!(review(&st, owner, asst).await, Err(AdvisorError::NoModel)));
    // Neither failure called the engine or wrote a review row.
    assert!(log.lock().unwrap().completions.is_empty());
    let mut tx = db::tenant_tx(&db, owner).await.unwrap();
    assert!(super::list_reviews(&mut tx, None, None, 10).await.unwrap().is_empty());
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn review_is_bounded_attributed_and_tied_to_the_reviewed_revision() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let Some(db) = pool().await else { return };
    let owner = user(&db, "bounded").await;
    let log = Arc::new(Mutex::new(MockLog::default()));
    let addr = mock_engine(log.clone(), &["advisor-model", "chat-model"], None).await;
    let st = test_state(db.clone(), addr, 1).await;
    let (_, _, asst, run_id) = question_and_reply(&db, owner, &"q".repeat(9000), &"a".repeat(20_000)).await;
    configure(&st, owner, Some("advisor-model"), Some(512), None).await;

    let r = review(&st, owner, asst).await.expect("review");
    assert_eq!(r.status, "done");
    assert_eq!(r.model, "advisor-model", "attribution is the actual advisor model");
    assert_eq!(r.message_id, asst);
    assert_eq!(r.run_id, Some(run_id));
    assert_eq!(r.reviewed["message_id"], json!(asst));
    assert_eq!(r.reviewed["run_id"], json!(run_id));
    assert_eq!(r.reviewed["run_status"], json!("done"));
    assert_eq!(r.bounds["max_output_tokens"], json!(512));
    assert_eq!(r.bounds["engine_calls"], json!(1));

    let requests = log.lock().unwrap().completions.clone();
    assert_eq!(requests.len(), 1, "one bounded engine call, no loop");
    let body = &requests[0];
    assert_eq!(body["model"], json!("advisor-model"));
    assert_eq!(body["max_tokens"], json!(512));
    assert!(body.get("tools").is_none(), "the advisor gets no tools");
    assert_eq!(body["messages"][0]["role"], json!("system"));
    let sent = body["messages"][1]["content"].as_str().unwrap();
    assert!(sent.len() < 3_000 + 8_000 + 200, "prompt input is clipped ({})", sent.len());
    assert_eq!(r.advice, "advice attempt 1");
}

#[tokio::test]
async fn unavailable_model_fails_clearly_without_fallback() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let Some(db) = pool().await else { return };
    let owner = user(&db, "gone-model").await;
    let log = Arc::new(Mutex::new(MockLog::default()));
    let addr = mock_engine(log.clone(), &["chat-model"], None).await;
    let st = test_state(db.clone(), addr, 1).await;
    let (_, _, asst, _) = question_and_reply(&db, owner, "q", "a").await;
    configure(&st, owner, Some("retired-model"), None, None).await;

    match review(&st, owner, asst).await {
        Err(AdvisorError::Unavailable(m)) => {
            assert_eq!(m, "retired-model");
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }
    // No silent fallback: the completions endpoint was never called and nothing was stored.
    assert!(log.lock().unwrap().completions.is_empty());
    let mut tx = db::tenant_tx(&db, owner).await.unwrap();
    assert!(super::list_reviews(&mut tx, None, None, 10).await.unwrap().is_empty());
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn review_does_not_mutate_conversation_memory_or_messages() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let Some(db) = pool().await else { return };
    let owner = user(&db, "read-only").await;
    let log = Arc::new(Mutex::new(MockLog::default()));
    let addr = mock_engine(log.clone(), &["advisor-model"], None).await;
    let st = test_state(db.clone(), addr, 1).await;
    let (conv, _, asst, _) = question_and_reply(&db, owner, "q", "a").await;
    configure(&st, owner, Some("advisor-model"), None, None).await;
    // Existing memory must be untouched by advice.
    let mut tx = db::tenant_tx(&db, owner).await.unwrap();
    crate::learning::memory::insert(&mut tx, owner, "memory", "keep me", &crate::learning::memory::Provenance::user()).await.unwrap();
    let before_conv = crate::store::get_conversation(&mut tx, conv).await.unwrap();
    let before_msg = crate::store::get_message(&mut tx, asst).await.unwrap();
    tx.commit().await.unwrap();

    let r = review(&st, owner, asst).await.expect("review");
    assert_eq!(r.status, "done");

    let mut tx = db::tenant_tx(&db, owner).await.unwrap();
    let after_conv = crate::store::get_conversation(&mut tx, conv).await.unwrap();
    let after_msg = crate::store::get_message(&mut tx, asst).await.unwrap();
    assert_eq!(after_conv.updated_at, before_conv.updated_at, "advice does not touch the conversation");
    assert_eq!(after_conv.active_leaf, before_conv.active_leaf);
    assert_eq!((after_msg.content, after_msg.status), (before_msg.content, before_msg.status));
    let n_messages: i64 = sqlx::query_scalar("SELECT count(*) FROM messages WHERE conversation_id = $1")
        .bind(conv)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(n_messages, 2, "advice is not a chat message (and cannot be reviewed again)");
    let mem: Vec<String> = sqlx::query_scalar("SELECT content FROM memory_entries")
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    assert_eq!(mem, vec!["keep me".to_string()], "advice never writes durable memory");
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn two_accounts_are_isolated() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let Some(db) = pool().await else { return };
    let (a, b) = (user(&db, "alice").await, user(&db, "bob").await);
    let log = Arc::new(Mutex::new(MockLog::default()));
    let addr = mock_engine(log.clone(), &["advisor-model"], None).await;
    let st = test_state(db.clone(), addr, 1).await;
    let (_, _, asst, _) = question_and_reply(&db, a, "q", "a").await;
    configure(&st, a, Some("advisor-model"), None, None).await;
    let r = review(&st, a, asst).await.expect("review");

    // Bob sees neither Alice's settings nor her reviews.
    let mut tx = db::tenant_tx(&db, b).await.unwrap();
    let s = settings(&mut tx).await.unwrap();
    assert!(!s.enabled && s.model.is_none());
    assert!(super::list_reviews(&mut tx, None, None, 10).await.unwrap().is_empty());
    assert!(matches!(super::get_review(&mut tx, r.id).await, Err(sqlx::Error::RowNotFound)));
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM advisor_reviews WHERE owner_id = $1")
        .bind(a)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(n, 0, "reviews leak across tenants");
    // Bob cannot review Alice's message (RLS hides it) or write a row in her name.
    drop(tx);
    configure(&st, b, Some("advisor-model"), None, None).await;
    assert!(matches!(review(&st, b, asst).await, Err(AdvisorError::NotFound)));
    let mut tx = db::tenant_tx(&db, b).await.unwrap();
    let forged = sqlx::query(
        "INSERT INTO advisor_reviews (id, owner_id, conversation_id, message_id, model, status, reviewed, bounds)
         VALUES ($1, $2, $3, $4, 'x', 'done', '{}', '{}')",
    )
    .bind(db::new_id())
    .bind(a)
    .bind(r.conversation_id)
    .bind(asst)
    .execute(&mut *tx)
    .await;
    assert!(forged.is_err(), "inserting a review owned by another user must fail");
}

#[tokio::test]
async fn daily_cap_bounds_calls() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let Some(db) = pool().await else { return };
    let owner = user(&db, "daily-cap").await;
    let log = Arc::new(Mutex::new(MockLog::default()));
    let addr = mock_engine(log.clone(), &["advisor-model"], None).await;
    let st = test_state(db.clone(), addr, 1).await;
    let (_, _, asst, _) = question_and_reply(&db, owner, "q", "a").await;
    configure(&st, owner, Some("advisor-model"), None, Some(1)).await;

    assert!(review(&st, owner, asst).await.is_ok());
    assert!(matches!(review(&st, owner, asst).await, Err(AdvisorError::DailyCap(1))));
    assert_eq!(log.lock().unwrap().completions.len(), 1, "the cap blocks the second engine call");
}

#[tokio::test]
async fn foreground_chat_preempts_and_blocks_advice() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let Some(db) = pool().await else { return };
    let owner = user(&db, "preempt").await;
    let log = Arc::new(Mutex::new(MockLog::default()));
    let gate = Arc::new(Gate::default());
    let addr = mock_engine(log.clone(), &["advisor-model"], Some(gate.clone())).await;
    let st = test_state(db.clone(), addr, 1).await;
    let (_, _, asst, _) = question_and_reply(&db, owner, "q", "a").await;
    configure(&st, owner, Some("advisor-model"), None, None).await;

    let st2 = st.clone();
    let advice = tokio::spawn(async move { review(&st2, owner, asst).await });
    tokio::time::timeout(Duration::from_secs(2), gate.started.notified()).await.unwrap();

    // Foreground chat arrives: the in-flight advice call is aborted and the
    // retry cannot start while the interactive guard is alive.
    let guard = st.engine_slots.interactive();
    tokio::time::sleep(Duration::from_millis(1_500)).await; // past the settle delay
    assert_eq!(log.lock().unwrap().completions.len(), 1, "no advice call while foreground work holds the engine");
    assert!(!advice.is_finished());
    gate.release.notify_one();
    drop(guard);

    let r = tokio::time::timeout(Duration::from_secs(10), advice).await.unwrap().unwrap().expect("review");
    assert_eq!(r.status, "done");
    assert_eq!(r.advice, "advice attempt 2", "the preempted call was retried after yielding");
    assert_eq!(log.lock().unwrap().completions.len(), 2, "aborted attempt plus one retry");
}

#[tokio::test]
async fn one_review_per_user_at_a_time() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let Some(db) = pool().await else { return };
    let owner = user(&db, "busy").await;
    let log = Arc::new(Mutex::new(MockLog::default()));
    let gate = Arc::new(Gate::default());
    let addr = mock_engine(log.clone(), &["advisor-model"], Some(gate.clone())).await;
    let st = test_state(db.clone(), addr, 1).await;
    let (_, _, asst, _) = question_and_reply(&db, owner, "q", "a").await;
    configure(&st, owner, Some("advisor-model"), None, None).await;

    let st2 = st.clone();
    let first = tokio::spawn(async move { review(&st2, owner, asst).await });
    tokio::time::timeout(Duration::from_secs(2), gate.started.notified()).await.unwrap();
    assert!(matches!(review(&st, owner, asst).await, Err(AdvisorError::Busy)));
    gate.release.notify_one();
    let r = tokio::time::timeout(Duration::from_secs(10), first).await.unwrap().unwrap().expect("review");
    assert_eq!(r.status, "done");
    assert_eq!(log.lock().unwrap().completions.len(), 1);
}
