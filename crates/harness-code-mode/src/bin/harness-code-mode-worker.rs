//! Internal companion process. It has no direct tool implementations or credentials.
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use harness_code_mode::{
    ErrorKind, MAX_CALL_INPUT_BYTES, MAX_CALL_RESULT_BYTES, MAX_DEFINITION_BYTES, MAX_DEFINITIONS,
    MAX_ERROR_BYTES, MAX_MEMORY_BYTES, MAX_OUTPUT_BYTES, MAX_SOURCE_BYTES, MAX_STACK_BYTES,
    MAX_TOOL_CALLS, TIMEOUT,
};
use rquickjs::{
    AsyncContext, AsyncRuntime, CatchResultExt, CaughtError, Ctx, Exception, Function, Object,
    Value,
    context::intrinsic,
    function::{Async, Opt},
};
use serde_json::Value as Json;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

#[path = "../protocol.rs"]
mod protocol;
use protocol::{MAX_FRAME, MAX_INITIAL_FRAME, ParentMessage, VERSION, WorkerMessage, bounded_json};

struct Error {
    kind: ErrorKind,
    message: String,
}
impl Error {
    fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: clip(&message.into(), MAX_ERROR_BYTES),
        }
    }
}
struct Reply {
    payload: Vec<u8>,
    error: bool,
}
type Outgoing = (WorkerMessage, Option<oneshot::Sender<()>>);

struct Bridge {
    definitions: String,
    next_id: AtomicUsize,
    pending: Mutex<HashMap<u32, oneshot::Sender<Reply>>>,
    output: mpsc::Sender<Outgoing>,
}

impl Bridge {
    fn start(
        &self,
        name: String,
        arguments: Option<String>,
        _: &tokio::runtime::Handle,
    ) -> Result<oneshot::Receiver<Reply>, String> {
        let raw = arguments.unwrap_or_else(|| "{}".into());
        if raw.len() > MAX_CALL_INPUT_BYTES {
            return Err("tool arguments exceed 65536 bytes".into());
        }
        let arguments: Json =
            serde_json::from_str(&raw).map_err(|_| "tool arguments are not valid JSON")?;
        if !arguments.is_object() {
            return Err("tool arguments must be a JSON object".into());
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        if id >= MAX_TOOL_CALLS {
            return Err("Code Mode allows at most 32 tool calls".into());
        }
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id as u32, tx);
        if self
            .output
            .try_send((
                WorkerMessage::Call {
                    id: id as u32,
                    name,
                    arguments,
                },
                None,
            ))
            .is_err()
        {
            self.pending.lock().unwrap().remove(&(id as u32));
            return Err("Code Mode request queue closed".into());
        }
        Ok(rx)
    }
}

include!("../interpreter.rs");

async fn run() -> Result<(), ()> {
    let mut input = tokio::io::stdin();
    let initial: ParentMessage = protocol::read(&mut input, MAX_INITIAL_FRAME)
        .await
        .map_err(|_| ())?;
    let ParentMessage::Start {
        version: VERSION,
        source,
        definitions,
        timeout_ms,
    } = initial
    else {
        return Err(());
    };
    if source.len() > MAX_SOURCE_BYTES
        || source.trim().is_empty()
        || definitions.len() > MAX_DEFINITIONS
    {
        return Err(());
    }
    let definitions = bounded_json(&definitions, MAX_DEFINITION_BYTES).map_err(|_| ())?;
    let definitions = String::from_utf8(definitions).map_err(|_| ())?;
    let cancel = CancellationToken::new();
    let (output, mut queue) = mpsc::channel::<Outgoing>(MAX_TOOL_CALLS + 1);
    let state = Arc::new(Bridge {
        definitions,
        next_id: AtomicUsize::new(0),
        pending: Mutex::new(HashMap::new()),
        output,
    });
    let writer_cancel = cancel.clone();
    let writer = tokio::spawn(async move {
        let mut output = tokio::io::stdout();
        while let Some((message, ack)) = queue.recv().await {
            if protocol::write(&mut output, &message, MAX_FRAME)
                .await
                .is_err()
            {
                writer_cancel.cancel();
                break;
            }
            if let Some(ack) = ack {
                let _ = ack.send(());
            }
        }
    });
    let reader_state = state.clone();
    let reader_cancel = cancel.clone();
    let reader = tokio::spawn(async move {
        loop {
            let message = tokio::select! {
                _ = reader_cancel.cancelled() => break,
                r = protocol::read::<_, ParentMessage>(&mut input, MAX_FRAME) => r,
            };
            let Ok(ParentMessage::Reply { id, result }) = message else {
                reader_cancel.cancel();
                break;
            };
            let (payload, error) = match result {
                Ok(value) => (bounded_json(&value, MAX_CALL_RESULT_BYTES), false),
                Err(message) if message.len() <= MAX_ERROR_BYTES => {
                    (bounded_json(&message, MAX_CALL_RESULT_BYTES), true)
                }
                _ => {
                    reader_cancel.cancel();
                    break;
                }
            };
            let Ok(payload) = payload else {
                reader_cancel.cancel();
                break;
            };
            let Some(reply) = reader_state.pending.lock().unwrap().remove(&id) else {
                reader_cancel.cancel();
                break;
            };
            let _ = reply.send(Reply { payload, error });
        }
        reader_state.pending.lock().unwrap().clear();
    });
    let result = run_javascript(
        source,
        state.clone(),
        tokio::runtime::Handle::current(),
        cancel,
        Arc::new(AtomicU8::new(0)),
        Instant::now() + Duration::from_millis(timeout_ms).min(TIMEOUT),
    )
    .await;
    let message = match result {
        Ok(output) => WorkerMessage::Finished {
            value: serde_json::from_str(&output).map_err(|_| ())?,
        },
        Err(error) => WorkerMessage::Failed {
            kind: error.kind,
            message: error.message,
        },
    };
    let (ack, flushed) = oneshot::channel();
    state
        .output
        .send((message, Some(ack)))
        .await
        .map_err(|_| ())?;
    flushed.await.map_err(|_| ())?;
    reader.abort();
    writer.abort();
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let status = if run().await.is_ok() { 0 } else { 1 };
    // Tokio stdin uses a blocking OS read. Do not wait for that helper thread on exit.
    std::process::exit(status);
}
