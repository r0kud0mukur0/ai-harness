use std::{path::PathBuf, process::Stdio, sync::Arc};

use futures::{StreamExt, future::BoxFuture, stream::FuturesUnordered};
use tokio::{
    process::{Child, Command},
    sync::mpsc,
    task::JoinHandle,
};

use crate::protocol::{
    self, MAX_FRAME, MAX_INITIAL_FRAME, ParentMessage, VERSION, WorkerMessage, bounded_json,
};
use crate::{
    Error, ErrorKind, Invocation, InvocationGuard, MAX_CALL_INPUT_BYTES, MAX_ERROR_BYTES,
    MAX_OUTPUT_BYTES, MAX_TOOL_CALLS, Reply, clip,
};

fn failed(message: &str) -> Error {
    Error::new(ErrorKind::Worker, message)
}

pub(super) async fn supervise(
    path: PathBuf,
    source: String,
    state: Arc<Invocation>,
    dispatcher_runtime: tokio::runtime::Handle,
    deadline: tokio::time::Instant,
) -> Result<String, Error> {
    let _cleanup = InvocationGuard(state.clone());
    if state.cancel.is_cancelled() {
        return Err(Error::new(ErrorKind::Cancelled, "Code Mode was cancelled"));
    }
    if tokio::time::Instant::now() >= deadline {
        return Err(Error::new(
            ErrorKind::Timeout,
            "Code Mode timed out before starting",
        ));
    }
    if !path.is_absolute() {
        return Err(failed("Code Mode worker is not installed"));
    }
    let mut command = Command::new(path);
    command
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        // Windows system DLL lookup may require this non-secret OS path.
        if let Some(root) = std::env::var_os("SystemRoot") {
            command.env("SystemRoot", root);
        }
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    let mut child = command
        .spawn()
        .map_err(|_| failed("Could not start the Code Mode worker"))?;
    let mut io = match ChildIo::new(&mut child) {
        Ok(io) => io,
        Err(error) => {
            let _ = child.start_kill();
            child
                .wait()
                .await
                .map_err(|_| failed("Could not reap the Code Mode worker"))?;
            return Err(error);
        }
    };
    let result = tokio::select! {
        biased;
        _ = state.cancel.cancelled() => Err(Error::new(ErrorKind::Cancelled, "Code Mode was cancelled")),
        _ = tokio::time::sleep_until(deadline) => Err(Error::new(ErrorKind::Timeout, "Code Mode exceeded its deadline")),
        result = session(&mut io, source, state.clone(), deadline, dispatcher_runtime) => result,
    };
    // Kill independently of dispatcher draining: a pending tool must not delay termination.
    state.cancel_and_abort();
    let _ = child.start_kill();
    let (reaped, _, _) = tokio::join!(child.wait(), state.abort_and_drain(), io.shutdown());
    reaped.map_err(|_| failed("Could not reap the Code Mode worker"))?;
    result
}

struct ChildIo {
    outgoing: mpsc::Sender<ParentMessage>,
    incoming: mpsc::Receiver<Result<WorkerMessage, Error>>,
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
}

impl ChildIo {
    fn new(child: &mut Child) -> Result<Self, Error> {
        let mut input = child
            .stdin
            .take()
            .ok_or_else(|| failed("Worker stdin is unavailable"))?;
        let mut output = child
            .stdout
            .take()
            .ok_or_else(|| failed("Worker stdout is unavailable"))?;
        let (outgoing, mut write_queue) = mpsc::channel::<ParentMessage>(4);
        let (read_queue, incoming) = mpsc::channel(4);
        let write_errors = read_queue.clone();
        let writer = tokio::spawn(async move {
            let mut first = true;
            while let Some(message) = write_queue.recv().await {
                let limit = if first { MAX_INITIAL_FRAME } else { MAX_FRAME };
                first = false;
                if protocol::write(&mut input, &message, limit).await.is_err() {
                    let _ = write_errors
                        .send(Err(failed("Code Mode worker input failed")))
                        .await;
                    break;
                }
            }
        });
        let reader = tokio::spawn(async move {
            loop {
                let message = protocol::read(&mut output, MAX_FRAME)
                    .await
                    .map_err(|_| failed("Code Mode worker exited or sent an invalid frame"));
                let done = message.is_err();
                if read_queue.send(message).await.is_err() || done {
                    break;
                }
            }
        });
        Ok(Self {
            outgoing,
            incoming,
            reader,
            writer,
        })
    }

    async fn shutdown(&mut self) {
        self.reader.abort();
        self.writer.abort();
        let _ = tokio::join!(&mut self.reader, &mut self.writer);
    }
}

impl Drop for ChildIo {
    fn drop(&mut self) {
        self.reader.abort();
        self.writer.abort();
    }
}

async fn session(
    io: &mut ChildIo,
    source: String,
    state: Arc<Invocation>,
    deadline: tokio::time::Instant,
    dispatcher_runtime: tokio::runtime::Handle,
) -> Result<String, Error> {
    let definitions =
        serde_json::from_str(&state.definitions).map_err(|_| failed("Invalid tool definitions"))?;
    io.outgoing
        .send(ParentMessage::Start {
            version: VERSION,
            source,
            definitions,
            timeout_ms: deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .as_millis() as u64,
        })
        .await
        .map_err(|_| failed("Code Mode worker input closed"))?;
    let mut next_id = 0u32;
    let mut replies: FuturesUnordered<BoxFuture<'static, (u32, Result<Reply, String>)>> =
        FuturesUnordered::new();
    loop {
        tokio::select! {
            biased;
            // Final frames take precedence over completed tool replies; no later frame dispatches.
            frame = io.incoming.recv() => {
                let message = frame.ok_or_else(|| failed("Code Mode worker output closed"))??;
                if state.cancel.is_cancelled() { return Err(Error::new(ErrorKind::Cancelled, "Code Mode was cancelled")); }
                if tokio::time::Instant::now() >= deadline { return Err(Error::new(ErrorKind::Timeout, "Code Mode exceeded its deadline")); }
                match message {
                    WorkerMessage::Call {id, name, arguments} => {
                        if id != next_id || id as usize >= MAX_TOOL_CALLS || name.is_empty() || name.len() > 128 || !arguments.is_object() {
                            return Err(failed("Invalid Code Mode tool request"));
                        }
                        next_id += 1;
                        let raw = bounded_json(&arguments, MAX_CALL_INPUT_BYTES).map_err(|_| failed("Code Mode tool arguments exceed limit"))?;
                        let raw = String::from_utf8(raw).map_err(|_| failed("Invalid tool JSON"))?;
                        let started = state.start(name, Some(raw), &dispatcher_runtime);
                        replies.push(Box::pin(async move { (id, match started {
                            Ok(rx) => rx.await.map_err(|_| "tool call was cancelled".into()),
                            Err(error) => Err(error),
                        }) }));
                    }
                    WorkerMessage::Finished {value} => {
                        let bytes = bounded_json(&value, MAX_OUTPUT_BYTES).map_err(|_| Error::new(ErrorKind::OutputLimit, "Code Mode output exceeds limit"))?;
                        return String::from_utf8(bytes).map_err(|_| failed("Invalid final JSON"));
                    }
                    WorkerMessage::Failed {kind, message} => {
                        if message.len() > MAX_ERROR_BYTES { return Err(failed("Code Mode error exceeds limit")); }
                        return Err(Error::new(kind, message));
                    }
                }
            }
            reply = replies.next(), if !replies.is_empty() => {
                let (id, reply) = reply.ok_or_else(|| failed("Missing Code Mode tool reply"))?;
                let result = match reply {
                    Ok(reply) if !reply.error => serde_json::from_slice(&reply.payload).map_err(|_| "Invalid tool result".into()),
                    Ok(reply) => Err(serde_json::from_slice::<String>(&reply.payload).unwrap_or_else(|_| "Tool failed".into())),
                    Err(message) => Err(clip(&message, MAX_ERROR_BYTES)),
                };
                io.outgoing.send(ParentMessage::Reply {id, result}).await.map_err(|_| failed("Code Mode worker input closed"))?;
            }
        }
    }
}
