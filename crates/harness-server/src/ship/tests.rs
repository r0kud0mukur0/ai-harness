//! Database tests for /ship: prepare parsing, the explicit publish path
//! (idempotent, concurrent-safe, never replayed when uncertain), the bounded
//! monitor, RLS isolation and restart recovery.
//!
//! A fake CLI replaces the computer: it consumes `tool.request` items from the
//! agent session's connect stream and answers through `AgentHub::complete`.
//! No HTTP server, no model, no real gh.
//!
//! Needs Postgres like the autonomy tests (HARNESS_TEST_DATABASE_URL).

use std::sync::{Arc, Mutex};

use chrono::Utc;
use futures::StreamExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::*;
use crate::{
    agent::{self, AgentSession},
    autonomy::tests as at,
    db,
};

const REV: &str = "0123456789abcdef0123456789abcdef01234567";

/// Startup recovery and monitor claiming are global operations, and every test
/// shares one database: run the async tests one at a time.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn workspace(db: &PgPool, owner: Uuid) -> AgentSession {
    let mut tx = db::tenant_tx(db, owner).await.unwrap();
    let conv = crate::store::create_conversation(&mut tx, owner, None, "mock", None).await.unwrap();
    let s = agent::upsert(&mut tx, owner, conv.id, "buildbox", "C:/repo", "windows", "cmd", Some("yolo")).await.unwrap();
    tx.commit().await.unwrap();
    s
}

async fn new_request(db: &PgPool, owner: Uuid, session: &AgentSession) -> ShipRequest {
    let mut tx = db::tenant_tx(db, owner).await.unwrap();
    let r = create(&mut tx, owner, session.id, "", "").await.unwrap();
    tx.commit().await.unwrap();
    r
}

async fn row(db: &PgPool, owner: Uuid, id: Uuid) -> ShipRequest {
    let mut tx = db::tenant_tx(db, owner).await.unwrap();
    let r = get(&mut tx, id).await.unwrap();
    tx.commit().await.unwrap();
    r
}

async fn wait_status(db: &PgPool, owner: Uuid, id: Uuid, want: &[&str]) -> ShipRequest {
    for _ in 0..240 {
        let r = row(db, owner, id).await;
        if want.contains(&r.status.as_str()) {
            return r;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let r = row(db, owner, id).await;
    panic!("status never became {want:?} (still {}, error {:?})", r.status, r.error);
}

async fn inbox_titles(db: &PgPool, owner: Uuid) -> Vec<String> {
    let mut tx = db::tenant_tx(db, owner).await.unwrap();
    let items = inbox::list(&mut tx, false, None, 50).await.unwrap();
    tx.commit().await.unwrap();
    items.into_iter().map(|i| i.title).collect()
}

/// What the fake CLI answers per call_id. None = withhold the answer (the
/// computer is "still working"), which is how mid-publish cancel is tested.
type Script = Arc<dyn Fn(&Value) -> Option<(bool, String)> + Send + Sync>;

fn fake_cli(st: &AppState, owner: Uuid, session: &AgentSession, script: Script) -> (tokio::task::JoinHandle<()>, Arc<Mutex<Vec<Value>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let stream = agent::connect(st.clone(), owner, session.clone());
    let (st2, seen2) = (st.clone(), seen.clone());
    let handle = tokio::spawn(async move {
        futures::pin_mut!(stream);
        while let Some((kind, data)) = stream.next().await {
            if kind != "tool.request" {
                continue;
            }
            seen2.lock().unwrap().push(data.clone());
            if let Some((ok, out)) = script(&data) {
                let rid = Uuid::parse_str(data["request_id"].as_str().unwrap()).unwrap();
                st2.agents.complete(owner, rid, ok, out);
            }
        }
    });
    (handle, seen)
}

fn calls(seen: &Arc<Mutex<Vec<Value>>>) -> Vec<String> {
    seen.lock().unwrap().iter().map(|d| d["call_id"].as_str().unwrap_or("").to_string()).collect()
}

fn command(seen: &Arc<Mutex<Vec<Value>>>, call_id: &str) -> Option<String> {
    seen.lock()
        .unwrap()
        .iter()
        .find(|d| d["call_id"] == call_id)
        .map(|d| d["arguments"]["command"].as_str().unwrap_or("").to_string())
}

fn gather1_output() -> String {
    [
        "=== ship:rev ===",
        REV,
        "=== ship:branch ===",
        "feat-ship",
        "=== ship:origin ===",
        "https://github.com/acme/widgets.git",
        "=== ship:base ===",
        "origin/main",
        "=== ship:status ===",
        "=== ship:gh ===",
        "gh version 2.62.0 (2024-11-14)",
    ]
    .join("\n")
}

fn gather2_output() -> String {
    [
        "=== ship:log ===",
        "abc1234 add the thing",
        "=== ship:diffstat ===",
        " src/a.rs | 2 +-",
        "=== ship:diff ===",
        "diff --git a/src/a.rs b/src/a.rs",
        "+new line",
    ]
    .join("\n")
}

fn prepare_script() -> Script {
    Arc::new(|d: &Value| {
        let out = match d["call_id"].as_str().unwrap_or("") {
            "ship_gather_1" => gather1_output(),
            "ship_gather_2" => gather2_output(),
            other => panic!("unexpected tool call {other}"),
        };
        Some((true, out))
    })
}

fn verify_output() -> String {
    format!("{REV}\nfeat-ship")
}

// ---------- validators (pure) ----------

#[test]
fn branch_and_repo_names_are_conservative() {
    assert!(valid_branch("main"));
    assert!(valid_branch("feat/x.y-z_1"));
    for bad in ["", " main", "a b", "a;b", "a$b", "a`b`", "a\"b", "-x", "a&b", &"a".repeat(201)] {
        assert!(!valid_branch(bad), "{bad:?} must be rejected");
    }
    assert!(valid_repo("acme/widgets"));
    assert!(valid_repo("a.b/c_d-e"));
    for bad in ["", "acme", "a/b/c", "a b/c", "a/b c", "/b", "a/", "a$(x)/b"] {
        assert!(!valid_repo(bad), "{bad:?} must be rejected");
    }
}

#[test]
fn title_must_survive_double_quotes_on_every_shell() {
    assert!(shell_safe_title("Add the thing (v2) [skip ci]").is_ok());
    for bad in ["", "  ", "has \"quote\"", "has `tick`", "has $dollar", "has \\backslash", "line\nbreak", &"x".repeat(300)] {
        assert!(shell_safe_title(bad).is_err(), "{bad:?} must be rejected");
    }
}

#[test]
fn parses_github_remote_and_pr_urls() {
    assert_eq!(parse_repo("https://github.com/acme/widgets.git"), Some("acme/widgets".into()));
    assert_eq!(parse_repo("git@github.com:acme/widgets.git"), Some("acme/widgets".into()));
    assert_eq!(parse_repo("ssh://git@github.com/acme/widgets"), Some("acme/widgets".into()));
    assert_eq!(parse_repo("https://gitlab.com/acme/widgets.git"), None);
    assert_eq!(parse_repo("https://github.com/acme"), None);
    assert_eq!(
        parse_pr_url("remote: stuff\nhttps://github.com/acme/widgets/pull/12\n"),
        Some(("https://github.com/acme/widgets/pull/12".into(), "acme/widgets".into(), 12))
    );
    assert_eq!(parse_pr_url("no url here"), None);
    assert_eq!(
        parse_pr_list(r#"[{"number":7,"url":"https://github.com/acme/widgets/pull/7"}]"#),
        Some(("https://github.com/acme/widgets/pull/7".into(), "acme/widgets".into(), 7))
    );
    assert_eq!(parse_pr_list("[]"), None);
}

#[test]
fn gather_sections_and_drafts() {
    let secs = sections(&gather1_output());
    assert_eq!(section(&secs, "rev"), Some(REV));
    assert_eq!(section(&secs, "branch"), Some("feat-ship"));
    assert_eq!(section(&secs, "base"), Some("origin/main"));
    assert_eq!(section(&secs, "status"), None);
    // The gather script never sees the title or body, only validated refs.
    let script = gather_script(Some("main"));
    assert!(script.contains("git log --oneline main..HEAD"));
    assert!(script.contains("git diff main...HEAD"));
    assert_eq!(draft_title("abc1234 add the thing\n", "feat-ship"), "add the thing");
    assert_eq!(draft_title("", "feat/the-thing"), "feat the thing");
    let body = draft_body("abc1234 add the thing", "`cargo test` passed.", " src/a.rs | 2 +-");
    assert!(body.contains("## Summary") && body.contains("- add the thing") && body.contains("## Checks") && body.contains("## Diff"));
}

// ---------- prepare ----------

#[tokio::test]
async fn prepare_ready_with_parsed_fields() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let _serial = SERIAL.lock().await;
    let Some(db) = at::pool().await else { return };
    let owner = at::user(&db, "ship-prep").await;
    let engine = at::mock_engine(Default::default()).await;
    let st = at::test_state(db.clone(), engine).await;
    let session = workspace(&db, owner).await;
    let req = new_request(&db, owner, &session).await;

    let (cli, seen) = fake_cli(&st, owner, &session, prepare_script());
    tokio::spawn(prepare(st.clone(), owner, req.id));
    let done = wait_status(&db, owner, req.id, &["ready", "failed"]).await;
    cli.abort();

    assert_eq!(done.status, "ready", "error: {:?}", done.error);
    assert_eq!(done.title, "add the thing");
    assert_eq!(done.base_branch, "main");
    assert_eq!(done.head_branch, "feat-ship");
    assert_eq!(done.head_revision, REV);
    assert_eq!(done.repo, "acme/widgets");
    assert!(done.gh_available);
    assert_eq!(done.summary, "1 commit ahead of main");
    assert!(done.body.contains("## Summary") && done.body.contains("- add the thing"));
    assert!(done.diff.contains("diff --git"));
    assert_eq!(calls(&seen), vec!["ship_gather_1", "ship_gather_2"]);
    // The gather script is fixed: no user text is interpolated into it.
    let g2 = command(&seen, "ship_gather_2").unwrap();
    assert!(g2.contains("git log --oneline main..HEAD"));
    assert!(!g2.contains("add the thing") && !g2.contains(&req.id.to_string()));
}

#[tokio::test]
async fn prepare_fails_outside_a_git_repo() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let _serial = SERIAL.lock().await;
    let Some(db) = at::pool().await else { return };
    let owner = at::user(&db, "ship-nogit").await;
    let engine = at::mock_engine(Default::default()).await;
    let st = at::test_state(db.clone(), engine).await;
    let session = workspace(&db, owner).await;
    let req = new_request(&db, owner, &session).await;

    let script: Script = Arc::new(|_| Some((true, "=== ship:base ===\norigin/main\n".to_string())));
    let (cli, _seen) = fake_cli(&st, owner, &session, script);
    tokio::spawn(prepare(st.clone(), owner, req.id));
    let done = wait_status(&db, owner, req.id, &["ready", "failed"]).await;
    cli.abort();
    assert_eq!(done.status, "failed");
    assert!(done.error.unwrap().contains("not a git repository"));
}

// ---------- publish ----------

/// Claim and run a publish worker like the API handler does.
async fn run_publish(st: &AppState, db: &PgPool, owner: Uuid, id: Uuid, expected_head: &str) {
    let mut tx = db::tenant_tx(db, owner).await.unwrap();
    let was_uncertain = get(&mut tx, id).await.unwrap().status == "uncertain";
    assert!(claim_for_publish(&mut tx, id).await.unwrap(), "claim must win");
    tx.commit().await.unwrap();
    tokio::spawn(publish(st.clone(), owner, id, expected_head.to_string(), was_uncertain));
}

/// Bring a request to `ready` first.
async fn prepared(st: &AppState, db: &PgPool, owner: Uuid, session: &AgentSession, seen: &Arc<Mutex<Vec<Value>>>) -> ShipRequest {
    let req = new_request(db, owner, session).await;
    tokio::spawn(prepare(st.clone(), owner, req.id));
    let done = wait_status(db, owner, req.id, &["ready"]).await;
    seen.lock().unwrap().clear();
    done
}

fn publish_script(create_out: Option<(bool, String)>) -> Script {
    Arc::new(move |d: &Value| {
        match d["call_id"].as_str().unwrap_or("") {
            "ship_gather_1" => Some((true, gather1_output())),
            "ship_gather_2" => Some((true, gather2_output())),
            "ship_verify" => Some((true, verify_output())),
            "ship_body" => {
                assert_eq!(d["name"], "write_file");
                Some((true, String::new()))
            }
            "ship_create" => create_out.clone(),
            other => panic!("unexpected tool call {other}"),
        }
    })
}

#[tokio::test]
async fn publish_happy_path_is_explicit_and_bounded() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let _serial = SERIAL.lock().await;
    let Some(db) = at::pool().await else { return };
    let owner = at::user(&db, "ship-pub").await;
    let engine = at::mock_engine(Default::default()).await;
    let st = at::test_state(db.clone(), engine).await;
    let session = workspace(&db, owner).await;
    let url = "https://github.com/acme/widgets/pull/12";
    let (cli, seen) = fake_cli(&st, owner, &session, publish_script(Some((true, format!("{url}\n")))));
    let done = prepared(&st, &db, owner, &session, &seen).await;

    run_publish(&st, &db, owner, done.id, REV).await;
    let done = wait_status(&db, owner, done.id, &["published", "failed", "uncertain"]).await;
    cli.abort();

    assert_eq!(done.status, "published", "error: {:?}", done.error);
    assert_eq!(done.pr_url.as_deref(), Some(url));
    assert_eq!(done.pr_number, Some(12));
    assert_eq!(done.pr_repo.as_deref(), Some("acme/widgets"));
    assert_eq!(done.pr_head.as_deref(), Some(REV));
    // The monitor starts enabled and expires exactly 7 days after the publish.
    let monitor = done.monitor.unwrap();
    assert_eq!(monitor["enabled"], json!(true));
    let published_at = done.published_at.unwrap();
    let expires = DateTime::parse_from_rfc3339(monitor["expires_at"].as_str().unwrap()).unwrap();
    assert_eq!((expires.with_timezone(&Utc) - published_at).num_seconds(), MONITOR_MAX_AGE.num_seconds());
    assert!(published_at + MONITOR_MAX_AGE <= Utc::now() + MONITOR_MAX_AGE);

    // The untrusted body travels by structured write_file; the gh command line
    // carries only the validated title/branches/repo, never the body text.
    assert_eq!(calls(&seen), vec!["ship_verify", "ship_body", "ship_create"]);
    let body_call = seen.lock().unwrap().iter().find(|d| d["call_id"] == "ship_body").unwrap().clone();
    assert_eq!(body_call["name"], "write_file");
    assert!(body_call["arguments"]["content"].as_str().unwrap().contains("## Summary"));
    let create = command(&seen, "ship_create").unwrap();
    let want = format!(
        "gh pr create --base main --head feat-ship --title \"add the thing\" --body-file \".harness/ship/{}-body.md\" --repo acme/widgets",
        done.id
    );
    assert_eq!(create, want);
    assert!(!create.contains("## Summary"), "the body must never be interpolated into the shell");
    // Publishing delivered an inbox notice.
    assert!(inbox_titles(&db, owner).await.iter().any(|t| t.contains("Published: add the thing")));
}

#[tokio::test]
async fn publish_rejects_a_mismatched_reviewed_revision() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let _serial = SERIAL.lock().await;
    let Some(db) = at::pool().await else { return };
    let owner = at::user(&db, "ship-rev").await;
    let engine = at::mock_engine(Default::default()).await;
    let st = at::test_state(db.clone(), engine).await;
    let session = workspace(&db, owner).await;
    let (cli, seen) = fake_cli(&st, owner, &session, publish_script(Some((true, "https://github.com/acme/widgets/pull/1\n".into()))));
    let done = prepared(&st, &db, owner, &session, &seen).await;

    run_publish(&st, &db, owner, done.id, "ffffffffffffffffffffffffffffffffffffffff").await;
    let done = wait_status(&db, owner, done.id, &["published", "failed", "uncertain"]).await;
    cli.abort();
    assert_eq!(done.status, "failed");
    assert!(done.error.unwrap().contains("reviewed revision"));
    assert!(!calls(&seen).contains(&"ship_create".to_string()), "nothing may be created");
}

#[tokio::test]
async fn publish_claim_is_atomic_under_concurrency() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let _serial = SERIAL.lock().await;
    let Some(db) = at::pool().await else { return };
    let owner = at::user(&db, "ship-race").await;
    let session = workspace(&db, owner).await;
    let req = new_request(&db, owner, &session).await;
    // Pretend prepare finished.
    let mut tx = db::tenant_tx(&db, owner).await.unwrap();
    sqlx::query("UPDATE ship_requests SET status = 'ready', head_revision = $2 WHERE id = $1")
        .bind(req.id)
        .bind(REV)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let (a, b) = (db.clone(), db.clone());
    let (ra, rb) = tokio::join!(
        async move {
            let mut tx = db::tenant_tx(&a, owner).await.unwrap();
            let r = claim_for_publish(&mut tx, req.id).await.unwrap();
            tx.commit().await.unwrap();
            r
        },
        async move {
            let mut tx = db::tenant_tx(&b, owner).await.unwrap();
            let r = claim_for_publish(&mut tx, req.id).await.unwrap();
            tx.commit().await.unwrap();
            r
        },
    );
    assert!(ra != rb, "exactly one concurrent publish may win the claim");
}

#[tokio::test]
async fn cancelled_publish_is_uncertain_and_retry_only_probes() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let _serial = SERIAL.lock().await;
    let Some(db) = at::pool().await else { return };
    let owner = at::user(&db, "ship-unc").await;
    let engine = at::mock_engine(Default::default()).await;
    let st = at::test_state(db.clone(), engine).await;
    let session = workspace(&db, owner).await;
    // ship_create is never answered: the computer is still working when the
    // user stops the run, so the write outcome is unknown.
    let (cli, seen) = fake_cli(&st, owner, &session, publish_script(None));
    let done = prepared(&st, &db, owner, &session, &seen).await;

    run_publish(&st, &db, owner, done.id, REV).await;
    // Wait until the create call is actually in flight, then cancel the run.
    for _ in 0..200 {
        if calls(&seen).contains(&"ship_create".to_string()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(calls(&seen).contains(&"ship_create".to_string()));
    let run_id = row(&db, owner, done.id).await.run_id.expect("publish run id");
    assert!(st.runs.cancel(run_id, owner), "cancel must find the publish run");
    let done = wait_status(&db, owner, done.id, &["uncertain", "cancelled", "failed"]).await;
    assert_eq!(done.status, "uncertain", "a mid-write cancel is uncertain, never silently cancelled: {:?}", done.error);
    assert!(done.monitor.is_none() || done.monitor.as_ref().unwrap()["enabled"] != json!(true));

    // The retry does not replay the write: it probes read-only first and
    // adopts the PR that the first attempt actually created.
    seen.lock().unwrap().clear();
    let found = json!([{ "number": 7, "url": "https://github.com/acme/widgets/pull/7" }]).to_string();
    let retry: Script = Arc::new(move |d: &Value| {
        match d["call_id"].as_str().unwrap_or("") {
            "ship_verify" => Some((true, verify_output())),
            "ship_probe" => Some((true, found.clone())),
            other => panic!("retry must not call {other}"),
        }
    });
    let (cli2, seen2) = fake_cli(&st, owner, &session, retry);
    run_publish(&st, &db, owner, done.id, REV).await;
    let done = wait_status(&db, owner, done.id, &["published", "failed", "uncertain"]).await;
    cli.abort();
    cli2.abort();

    assert_eq!(done.status, "published", "error: {:?}", done.error);
    assert_eq!(done.pr_number, Some(7));
    assert_eq!(calls(&seen2), vec!["ship_verify", "ship_probe"], "no second create, no body rewrite");
}

// ---------- monitor ----------

/// A published row with a monitor in the given state.
async fn published_with_monitor(db: &PgPool, owner: Uuid, session: &AgentSession, enabled: bool, expires: DateTime<Utc>, next: DateTime<Utc>) -> ShipRequest {
    let req = new_request(db, owner, session).await;
    let monitor = monitor_json(enabled, expires, next, None, None);
    let mut tx = db::tenant_tx(db, owner).await.unwrap();
    sqlx::query(
        "UPDATE ship_requests SET status = 'published', title = 'add the thing', head_branch = 'feat-ship', head_revision = $2,
           pr_url = 'https://github.com/acme/widgets/pull/12', pr_number = 12, pr_repo = 'acme/widgets', pr_head = $2,
           published_at = now(), monitor = $3 WHERE id = $1",
    )
    .bind(req.id)
    .bind(REV)
    .bind(&monitor)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    row(db, owner, req.id).await
}

#[tokio::test]
async fn monitor_expires_without_polling() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let _serial = SERIAL.lock().await;
    let Some(db) = at::pool().await else { return };
    let owner = at::user(&db, "ship-exp").await;
    let engine = at::mock_engine(Default::default()).await;
    let st = at::test_state(db.clone(), engine).await;
    let session = workspace(&db, owner).await;
    let now = Utc::now();
    let req = published_with_monitor(&db, owner, &session, true, now - chrono::Duration::hours(1), now - chrono::Duration::hours(2)).await;

    let script: Script = Arc::new(|_| panic!("an expired monitor must not call the computer"));
    let (cli, _seen) = fake_cli(&st, owner, &session, script);
    let n = poll_due(&st, now).await.unwrap();
    cli.abort();
    assert!(n >= 1);
    let done = row(&db, owner, req.id).await;
    assert_eq!(done.monitor.unwrap()["enabled"], json!(false));
    assert!(inbox_titles(&db, owner).await.iter().any(|t| t.contains("Stopped watching")), "expiry notifies once");
}

#[tokio::test]
async fn monitor_offline_session_only_records_the_error() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let _serial = SERIAL.lock().await;
    let Some(db) = at::pool().await else { return };
    let owner = at::user(&db, "ship-off").await;
    let engine = at::mock_engine(Default::default()).await;
    let st = at::test_state(db.clone(), engine).await;
    let session = workspace(&db, owner).await;
    // No fake CLI: the workspace is disconnected.
    let now = Utc::now();
    let req = published_with_monitor(&db, owner, &session, true, now + MONITOR_MAX_AGE, now - chrono::Duration::minutes(1)).await;

    poll_one(&st, owner, req.id, now).await.unwrap();
    let done = row(&db, owner, req.id).await;
    let m = done.monitor.unwrap();
    assert_eq!(m["enabled"], json!(true), "a disconnected target is retried until expiry");
    assert!(m["last_error"].as_str().unwrap().contains("offline"));
    assert!(inbox_titles(&db, owner).await.is_empty(), "no notification for a transient disconnect");
    let mut tx = db::tenant_tx(&db, owner).await.unwrap();
    set_monitor(&mut tx, req.id, Some(&json!({ "enabled": false }))).await.unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn monitor_stops_when_the_pr_is_gone() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let _serial = SERIAL.lock().await;
    let Some(db) = at::pool().await else { return };
    let owner = at::user(&db, "ship-gone").await;
    let engine = at::mock_engine(Default::default()).await;
    let st = at::test_state(db.clone(), engine).await;
    let session = workspace(&db, owner).await;
    let now = Utc::now();
    let req = published_with_monitor(&db, owner, &session, true, now + MONITOR_MAX_AGE, now - chrono::Duration::minutes(1)).await;

    let script: Script = Arc::new(|d: &Value| {
        assert_eq!(d["call_id"], "ship_poll");
        Some((false, "gh: Could not resolve to a PullRequest with the number 12.".to_string()))
    });
    let (cli, _seen) = fake_cli(&st, owner, &session, script);
    poll_one(&st, owner, req.id, now).await.unwrap();
    cli.abort();
    let done = row(&db, owner, req.id).await;
    assert_eq!(done.monitor.unwrap()["enabled"], json!(false));
    assert!(inbox_titles(&db, owner).await.iter().any(|t| t.contains("Stopped watching")));
}

#[tokio::test]
async fn monitor_notifies_once_per_new_actionable_change() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let _serial = SERIAL.lock().await;
    let Some(db) = at::pool().await else { return };
    let owner = at::user(&db, "ship-mon").await;
    let engine = at::mock_engine(Default::default()).await;
    let st = at::test_state(db.clone(), engine).await;
    let session = workspace(&db, owner).await;
    let now = Utc::now();
    let req = published_with_monitor(&db, owner, &session, true, now + MONITOR_MAX_AGE, now - chrono::Duration::minutes(1)).await;

    let pr_json = Arc::new(Mutex::new(
        json!({ "number": 12, "url": "https://github.com/acme/widgets/pull/12", "state": "OPEN",
                "statusCheckRollup": [{ "conclusion": "SUCCESS" }], "reviews": [] })
        .to_string(),
    ));
    let pr2 = pr_json.clone();
    let script: Script = Arc::new(move |d: &Value| {
        assert_eq!(d["call_id"], "ship_poll");
        Some((true, pr2.lock().unwrap().clone()))
    });
    let (cli, seen) = fake_cli(&st, owner, &session, script);

    // First poll: sets the baseline silently.
    poll_one(&st, owner, req.id, now).await.unwrap();
    assert!(inbox_titles(&db, owner).await.is_empty(), "the baseline poll is silent");
    assert_eq!(command(&seen, "ship_poll").unwrap(), "gh pr view 12 --json number,url,state,title,statusCheckRollup,reviews --repo acme/widgets");

    // The PR is merged: one notification.
    *pr_json.lock().unwrap() = json!({ "number": 12, "url": "https://github.com/acme/widgets/pull/12", "state": "MERGED",
        "statusCheckRollup": [{ "conclusion": "SUCCESS" }], "reviews": [] })
    .to_string();
    poll_one(&st, owner, req.id, now + chrono::Duration::minutes(30)).await.unwrap();
    let titles = inbox_titles(&db, owner).await;
    assert_eq!(titles.iter().filter(|t| t.contains("was merged")).count(), 1, "titles: {titles:?}");

    // Same state again: no repeat.
    poll_one(&st, owner, req.id, now + chrono::Duration::minutes(60)).await.unwrap();
    let titles = inbox_titles(&db, owner).await;
    assert_eq!(titles.iter().filter(|t| t.contains("was merged")).count(), 1, "no duplicate notification");
    cli.abort();
    let mut tx = db::tenant_tx(&db, owner).await.unwrap();
    set_monitor(&mut tx, req.id, Some(&json!({ "enabled": false }))).await.unwrap();
    tx.commit().await.unwrap();
}

// ---------- isolation & recovery ----------

#[tokio::test]
async fn rls_isolates_ship_requests() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let _serial = SERIAL.lock().await;
    let Some(db) = at::pool().await else { return };
    let (a, b) = (at::user(&db, "ship-isa").await, at::user(&db, "ship-isb").await);
    let session = workspace(&db, a).await;
    let req = new_request(&db, a, &session).await;

    let mut tx = db::tenant_tx(&db, b).await.unwrap();
    assert!(list(&mut tx, 100).await.unwrap().is_empty());
    assert!(matches!(get(&mut tx, req.id).await, Err(sqlx::Error::RowNotFound)));
    assert!(!delete(&mut tx, req.id).await.unwrap());
    let upd = sqlx::query("UPDATE ship_requests SET title = 'pwned' WHERE id = $1")
        .bind(req.id)
        .execute(&mut *tx)
        .await
        .unwrap();
    assert_eq!(upd.rows_affected(), 0);
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM ship_requests WHERE owner_id = $1")
        .bind(a)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(n, 0, "ship_requests leaks across tenants");
    tx.commit().await.unwrap();

    let mut sys = db::system_tx(&db).await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM ship_requests WHERE id = $1")
        .bind(req.id)
        .fetch_one(&mut *sys)
        .await
        .unwrap();
    assert_eq!(n, 1);
    sys.rollback().await.unwrap();
}

#[tokio::test]
async fn deleting_the_session_revokes_the_request() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let _serial = SERIAL.lock().await;
    let Some(db) = at::pool().await else { return };
    let owner = at::user(&db, "ship-casc").await;
    let session = workspace(&db, owner).await;
    let req = new_request(&db, owner, &session).await;

    let mut tx = db::tenant_tx(&db, owner).await.unwrap();
    sqlx::query("DELETE FROM agent_sessions WHERE id = $1").bind(session.id).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();

    let mut sys = db::system_tx(&db).await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM ship_requests WHERE id = $1")
        .bind(req.id)
        .fetch_one(&mut *sys)
        .await
        .unwrap();
    assert_eq!(n, 0, "deleting the session must cascade to the ship request");
    sys.rollback().await.unwrap();
}

#[tokio::test]
async fn restart_marks_in_flight_work() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let _serial = SERIAL.lock().await;
    let Some(db) = at::pool().await else { return };
    let owner = at::user(&db, "ship-rec").await;
    let session = workspace(&db, owner).await;
    let preparing = new_request(&db, owner, &session).await;
    let publishing = new_request(&db, owner, &session).await;
    let mut tx = db::tenant_tx(&db, owner).await.unwrap();
    sqlx::query("UPDATE ship_requests SET status = 'ready', head_revision = $2 WHERE id = $1")
        .bind(publishing.id)
        .bind(REV)
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(claim_for_publish(&mut tx, publishing.id).await.unwrap());
    tx.commit().await.unwrap();

    let mut sys = db::system_tx(&db).await.unwrap();
    system_recover(&mut sys).await.unwrap();
    sys.commit().await.unwrap();

    assert_eq!(row(&db, owner, preparing.id).await.status, "failed");
    let p = row(&db, owner, publishing.id).await;
    assert_eq!(p.status, "uncertain");
    assert!(p.error.unwrap().contains("may or may not exist"));
}
