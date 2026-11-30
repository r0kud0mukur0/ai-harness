//! One authenticated connection: decode requests, dispatch, multiplex replies.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use harness_sandbox_proto::{self as proto, ErrorCode, Event, FromSandbox, Op, ProtoError, ToSandbox};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_util::sync::CancellationToken;

use crate::files::FileOp;
use crate::pty::PtyHandle;
use crate::runtime::Runtime;

const PING_EVERY: Duration = Duration::from_secs(20);
const IDLE_LIMIT: Duration = Duration::from_secs(65);

#[derive(Default)]
struct State {
    execs: Mutex<HashMap<u64, CancellationToken>>,
    ptys: Mutex<HashMap<u64, Arc<PtyHandle>>>,
}

impl State {
    fn shutdown(&self) {
        for (_, t) in self.execs.lock().unwrap().drain() {
            t.cancel();
        }
        for (_, p) in self.ptys.lock().unwrap().drain() {
            p.kill();
        }
    }
}

/// Serve requests until the connection drops. Generic over the socket so it
/// can be unit-tested without TLS.
pub async fn serve<S>(ws: S, rt: Arc<Runtime>) -> Result<()>
where
    S: Stream<Item = Result<Message, WsError>> + Sink<Message, Error = WsError> + Unpin + Send + 'static,
{
    let (mut sink, mut stream) = ws.split();
    let (out_tx, mut out_rx) = mpsc::channel::<FromSandbox>(512);

    let writer = tokio::spawn(async move {
        let mut ping = tokio::time::interval(PING_EVERY);
        ping.tick().await;
        loop {
            tokio::select! {
                m = out_rx.recv() => match m {
                    Some(m) => sink.send(Message::Text(proto::encode(&m).into())).await?,
                    None => break,
                },
                _ = ping.tick() => sink.send(Message::Ping(Vec::new().into())).await?,
            }
        }
        let _ = sink.close().await;
        Ok::<_, WsError>(())
    });

    let state = Arc::new(State::default());
    let result = async {
        loop {
            let msg = match tokio::time::timeout(IDLE_LIMIT, stream.next()).await {
                Err(_) => bail!("control endpoint silent for {IDLE_LIMIT:?}"),
                Ok(None) => return Ok(()),
                Ok(Some(m)) => m?,
            };
            match msg {
                Message::Text(t) => match proto::decode::<ToSandbox>(&t) {
                    Ok(req) => dispatch(req, &rt, &state, &out_tx).await,
                    Err(e) => tracing::warn!("undecodable request: {e}"),
                },
                Message::Close(_) => return Ok(()),
                _ => {}
            }
            if writer.is_finished() {
                return Err(anyhow!("writer stopped"));
            }
        }
    }
    .await;

    state.shutdown();
    drop(out_tx);
    let _ = tokio::time::timeout(Duration::from_secs(2), writer).await;
    result
}

async fn reply(out: &mpsc::Sender<FromSandbox>, id: u64, event: Event) {
    let _ = out.send(FromSandbox { id, event }).await;
}

fn err(code: ErrorCode, msg: impl Into<String>) -> Event {
    Event::Error(ProtoError::new(code, msg))
}

async fn dispatch(req: ToSandbox, rt: &Arc<Runtime>, state: &Arc<State>, out: &mpsc::Sender<FromSandbox>) {
    let id = req.id;
    match req.op {
        Op::Exec(e) => {
            let token = CancellationToken::new();
            let admitted = {
                let mut execs = state.execs.lock().unwrap();
                let ok = execs.len() < rt.cfg.max_execs;
                if ok {
                    execs.insert(id, token.clone());
                }
                ok
            };
            if !admitted {
                return reply(out, id, err(ErrorCode::Busy, "too many concurrent execs")).await;
            }
            let (rt, st, out) = (rt.clone(), state.clone(), out.clone());
            tokio::spawn(async move {
                crate::exec::run(rt, id, e, out, token).await;
                st.execs.lock().unwrap().remove(&id);
            });
        }
        Op::Cancel { target } => {
            let exec = state.execs.lock().unwrap().get(&target).cloned();
            let pty = state.ptys.lock().unwrap().get(&target).cloned();
            let ev = match (exec, pty) {
                (Some(t), _) => {
                    t.cancel();
                    Event::Done
                }
                (None, Some(p)) => {
                    p.kill();
                    Event::Done
                }
                _ => err(ErrorCode::NotFound, format!("no running request {target}")),
            };
            reply(out, id, ev).await;
        }
        Op::PtyOpen(p) => {
            let full = state.ptys.lock().unwrap().len() >= rt.cfg.max_ptys;
            if full {
                return reply(out, id, err(ErrorCode::Busy, "too many open terminals")).await;
            }
            let st = state.clone();
            let on_exit = Box::new(move || {
                st.ptys.lock().unwrap().remove(&id);
            });
            let ev = match crate::pty::open(rt.clone(), id, p, out.clone(), on_exit) {
                Ok((h, pid)) => {
                    state.ptys.lock().unwrap().insert(id, Arc::new(h));
                    Event::PtyOpened { pid }
                }
                Err(e) => Event::Error(e),
            };
            reply(out, id, ev).await;
        }
        Op::PtyInput { pty, data } => {
            let ev = with_pty(state, pty, |h| h.write(data.as_slice()));
            reply(out, id, ev).await;
        }
        Op::PtyResize { pty, cols, rows } => {
            let ev = with_pty(state, pty, |h| h.resize(cols, rows));
            reply(out, id, ev).await;
        }
        Op::PtyClose { pty } => {
            let ev = with_pty(state, pty, |h| {
                h.kill();
                Ok(())
            });
            reply(out, id, ev).await;
        }
        Op::FileRead(r) => file(rt, out, id, FileOp::Read(r)),
        Op::ScopedFile {root,operation} => {
            let operation=match *operation {
                Op::FileRead(r)=>Some(FileOp::Read(r)),Op::FileWrite(w)=>Some(FileOp::Write(w)),
                Op::FileList {path}=>Some(FileOp::List(path)),Op::FileStat {path}=>Some(FileOp::Stat(path)),
                Op::FileDelete {path,recursive}=>Some(FileOp::Delete {path,recursive}),_=>None,
            };
            match operation {Some(operation)=>file(rt,out,id,FileOp::Scoped(root,Box::new(operation))),None=>reply(out,id,err(ErrorCode::BadRequest,"scope accepts only file operations")).await}
        }
        Op::FileWrite(w) => file(rt, out, id, FileOp::Write(w)),
        Op::FileList { path } => file(rt, out, id, FileOp::List(path)),
        Op::FileStat { path } => file(rt, out, id, FileOp::Stat(path)),
        Op::FileDelete { path, recursive } => file(rt, out, id, FileOp::Delete { path, recursive }),
        Op::Health => reply(out, id, Event::Health(crate::health::report(rt))).await,
        Op::Ping => reply(out, id, Event::Pong).await,
    }
}

fn with_pty(state: &State, pty: u64, f: impl FnOnce(&PtyHandle) -> Result<(), ProtoError>) -> Event {
    let h = state.ptys.lock().unwrap().get(&pty).cloned();
    match h {
        Some(h) => match f(&h) {
            Ok(()) => Event::Done,
            Err(e) => Event::Error(e),
        },
        None => err(ErrorCode::NotFound, format!("no open terminal {pty}")),
    }
}

/// File ops run on the worker thread; don't block the reader loop on them.
fn file(rt: &Arc<Runtime>, out: &mpsc::Sender<FromSandbox>, id: u64, op: FileOp) {
    let (rt, out) = (rt.clone(), out.clone());
    tokio::spawn(async move {
        let ev = rt.files.call(op).await;
        reply(&out, id, ev).await;
    });
}
