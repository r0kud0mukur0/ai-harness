//! Database tests for /ship: prepare parsing, the explicit publish path
//! (idempotent, concurrent-safe, never replayed when uncertain), the bounded
//! monitor, RLS isolation and restart recovery.
//!
//! A fake CLI replaces the computer: it consumes `tool.request` items from the
//! agent session's connect stream and answers through `AgentHub::complete`.
//! Loopback HTTP and a local Git fixture cover the boundaries; no model or GitHub calls.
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

/// Connect first, then expose each request without answering it. Tests release
/// the real AgentHub wait only after the competing user action has committed.
async fn delayed_cli(st: &AppState, owner: Uuid, session: &AgentSession) -> (tokio::task::JoinHandle<()>, tokio::sync::mpsc::Receiver<Value>) {
    let stream = agent::connect(st.clone(), owner, session.clone());
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (calls_tx, calls_rx) = tokio::sync::mpsc::channel(1);
    let handle = tokio::spawn(async move {
        futures::pin_mut!(stream);
        let mut ready = Some(ready_tx);
        while let Some((kind, mut data)) = stream.next().await {
            if kind == "hello" {
                if let Some(tx) = ready.take() { let _ = tx.send(()); }
            } else if matches!(kind, "tool.request" | "tool.cancel") {
                data["event_kind"] = json!(kind);
                if calls_tx.send(data).await.is_err() { break; }
            }
        }
    });
    tokio::time::timeout(Duration::from_secs(5), ready_rx).await.unwrap().unwrap();
    (handle, calls_rx)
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
    let script = gather_script(Some("main"), "sh");
    assert!(script.contains("git log --oneline main..HEAD"));
    assert!(script.contains("git diff main...HEAD"));
    assert_eq!(draft_title("abc1234 add the thing\n", "feat-ship"), "add the thing");
    assert_eq!(draft_title("", "feat/the-thing"), "feat the thing");
    let body = draft_body("abc1234 add the thing", "`cargo test` passed.", " src/a.rs | 2 +-");
    assert!(body.contains("## Summary") && body.contains("- add the thing") && body.contains("## Checks") && body.contains("## Diff"));
}

#[cfg(windows)]
#[test]
fn gather_and_verify_execute_on_windows_cmd() {
    use std::{fs, path::PathBuf, process::Command};
    struct Fixture { path: PathBuf, parent: PathBuf }
    impl Drop for Fixture {
        fn drop(&mut self) {
            // Delete only this exact generated fixture under the resolved temp directory.
            if let Ok(path) = self.path.canonicalize() {
                if path.parent() == Some(self.parent.as_path()) && path.file_name().unwrap().to_string_lossy().starts_with("harness-ship-cmd-") {
                    let _ = fs::remove_dir_all(path);
                }
            }
        }
    }
    let parent = std::env::temp_dir().canonicalize().unwrap();
    let fixture = Fixture { path: parent.join(format!("harness-ship-cmd-{}", db::new_id())), parent };
    fs::create_dir(&fixture.path).unwrap();
    let git = |args: &[&str]| {
        let output = Command::new("git").current_dir(&fixture.path)
            .env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_CONFIG_GLOBAL", "NUL")
            .args(["-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid", "-c", "commit.gpgsign=false"])
            .args(args).output().unwrap();
        assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    };
    git(&["init", "--initial-branch=main"]);
    fs::write(fixture.path.join("README.md"), "baseline\n").unwrap();
    git(&["add", "README.md"]);
    git(&["commit", "-m", "baseline"]);
    git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(&["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"]);
    git(&["remote", "add", "origin", "https://example.invalid/fixture.git"]);
    git(&["switch", "-c", "feat-fixture"]);
    fs::write(fixture.path.join("README.md"), "baseline\nfixture addition\n").unwrap();
    git(&["commit", "-am", "fixture change"]);
    let head = git(&["rev-parse", "HEAD"]);
    let bin = fixture.path.join(".git/qa-bin");
    fs::create_dir(&bin).unwrap();
    fs::write(bin.join("gh.cmd"), "@echo off\r\necho gh version fixture\r\n").unwrap();
    let mut paths = vec![bin];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()));
    let path = std::env::join_paths(paths).unwrap();
    let cmd = |script: String| {
        let output = Command::new("cmd.exe").args(["/D", "/C", &script]).current_dir(&fixture.path)
            .env("PATH", &path).env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_CONFIG_GLOBAL", "NUL")
            .output().unwrap();
        assert!(output.status.success(), "cmd probe failed: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap()
    };
    for base in [None, Some("main")] {
        let output = cmd(gather_script(base, "cmd.exe"));
        let sections = sections(&output);
        assert_eq!(section(&sections, "rev"), Some(head.as_str()));
        assert_eq!(section(&sections, "branch"), Some("feat-fixture"));
        assert_eq!(section(&sections, "origin"), Some("https://example.invalid/fixture.git"));
        assert_eq!(section(&sections, "base"), Some("origin/main"));
        assert_eq!(section(&sections, "status"), None);
        assert_eq!(section(&sections, "gh"), Some("gh version fixture"));
        if base.is_some() {
            assert!(section(&sections, "log").unwrap().contains("fixture change"));
            assert!(section(&sections, "diffstat").unwrap().contains("README.md"));
            assert!(section(&sections, "diff").unwrap().contains("+fixture addition"));
        }
    }
    let verify = cmd(verify_script("cmd.exe"));
    assert_eq!(verify.lines().map(str::trim).collect::<Vec<_>>(), vec![head.as_str(), "feat-fixture"]);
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

struct ShipHttp { base: String, token: String, app: tokio::task::JoinHandle<()> }
impl Drop for ShipHttp { fn drop(&mut self) { self.app.abort(); } }
impl ShipHttp {
    async fn new(st: &AppState, owner: Uuid) -> Self {
        let token = crate::accounts::create_session(&st.db, owner, "Ship HTTP fixture", 1).await.unwrap().0;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let router = crate::api::router(st.clone());
        let app = tokio::spawn(async move { axum::serve(listener, router).await.unwrap(); });
        Self { base, token, app }
    }
    fn request(&self, method: reqwest::Method, id: Uuid, action: &str, body: Value) -> reqwest::RequestBuilder {
        reqwest::Client::new().request(method, format!("{}/v1/ship/{id}{action}", self.base))
            .bearer_auth(&self.token).json(&body)
    }
}

fn reviewed(row: &ShipRequest) -> Value {
    json!({"expected_head":row.head_revision,"expected_title":row.title,"expected_body":row.body,"expected_base_branch":row.base_branch})
}

#[tokio::test]
async fn publish_http_requires_exact_reviewed_text_and_keeps_owner_scoped_idempotency() {
    use reqwest::{Method, StatusCode};
    let _fixtures = db::TEST_FIXTURES.read().await;
    let _serial = SERIAL.lock().await;
    let Some(db) = at::pool().await else { return };
    let owner = at::user(&db, "ship-review-http").await;
    let other = at::user(&db, "ship-review-other").await;
    let st = at::test_state(db.clone(), at::mock_engine(Default::default()).await).await;
    let session = workspace(&db, owner).await;
    let (cli, seen) = fake_cli(&st, owner, &session, publish_script(Some((true, "https://github.com/acme/widgets/pull/12".into()))));
    let req = prepared(&st, &db, owner, &session, &seen).await;
    let http = ShipHttp::new(&st, owner).await;
    let other_http = ShipHttp::new(&st, other).await;
    let expected = reviewed(&req);
    for field in ["expected_title", "expected_body", "expected_base_branch"] {
        let mut missing = expected.clone();
        missing.as_object_mut().unwrap().remove(field);
        let response = http.request(Method::POST, req.id, "/publish", missing).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let error: Value = response.json().await.unwrap();
        assert_eq!(error["error"]["code"], "bad_request");
        assert!(error["error"]["message"].as_str().unwrap().contains("review"));
        let mut stale = expected.clone();
        stale[field] = json!(format!("{} changed", expected[field].as_str().unwrap()));
        let response = http.request(Method::POST, req.id, "/publish", stale).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }
    assert_eq!(row(&db, owner, req.id).await.status, "ready");
    assert!(calls(&seen).is_empty(), "rejected text cannot start any remote work");
    assert_eq!(other_http.request(Method::POST, req.id, "/publish", expected.clone()).send().await.unwrap().status(), StatusCode::NOT_FOUND);
    let response = http.request(Method::POST, req.id, "/publish", expected.clone()).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let done = wait_status(&db, owner, req.id, &["published", "failed", "uncertain"]).await;
    assert_eq!(done.status, "published", "{:?}", done.error);
    let body_call = seen.lock().unwrap().iter().find(|d| d["call_id"] == "ship_body").unwrap().clone();
    assert_eq!(body_call["arguments"]["content"], req.body);
    let before = calls(&seen);
    let retry = http.request(Method::POST, req.id, "/publish", json!({"expected_head":"old"})).send().await.unwrap();
    assert_eq!(retry.status(), StatusCode::OK, "an owner's published retry is a read, including older clients");
    assert_eq!(retry.json::<Value>().await.unwrap()["pr_url"], done.pr_url.unwrap());
    assert_eq!(calls(&seen), before, "retry cannot replay remote writes");
    assert_eq!(other_http.request(Method::POST, req.id, "/publish", json!({"expected_head":"old"})).send().await.unwrap().status(), StatusCode::NOT_FOUND);
    cli.abort();
    let mut tx = db::tenant_tx(&db, owner).await.unwrap();
    set_monitor(&mut tx, req.id, Some(&json!({"enabled":false}))).await.unwrap();
    tx.commit().await.unwrap();
}

async fn wait_for_ship_lock(db: &PgPool, blocker: i32) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid)) AND query LIKE '%ship_requests%')")
                .bind(blocker).fetch_one(db).await.unwrap();
            if waiting { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("the competing HTTP request reached the actual row lock");
}

#[tokio::test]
async fn publish_http_rechecks_after_edit_wait_and_patch_rechecks_after_publish_wait() {
    use reqwest::{Method, StatusCode};
    let _fixtures = db::TEST_FIXTURES.read().await;
    let _serial = SERIAL.lock().await;
    let Some(db) = at::pool().await else { return };
    let owner = at::user(&db, "ship-review-lock").await;
    let st = at::test_state(db.clone(), at::mock_engine(Default::default()).await).await;
    let session = workspace(&db, owner).await;
    let (cli, seen) = fake_cli(&st, owner, &session, prepare_script());
    let req = prepared(&st, &db, owner, &session, &seen).await;
    let http = ShipHttp::new(&st, owner).await;
    // An edit commits while Publish is waiting. The saved text must be checked
    // after that wait, not from a snapshot obtained before taking the lock.
    let mut edit = db::tenant_tx(&db, owner).await.unwrap();
    get_for_update(&mut edit, req.id).await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *edit).await.unwrap();
    sqlx::query("UPDATE ship_requests SET body = 'Another client edited this' WHERE id = $1").bind(req.id).execute(&mut *edit).await.unwrap();
    let publish = http.request(Method::POST, req.id, "/publish", reviewed(&req));
    let pending = tokio::spawn(async move { publish.send().await.unwrap() });
    wait_for_ship_lock(&db, pid).await;
    edit.commit().await.unwrap();
    assert_eq!(pending.await.unwrap().status(), StatusCode::CONFLICT);
    assert_eq!(row(&db, owner, req.id).await.status, "ready");
    assert!(calls(&seen).is_empty());
    // Conversely, a successful claim holds the row until committing. An edit
    // already waiting on it must see publishing and leave the reviewed text alone.
    let mut claim = db::tenant_tx(&db, owner).await.unwrap();
    let snapshot = get_for_update(&mut claim, req.id).await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *claim).await.unwrap();
    assert!(claim_for_publish(&mut claim, req.id).await.unwrap());
    let patch = http.request(Method::PATCH, req.id, "", json!({"title":"Too late","body":"Too late","base_branch":"release"}));
    let pending = tokio::spawn(async move { patch.send().await.unwrap() });
    wait_for_ship_lock(&db, pid).await;
    claim.commit().await.unwrap();
    assert_eq!(pending.await.unwrap().status(), StatusCode::CONFLICT);
    let after = row(&db, owner, req.id).await;
    assert_eq!((after.title, after.body, after.base_branch), (snapshot.title, snapshot.body, snapshot.base_branch));
    assert!(calls(&seen).is_empty());
    cli.abort();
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
async fn scheduler_tick_does_not_wait_for_a_due_monitor() {
    // This fixture claims database-wide due schedules and monitors.
    let _fixtures = db::TEST_FIXTURES.write().await;
    let _serial = SERIAL.lock().await;
    let Some(db) = at::pool().await else { return };
    let owner = at::user(&db, "ship-tick").await;
    let engine = at::mock_engine(Default::default()).await;
    let st = at::test_state(db.clone(), engine).await;
    let session = workspace(&db, owner).await;
    let now = Utc::now();
    let req = published_with_monitor(&db, owner, &session, true, now + MONITOR_MAX_AGE, now - chrono::Duration::minutes(1)).await;
    let (cli, mut requests) = delayed_cli(&st, owner, &session).await;

    use crate::autonomy::{scheduler, store as astore, when::{Kind, When}};
    let mut tx = db::tenant_tx(&db, owner).await.unwrap();
    let when = When::new(Kind::Interval, "1h", "UTC", now).unwrap();
    let scheduled = astore::create_schedule(&mut tx, owner, astore::NewSchedule {
        name: "runs while monitor waits", when: &when, prompt: "hello", model: Some("mock"),
        // Include the production system/tool prompt reservation; this test is
        // about scheduler admission while remote I/O waits, not token exhaustion.
        notify: false, max_steps: Some(1), max_tokens: Some(4000), max_seconds: Some(30), created_via: "user",
    }).await.unwrap();
    sqlx::query("UPDATE schedules SET next_run_at = now() - interval '1 minute' WHERE id = $1")
        .bind(scheduled.id).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();

    let launched = tokio::time::timeout(Duration::from_secs(5), scheduler::tick_once(&st)).await
        .expect("a due monitor must not hold the schedule tick").unwrap();
    assert!(launched >= 1);
    assert!(requests.try_recv().is_err(), "schedule admission does not run remote polls");

    // The independent monitor worker still makes progress and is finite; its
    // unanswered remote call cannot hold even the next schedule tick.
    let poll_state = st.clone();
    let poll = tokio::spawn(async move { poll_due(&poll_state, now).await });
    let call = tokio::time::timeout(Duration::from_secs(5), requests.recv()).await.unwrap().unwrap();
    assert_eq!(call["call_id"], "ship_poll");
    assert!(!poll.is_finished());
    tokio::time::timeout(Duration::from_secs(5), scheduler::tick_once(&st)).await.unwrap().unwrap();
    assert!(st.agents.complete(owner, Uuid::parse_str(call["request_id"].as_str().unwrap()).unwrap(), true,
        json!({"state":"OPEN","statusCheckRollup":[],"reviews":[]}).to_string()));
    poll.await.unwrap().unwrap();
    cli.abort();
    let mut tx = db::tenant_tx(&db, owner).await.unwrap();
    set_monitor(&mut tx, req.id, Some(&json!({"enabled":false}))).await.unwrap();
    tx.commit().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let mut tx = db::tenant_tx(&db, owner).await.unwrap();
            let status = astore::get_schedule(&mut tx, scheduled.id).await.unwrap().last_status;
            tx.commit().await.unwrap();
            if let Some(status) = status { assert_eq!(status, "done"); break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("the scheduled mock run and its durable completion finish independently");
}

#[tokio::test]
async fn delayed_monitor_results_cannot_undo_stop_or_restart() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let _serial = SERIAL.lock().await;
    let Some(db) = at::pool().await else { return };
    let owner = at::user(&db, "ship-stop-race").await;
    let engine = at::mock_engine(Default::default()).await;
    let st = at::test_state(db.clone(), engine).await;
    let session = workspace(&db, owner).await;
    let (cli, mut requests) = delayed_cli(&st, owner, &session).await;
    for (restart, ok, response) in [
        (false, true, json!({"state":"MERGED","statusCheckRollup":[],"reviews":[]}).to_string()),
        (false, false, "the tool call was dropped".into()),
        (true, false, "gh: Could not resolve to a PullRequest".into()),
    ] {
        let now = Utc::now();
        let req = published_with_monitor(&db, owner, &session, true, now + MONITOR_MAX_AGE, now).await;
        let mut initial = req.monitor.unwrap();
        initial["last_seen"] = json!({"state":"OPEN","checks":"passing","review":"none"});
        let mut tx = db::tenant_tx(&db, owner).await.unwrap();
        set_monitor(&mut tx, req.id, Some(&initial)).await.unwrap();
        tx.commit().await.unwrap();
        let poll_state = st.clone();
        let poll = tokio::spawn(async move { poll_one(&poll_state, owner, req.id, now).await });
        let call = tokio::time::timeout(Duration::from_secs(5), requests.recv()).await.unwrap().unwrap();

        let mut replacement = initial.clone();
        replacement["enabled"] = json!(false);
        let mut tx = db::tenant_tx(&db, owner).await.unwrap();
        set_monitor(&mut tx, req.id, Some(&replacement)).await.unwrap();
        tx.commit().await.unwrap();
        if restart {
            replacement = monitor_json(true, now + MONITOR_MAX_AGE, now + MONITOR_CADENCE, None, None);
            let mut tx = db::tenant_tx(&db, owner).await.unwrap();
            set_monitor(&mut tx, req.id, Some(&replacement)).await.unwrap();
            tx.commit().await.unwrap();
        }
        assert!(st.agents.complete(owner, Uuid::parse_str(call["request_id"].as_str().unwrap()).unwrap(), ok, response));
        poll.await.unwrap().unwrap();
        assert_eq!(row(&db, owner, req.id).await.monitor, Some(replacement), "a stale result cannot change the user's current monitor");
        assert!(inbox_titles(&db, owner).await.is_empty(), "discarded poll results must not notify");
        let mut tx = db::tenant_tx(&db, owner).await.unwrap();
        set_monitor(&mut tx, req.id, Some(&json!({"enabled":false}))).await.unwrap();
        tx.commit().await.unwrap();
    }
    cli.abort();
}

#[tokio::test]
async fn monitor_cancel_reaches_agent_and_discards_late_result() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let _serial = SERIAL.lock().await;
    let Some(db) = at::pool().await else { return };
    let owner = at::user(&db, "ship-monitor-cancel").await;
    let st = at::test_state(db.clone(), at::mock_engine(Default::default()).await).await;
    let session = workspace(&db, owner).await;
    let now = Utc::now();
    let req = published_with_monitor(&db, owner, &session, true, now + MONITOR_MAX_AGE, now).await;
    let (cli, mut requests) = delayed_cli(&st, owner, &session).await;
    let state = st.clone();
    let poll = tokio::spawn(async move { poll_one(&state, owner, req.id, now).await });
    let call = tokio::time::timeout(Duration::from_secs(5), requests.recv()).await.unwrap().unwrap();
    assert_eq!(call["call_id"], "ship_poll");
    let run_id = st.runs.active_in(owner, session.conversation_id).unwrap();
    let run = st.runs.get(run_id, owner).unwrap();
    assert!(st.runs.cancel(run_id, owner));
    tokio::time::timeout(Duration::from_secs(5), poll).await.expect("cancel cannot wait for the remote tool timeout").unwrap().unwrap();
    let cancel = tokio::time::timeout(Duration::from_secs(5), requests.recv()).await.unwrap().unwrap();
    assert_eq!(cancel["event_kind"], "tool.cancel");
    assert_eq!(cancel["request_id"], call["request_id"]);
    let events: Vec<_> = run.subscribe(0).collect().await;
    assert_eq!(events.last().unwrap().data["status"], "cancelled");
    assert!(!st.agents.complete(owner, Uuid::parse_str(call["request_id"].as_str().unwrap()).unwrap(), true,
        json!({"state":"MERGED","statusCheckRollup":[],"reviews":[]}).to_string()), "cancel removes the pending AgentHub request");
    assert_eq!(row(&db, owner, req.id).await.monitor, req.monitor);
    assert!(inbox_titles(&db, owner).await.is_empty());
    cli.abort();
    let mut tx = db::tenant_tx(&db, owner).await.unwrap();
    set_monitor(&mut tx, req.id, Some(&json!({"enabled":false}))).await.unwrap();
    tx.commit().await.unwrap();
}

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
