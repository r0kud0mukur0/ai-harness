//! Generic approvals: a run pauses until a person allows or denies an action.
//!
//! Any tool (CLI agent, sandbox, future connectors) can ask. The question goes
//! out as an `approval.requested` event on the run's own stream and on the
//! owner's `/v1/events` channel, so whichever client is open (CLI prompt,
//! iPhone card, web card) can answer with
//! `POST /v1/runs/{run_id}/approvals/{approval_id}`. The first answer wins.
//! Stopping the run cancels the question; an unanswered one expires.
//!
//! Push hook: [`Approvals::set_hook`] is called for every new question, so the
//! notifications workstream can send an APNs alert without this module
//! knowing about APNs.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};

use chrono::Utc;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{AppState, db, runs::RunState};

/// Invocation cleanup waits for audit closure, even when a tool future is dropped.
#[derive(Default)]
pub(crate) struct Cleanup {
    active: std::sync::atomic::AtomicUsize,
    idle: tokio::sync::Notify,
}
impl Cleanup {
    pub(crate) fn track(self: &Arc<Self>) -> CleanupGuard {
        self.active.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        CleanupGuard(self.clone())
    }
    pub(crate) async fn wait(&self) {
        loop {
            let notified = self.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.active.load(std::sync::atomic::Ordering::SeqCst) == 0 { return; }
            notified.await;
        }
    }
}
pub(crate) struct CleanupGuard(Arc<Cleanup>);
impl Drop for CleanupGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        self.0.idle.notify_waiters();
    }
}
#[derive(Clone)]
pub(crate) struct ToolScope {
    pub call_id: String,
    pub parent_call_id: Option<String>,
    pub cleanup: Arc<Cleanup>,
}
tokio::task_local! { pub(crate) static TOOL_SCOPE: ToolScope; }

/// How long a question waits before it counts as denied.
pub const EXPIRES_AFTER: Duration = Duration::from_secs(30 * 60);

/// One "always allow" choice offered with a question, e.g.
/// `{scope: "command", label: "Always allow `cargo test` in this session"}`.
#[derive(Debug, Clone)]
pub struct AlwaysOption {
    pub scope: &'static str,
    pub label: String,
}

/// What the caller wants approved.
#[derive(Debug, Clone)]
pub struct Request {
    pub conversation_id: Uuid,
    /// Tool name (`run_shell`, `write_file`, …).
    pub tool: String,
    /// One line for the card/prompt: "Run `cargo test` on laptop".
    pub summary: String,
    /// The tool arguments, shown in full when expanded.
    pub arguments: Value,
    /// Where it runs, e.g. `agent:laptop` or `sandbox`.
    pub source: String,
    pub always: Vec<AlwaysOption>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    pub approved: bool,
    /// The "always" scope picked (one of the offered `AlwaysOption::scope`s).
    pub always: Option<String>,
    /// approved | denied | cancelled | expired
    pub outcome: &'static str,
    /// Device label of whoever answered.
    pub by: Option<String>,
    pub reason: Option<String>,
}

impl Decision {
    fn closed(outcome: &'static str) -> Self {
        Self { approved: false, always: None, outcome, by: None, reason: None }
    }
}

struct Pending {
    owner: Uuid,
    run_id: Uuid,
    info: Value,
    always_scopes: Vec<&'static str>,
    tx: oneshot::Sender<Decision>,
}

pub type Hook = Arc<dyn Fn(Uuid, &Value) + Send + Sync>;

#[derive(Default)]
pub struct Approvals {
    pending: Mutex<HashMap<Uuid, Pending>>,
    hook: RwLock<Option<Hook>>,
}

#[derive(Debug, PartialEq)]
pub enum AnswerError {
    NotFound,
    BadScope,
}

impl Approvals {
    /// Called with (owner, approval event data) for every new question.
    #[allow(dead_code)] // for the notifications (APNs) workstream
    pub fn set_hook(&self, hook: Hook) {
        *self.hook.write().unwrap() = Some(hook);
    }

    /// Open questions of one user (for clients that join late).
    pub fn pending_for(&self, owner: Uuid) -> Vec<Value> {
        let p = self.pending.lock().unwrap();
        let mut v: Vec<Value> = p.values().filter(|x| x.owner == owner).map(|x| x.info.clone()).collect();
        v.sort_by(|a, b| a["created_at"].as_str().cmp(&b["created_at"].as_str()));
        v
    }

    /// Answer a question. The first answer wins; later ones get NotFound.
    pub fn answer(&self, owner: Uuid, run_id: Uuid, id: Uuid, d: Decision) -> Result<(), AnswerError> {
        let mut p = self.pending.lock().unwrap();
        match p.get(&id) {
            Some(x) if x.owner == owner && x.run_id == run_id => {
                if let Some(s) = &d.always {
                    if !x.always_scopes.contains(&s.as_str()) {
                        return Err(AnswerError::BadScope);
                    }
                }
            }
            _ => return Err(AnswerError::NotFound),
        }
        let x = p.remove(&id).expect("checked above");
        let _ = x.tx.send(d);
        Ok(())
    }

    fn register(&self, id: Uuid, pending: Pending) {
        self.pending.lock().unwrap().insert(id, pending);
    }

    fn forget(&self, id: Uuid) {
        self.pending.lock().unwrap().remove(&id);
    }
}

/// Ask, wait for the answer (or the run being stopped, or expiry), and report it.
///
/// The cleanup runs in a detached worker so a caller that stops waiting (run
/// cancellation, deadline) still leaves the pending entry, resolved event and
/// audit row closed. The wrapper's drop guard cancels the worker's caller token;
/// dropping the `JoinHandle` detaches the worker so it can finish its cleanup.
pub async fn request(st: &AppState, run: &Arc<RunState>, owner: Uuid, run_id: Uuid, req: Request) -> Decision {
    let caller = CancellationToken::new();
    let _drop_guard = caller.clone().drop_guard();
    let scope = TOOL_SCOPE.try_with(Clone::clone).ok();
    let cleanup = scope.as_ref().map(|scope| scope.cleanup.track());
    let st = st.clone();
    let run = run.clone();
    let handle = tokio::spawn(async move {
        let _cleanup = cleanup;
        worker(st, run, owner, run_id, req, caller, scope).await
    });
    match handle.await {
        Ok(d) => d,
        Err(_) => Decision::closed("cancelled"),
    }
}

async fn worker(st: AppState, run: Arc<RunState>, owner: Uuid, run_id: Uuid, req: Request, caller: CancellationToken, scope: Option<ToolScope>) -> Decision {
    let id = db::new_id();
    let info = json!({
        "approval_id": id,
        "run_id": run_id,
        "conversation_id": req.conversation_id,
        "tool_call_id": scope.as_ref().map(|s| &s.call_id),
        "parent_call_id": scope.as_ref().and_then(|s| s.parent_call_id.as_ref()),
        "tool": req.tool,
        "summary": req.summary,
        "arguments": req.arguments,
        "source": req.source,
        "always_options": req.always.iter().map(|a| json!({ "scope": a.scope, "label": a.label })).collect::<Vec<_>>(),
        "created_at": Utc::now(),
        "expires_at": Utc::now() + chrono::Duration::from_std(EXPIRES_AFTER).unwrap(),
    });
    let (tx, rx) = oneshot::channel();
    let cancel = run.cancel_token();

    // Nothing was opened yet, so there is nothing to clean up.
    if caller.is_cancelled() || cancel.is_cancelled() {
        return Decision::closed("cancelled");
    }

    st.approvals.register(
        id,
        Pending { owner, run_id, info: info.clone(), always_scopes: req.always.iter().map(|a| a.scope).collect(), tx },
    );
    // Finish this write even if the caller is gone, so the close below always
    // follows a committed open (no close-before-open race).
    audit_open(&st, owner, id, run_id, &req).await;

    let d = if caller.is_cancelled() || cancel.is_cancelled() {
        Decision::closed("cancelled")
    } else {
        run.emit("approval.requested", info.clone());
        st.events.publish(owner, "approval.requested", info.clone());
        let hook = st.approvals.hook.read().unwrap().clone();
        if let Some(h) = hook {
            h(owner, &info);
        }

        tokio::select! {
            r = rx => r.unwrap_or_else(|_| Decision::closed("cancelled")),
            _ = cancel.cancelled() => Decision::closed("cancelled"),
            _ = caller.cancelled() => Decision::closed("cancelled"),
            _ = tokio::time::sleep(EXPIRES_AFTER) => Decision::closed("expired"),
        }
    };
    st.approvals.forget(id);

    let resolved = json!({
        "approval_id": id, "run_id": run_id, "conversation_id": req.conversation_id,
        "tool_call_id": scope.as_ref().map(|s| &s.call_id),
        "parent_call_id": scope.as_ref().and_then(|s| s.parent_call_id.as_ref()),
        "decision": d.outcome, "always": d.always, "by": d.by, "reason": d.reason,
    });
    run.emit("approval.resolved", resolved.clone());
    st.events.publish(owner, "approval.resolved", resolved);
    audit_close(&st, owner, id, &d).await;
    d
}

/// One ordered audit transaction. Server-side timeouts make a wedged row or
/// database a definite rollback (startup recovery closes the orphan), never an
/// uncertain COMMIT abandoned by an outer client timeout.
async fn audit_tx(st: &AppState, owner: Uuid) -> sqlx::Result<db::Tx> {
    let mut tx = db::tenant_tx(&st.db, owner).await?;
    sqlx::query("SET LOCAL statement_timeout = '30s'").execute(&mut *tx).await?;
    sqlx::query("SET LOCAL lock_timeout = '30s'").execute(&mut *tx).await?;
    Ok(tx)
}

async fn audit_open(st: &AppState, owner: Uuid, id: Uuid, run_id: Uuid, req: &Request) {
    let r = async {
        let mut tx = audit_tx(st, owner).await?;
        sqlx::query("INSERT INTO approvals (id, owner_id, run_id, tool, summary, arguments) VALUES ($1, $2, $3, $4, $5, $6)")
            .bind(id)
            .bind(owner)
            .bind(run_id)
            .bind(&req.tool)
            .bind(&req.summary)
            .bind(&req.arguments)
            .execute(&mut *tx)
            .await?;
        tx.commit().await
    }
    .await;
    if let Err(e) = r {
        tracing::warn!(error = %e, "recording approval failed");
    }
}

async fn audit_close(st: &AppState, owner: Uuid, id: Uuid, d: &Decision) {
    let r = async {
        let mut tx = audit_tx(st, owner).await?;
        sqlx::query("UPDATE approvals SET decision = $2, always = $3, decided_by = $4, decided_at = now() WHERE id = $1")
            .bind(id)
            .bind(d.outcome)
            .bind(&d.always)
            .bind(&d.by)
            .execute(&mut *tx)
            .await?;
        tx.commit().await
    }
    .await;
    if let Err(e) = r {
        tracing::warn!(error = %e, "recording approval answer failed");
    }
}

/// Startup recovery: questions do not survive a restart.
pub async fn close_orphaned(tx: &mut db::Tx) -> sqlx::Result<u64> {
    let r = sqlx::query("UPDATE approvals SET decision = 'cancelled', decided_at = now() WHERE decision IS NULL")
        .execute(&mut **tx)
        .await?;
    Ok(r.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending(owner: Uuid, run_id: Uuid) -> (Pending, oneshot::Receiver<Decision>) {
        let (tx, rx) = oneshot::channel();
        (Pending { owner, run_id, info: json!({ "created_at": "x" }), always_scopes: vec!["tool"], tx }, rx)
    }

    fn yes(always: Option<&str>) -> Decision {
        Decision { approved: true, always: always.map(str::to_string), outcome: "approved", by: Some("phone".into()), reason: None }
    }

    #[tokio::test]
    async fn first_answer_wins_and_owner_is_checked() {
        let a = Approvals::default();
        let (owner, run, id) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let (p, rx) = pending(owner, run);
        a.register(id, p);
        assert_eq!(a.pending_for(owner).len(), 1);
        assert_eq!(a.pending_for(Uuid::now_v7()).len(), 0);
        // Someone else, or the wrong run, cannot answer.
        assert_eq!(a.answer(Uuid::now_v7(), run, id, yes(None)), Err(AnswerError::NotFound));
        assert_eq!(a.answer(owner, Uuid::now_v7(), id, yes(None)), Err(AnswerError::NotFound));
        // Only offered scopes are accepted.
        assert_eq!(a.answer(owner, run, id, yes(Some("everything"))), Err(AnswerError::BadScope));
        assert_eq!(a.answer(owner, run, id, yes(Some("tool"))), Ok(()));
        assert_eq!(a.answer(owner, run, id, yes(None)), Err(AnswerError::NotFound));
        assert_eq!(rx.await.unwrap().always.as_deref(), Some("tool"));
        assert!(a.pending_for(owner).is_empty());
    }
}
