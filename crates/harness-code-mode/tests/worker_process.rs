use harness_code_mode::{ErrorKind, Executor};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

const WORKER: &str = env!("CARGO_BIN_EXE_harness-code-mode-worker");

#[tokio::test]
async fn packaged_worker_executes_json() {
    let output = Executor::with_worker_path(WORKER)
        .unwrap()
        .execute(
            "return {worker: true};",
            vec![],
            |_| async { Ok(Value::Null) },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(output, r#"{"worker":true}"#);
}

#[tokio::test]
async fn native_sparse_json_is_killed_by_parent() {
    let entered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observed = entered.clone();
    let start = std::time::Instant::now();
    let error = Executor::with_worker_path(WORKER)
        .unwrap()
        .execute_with_timeout(
            "await tools.call('entered'); return JSON.stringify({}, new Array(4294967295));",
            vec![serde_json::json!({"name":"entered"})],
            move |_| {
                observed.store(true, std::sync::atomic::Ordering::SeqCst);
                async { Ok(Value::Null) }
            },
            CancellationToken::new(),
            std::time::Duration::from_secs(1),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Timeout);
    assert!(
        entered.load(std::sync::atomic::Ordering::SeqCst),
        "worker did not reach program execution"
    );
    assert!(
        start.elapsed() < std::time::Duration::from_secs(3),
        "native loop was not killed"
    );
}

#[cfg(feature = "test-worker")]
mod adversarial {
    use super::*;
    use serde_json::json;
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };
    const FIXTURE: &str = env!("CARGO_BIN_EXE_harness-code-mode-protocol-fixture");

    async fn fixture(
        source: &str,
        calls: Arc<AtomicUsize>,
    ) -> Result<String, harness_code_mode::Error> {
        Executor::with_worker_path(FIXTURE)
            .unwrap()
            .execute_with_timeout(
                source,
                vec![json!({"name":"allowed"}), json!({"name":"code_mode"})],
                move |_| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    async { Ok(Value::Null) }
                },
                CancellationToken::new(),
                Duration::from_secs(3),
            )
            .await
    }

    #[tokio::test]
    async fn invalid_frames_exit_and_ids_do_not_dispatch() {
        for source in [
            "malformed",
            "identity",
            "oversized_frame",
            "truncated",
            "abrupt",
            "out_of_order",
            "oversized_arguments",
        ] {
            let calls = Arc::new(AtomicUsize::new(0));
            let error = fixture(source, calls.clone()).await.unwrap_err();
            assert_eq!(error.kind, ErrorKind::Worker, "{source}: {error}");
            assert_eq!(calls.load(Ordering::SeqCst), 0, "{source}");
        }
    }

    #[tokio::test]
    async fn parent_rejects_duplicate_ids_and_excess_calls() {
        for (source, maximum) in [("repeated_id", 1), ("excess_calls", 32)] {
            let calls = Arc::new(AtomicUsize::new(0));
            assert_eq!(
                fixture(source, calls.clone()).await.unwrap_err().kind,
                ErrorKind::Worker
            );
            assert!(calls.load(Ordering::SeqCst) <= maximum);
        }
    }

    #[tokio::test]
    async fn parent_enforces_authority_and_terminal_state() {
        let calls = Arc::new(AtomicUsize::new(0));
        for source in ["unknown", "recursive"] {
            assert_eq!(
                fixture(source, calls.clone()).await.unwrap(),
                r#"{"denied":true}"#
            );
        }
        assert_eq!(
            fixture("late_call", calls.clone()).await.unwrap(),
            r#"{"done":true}"#
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn parent_bounds_input_budget_and_final_output() {
        let calls = Arc::new(AtomicUsize::new(0));
        let output = fixture("input_budget", calls.clone()).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 16);
        assert_eq!(output, r#"{"denied":16}"#);
        assert_eq!(
            fixture("oversized_result", calls).await.unwrap_err().kind,
            ErrorKind::OutputLimit
        );
    }

    #[tokio::test]
    async fn child_does_not_inherit_parent_environment() {
        assert!(std::env::var_os("PATH").is_some());
        let result = fixture("environment", Arc::new(AtomicUsize::new(0)))
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&result).unwrap(),
            json!({"path":false,"marker":false})
        );
    }

    #[tokio::test]
    async fn deadline_covers_worker_that_never_replies() {
        for source in ["stall", "partial_stall", "stop_reading_replies"] {
            let started = std::time::Instant::now();
            let result = Executor::with_worker_path(FIXTURE)
                .unwrap()
                .execute_with_timeout(
                    source,
                    vec![json!({"name":"allowed"})],
                    |_| async { Ok(json!("x".repeat(64000))) },
                    CancellationToken::new(),
                    Duration::from_millis(100),
                )
                .await
                .unwrap_err();
            assert_eq!(result.kind, ErrorKind::Timeout);
            assert!(started.elapsed() < Duration::from_secs(2), "{source}");
        }
    }

    #[tokio::test]
    async fn child_cannot_exceed_parent_dispatch_concurrency() {
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let a = active.clone();
        let m = maximum.clone();
        let output = Executor::with_worker_path(FIXTURE)
            .unwrap()
            .execute(
                "parallel",
                vec![json!({"name":"allowed"})],
                move |_| {
                    let active = a.clone();
                    let maximum = m.clone();
                    async move {
                        let count = active.fetch_add(1, Ordering::SeqCst) + 1;
                        maximum.fetch_max(count, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(15)).await;
                        active.fetch_sub(1, Ordering::SeqCst);
                        Ok(Value::Null)
                    }
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(output, "32");
        assert_eq!(maximum.load(Ordering::SeqCst), 4);
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }
}
