//! Control endpoint on the Burrow VM that every `sandboxd` dials into, and the
//! [`SandboxHandle`] API the platform uses to drive a connected sandbox.
//!
//! Identity checks on each connection:
//! * TLS 1.3 with the platform CA. `/v1/connect` requires a client
//!   certificate whose CN is `sandbox-<vmid>`.
//! * The peer's source address must be the one the address plan assigns to
//!   that VMID (Proxmox `ipfilter` stops a sandbox from spoofing another's).
//! * `/v1/enroll` (no client certificate) only works while the provisioner
//!   holds an enrollment permit for that VMID, i.e. right after it created
//!   the sandbox, and only from the VMID's address. A permit is single-use.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use harness_sandbox_proto::{
    self as proto, AddressPlan, Bytes, Event, ExecRequest, ExitStatus, FileEntry, FileReadRequest,
    FileWriteRequest, FromSandbox, HealthReport, Hello, Op, ProtoError, PtyOpenRequest, ToSandbox,
    Welcome, WriteMode,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_util::sync::CancellationToken;

use crate::pki::{self, Issuer};

const PING_EVERY: Duration = Duration::from_secs(20);
const IDLE_LIMIT: Duration = Duration::from_secs(65);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(60);
const CLIENT_CERT_DAYS: i64 = 365;

/// How a connection's source address is bound to a VMID.
#[derive(Debug, Clone)]
pub enum PeerBinding {
    /// Production: the source IP must be the plan's address for the VMID.
    Plan(AddressPlan),
    /// Tests only: accept any source address.
    Unchecked,
}

impl PeerBinding {
    fn check(&self, peer: IpAddr, vmid: u32) -> Result<(), String> {
        match self {
            PeerBinding::Unchecked => Ok(()),
            PeerBinding::Plan(plan) => {
                let expected = plan.ip_for_vmid(vmid).ok_or_else(|| format!("VMID {vmid} is outside the sandbox range"))?;
                let peer4 = match peer {
                    IpAddr::V4(v) => v,
                    IpAddr::V6(v) => v.to_ipv4_mapped().ok_or_else(|| format!("unexpected IPv6 peer {v}"))?,
                };
                if peer4 == expected {
                    Ok(())
                } else {
                    Err(format!("VMID {vmid} must connect from {expected}, not {peer4}"))
                }
            }
        }
    }
}

pub struct ControlConfig {
    pub listen: SocketAddr,
    pub ca_cert_pem: String,
    pub ca_key_pem: String,
    pub server_cert_pem: String,
    pub server_key_pem: String,
    pub binding: PeerBinding,
}

#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    #[error("sandbox {0} is not connected")]
    NotConnected(u32),
    #[error("sandbox connection closed")]
    Disconnected,
    #[error("timed out waiting for the sandbox")]
    Timeout,
    #[error("sandbox error: {0}")]
    Remote(#[from] ProtoError),
    #[error("unexpected reply: {0}")]
    Unexpected(String),
}

// ---------------------------------------------------------------------------
// Hub
// ---------------------------------------------------------------------------

/// Registry of connected sandboxes plus enrollment permits. Cheap to clone.
#[derive(Clone)]
pub struct ControlHub {
    inner: Arc<HubInner>,
}

struct HubInner {
    sandboxes: Mutex<HashMap<u32, SandboxHandle>>,
    permits: Mutex<HashMap<u32, Instant>>,
    changed: Notify,
    issuer: Issuer,
    binding: PeerBinding,
    shutdown: CancellationToken,
}

impl ControlHub {
    /// Allow one enrollment for `vmid` within `ttl`.
    pub fn allow_enrollment(&self, vmid: u32, ttl: Duration) {
        self.inner.permits.lock().unwrap().insert(vmid, Instant::now() + ttl);
    }

    pub fn revoke_enrollment(&self, vmid: u32) {
        self.inner.permits.lock().unwrap().remove(&vmid);
    }

    fn take_permit(&self, vmid: u32) -> bool {
        let mut p = self.inner.permits.lock().unwrap();
        match p.remove(&vmid) {
            Some(exp) if exp > Instant::now() => true,
            _ => false,
        }
    }

    pub fn handle(&self, vmid: u32) -> Option<SandboxHandle> {
        self.inner.sandboxes.lock().unwrap().get(&vmid).filter(|h| h.is_connected()).cloned()
    }

    pub fn connected(&self) -> Vec<u32> {
        let mut v: Vec<u32> = self
            .inner
            .sandboxes
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, h)| h.is_connected())
            .map(|(k, _)| *k)
            .collect();
        v.sort();
        v
    }

    /// Wait until `vmid` has an open session.
    pub async fn wait_connected(&self, vmid: u32, timeout: Duration) -> Result<SandboxHandle, SandboxError> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.inner.changed.notified();
            if let Some(h) = self.handle(vmid) {
                return Ok(h);
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Err(SandboxError::Timeout);
            }
        }
    }

    /// Drop the session of `vmid` (e.g. before destroying it).
    pub fn disconnect(&self, vmid: u32) {
        if let Some(h) = self.inner.sandboxes.lock().unwrap().remove(&vmid) {
            h.inner.closed.cancel();
        }
        self.inner.changed.notify_waiters();
    }

    pub fn shutdown(&self) {
        self.inner.shutdown.cancel();
    }

    fn register(&self, h: SandboxHandle) {
        let old = self.inner.sandboxes.lock().unwrap().insert(h.vmid(), h);
        if let Some(old) = old {
            old.inner.closed.cancel();
        }
        self.inner.changed.notify_waiters();
    }

    fn unregister(&self, h: &SandboxHandle) {
        let mut m = self.inner.sandboxes.lock().unwrap();
        if m.get(&h.vmid()).is_some_and(|cur| Arc::ptr_eq(&cur.inner, &h.inner)) {
            m.remove(&h.vmid());
        }
        drop(m);
        self.inner.changed.notify_waiters();
    }
}

/// Bind the control endpoint and start accepting sandboxes in the background.
pub async fn serve(cfg: ControlConfig) -> Result<(ControlHub, SocketAddr, tokio::task::JoinHandle<()>)> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut roots = rustls::RootCertStore::empty();
    for c in CertificateDer::pem_slice_iter(cfg.ca_cert_pem.as_bytes()) {
        roots.add(c?)?;
    }
    let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone())
        .allow_unauthenticated()
        .build()
        .map_err(|e| anyhow!("client verifier: {e}"))?;
    let chain: Vec<CertificateDer<'static>> =
        CertificateDer::pem_slice_iter(cfg.server_cert_pem.as_bytes()).collect::<Result<_, _>>()?;
    let key = PrivateKeyDer::from_pem_slice(cfg.server_key_pem.as_bytes())?;
    let tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(verifier)
        .with_single_cert(chain, key)?;
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));

    let issuer = Issuer::from_pem(&cfg.ca_cert_pem, &cfg.ca_key_pem)?;
    let hub = ControlHub {
        inner: Arc::new(HubInner {
            sandboxes: Mutex::new(HashMap::new()),
            permits: Mutex::new(HashMap::new()),
            changed: Notify::new(),
            issuer,
            binding: cfg.binding,
            shutdown: CancellationToken::new(),
        }),
    };
    let listener = TcpListener::bind(cfg.listen).await.with_context(|| format!("binding {}", cfg.listen))?;
    let addr = listener.local_addr()?;
    let h = hub.clone();
    let task = tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                a = listener.accept() => a,
                _ = h.inner.shutdown.cancelled() => break,
            };
            let (tcp, peer) = match accepted {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!("accept: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let (acceptor, hub) = (acceptor.clone(), h.clone());
            tokio::spawn(async move {
                if let Err(e) = handle_conn(tcp, peer, acceptor, hub).await {
                    tracing::info!(%peer, "sandbox connection ended: {e:#}");
                }
            });
        }
    });
    Ok((hub, addr, task))
}

fn ws_config() -> WebSocketConfig {
    let mut c = WebSocketConfig::default();
    c.max_message_size = Some(proto::MAX_FRAME_BYTES);
    c.max_frame_size = Some(proto::MAX_FRAME_BYTES);
    c
}

async fn handle_conn(tcp: TcpStream, peer: SocketAddr, acceptor: tokio_rustls::TlsAcceptor, hub: ControlHub) -> Result<()> {
    tcp.set_nodelay(true).ok();
    let tls = tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(tcp)).await.context("TLS timeout")??;
    let client_cert: Option<Vec<u8>> =
        tls.get_ref().1.peer_certificates().and_then(|c| c.first()).map(|c| c.as_ref().to_vec());

    let path = Arc::new(Mutex::new(String::new()));
    let p2 = path.clone();
    let callback = move |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
        let p = req.uri().path().to_string();
        if p != proto::CONNECT_PATH && p != proto::ENROLL_PATH {
            let mut r = ErrorResponse::new(Some("not found".into()));
            *r.status_mut() = tokio_tungstenite::tungstenite::http::StatusCode::NOT_FOUND;
            return Err(r);
        }
        *p2.lock().unwrap() = p;
        Ok(resp)
    };
    let mut ws = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        tokio_tungstenite::accept_hdr_async_with_config(tls, callback, Some(ws_config())),
    )
    .await
    .context("WebSocket timeout")??;
    let path = path.lock().unwrap().clone();

    let first = tokio::time::timeout(HANDSHAKE_TIMEOUT, ws.next())
        .await
        .context("no first frame")?
        .ok_or_else(|| anyhow!("closed before first frame"))??;
    let Message::Text(first) = first else { bail!("first frame is not text") };

    if path == proto::ENROLL_PATH {
        let req: proto::EnrollRequest = proto::decode(&first)?;
        let resp = match enroll(&hub, peer.ip(), &req) {
            Ok(cert_pem) => {
                tracing::info!(vmid = req.vmid, %peer, "sandbox enrolled");
                proto::EnrollResponse::Issued { cert_pem }
            }
            Err(reason) => {
                tracing::warn!(vmid = req.vmid, %peer, "enrollment refused: {reason}");
                proto::EnrollResponse::Rejected { reason }
            }
        };
        ws.send(Message::Text(proto::encode(&resp).into())).await?;
        let _ = ws.close(None).await;
        return Ok(());
    }

    // /v1/connect
    let hello: Hello = proto::decode(&first)?;
    let verdict = (|| -> Result<(), String> {
        let der = client_cert.as_ref().ok_or("client certificate required; re-enroll")?;
        let vmid = pki::client_cert_vmid(der).map_err(|e| e.to_string())?;
        if vmid != hello.vmid {
            return Err(format!("certificate is for VMID {vmid}, hello says {}", hello.vmid));
        }
        if hello.protocol != proto::PROTOCOL_VERSION {
            return Err(format!("protocol {} not supported (want {})", hello.protocol, proto::PROTOCOL_VERSION));
        }
        hub.inner.binding.check(peer.ip(), vmid)
    })();
    if let Err(reason) = verdict {
        tracing::warn!(vmid = hello.vmid, %peer, "connection refused: {reason}");
        ws.send(Message::Text(proto::encode(&Welcome::Rejected { reason: reason.clone() }).into())).await?;
        let _ = ws.close(None).await;
        bail!(reason);
    }
    ws.send(Message::Text(proto::encode(&Welcome::Accepted { protocol: proto::PROTOCOL_VERSION }).into())).await?;
    tracing::info!(vmid = hello.vmid, %peer, version = %hello.daemon_version, "sandbox connected");
    run_session(ws, hello, hub).await
}

fn enroll(hub: &ControlHub, peer: IpAddr, req: &proto::EnrollRequest) -> Result<String, String> {
    hub.inner.binding.check(peer, req.vmid)?;
    if proto::parse_sandbox_hostname(&req.hostname) != Some(req.vmid) {
        return Err(format!("hostname {:?} does not match VMID {}", req.hostname, req.vmid));
    }
    if !hub.take_permit(req.vmid) {
        return Err(format!("no enrollment permit for VMID {}", req.vmid));
    }
    hub.inner.issuer.sign_client_csr(&req.csr_pem, req.vmid, CLIENT_CERT_DAYS).map_err(|e| e.to_string())
}

async fn run_session<S>(ws: S, hello: Hello, hub: ControlHub) -> Result<()>
where
    S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
        + futures_util::Sink<Message, Error = tokio_tungstenite::tungstenite::Error>
        + Unpin
        + Send
        + 'static,
{
    let (mut sink, mut stream) = ws.split();
    let (out_tx, mut out_rx) = mpsc::channel::<ToSandbox>(512);
    let handle = SandboxHandle {
        inner: Arc::new(Conn {
            hello,
            out: out_tx,
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            closed: CancellationToken::new(),
        }),
    };
    hub.register(handle.clone());
    let closed = handle.inner.closed.clone();

    let writer_closed = closed.clone();
    let writer = tokio::spawn(async move {
        let mut ping = tokio::time::interval(PING_EVERY);
        ping.tick().await;
        loop {
            tokio::select! {
                m = out_rx.recv() => match m {
                    Some(m) => { if sink.send(Message::Text(proto::encode(&m).into())).await.is_err() { break; } }
                    None => break,
                },
                _ = ping.tick() => { if sink.send(Message::Ping(Vec::new().into())).await.is_err() { break; } }
                _ = writer_closed.cancelled() => break,
            }
        }
        let _ = sink.close().await;
    });

    let result = async {
        loop {
            let next = tokio::select! {
                n = tokio::time::timeout(IDLE_LIMIT, stream.next()) => n,
                _ = closed.cancelled() => return Ok(()),
            };
            let msg = match next {
                Err(_) => bail!("sandbox silent for {IDLE_LIMIT:?}"),
                Ok(None) => return Ok(()),
                Ok(Some(m)) => m?,
            };
            match msg {
                Message::Text(t) => match proto::decode::<FromSandbox>(&t) {
                    Ok(f) => handle.inner.deliver(f),
                    Err(e) => tracing::warn!(vmid = handle.vmid(), "undecodable frame: {e}"),
                },
                Message::Close(_) => return Ok(()),
                _ => {}
            }
        }
    }
    .await;

    closed.cancel();
    handle.inner.pending.lock().unwrap().clear();
    hub.unregister(&handle);
    // Let the writer send a Close frame, then give up on it.
    if tokio::time::timeout(Duration::from_secs(2), writer).await.is_err() {
        tracing::debug!(vmid = handle.vmid(), "writer did not finish");
    }
    tracing::info!(vmid = handle.vmid(), "sandbox disconnected");
    result
}

// ---------------------------------------------------------------------------
// SandboxHandle
// ---------------------------------------------------------------------------

struct Conn {
    hello: Hello,
    out: mpsc::Sender<ToSandbox>,
    pending: Mutex<HashMap<u64, mpsc::UnboundedSender<Event>>>,
    next_id: AtomicU64,
    closed: CancellationToken,
}

impl Conn {
    fn deliver(&self, f: FromSandbox) {
        let terminal = f.event.is_terminal();
        let mut p = self.pending.lock().unwrap();
        if let Some(tx) = p.get(&f.id) {
            let _ = tx.send(f.event);
        }
        if terminal {
            p.remove(&f.id);
        }
    }
}

/// A live connection to one sandbox's `sandboxd`. Cheap to clone.
#[derive(Clone)]
pub struct SandboxHandle {
    inner: Arc<Conn>,
}

/// The stream of replies to one request. Dropping it stops delivery.
pub struct Call {
    id: u64,
    rx: mpsc::UnboundedReceiver<Event>,
    conn: Arc<Conn>,
}

impl Call {
    pub fn id(&self) -> u64 {
        self.id
    }
    /// Next event, or `None` once the request finished or the link dropped.
    pub async fn next(&mut self) -> Option<Event> {
        self.rx.recv().await
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        self.conn.pending.lock().unwrap().remove(&self.id);
    }
}

#[derive(Debug, Clone, Default)]
pub struct ExecOutput {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl ExecOutput {
    pub fn stdout_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
    pub fn stderr_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

#[derive(Debug, Clone)]
pub enum ExecEvent {
    Started { pid: u32 },
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    Exited(ExitStatus),
}

pub struct ExecStream {
    call: Call,
    handle: SandboxHandle,
    done: bool,
}

impl ExecStream {
    pub async fn next(&mut self) -> Option<Result<ExecEvent, SandboxError>> {
        if self.done {
            return None;
        }
        let ev = match self.call.next().await {
            Some(ev) => ev,
            None => {
                self.done = true;
                return Some(Err(SandboxError::Disconnected));
            }
        };
        Some(match ev {
            Event::ExecStarted { pid } => Ok(ExecEvent::Started { pid }),
            Event::Stdout { data } => Ok(ExecEvent::Stdout(data.into_vec())),
            Event::Stderr { data } => Ok(ExecEvent::Stderr(data.into_vec())),
            Event::Exited(st) => {
                self.done = true;
                Ok(ExecEvent::Exited(st))
            }
            Event::Error(e) => {
                self.done = true;
                Err(SandboxError::Remote(e))
            }
            other => {
                self.done = true;
                Err(SandboxError::Unexpected(format!("{other:?}")))
            }
        })
    }

    /// Ask the sandbox to kill the process group; `Exited { cancelled }` follows.
    pub async fn cancel(&self) -> Result<(), SandboxError> {
        self.handle.unary(Op::Cancel { target: self.call.id }, DEFAULT_CALL_TIMEOUT).await.map(|_| ())
    }
}

#[derive(Debug, Clone)]
pub enum PtyEvent {
    Output(Vec<u8>),
    Exited(ExitStatus),
}

pub struct PtySession {
    call: Call,
    handle: SandboxHandle,
    pub pid: u32,
}

impl PtySession {
    pub async fn next(&mut self) -> Option<Result<PtyEvent, SandboxError>> {
        match self.call.next().await? {
            Event::PtyOutput { data } => Some(Ok(PtyEvent::Output(data.into_vec()))),
            Event::PtyExited(st) => Some(Ok(PtyEvent::Exited(st))),
            Event::Error(e) => Some(Err(SandboxError::Remote(e))),
            other => Some(Err(SandboxError::Unexpected(format!("{other:?}")))),
        }
    }

    pub async fn write(&self, data: &[u8]) -> Result<(), SandboxError> {
        self.handle
            .unary(Op::PtyInput { pty: self.call.id, data: Bytes::from(data) }, DEFAULT_CALL_TIMEOUT)
            .await
            .map(|_| ())
    }

    pub async fn resize(&self, cols: u16, rows: u16) -> Result<(), SandboxError> {
        self.handle.unary(Op::PtyResize { pty: self.call.id, cols, rows }, DEFAULT_CALL_TIMEOUT).await.map(|_| ())
    }

    pub async fn close(&self) -> Result<(), SandboxError> {
        self.handle.unary(Op::PtyClose { pty: self.call.id }, DEFAULT_CALL_TIMEOUT).await.map(|_| ())
    }

    /// A handle that writes to (and closes) this terminal while another task reads it.
    pub fn writer(&self) -> PtyWriter {
        PtyWriter { handle: self.handle.clone(), pty: self.call.id }
    }
}

/// Marker printed once a [`raw_pty_argv`] terminal is in raw mode.
pub const RAW_PTY_READY: &[u8] = b"\x1eHARNESS-PTY-RAW";

/// `argv` for a PTY that carries a byte stream (e.g. an MCP stdio server):
/// the shell switches the terminal to raw mode (no echo, no line editing, no
/// LF to CRLF rewriting), prints [`RAW_PTY_READY`] and a newline, then execs
/// `cmd` with stderr appended to `stderr_log`. Write nothing before the marker.
pub fn raw_pty_argv(cmd: &str, stderr_log: &str) -> Vec<String> {
    let script = format!("stty raw -echo 2>/dev/null; printf '\\036HARNESS-PTY-RAW\\n'; exec {cmd} 2>>{stderr_log}");
    vec!["/bin/sh".into(), "-c".into(), script]
}

/// Write side of a [`PtySession`], usable concurrently with [`PtySession::next`].
#[derive(Clone)]
pub struct PtyWriter {
    handle: SandboxHandle,
    pty: u64,
}

impl PtyWriter {
    pub async fn write(&self, data: &[u8]) -> Result<(), SandboxError> {
        self.handle.unary(Op::PtyInput { pty: self.pty, data: Bytes::from(data) }, DEFAULT_CALL_TIMEOUT).await.map(|_| ())
    }

    pub async fn close(&self) -> Result<(), SandboxError> {
        self.handle.unary(Op::PtyClose { pty: self.pty }, DEFAULT_CALL_TIMEOUT).await.map(|_| ())
    }
}

/// Path-restricted file access inside the sandbox's `/workspace`.
pub struct Files<'a> {
    h: &'a SandboxHandle,
    root: Option<String>,
}

impl Files<'_> {
    async fn unary(&self, op:Op)->Result<Event,SandboxError> {
        let op=match &self.root {Some(root)=>Op::ScopedFile {root:root.clone(),operation:Box::new(op)},None=>op};
        self.h.unary(op,DEFAULT_CALL_TIMEOUT).await
    }
    pub async fn read_chunk(&self, path: &str, offset: u64, len: u64) -> Result<(Vec<u8>, u64, bool), SandboxError> {
        let ev = self
            .unary(Op::FileRead(FileReadRequest { path: path.into(), offset, len: Some(len) }))
            .await?;
        match ev {
            Event::FileData { data, size, eof, .. } => Ok((data.into_vec(), size, eof)),
            other => Err(SandboxError::Unexpected(format!("{other:?}"))),
        }
    }

    /// Read a whole file, refusing files larger than `max_bytes`.
    pub async fn read(&self, path: &str, max_bytes: u64) -> Result<Vec<u8>, SandboxError> {
        let mut out = Vec::new();
        loop {
            let (chunk, size, eof) = self.read_chunk(path, out.len() as u64, proto::MAX_FILE_READ_CHUNK).await?;
            if size > max_bytes {
                return Err(SandboxError::Remote(ProtoError::new(
                    proto::ErrorCode::TooLarge,
                    format!("{path} is {size} bytes (limit {max_bytes})"),
                )));
            }
            let empty = chunk.is_empty();
            out.extend(chunk);
            if eof || empty {
                return Ok(out);
            }
        }
    }

    /// Write a file of any size: the first chunk replaces, the rest append.
    pub async fn write(&self, path: &str, data: &[u8], create_dirs: bool) -> Result<(), SandboxError> {
        let mut chunks = data.chunks(proto::MAX_FILE_WRITE_BYTES);
        let first = chunks.next().unwrap_or(&[]);
        self.write_with(FileWriteRequest {
            path: path.into(),
            data: first.into(),
            mode: WriteMode::Truncate,
            create_dirs,
            permissions: None,
        })
        .await?;
        for c in chunks {
            self.write_with(FileWriteRequest {
                path: path.into(),
                data: c.into(),
                mode: WriteMode::Append,
                create_dirs: false,
                permissions: None,
            })
            .await?;
        }
        Ok(())
    }

    pub async fn write_with(&self, req: FileWriteRequest) -> Result<u64, SandboxError> {
        match self.unary(Op::FileWrite(req)).await? {
            Event::FileWritten { bytes } => Ok(bytes),
            other => Err(SandboxError::Unexpected(format!("{other:?}"))),
        }
    }

    pub async fn list(&self, path: &str) -> Result<Vec<FileEntry>, SandboxError> {
        match self.unary(Op::FileList { path: path.into() }).await? {
            Event::Listing { entries } => Ok(entries),
            other => Err(SandboxError::Unexpected(format!("{other:?}"))),
        }
    }

    pub async fn stat(&self, path: &str) -> Result<FileEntry, SandboxError> {
        match self.unary(Op::FileStat { path: path.into() }).await? {
            Event::Stat(e) => Ok(e),
            other => Err(SandboxError::Unexpected(format!("{other:?}"))),
        }
    }

    pub async fn delete(&self, path: &str, recursive: bool) -> Result<(), SandboxError> {
        self.unary(Op::FileDelete { path: path.into(), recursive }).await.map(|_| ())
    }
}

impl SandboxHandle {
    pub fn vmid(&self) -> u32 {
        self.inner.hello.vmid
    }

    pub fn hello(&self) -> &Hello {
        &self.inner.hello
    }

    pub fn is_connected(&self) -> bool {
        !self.inner.closed.is_cancelled()
    }

    /// Send a request and get the stream of its replies.
    pub async fn request(&self, op: Op) -> Result<Call, SandboxError> {
        if !self.is_connected() {
            return Err(SandboxError::NotConnected(self.vmid()));
        }
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::unbounded_channel();
        self.inner.pending.lock().unwrap().insert(id, tx);
        let call = Call { id, rx, conn: self.inner.clone() };
        self.inner.out.send(ToSandbox { id, op }).await.map_err(|_| SandboxError::Disconnected)?;
        Ok(call)
    }

    /// Request with exactly one (terminal) reply.
    pub async fn unary(&self, op: Op, timeout: Duration) -> Result<Event, SandboxError> {
        let mut call = self.request(op).await?;
        match tokio::time::timeout(timeout, call.next()).await {
            Err(_) => Err(SandboxError::Timeout),
            Ok(None) => Err(SandboxError::Disconnected),
            Ok(Some(Event::Error(e))) => Err(SandboxError::Remote(e)),
            Ok(Some(ev)) => Ok(ev),
        }
    }

    /// Start a command and stream its output.
    pub async fn exec(&self, req: ExecRequest) -> Result<ExecStream, SandboxError> {
        let call = self.request(Op::Exec(req)).await?;
        Ok(ExecStream { call, handle: self.clone(), done: false })
    }

    /// Run a command to completion and collect its output.
    pub async fn exec_collect(&self, req: ExecRequest) -> Result<ExecOutput, SandboxError> {
        let mut s = self.exec(req).await?;
        let mut out = ExecOutput::default();
        while let Some(ev) = s.next().await {
            match ev? {
                ExecEvent::Started { .. } => {}
                ExecEvent::Stdout(d) => out.stdout.extend(d),
                ExecEvent::Stderr(d) => out.stderr.extend(d),
                ExecEvent::Exited(st) => {
                    out.status = st;
                    return Ok(out);
                }
            }
        }
        Err(SandboxError::Disconnected)
    }

    /// Open an interactive terminal.
    pub async fn pty(&self, req: PtyOpenRequest) -> Result<PtySession, SandboxError> {
        let mut call = self.request(Op::PtyOpen(req)).await?;
        match tokio::time::timeout(DEFAULT_CALL_TIMEOUT, call.next()).await {
            Err(_) => Err(SandboxError::Timeout),
            Ok(None) => Err(SandboxError::Disconnected),
            Ok(Some(Event::PtyOpened { pid })) => Ok(PtySession { call, handle: self.clone(), pid }),
            Ok(Some(Event::Error(e))) => Err(SandboxError::Remote(e)),
            Ok(Some(other)) => Err(SandboxError::Unexpected(format!("{other:?}"))),
        }
    }

    pub fn files(&self) -> Files<'_> {
        Files { h: self, root:None }
    }

    /// Refuse old daemons before sending a request that could ignore its root.
    pub fn scoped_files(&self,root:&str)->Result<Files<'_>,SandboxError> {
        require_scoped_files(&self.inner.hello)?;
        Ok(Files {h:self,root:Some(root.to_string())})
    }

    pub async fn health(&self) -> Result<HealthReport, SandboxError> {
        match self.unary(Op::Health, DEFAULT_CALL_TIMEOUT).await? {
            Event::Health(h) => Ok(h),
            other => Err(SandboxError::Unexpected(format!("{other:?}"))),
        }
    }

    /// Application-level round trip time.
    pub async fn ping(&self) -> Result<Duration, SandboxError> {
        let t = Instant::now();
        match self.unary(Op::Ping, DEFAULT_CALL_TIMEOUT).await? {
            Event::Pong => Ok(t.elapsed()),
            other => Err(SandboxError::Unexpected(format!("{other:?}"))),
        }
    }
}

fn require_scoped_files(hello:&Hello)->Result<(),SandboxError> {
    if !hello.capabilities.iter().any(|c|c==proto::SCOPED_FILES_CAPABILITY) {
        return Err(SandboxError::Unexpected("project file access requires an updated sandboxd with files_scoped_v1; no file operation was sent".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn scoped_files_require_explicit_daemon_capability() {
        let mut hello=Hello {protocol:proto::PROTOCOL_VERSION,vmid:2001,hostname:"qa".into(),daemon_version:"old".into(),capabilities:vec!["files".into()]};
        assert!(require_scoped_files(&hello).unwrap_err().to_string().contains("updated sandboxd"));
        hello.capabilities.push(proto::SCOPED_FILES_CAPABILITY.into());
        assert!(require_scoped_files(&hello).is_ok());
    }

    #[test]
    fn binding() {
        let b = PeerBinding::Plan(AddressPlan::default());
        assert!(b.check(IpAddr::V4(Ipv4Addr::new(10, 88, 0, 11)), 2001).is_ok());
        assert!(b.check(IpAddr::V4(Ipv4Addr::new(10, 88, 0, 12)), 2001).is_err());
        assert!(b.check(IpAddr::V4(Ipv4Addr::new(10, 88, 0, 11)), 101).is_err());
        let mapped: IpAddr = "::ffff:10.88.0.11".parse().unwrap();
        assert!(b.check(mapped, 2001).is_ok());
        assert!(PeerBinding::Unchecked.check(IpAddr::V4(Ipv4Addr::LOCALHOST), 5).is_ok());
    }
}
