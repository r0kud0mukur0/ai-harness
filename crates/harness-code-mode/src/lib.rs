//! Bounded, host-isolated JavaScript execution for tool composition.
//!
//! Each invocation gets a fresh QuickJS runtime. Only `tools.call` and
//! `tools.list` cross the host boundary; tool calls run on the parent's Tokio
//! runtime while a capped child process drives the interpreter.
//!
//! The parent kills and reaps a child process at its deadline, including during
//! non-interruptible native built-ins. This is not an OS security sandbox or a
//! whole-process RSS limit; all real tool authority remains in the parent.

mod process;
mod protocol;
use protocol::bounded_json;

use std::{
    collections::HashSet,
    fmt,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use tokio::sync::{Notify, Semaphore, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub const MAX_SOURCE_BYTES: usize = 32 * 1024;
pub const MAX_MEMORY_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_STACK_BYTES: usize = 256 * 1024;
pub const MAX_TOOL_CALLS: usize = 32;
pub const MAX_PARALLEL_CALLS: usize = 4;
pub const MAX_CALL_INPUT_BYTES: usize = 64 * 1024;
pub const MAX_CALL_RESULT_BYTES: usize = 64 * 1024;
pub const MAX_BRIDGE_BYTES: usize = 1024 * 1024;
pub const MAX_OUTPUT_BYTES: usize = 32 * 1024;
pub const MAX_DEFINITIONS: usize = 128;
pub const MAX_DEFINITION_BYTES: usize = 256 * 1024;
pub const MAX_ERROR_BYTES: usize = 4096;
pub const MAX_WORKERS: usize = 4;
pub const TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    InvalidInput,
    Cancelled,
    Timeout,
    MemoryLimit,
    StackLimit,
    OutputLimit,
    Script,
    Worker,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub kind: ErrorKind,
    pub message: String,
}

impl Error {
    fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: clip(&message.into(), MAX_ERROR_BYTES),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

pub struct ToolCall {
    /// Zero-based invocation order, unique within this code-mode call.
    pub sequence: usize,
    pub name: String,
    pub arguments: Json,
}

pub type ToolFuture = Pin<Box<dyn Future<Output = Result<Json, String>> + Send + 'static>>;

pub trait Dispatcher: Send + Sync + 'static {
    /// Keep cancellable work in this future. Dropping it must cancel pending approval
    /// or tool work; detached tasks and already-committed side effects cannot be undone here.
    fn call(&self, call: ToolCall) -> ToolFuture;
}

impl<F, Fut> Dispatcher for F
where
    F: Fn(ToolCall) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Json, String>> + Send + 'static,
{
    fn call(&self, call: ToolCall) -> ToolFuture {
        Box::pin(self(call))
    }
}

#[derive(Clone)]
pub struct Executor {
    workers: Arc<Semaphore>,
    worker_path: PathBuf,
}

impl Default for Executor {
    fn default() -> Self {
        static WORKERS: OnceLock<Arc<Semaphore>> = OnceLock::new();
        Self {
            workers: WORKERS
                .get_or_init(|| Arc::new(Semaphore::new(MAX_WORKERS)))
                .clone(),
            worker_path: std::env::current_exe()
                .map(|p| p.with_file_name(worker_name()))
                .unwrap_or_default(),
        }
    }
}

fn worker_name() -> &'static str {
    if cfg!(windows) {
        "harness-code-mode-worker.exe"
    } else {
        "harness-code-mode-worker"
    }
}

impl Executor {
    /// Use an administrator-controlled absolute executable path. Never derive this
    /// from an untrusted request. Default locates the packaged sibling worker.
    pub fn with_worker_path(path: impl AsRef<Path>) -> Result<Self, Error> {
        if !path.as_ref().is_absolute() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "worker path must be absolute",
            ));
        }
        let path = path
            .as_ref()
            .canonicalize()
            .map_err(|_| Error::new(ErrorKind::Worker, "Code Mode worker is not installed"))?;
        if !path.is_file() {
            return Err(Error::new(
                ErrorKind::Worker,
                "Code Mode worker is not a file",
            ));
        }
        Ok(Self {
            worker_path: path,
            ..Self::default()
        })
    }

    /// Run source as the body of an async function. `definitions` uses
    /// `{name, description?, parameters?}` entries and is also the allow-list.
    pub async fn execute<D>(
        &self,
        source: &str,
        definitions: Vec<Json>,
        dispatcher: D,
        parent: CancellationToken,
    ) -> Result<String, Error>
    where
        D: Dispatcher,
    {
        self.execute_with_timeout(source, definitions, dispatcher, parent, TIMEOUT)
            .await
    }

    /// Use an earlier parent deadline; callers cannot extend the absolute 120-second cap.
    pub async fn execute_with_timeout<D>(
        &self,
        source: &str,
        definitions: Vec<Json>,
        dispatcher: D,
        parent: CancellationToken,
        timeout: Duration,
    ) -> Result<String, Error>
    where
        D: Dispatcher,
    {
        if source.len() > MAX_SOURCE_BYTES {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!("JavaScript source exceeds {MAX_SOURCE_BYTES} bytes"),
            ));
        }
        if source.trim().is_empty() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "JavaScript source is empty",
            ));
        }
        let deadline = tokio::time::Instant::now() + timeout.min(TIMEOUT);
        let workers = self.workers.clone();
        let permit = tokio::select! {
            biased;
            _ = parent.cancelled() => return Err(Error::new(ErrorKind::Cancelled, "Code Mode was cancelled")),
            _ = tokio::time::sleep_until(deadline) => return Err(Error::new(ErrorKind::Timeout, "Code Mode timed out before starting")),
            p = workers.acquire_owned() => p.map_err(|_| Error::new(ErrorKind::Worker, "Code Mode worker pool is closed"))?,
        };

        let cancel = parent.child_token();
        let state = Arc::new(Invocation::new(definitions, Arc::new(dispatcher), cancel)?);
        let _cleanup = InvocationGuard(state.clone());
        let path = self.worker_path.clone();
        let source = source.to_owned();
        let dispatcher_runtime = tokio::runtime::Handle::current();
        let (reply, worker) = oneshot::channel();
        std::thread::Builder::new()
            .name("code-mode-supervisor".into())
            .spawn(move || {
                let result = (|| {
                    // Retain the slot through runtime shutdown, including all pipe helpers.
                    let _permit = permit;
                    let _cleanup = InvocationGuard(state.clone());
                    // Windows Tokio pipes use blocking helpers. Give only the two pipe
                    // directions their own pool; unrelated host work cannot queue them.
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .max_blocking_threads(2)
                        .build()
                        .map_err(|_| {
                            Error::new(
                                ErrorKind::Worker,
                                "Could not start the Code Mode supervisor",
                            )
                        })?;
                    runtime.block_on(process::supervise(
                        path,
                        source,
                        state,
                        dispatcher_runtime,
                        deadline,
                    ))
                })();
                let _ = reply.send(result);
            })
            .map_err(|_| {
                Error::new(
                    ErrorKind::Worker,
                    "Could not start the Code Mode supervisor",
                )
            })?;
        worker
            .await
            .unwrap_or_else(|_| Err(Error::new(ErrorKind::Worker, "Code Mode supervisor failed")))
    }
}

struct InvocationGuard(Arc<Invocation>);

impl Drop for InvocationGuard {
    fn drop(&mut self) {
        self.0.cancel_and_abort();
    }
}

struct Reply {
    payload: Vec<u8>,
    error: bool,
}

struct Invocation {
    allowed: HashSet<String>,
    definitions: String,
    dispatcher: Arc<dyn Dispatcher>,
    cancel: CancellationToken,
    parallel: Semaphore,
    calls: AtomicUsize,
    bytes: AtomicUsize,
    active: AtomicUsize,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    idle: Notify,
}

impl Invocation {
    fn new(
        definitions: Vec<Json>,
        dispatcher: Arc<dyn Dispatcher>,
        cancel: CancellationToken,
    ) -> Result<Self, Error> {
        if definitions.len() > MAX_DEFINITIONS {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!("Code Mode supports at most {MAX_DEFINITIONS} advertised tools"),
            ));
        }
        let mut allowed = HashSet::new();
        for def in &definitions {
            let Some(name) = def["name"]
                .as_str()
                .filter(|n| !n.is_empty() && n.len() <= 128)
            else {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "Every advertised tool needs a bounded name",
                ));
            };
            allowed.insert(name.to_string());
        }
        let definitions =
            bounded_json(&Json::Array(definitions), MAX_DEFINITION_BYTES).map_err(|_| {
                Error::new(
                    ErrorKind::InvalidInput,
                    format!("Tool definitions exceed {MAX_DEFINITION_BYTES} bytes"),
                )
            })?;
        let definitions = String::from_utf8(definitions).map_err(|_| {
            Error::new(
                ErrorKind::InvalidInput,
                "Tool definitions are not UTF-8 JSON",
            )
        })?;
        Ok(Self {
            allowed,
            definitions,
            dispatcher,
            cancel,
            parallel: Semaphore::new(MAX_PARALLEL_CALLS),
            calls: AtomicUsize::new(0),
            bytes: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
            tasks: Mutex::new(Vec::new()),
            idle: Notify::new(),
        })
    }

    fn charge(&self, bytes: usize) -> Result<(), String> {
        let mut old = self.bytes.load(Ordering::Relaxed);
        loop {
            let Some(new) = old.checked_add(bytes).filter(|n| *n <= MAX_BRIDGE_BYTES) else {
                return Err(format!(
                    "tool bridge exceeds its {MAX_BRIDGE_BYTES} byte budget"
                ));
            };
            match self
                .bytes
                .compare_exchange_weak(old, new, Ordering::SeqCst, Ordering::Relaxed)
            {
                Ok(_) => return Ok(()),
                Err(n) => old = n,
            }
        }
    }

    fn start(
        self: &Arc<Self>,
        name: String,
        arguments: Option<String>,
        handle: &tokio::runtime::Handle,
    ) -> Result<oneshot::Receiver<Reply>, String> {
        let sequence = self.calls.fetch_add(1, Ordering::SeqCst);
        if sequence >= MAX_TOOL_CALLS {
            return Err(format!(
                "Code Mode allows at most {MAX_TOOL_CALLS} tool calls"
            ));
        }
        if name == "code_mode" || !self.allowed.contains(&name) {
            return Err(format!(
                "tool {name:?} is not available to this Code Mode call"
            ));
        }
        let raw = arguments.unwrap_or_else(|| "{}".into());
        if raw.len() > MAX_CALL_INPUT_BYTES {
            return Err(format!(
                "tool arguments exceed {MAX_CALL_INPUT_BYTES} bytes"
            ));
        }
        let arguments: Json = serde_json::from_str(&raw)
            .map_err(|_| "tool arguments are not valid JSON".to_string())?;
        if !arguments.is_object() {
            return Err("tool arguments must be a JSON object".into());
        }
        self.charge(raw.len())?;
        let mut tasks = self.tasks.lock().unwrap();
        if self.cancel.is_cancelled() {
            return Err("Code Mode was cancelled".into());
        }

        let (tx, rx) = oneshot::channel();
        self.active.fetch_add(1, Ordering::SeqCst);
        // Capture the guard before spawning so abort-before-first-poll also decrements.
        let active = ActiveGuard(self.clone());
        let this = self.clone();
        let task = handle.spawn(async move {
            let _active = active;
            let result = async {
                let _permit = tokio::select! {
                    p = this.parallel.acquire() => p.map_err(|_| "tool concurrency limiter closed".to_string())?,
                    _ = this.cancel.cancelled() => return Err("Code Mode was cancelled".into()),
                };
                if this.cancel.is_cancelled() {
                    return Err("Code Mode was cancelled".into());
                }
                let call = ToolCall { sequence, name, arguments };
                tokio::select! {
                    r = this.dispatcher.call(call) => r,
                    _ = this.cancel.cancelled() => Err("Code Mode was cancelled".into()),
                }
            }
            .await;
            let (payload, error) = match result {
                Ok(value) => match bounded_json(&value, MAX_CALL_RESULT_BYTES) {
                    Ok(v) => (v, false),
                    Err(_) => (b"\"tool result exceeds 65536 bytes\"".to_vec(), true),
                },
                Err(e) => {
                    let e = clip(&e, MAX_ERROR_BYTES);
                    (serde_json::to_vec(&Json::String(e)).unwrap_or_else(|_| b"\"tool failed\"".to_vec()), true)
                }
            };
            let reply = if payload.len() > MAX_CALL_RESULT_BYTES {
                Reply { payload: b"\"tool result exceeds 65536 bytes\"".to_vec(), error: true }
            } else if let Err(e) = this.charge(payload.len()) {
                Reply { payload: serde_json::to_vec(&Json::String(e)).unwrap(), error: true }
            } else {
                Reply { payload, error }
            };
            let _ = tx.send(reply);
        });
        tasks.push(task);
        Ok(rx)
    }

    fn cancel_and_abort(&self) {
        self.cancel.cancel();
        for task in self.tasks.lock().unwrap().drain(..) {
            task.abort();
        }
    }

    async fn abort_and_drain(&self) {
        self.cancel_and_abort();
        while self.active.load(Ordering::SeqCst) != 0 {
            let notified = self.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.active.load(Ordering::SeqCst) == 0 {
                break;
            }
            notified.await;
        }
    }
}

struct ActiveGuard(Arc<Invocation>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
        self.0.idle.notify_waiters();
    }
}

fn clip(value: &str, max: usize) -> String {
    if value.len() <= max {
        return value.to_string();
    }
    let mut end = max;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_string()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::time::Instant;

    use serde_json::json;
    use tokio::sync::Notify;

    use super::*;

    fn defs(names: &[&str]) -> Vec<Json> {
        names
            .iter()
            .map(|name| json!({"name": name, "parameters": {"type": "object"}}))
            .collect()
    }

    fn value(value: Json) -> impl Fn(ToolCall) -> ToolFuture + Clone + Send + Sync + 'static {
        move |_| Box::pin(std::future::ready(Ok(value.clone())))
    }

    fn executor() -> Executor {
        Executor {
            workers: Arc::new(Semaphore::new(MAX_WORKERS)),
            worker_path: std::env::current_exe()
                .unwrap()
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join(worker_name()),
        }
    }

    async fn run<D: Dispatcher>(
        source: &str,
        names: &[&str],
        dispatcher: D,
    ) -> Result<String, Error> {
        executor()
            .execute_with_timeout(
                source,
                defs(names),
                dispatcher,
                CancellationToken::new(),
                Duration::from_secs(2),
            )
            .await
    }

    #[tokio::test]
    async fn independent_calls_overlap_and_results_can_be_filtered() {
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let a = active.clone();
        let m = maximum.clone();
        let output = run(
            r#"
            const [a, b] = await Promise.all([
                tools.call('left', {query: 'a'}),
                tools.call('right', {query: 'b'})
            ]);
            return {names: [a.name, b.name], total: a.items.length + b.items.length};
            "#,
            &["left", "right"],
            move |call: ToolCall| {
                let active = a.clone();
                let maximum = m.clone();
                Box::pin(async move {
                    let n = active.fetch_add(1, Ordering::SeqCst) + 1;
                    maximum.fetch_max(n, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    Ok(json!({"name": call.name, "items": [call.arguments["query"], "discard"]}))
                })
            },
        )
        .await
        .unwrap();
        assert_eq!(maximum.load(Ordering::SeqCst), 2);
        assert_eq!(
            serde_json::from_str::<Json>(&output).unwrap(),
            json!({"names": ["left", "right"], "total": 4})
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dispatcher_stays_on_the_callers_runtime() {
        let output = run(
            "return await tools.call('runtime');",
            &["runtime"],
            |_| async {
                Ok(Json::Bool(matches!(
                    tokio::runtime::Handle::current().runtime_flavor(),
                    tokio::runtime::RuntimeFlavor::MultiThread
                )))
            },
        )
        .await
        .unwrap();
        assert_eq!(output, "true");
    }

    #[tokio::test]
    async fn dependent_calls_preserve_order_and_use_prior_json() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        let output = run(
            r#"
            const first = await tools.call('first', {n: 2});
            const second = await tools.call('second', {n: first.next});
            return second.values.filter(x => x > 3);
            "#,
            &["first", "second"],
            move |call: ToolCall| {
                let seen = s.clone();
                Box::pin(async move {
                    seen.lock().unwrap().push(call.name.clone());
                    if call.name == "first" {
                        Ok(json!({"next": 3}))
                    } else {
                        Ok(json!({"values": [call.arguments["n"], 4, 2]}))
                    }
                })
            },
        )
        .await
        .unwrap();
        assert_eq!(*seen.lock().unwrap(), ["first", "second"]);
        assert_eq!(output, "[4]");
    }

    #[tokio::test]
    async fn denied_unknown_and_recursive_calls_execute_nothing() {
        let executions = Arc::new(AtomicUsize::new(0));
        let e = executions.clone();
        let output = run(
            r#"
            const errors = [];
            for (const name of ['write_file', 'unknown', 'code_mode']) {
                try { await tools.call(name, {run_id: 'another-run', content: 'no'}); }
                catch (e) { errors.push(e.message); }
            }
            return errors;
            "#,
            &["write_file"],
            move |call: ToolCall| {
                let executions = e.clone();
                Box::pin(async move {
                    if call.name == "write_file" {
                        return Err("the user denied this action".into());
                    }
                    executions.fetch_add(1, Ordering::SeqCst);
                    Ok(Json::Null)
                })
            },
        )
        .await
        .unwrap();
        assert_eq!(executions.load(Ordering::SeqCst), 0);
        let errors: Vec<String> = serde_json::from_str(&output).unwrap();
        assert!(errors[0].contains("denied"));
        assert!(errors[1].contains("not available"));
        assert!(errors[2].contains("not available"));
    }

    #[tokio::test]
    async fn throw_getter_cycle_and_oversize_are_bounded_errors() {
        let err = run("throw new Error('bad input')", &[], value(Json::Null))
            .await
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Script);
        assert!(err.message.contains("bad input"));

        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let err = run(
            "const x = {}; x.x = x; await tools.call('read', x); return null;",
            &["read"],
            move |_| {
                c.fetch_add(1, Ordering::SeqCst);
                Box::pin(std::future::ready(Ok(Json::Null)))
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Script);
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        let err = run("const x = {}; Object.defineProperty(x, 'a', {enumerable: true, get() { throw new Error('getter') }}); await tools.call('read', x);", &["read"], value(Json::Null))
            .await
            .unwrap_err();
        assert!(err.message.contains("getter"));

        let err = run("return 'x'.repeat(40000);", &[], value(Json::Null))
            .await
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::OutputLimit);
        let err = run(
            "return await tools.call('large', {});",
            &["large"],
            value(Json::String("x".repeat(70 * 1024))),
        )
        .await
        .unwrap_err();
        assert!(err.message.contains("65536"));
    }

    #[tokio::test]
    async fn infinite_loop_recursion_and_promise_flood_stop() {
        let err = run("while (true) {}", &[], value(Json::Null))
            .await
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Timeout, "{err}");
        let err = run("function f() { return f(); } f();", &[], value(Json::Null))
            .await
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::StackLimit, "{err}");
        let err = run("for (let i = 0; i < 10000000; i++) { Promise.resolve(i).then(() => {}); } return true;", &[], value(Json::Null))
            .await
            .unwrap_err();
        assert!(
            matches!(err.kind, ErrorKind::Timeout | ErrorKind::MemoryLimit),
            "{err}"
        );
    }

    #[tokio::test]
    async fn quickjs_memory_limit_is_enforced() {
        let err = run(
            "const chunks = []; while (true) { chunks.push('x'.repeat(1048576)); }",
            &[],
            value(Json::Null),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind, ErrorKind::MemoryLimit, "{err}");
    }

    #[tokio::test]
    async fn unawaited_tool_is_cancelled_and_drained() {
        let started = Arc::new(Notify::new());
        let dropped = Arc::new(AtomicBool::new(false));
        let s = started.clone();
        let d = dropped.clone();
        let output = run(
            "tools.call('slow', {}); await tools.call('started', {}); return {finished: true};",
            &["slow", "started"],
            move |call: ToolCall| {
                let started = s.clone();
                let dropped = d.clone();
                Box::pin(async move {
                    if call.name == "started" {
                        started.notified().await;
                        return Ok(Json::Null);
                    }
                    struct DropFlag(Arc<AtomicBool>);
                    impl Drop for DropFlag {
                        fn drop(&mut self) {
                            self.0.store(true, Ordering::SeqCst);
                        }
                    }
                    let _drop = DropFlag(dropped);
                    started.notify_one();
                    std::future::pending::<()>().await;
                    #[allow(unreachable_code)]
                    Ok(Json::Null)
                })
            },
        )
        .await
        .unwrap();
        assert_eq!(output, r#"{"finished":true}"#);
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn caller_stop_cancels_waiting_tool_and_releases_worker() {
        let executor = executor();
        let parent = CancellationToken::new();
        let p = parent.clone();
        let task = tokio::spawn(async move {
            executor
                .execute_with_timeout(
                    "await tools.call('wait', {}); return true;",
                    defs(&["wait"]),
                    |_| Box::pin(std::future::pending::<Result<Json, String>>()),
                    p,
                    Duration::from_secs(2),
                )
                .await
        });
        tokio::time::sleep(Duration::from_millis(60)).await;
        parent.cancel();
        assert_eq!(task.await.unwrap().unwrap_err().kind, ErrorKind::Cancelled);

        let executor = super::tests::executor();
        let _ = executor
            .execute_with_timeout(
                "while (true) {}",
                vec![],
                value(Json::Null),
                CancellationToken::new(),
                Duration::from_millis(40),
            )
            .await;
        let output = executor
            .execute(
                "return 42;",
                vec![],
                value(Json::Null),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(output, "42");
        assert_eq!(executor.workers.available_permits(), MAX_WORKERS);
    }

    #[tokio::test]
    async fn tool_and_parallel_caps_are_actual() {
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let a = active.clone();
        let m = maximum.clone();
        let output = run(
            r#"
            const calls = [];
            for (let i = 0; i < 40; i++) {
                calls.push(tools.call('work', {i}).catch(e => e.message));
            }
            return await Promise.all(calls);
            "#,
            &["work"],
            move |_| {
                let active = a.clone();
                let maximum = m.clone();
                Box::pin(async move {
                    let n = active.fetch_add(1, Ordering::SeqCst) + 1;
                    maximum.fetch_max(n, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(15)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    Ok(Json::Null)
                })
            },
        )
        .await
        .unwrap();
        let results: Vec<Json> = serde_json::from_str(&output).unwrap();
        assert_eq!(results.len(), 40);
        assert!(results[32].as_str().unwrap().contains("32"));
        assert!(maximum.load(Ordering::SeqCst) <= MAX_PARALLEL_CALLS);
    }

    #[tokio::test]
    async fn bridge_is_frozen_and_has_no_host_apis_or_clock() {
        let output = run(
            r#"
            const before = tools;
            try { tools = {}; } catch (_) {}
            return {
                same: tools === before,
                frozen: Object.isFrozen(tools) && Object.isFrozen(tools.call),
                host: typeof require + ',' + typeof process + ',' + typeof fetch + ',' + typeof std + ',' + typeof os,
                clock: typeof Date + ',' + typeof performance,
                schemas: tools.list()
            };
            "#,
            &["read"],
            value(Json::Null),
        )
        .await
        .unwrap();
        let value: Json = serde_json::from_str(&output).unwrap();
        assert_eq!(value["same"], true);
        assert_eq!(value["frozen"], true);
        assert_eq!(
            value["host"],
            "undefined,undefined,undefined,undefined,undefined"
        );
        assert_eq!(value["clock"], "undefined,undefined");
        assert_eq!(value["schemas"][0]["name"], "read");
    }

    async fn wait_for_workers(executor: &Executor, available: usize) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while executor.workers.available_permits() != available {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("worker permits did not settle");
    }

    #[test]
    fn default_executors_share_the_global_worker_limit() {
        assert!(Arc::ptr_eq(
            &Executor::default().workers,
            &Executor::default().workers
        ));
    }

    #[tokio::test]
    async fn unresolved_promise_times_out_and_releases_worker() {
        let executor = executor();
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            executor.execute_with_timeout(
                "await new Promise(() => {});",
                vec![],
                value(Json::Null),
                CancellationToken::new(),
                Duration::from_millis(40),
            ),
        )
        .await
        .expect("pending JS promise ignored deadline");
        assert_eq!(result.unwrap_err().kind, ErrorKind::Timeout);
        wait_for_workers(&executor, MAX_WORKERS).await;
    }

    #[tokio::test]
    async fn dropped_execute_interrupts_busy_and_suspended_javascript() {
        for source in [
            "while (true) {}",
            "await new Promise(() => {});",
            "return JSON.stringify({}, new Array(4294967295));",
        ] {
            let executor = executor();
            let running = executor.clone();
            let task = tokio::spawn(async move {
                running
                    .execute(source, vec![], value(Json::Null), CancellationToken::new())
                    .await
            });
            wait_for_workers(&executor, MAX_WORKERS - 1).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            wait_for_workers(&executor, MAX_WORKERS).await;
        }
    }

    #[tokio::test]
    async fn dropped_execute_cancels_inner_approval_future() {
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let executor = executor();
        let running = executor.clone();
        let started = Arc::new(Notify::new());
        let dropped = Arc::new(AtomicBool::new(false));
        let s = started.clone();
        let d = dropped.clone();
        let task = tokio::spawn(async move {
            running
                .execute(
                    "await tools.call('approval', {});",
                    defs(&["approval"]),
                    move |_| {
                        let started = s.clone();
                        let dropped = d.clone();
                        async move {
                            let _drop = DropFlag(dropped);
                            started.notify_one();
                            std::future::pending::<Result<Json, String>>().await
                        }
                    },
                    CancellationToken::new(),
                )
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        wait_for_workers(&executor, MAX_WORKERS).await;
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn native_loop_timeout_also_cancels_unawaited_approval() {
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let executor = executor();
        let started = Arc::new(Notify::new());
        let dropped = Arc::new(AtomicBool::new(false));
        let observed = dropped.clone();
        let result = executor.execute_with_timeout(
            "tools.call('approval'); await tools.call('started'); return JSON.stringify({}, new Array(4294967295));",
            defs(&["approval", "started"]), move |call: ToolCall| {
                let started = started.clone();
                let dropped = observed.clone();
                async move {
                    if call.name == "started" {started.notified().await; return Ok(Json::Null);}
                    let _drop = DropFlag(dropped);
                    started.notify_one();
                    std::future::pending::<Result<Json, String>>().await
                }
            }, CancellationToken::new(), Duration::from_secs(1),
        ).await.unwrap_err();
        assert_eq!(result.kind, ErrorKind::Timeout);
        assert!(dropped.load(Ordering::SeqCst));
        wait_for_workers(&executor, MAX_WORKERS).await;
    }

    #[tokio::test]
    async fn abort_before_first_tool_poll_drains_without_leaking_active_count() {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let state = Arc::new(
            Invocation::new(
                defs(&["queued"]),
                Arc::new(move |_| {
                    seen.fetch_add(1, Ordering::SeqCst);
                    std::future::ready(Ok(Json::Null))
                }),
                CancellationToken::new(),
            )
            .unwrap(),
        );
        let _receiver = state
            .start("queued".into(), None, &tokio::runtime::Handle::current())
            .unwrap();
        state.cancel_and_abort();
        tokio::time::timeout(Duration::from_secs(1), state.abort_and_drain())
            .await
            .unwrap();
        assert_eq!(state.active.load(Ordering::SeqCst), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(
            state
                .start("queued".into(), None, &tokio::runtime::Handle::current())
                .is_err()
        );
    }

    #[tokio::test]
    async fn worker_saturation_uses_the_original_deadline_without_dispatching() {
        let executor = executor();
        let mut holders = Vec::new();
        for _ in 0..MAX_WORKERS {
            let running = executor.clone();
            holders.push(tokio::spawn(async move {
                running
                    .execute(
                        "await new Promise(() => {});",
                        vec![],
                        value(Json::Null),
                        CancellationToken::new(),
                    )
                    .await
            }));
        }
        wait_for_workers(&executor, 0).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let error = executor
            .execute_with_timeout(
                "await tools.call('never', {});",
                defs(&["never"]),
                move |_| {
                    seen.fetch_add(1, Ordering::SeqCst);
                    std::future::ready(Ok(Json::Null))
                },
                CancellationToken::new(),
                Duration::from_millis(30),
            )
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Timeout);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        for task in holders {
            task.abort();
            let _ = task.await;
        }
        wait_for_workers(&executor, MAX_WORKERS).await;
    }

    #[tokio::test]
    async fn arguments_names_and_total_bridge_budget_are_bounded() {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let output = run(
            r#"
            const errors = [];
            for (const args of [null, [], 'string', {x: 'x'.repeat(65536)}]) {
                try { await tools.call('read', args); } catch (e) { errors.push(e.message); }
            }
            try { await tools.call('x'.repeat(1024), {}); } catch (e) { errors.push(e.message); }
            return errors.length;
        "#,
            &["read"],
            move |_| {
                seen.fetch_add(1, Ordering::SeqCst);
                std::future::ready(Ok(Json::Null))
            },
        )
        .await
        .unwrap();
        assert_eq!(output, "5");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let output = run(
            r#"
            const errors = [];
            for (let i = 0; i < 20; i++) {
                try { await tools.call('read', {}); } catch (e) { errors.push(e.message); }
            }
            return errors;
        "#,
            &["read"],
            value(Json::String("x".repeat(60000))),
        )
        .await
        .unwrap();
        let errors: Vec<String> = serde_json::from_str(&output).unwrap();
        assert_eq!(errors.len(), 3);
        assert!(errors.iter().all(|e| e.contains("1048576")));
        assert_eq!(
            run("throw null;", &[], value(Json::Null))
                .await
                .unwrap_err()
                .kind,
            ErrorKind::Script
        );
    }

    #[tokio::test]
    async fn getter_cpu_loops_and_caught_errors_remain_bounded() {
        let executor = executor();
        let error = executor
            .execute_with_timeout(
                r#"
            const args = {get x() { while (true) {} }};
            await tools.call('read', args);
        "#,
                defs(&["read"]),
                value(Json::Null),
                CancellationToken::new(),
                Duration::from_millis(40),
            )
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Timeout);
        let error = run(
            "throw new Error('界'.repeat(100000));",
            &[],
            value(Json::Null),
        )
        .await
        .unwrap_err();
        assert!(error.message.len() <= MAX_ERROR_BYTES);
        wait_for_workers(&executor, MAX_WORKERS).await;
    }

    #[tokio::test]
    async fn regexp_and_output_serialization_getters_observe_deadlines() {
        let executor = executor();
        for source in [
            "return /^(a+)+$/.test('a'.repeat(60) + '!');",
            "return {get x() { while (true) {} }};",
            "return {toJSON() { while (true) {} }};",
            "const e = new Error(); Object.defineProperty(e, 'message', {get() {while (true) {}}}); throw e;",
            "return Array.prototype.includes.call({length: 1e15}, 'missing');",
        ] {
            let result = tokio::time::timeout(
                Duration::from_secs(2),
                executor.execute_with_timeout(
                    source,
                    vec![],
                    value(Json::Null),
                    CancellationToken::new(),
                    Duration::from_millis(40),
                ),
            )
            .await
            .expect("native path did not return after deadline");
            assert_eq!(result.unwrap_err().kind, ErrorKind::Timeout, "{source}");
            wait_for_workers(&executor, MAX_WORKERS).await;
        }
    }

    #[tokio::test]
    async fn native_json_completion_cannot_escape_an_expired_deadline() {
        let executor = executor();
        let start = Instant::now();
        // The native sparse replacer loop does not poll interrupts. Keep this
        // fixture finite: the test verifies classification, not prompt shutdown.
        let result = executor
            .execute_with_timeout(
                "return JSON.stringify({}, new Array(1000000));",
                vec![],
                value(Json::Null),
                CancellationToken::new(),
                Duration::from_millis(10),
            )
            .await;
        let elapsed = start.elapsed();
        eprintln!("native sparse JSON replacer: {elapsed:?} for a 10ms deadline");
        match result {
            Err(error) => assert_eq!(error.kind, ErrorKind::Timeout),
            Ok(output) => {
                // A faster build/host may finish the finite fixture before its deadline.
                assert!(elapsed < Duration::from_millis(10));
                assert_eq!(output, r#""{}""#);
            }
        }
        wait_for_workers(&executor, MAX_WORKERS).await;
    }

    #[test]
    fn busy_tokio_blocking_pool_cannot_starve_code_mode() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let (release, wait) = std::sync::mpsc::channel();
        let (started, started_rx) = std::sync::mpsc::channel();
        let blocker = runtime.spawn_blocking(move || {
            started.send(()).unwrap();
            wait.recv().unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let result = runtime.block_on(async {
            tokio::time::timeout(
                Duration::from_secs(2),
                executor().execute_with_timeout(
                    "return 42;",
                    vec![],
                    value(Json::Null),
                    CancellationToken::new(),
                    Duration::from_secs(1),
                ),
            )
            .await
        });
        release.send(()).unwrap();
        runtime.block_on(blocker).unwrap();
        assert_eq!(
            result
                .expect("shared blocking pool delayed the deadline")
                .unwrap(),
            "42"
        );
    }
}
