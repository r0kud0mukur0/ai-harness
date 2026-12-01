//! End-to-end test of the unified activity view and monthly recap:
//! month/year boundaries, empty periods, measured/estimated/legacy-unknown
//! usage mixes, time zones, two-account isolation and duplicate events.
//! Needs `DATABASE_URL` (a plain role); skipped when unset.

use reqwest::{Method as M, StatusCode};
use serde_json::{Value, json};
use sqlx::Row;
use uuid::Uuid;

use crate::{accounts, db, e2e_identity};

/// One conversation + assistant message + run, fully linked.
struct SeedRun {
    conversation: Uuid,
    run: Uuid,
}

async fn seed_run(
    tx: &mut db::Tx,
    owner: Uuid,
    title: &str,
    origin: &str,
    status: &str,
    started: &str,
    ended: Option<&str>,
    usage: Option<Value>,
) -> SeedRun {
    let c = db::new_id();
    sqlx::query("INSERT INTO conversations (id, owner_id, model, title, origin) VALUES ($1, $2, 'mock', $3, $4)")
        .bind(c)
        .bind(owner)
        .bind(title)
        .bind(origin)
        .execute(&mut **tx)
        .await
        .unwrap();
    let m = db::new_id();
    sqlx::query("INSERT INTO messages (id, owner_id, conversation_id, role, content, status, usage, created_at) VALUES ($1, $2, $3, 'assistant', 'answer', 'done', $4, $5::timestamptz)")
        .bind(m)
        .bind(owner)
        .bind(c)
        .bind(usage)
        .bind(started)
        .execute(&mut **tx)
        .await
        .unwrap();
    let r = db::new_id();
    sqlx::query("INSERT INTO runs (id, owner_id, conversation_id, assistant_message_id, status, started_at, ended_at) VALUES ($1, $2, $3, $4, $5, $6::timestamptz, $7::timestamptz)")
        .bind(r)
        .bind(owner)
        .bind(c)
        .bind(m)
        .bind(status)
        .bind(started)
        .bind(ended)
        .execute(&mut **tx)
        .await
        .unwrap();
    SeedRun { conversation: c, run: r }
}

#[tokio::test]
async fn activity_view_and_monthly_recap() {
    let Some(h) = e2e_identity::start().await else {
        eprintln!("DATABASE_URL not set: skipping activity e2e test");
        return;
    };
    let alice = accounts::create_user(&h.db, &e2e_identity::uniq("activity-a"), "Activity Alice", "user", None).await.unwrap();
    let (token_a, _) = accounts::create_session(&h.db, alice.id, "Activity A", 1).await.unwrap();
    let bob = accounts::create_user(&h.db, &e2e_identity::uniq("activity-b"), "Activity Bob", "user", None).await.unwrap();
    let (token_b, _) = accounts::create_session(&h.db, bob.id, "Activity B", 1).await.unwrap();

    // ---- Seed Alice's November (UTC) work. ----
    let mut tx = db::tenant_tx(&h.db, alice.id).await.unwrap();
    // Chat run, provider-measured usage.
    let chat = seed_run(
        &mut tx,
        alice.id,
        "Chat work",
        "chat",
        "done",
        "2026-11-10T10:00:00Z",
        Some("2026-11-10T10:01:00Z"),
        Some(json!({"prompt_tokens": 60, "completion_tokens": 40, "total_tokens": 100, "measured_tokens": 100, "estimated_tokens": 0, "estimated": false})),
    )
    .await;
    // Scheduled job, legacy usage JSON without the measured/estimated split.
    let job = seed_run(
        &mut tx,
        alice.id,
        "Job conversation",
        "job",
        "done",
        "2026-11-11T10:00:00Z",
        Some("2026-11-11T10:00:30Z"),
        Some(json!({"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15})),
    )
    .await;
    let schedule = db::new_id();
    sqlx::query("INSERT INTO schedules (id, owner_id, name, kind, expr, prompt) VALUES ($1, $2, 'Nightly summary', 'cron', '0 7 1 1 *', 'summarize')")
        .bind(schedule)
        .bind(alice.id)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO schedule_runs (id, owner_id, schedule_id, run_id, conversation_id, status, started_at, ended_at) VALUES ($1, $2, $3, $4, $5, 'done', '2026-11-11T10:00:00Z', '2026-11-11T10:00:30Z')")
        .bind(db::new_id())
        .bind(alice.id)
        .bind(schedule)
        .bind(job.run)
        .bind(job.conversation)
        .execute(&mut *tx)
        .await
        .unwrap();
    // Subagent run with estimated usage.
    let sub = seed_run(
        &mut tx,
        alice.id,
        "Subagent work",
        "subagent",
        "failed",
        "2026-11-12T10:00:00Z",
        Some("2026-11-12T10:02:00Z"),
        Some(json!({"total_tokens": 25, "measured_tokens": 0, "estimated_tokens": 25, "estimated": true})),
    )
    .await;
    sqlx::query("UPDATE runs SET parent_run_id = $2 WHERE id = $1")
        .bind(sub.run)
        .bind(chat.run)
        .execute(&mut *tx)
        .await
        .unwrap();
    // Remote run (agent session on the conversation), still running, approval pending.
    let remote = seed_run(&mut tx, alice.id, "Remote session", "chat", "running", "2026-11-13T10:00:00Z", None, None).await;
    sqlx::query("INSERT INTO agent_sessions (id, owner_id, conversation_id, host, cwd) VALUES ($1, $2, $3, 'workstation', '/srv')")
        .bind(db::new_id())
        .bind(alice.id)
        .bind(remote.conversation)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO approvals (id, owner_id, run_id, tool, summary) VALUES ($1, $2, $3, 'run_shell', 'rm -rf build')")
        .bind(db::new_id())
        .bind(alice.id)
        .bind(remote.run)
        .execute(&mut *tx)
        .await
        .unwrap();
    // Boundary run: October in UTC, November 1st in Europe/Istanbul (UTC+3, no DST).
    let boundary = seed_run(
        &mut tx,
        alice.id,
        "Boundary chat",
        "chat",
        "done",
        "2026-10-31T22:30:00Z",
        Some("2026-10-31T22:31:00Z"),
        Some(json!({"total_tokens": 7, "measured_tokens": 7, "estimated_tokens": 0})),
    )
    .await;
    // MCP task waiting on input, an ingested capture, a stopped meeting.
    sqlx::query("INSERT INTO mcp_tasks (id, owner_id, server_id, server_name, run_id, conversation_id, provider_task_id, tool_name, status, expires_at) VALUES ($1, $2, $3, 'filesrv', $4, $5, 'pt-1', 'read_all', 'input_required', '2026-12-01T00:00:00Z')")
        .bind(db::new_id())
        .bind(alice.id)
        .bind(db::new_id())
        .bind(chat.run)
        .bind(chat.conversation)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE mcp_tasks SET created_at = '2026-11-14T10:00:00Z' WHERE provider_task_id = 'pt-1'")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO lifeos_captures (id, owner_id, source, content, dedupe_hash, state, captured_at) VALUES ($1, $2, 'paste', 'a captured note', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'ready', '2026-11-15T10:00:00Z')")
        .bind(db::new_id())
        .bind(alice.id)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO meetings (id, owner_id, title, status, started_at, stopped_at) VALUES ($1, $2, 'Weekly sync', 'stopped', '2026-11-16T10:00:00Z', '2026-11-16T11:00:00Z')")
        .bind(db::new_id())
        .bind(alice.id)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    // ---- Activity list: statuses, sources, dedupe. ----
    let (status, list) = h.call(M::GET, "/v1/activity?limit=100", Some(&token_a), None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let items = list["data"].as_array().unwrap();
    let by_key = |prefix: &str, id: Uuid| items.iter().find(|i| i["id"].as_str() == Some(&format!("{prefix}:{id}"))).cloned();
    let scheduled = by_key("run", job.run).expect("scheduled run listed");
    assert_eq!(scheduled["source"], "schedule");
    assert_eq!(scheduled["status"], "completed");
    assert_eq!(scheduled["title"], "Nightly summary");
    // The same run appears exactly once even though schedule_runs also links it.
    assert_eq!(items.iter().filter(|i| i["run_id"].as_str() == Some(&job.run.to_string())).count(), 1);
    assert_eq!(by_key("run", sub.run).unwrap()["source"], "subagent");
    assert_eq!(by_key("run", sub.run).unwrap()["status"], "failed");
    let remote_item = by_key("run", remote.run).unwrap();
    assert_eq!(remote_item["source"], "remote");
    assert_eq!(remote_item["status"], "waiting-approval", "pending approval lifts running to waiting-approval");
    assert_eq!(by_key("run", chat.run).unwrap()["source"], "chat");
    let mcp = items.iter().find(|i| i["source"] == "mcp").expect("mcp task listed");
    assert_eq!(mcp["status"], "waiting-approval");
    assert_eq!(mcp["source_status"], "input_required");
    let capture = items.iter().find(|i| i["source"] == "capture").expect("capture listed");
    assert_eq!(capture["status"], "completed");
    let meeting = items.iter().find(|i| i["source"] == "meeting").expect("meeting listed");
    assert_eq!(meeting["title"], "Weekly sync");
    assert_eq!(meeting["status"], "completed");
    // Navigation references are present for runs and MCP tasks.
    assert_eq!(scheduled["conversation_id"].as_str(), Some(job.conversation.to_string()).as_deref());
    assert!(mcp["run_id"].as_str().is_some());
    // Filters.
    let (_, only_schedule) = h.call(M::GET, "/v1/activity?source=schedule", Some(&token_a), None).await;
    assert_eq!(only_schedule["data"].as_array().unwrap().len(), 1);
    let (_, waiting) = h.call(M::GET, "/v1/activity?status=waiting-approval", Some(&token_a), None).await;
    assert_eq!(waiting["data"].as_array().unwrap().len(), 2, "remote run + MCP task");
    let (bad, _) = h.call(M::GET, "/v1/activity?status=bogus", Some(&token_a), None).await;
    assert_eq!(bad, StatusCode::BAD_REQUEST);

    // Paging never repeats an item (replayed pages do not double-count).
    let mut seen = std::collections::HashSet::new();
    let mut cursor = String::new();
    loop {
        let (s, page) = h.call(M::GET, &format!("/v1/activity?limit=2{cursor}"), Some(&token_a), None).await;
        assert_eq!(s, StatusCode::OK);
        for item in page["data"].as_array().unwrap() {
            assert!(seen.insert(item["id"].as_str().unwrap().to_string()), "duplicate {}", item["id"]);
        }
        match page["next"].as_object() {
            Some(next) => {
                cursor = format!("&before={}&before_id={}", next["before"].as_str().unwrap(), next["before_id"].as_str().unwrap());
                if seen.len() > 50 {
                    panic!("pagination did not terminate");
                }
            }
            None => break,
        }
    }
    assert_eq!(seen.len(), 8, "5 runs + 1 MCP task + 1 capture + 1 meeting");

    // ---- Monthly recap: boundaries, mix, comparison. ----
    let (status, recap) = h.call(M::GET, "/v1/activity/recap?month=2026-11", Some(&token_a), None).await;
    assert_eq!(status, StatusCode::OK, "{recap}");
    assert_eq!(recap["tz"], "UTC");
    assert_eq!(recap["period"]["start"], "2026-11-01T00:00:00Z");
    assert_eq!(recap["period"]["end"], "2026-12-01T00:00:00Z");
    assert_eq!(recap["previous_period"]["month"], "2026-10");
    let cur = &recap["current"];
    // 4 November runs in UTC (chat, job, subagent, remote); the boundary run is October.
    assert_eq!(cur["runs"], 4);
    assert_eq!(cur["runs_by_source"]["chat"], 1);
    assert_eq!(cur["runs_by_source"]["schedule"], 1);
    assert_eq!(cur["runs_by_source"]["subagent"], 1);
    assert_eq!(cur["runs_by_source"]["remote"], 1);
    assert_eq!(cur["runs_by_status"]["completed"], 2);
    assert_eq!(cur["runs_by_status"]["failed"], 1);
    assert_eq!(cur["runs_by_status"]["waiting-approval"], 1);
    assert_eq!(cur["tokens_measured"], 100, "only the chat run is fully measured");
    assert_eq!(cur["tokens_estimated"], 25);
    assert_eq!(cur["tokens_unknown"], 15, "legacy usage JSON without the split");
    assert_eq!(cur["messages_without_usage"], 1, "the remote run's message has no usage");
    assert_eq!(cur["messages_assistant"], 4);
    assert_eq!(cur["elapsed_seconds"], 210.0, "60 + 30 + 120s; the running run is excluded");
    assert_eq!(cur["runs_without_elapsed"], 1);
    assert_eq!(cur["meetings"], 1);
    assert_eq!(cur["captures"], 1);
    assert_eq!(cur["mcp_tasks"], 1);
    // The scheduled run's tokens are counted once, via its message usage.
    assert_eq!(recap["sources"]["schedule_runs"], 1);
    assert_eq!(recap["previous"]["runs"], 1, "boundary run lands in October (UTC)");
    assert_eq!(recap["previous"]["tokens_measured"], 7);

    // Same month in Europe/Istanbul pulls the boundary run into November.
    let (_, recap_kw) = h.call(M::GET, "/v1/activity/recap?month=2026-11&tz=Europe%2FIstanbul", Some(&token_a), None).await;
    assert_eq!(recap_kw["period"]["start"], "2026-10-31T21:00:00Z");
    assert_eq!(recap_kw["current"]["runs"], 5);
    assert_eq!(recap_kw["current"]["tokens_measured"], 107);
    assert_eq!(recap_kw["previous"]["runs"], 0);

    // Empty period: zeros, not an error.
    let (status, empty) = h.call(M::GET, "/v1/activity/recap?month=2020-02", Some(&token_a), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty["current"]["runs"], 0);
    assert_eq!(empty["current"]["tokens_measured"], 0);
    // Replaying the recap changes nothing.
    let (_, again) = h.call(M::GET, "/v1/activity/recap?month=2026-11", Some(&token_a), None).await;
    assert_eq!(again["current"], recap["current"]);
    // Bad input is rejected.
    assert_eq!(h.call(M::GET, "/v1/activity/recap?month=2026-13", Some(&token_a), None).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(h.call(M::GET, "/v1/activity/recap?month=2026-11&tz=Nowhere%2FLand", Some(&token_a), None).await.0, StatusCode::BAD_REQUEST);

    // ---- Export. ----
    let resp = h.get_raw("/v1/activity/export?month=2026-11", &token_a).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.headers()["content-disposition"].to_str().unwrap().contains("harness-recap-2026-11.json"));
    let exported: Value = resp.json().await.unwrap();
    assert_eq!(exported["recap"]["current"], recap["current"]);
    let exported_ids: std::collections::HashSet<_> =
        exported["items"].as_array().unwrap().iter().map(|i| i["id"].as_str().unwrap().to_string()).collect();
    assert_eq!(exported_ids.len(), exported["items"].as_array().unwrap().len(), "export has no duplicate items");
    assert!(exported_ids.contains(&format!("run:{}", boundary.run)) == false, "October run is outside November UTC");
    assert!(exported_ids.contains(&format!("run:{}", job.run)));

    // ---- Two-account isolation. ----
    let (status, bob_list) = h.call(M::GET, "/v1/activity?limit=100", Some(&token_b), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bob_list["data"].as_array().unwrap().len(), 0, "Bob sees none of Alice's work");
    let (_, bob_recap) = h.call(M::GET, "/v1/activity/recap?month=2026-11", Some(&token_b), None).await;
    assert_eq!(bob_recap["current"]["runs"], 0);
    // Bob cannot reach Alice's rows even by guessing ids.
    let (_, bob_export) = h.call(M::GET, "/v1/activity/export?month=2026-11", Some(&token_b), None).await;
    assert_eq!(bob_export["items"].as_array().unwrap().len(), 0);
    // Auth is required.
    assert_eq!(h.call(M::GET, "/v1/activity", None, None).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(h.call(M::GET, "/v1/activity/recap?month=2026-11", None, None).await.0, StatusCode::UNAUTHORIZED);

    // The seeded schema rows are really there (guard against silently empty fixtures).
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM runs")
        .fetch_one(&mut *db::tenant_tx(&h.db, alice.id).await.unwrap())
        .await
        .unwrap();
    assert_eq!(n, 5);
    let row = sqlx::query("SELECT id FROM schedule_runs WHERE run_id = $1")
        .bind(job.run)
        .fetch_one(&mut *db::tenant_tx(&h.db, alice.id).await.unwrap())
        .await
        .unwrap();
    let _: Uuid = row.get("id");

    h.cleanup().await;
}
