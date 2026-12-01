//! Wire protocol between the Burrow control plane (on the Burrow VM) and
//! `sandboxd`, the daemon baked into every per-user sandbox.
//!
//! Transport: `sandboxd` dials **out** to the control endpoint over TLS with
//! mutual authentication and upgrades to a WebSocket. Every WebSocket text
//! frame carries one JSON message. The first frame from the sandbox is a
//! [`Hello`]; the control plane answers with a [`Welcome`]. After that the
//! control plane sends [`ToSandbox`] frames and the sandbox answers with
//! [`FromSandbox`] frames that carry the id of the request they belong to.
//! Many requests can be in flight at once (exec, PTYs, file calls), so the
//! one connection is multiplexed by request id.
//!
//! Enrollment (first boot, before the sandbox has a client certificate) uses
//! the same listener on [`ENROLL_PATH`]: the sandbox sends an
//! [`EnrollRequest`] with a CSR and receives an [`EnrollResponse`].

use std::collections::BTreeMap;
use std::fmt;
use std::net::Ipv4Addr;

use base64::Engine as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Bumped on any incompatible change to the messages below.
pub const PROTOCOL_VERSION: u32 = 1;

/// WebSocket path for an authenticated (mTLS) sandbox session.
pub const CONNECT_PATH: &str = "/v1/connect";
/// WebSocket path for first-boot enrollment (server-authenticated TLS only).
pub const ENROLL_PATH: &str = "/v1/enroll";
/// Default TCP port of the control endpoint on the Burrow VM.
pub const DEFAULT_CONTROL_PORT: u16 = 7443;

/// Largest WebSocket message either side accepts.
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
/// Default and maximum exec deadline.
pub const DEFAULT_EXEC_TIMEOUT_MS: u64 = 120_000;
pub const MAX_EXEC_TIMEOUT_MS: u64 = 60 * 60 * 1000;
/// Default and maximum bytes captured per output stream of one exec.
pub const DEFAULT_MAX_OUTPUT_BYTES: u64 = 1024 * 1024;
pub const MAX_OUTPUT_BYTES: u64 = 16 * 1024 * 1024;
/// Largest chunk returned by one `FileRead`.
pub const MAX_FILE_READ_CHUNK: u64 = 1024 * 1024;
/// Largest payload accepted by one `FileWrite`.
pub const MAX_FILE_WRITE_BYTES: usize = 4 * 1024 * 1024;
/// Size of each streamed stdout/stderr/PTY chunk.
pub const STREAM_CHUNK_BYTES: usize = 32 * 1024;

/// Root of the user's persistent workspace inside every sandbox.
pub const WORKSPACE_ROOT: &str = "/workspace";
/// Unprivileged account that runs all agent commands.
pub const AGENT_USER: &str = "agent";

// ---------------------------------------------------------------------------
// Binary payloads
// ---------------------------------------------------------------------------

/// Raw bytes, carried as standard base64 inside JSON.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Bytes(pub Vec<u8>);

impl Bytes {
    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn into_vec(self) -> Vec<u8> {
        self.0
    }
}

impl From<Vec<u8>> for Bytes {
    fn from(v: Vec<u8>) -> Self {
        Bytes(v)
    }
}
impl From<&[u8]> for Bytes {
    fn from(v: &[u8]) -> Self {
        Bytes(v.to_vec())
    }
}
impl From<&str> for Bytes {
    fn from(v: &str) -> Self {
        Bytes(v.as_bytes().to_vec())
    }
}

impl fmt::Debug for Bytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Bytes({} bytes)", self.0.len())
    }
}

impl Serialize for Bytes {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&base64::engine::general_purpose::STANDARD.encode(&self.0))
    }
}

impl<'de> Deserialize<'de> for Bytes {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        base64::engine::general_purpose::STANDARD
            .decode(s.as_bytes())
            .map(Bytes)
            .map_err(serde::de::Error::custom)
    }
}

// ---------------------------------------------------------------------------
// Handshake and enrollment
// ---------------------------------------------------------------------------

/// First frame on [`CONNECT_PATH`], sent by the sandbox.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol: u32,
    /// Proxmox VMID of this sandbox (also encoded in the client certificate).
    pub vmid: u32,
    pub hostname: String,
    pub daemon_version: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// Control plane's answer to [`Hello`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Welcome {
    Accepted { protocol: u32 },
    Rejected { reason: String },
}

/// Sent on [`ENROLL_PATH`] by a sandbox that has no client certificate yet.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnrollRequest {
    pub protocol: u32,
    pub vmid: u32,
    pub hostname: String,
    /// PKCS#10 CSR (PEM). Its key never leaves the sandbox.
    pub csr_pem: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum EnrollResponse {
    Issued { cert_pem: String },
    Rejected { reason: String },
}

// ---------------------------------------------------------------------------
// Control plane -> sandbox
// ---------------------------------------------------------------------------

/// One request from the control plane. `id` is unique per connection and is
/// echoed by every [`FromSandbox`] frame that answers it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToSandbox {
    pub id: u64,
    #[serde(flatten)]
    pub op: Op,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    /// Optional scope for a file operation, negotiated through Hello capabilities.
    /// The control plane supplies this root; it is never model-controlled.
    ScopedFile { root: String, operation: Box<Op> },
    /// Run a command to completion, streaming its output.
    Exec(ExecRequest),
    /// Abort an in-flight exec or PTY (by its request id).
    Cancel { target: u64 },
    /// Open an interactive terminal. Output is streamed under this request id.
    PtyOpen(PtyOpenRequest),
    /// Write keystrokes to the PTY opened by request `pty`.
    PtyInput { pty: u64, data: Bytes },
    PtyResize { pty: u64, cols: u16, rows: u16 },
    PtyClose { pty: u64 },
    FileRead(FileReadRequest),
    FileWrite(FileWriteRequest),
    FileList { path: String },
    FileStat { path: String },
    FileDelete {
        path: String,
        #[serde(default)]
        recursive: bool,
    },
    Health,
    Ping,
}

pub const SCOPED_FILES_CAPABILITY: &str = "files_scoped_v1";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExecRequest {
    /// Program and arguments; `argv[0]` is resolved through `PATH`.
    pub argv: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Working directory; defaults to [`WORKSPACE_ROOT`]. Must be inside it.
    #[serde(default)]
    pub cwd: Option<String>,
    /// Bytes written to stdin, after which stdin is closed.
    #[serde(default)]
    pub stdin: Option<Bytes>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// Cap per stream; output beyond it is discarded and flagged as truncated.
    #[serde(default)]
    pub max_output_bytes: Option<u64>,
}

impl ExecRequest {
    pub fn new<I, S>(argv: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        ExecRequest {
            argv: argv.into_iter().map(Into::into).collect(),
            ..Default::default()
        }
    }

    /// `sh -c <script>`.
    pub fn shell(script: impl Into<String>) -> Self {
        Self::new(["/bin/sh".to_string(), "-c".to_string(), script.into()])
    }

    pub fn timeout_ms(mut self, ms: u64) -> Self {
        self.timeout_ms = Some(ms);
        self
    }

    pub fn cwd(mut self, cwd: impl Into<String>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn stdin(mut self, data: impl Into<Bytes>) -> Self {
        self.stdin = Some(data.into());
        self
    }

    pub fn env(mut self, k: impl Into<String>, v: impl Into<String>) -> Self {
        self.env.insert(k.into(), v.into());
        self
    }

    /// Effective deadline after clamping.
    pub fn effective_timeout_ms(&self) -> u64 {
        self.timeout_ms
            .unwrap_or(DEFAULT_EXEC_TIMEOUT_MS)
            .clamp(1, MAX_EXEC_TIMEOUT_MS)
    }

    /// Effective per-stream cap after clamping.
    pub fn effective_max_output(&self) -> u64 {
        self.max_output_bytes
            .unwrap_or(DEFAULT_MAX_OUTPUT_BYTES)
            .min(MAX_OUTPUT_BYTES)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PtyOpenRequest {
    /// Defaults to the agent's login shell.
    #[serde(default)]
    pub argv: Option<Vec<String>>,
    pub cols: u16,
    pub rows: u16,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub cwd: Option<String>,
}

impl Default for PtyOpenRequest {
    fn default() -> Self {
        PtyOpenRequest {
            argv: None,
            cols: 80,
            rows: 24,
            env: BTreeMap::new(),
            cwd: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileReadRequest {
    pub path: String,
    #[serde(default)]
    pub offset: u64,
    /// Clamped to [`MAX_FILE_READ_CHUNK`].
    #[serde(default)]
    pub len: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteMode {
    /// Create or replace the whole file (written to a temp file, then renamed).
    #[default]
    Truncate,
    Append,
    /// Fail with `AlreadyExists` if the path exists.
    CreateNew,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileWriteRequest {
    pub path: String,
    pub data: Bytes,
    #[serde(default)]
    pub mode: WriteMode,
    /// Create missing parent directories.
    #[serde(default)]
    pub create_dirs: bool,
    /// Unix permission bits for a newly created file (default 0o644).
    #[serde(default)]
    pub permissions: Option<u32>,
}

// ---------------------------------------------------------------------------
// Sandbox -> control plane
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FromSandbox {
    /// Id of the request this answers.
    pub id: u64,
    #[serde(flatten)]
    pub event: Event,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    ExecStarted { pid: u32 },
    Stdout { data: Bytes },
    Stderr { data: Bytes },
    /// Terminal for `Exec`.
    Exited(ExitStatus),
    PtyOpened { pid: u32 },
    PtyOutput { data: Bytes },
    /// Terminal for `PtyOpen`.
    PtyExited(ExitStatus),
    /// Answer to `FileRead`.
    FileData {
        data: Bytes,
        offset: u64,
        /// Size of the whole file at read time.
        size: u64,
        eof: bool,
    },
    FileWritten { bytes: u64 },
    Listing { entries: Vec<FileEntry> },
    Stat(FileEntry),
    /// Generic success for calls with no payload (delete, resize, input, cancel...).
    Done,
    Health(HealthReport),
    Pong,
    /// Terminal: the request failed.
    Error(ProtoError),
}

impl Event {
    /// True if no further frames will follow for this request id.
    pub fn is_terminal(&self) -> bool {
        !matches!(
            self,
            Event::ExecStarted { .. }
                | Event::Stdout { .. }
                | Event::Stderr { .. }
                | Event::PtyOpened { .. }
                | Event::PtyOutput { .. }
        )
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitStatus {
    /// Exit code if the process exited normally.
    pub code: Option<i32>,
    /// Signal number if it was killed by a signal.
    pub signal: Option<i32>,
    #[serde(default)]
    pub timed_out: bool,
    #[serde(default)]
    pub cancelled: bool,
    #[serde(default)]
    pub stdout_truncated: bool,
    #[serde(default)]
    pub stderr_truncated: bool,
    #[serde(default)]
    pub duration_ms: u64,
}

impl ExitStatus {
    pub fn success(&self) -> bool {
        self.code == Some(0) && !self.timed_out && !self.cancelled
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    File,
    Dir,
    Symlink,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    /// File name for listings; full workspace path for `Stat`.
    pub name: String,
    pub kind: FileKind,
    pub size: u64,
    /// Unix permission bits.
    pub mode: u32,
    /// Modification time, milliseconds since the Unix epoch.
    pub modified_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HealthReport {
    pub protocol: u32,
    pub daemon_version: String,
    pub hostname: String,
    pub kernel: String,
    pub uptime_s: u64,
    pub load_avg: [f64; 3],
    pub mem_total_kb: u64,
    pub mem_available_kb: u64,
    pub workspace_total_bytes: u64,
    pub workspace_free_bytes: u64,
    pub running_execs: u32,
    pub open_ptys: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    BadRequest,
    NotFound,
    PermissionDenied,
    OutsideWorkspace,
    AlreadyExists,
    TooLarge,
    Busy,
    Unsupported,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{code:?}: {message}")]
pub struct ProtoError {
    pub code: ErrorCode,
    pub message: String,
}

impl ProtoError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        ProtoError {
            code,
            message: message.into(),
        }
    }
}

// ---------------------------------------------------------------------------
// Codec
// ---------------------------------------------------------------------------

pub fn encode<T: Serialize>(msg: &T) -> String {
    // Our types contain only strings, numbers, maps and base64 blobs, so
    // serialisation cannot fail.
    serde_json::to_string(msg).expect("protocol message serialises")
}

pub fn decode<'a, T: Deserialize<'a>>(frame: &'a str) -> Result<T, serde_json::Error> {
    serde_json::from_str(frame)
}

// ---------------------------------------------------------------------------
// Naming and addressing conventions shared by both sides
// ---------------------------------------------------------------------------

/// Hostname given to a sandbox at clone time.
pub fn sandbox_hostname(vmid: u32) -> String {
    format!("sbx-{vmid}")
}

/// Inverse of [`sandbox_hostname`].
pub fn parse_sandbox_hostname(hostname: &str) -> Option<u32> {
    let rest = hostname.trim().strip_prefix("sbx-")?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse().ok()
}

/// Common name of a sandbox's client certificate.
pub fn client_cert_cn(vmid: u32) -> String {
    format!("sandbox-{vmid}")
}

pub fn parse_client_cert_cn(cn: &str) -> Option<u32> {
    let rest = cn.strip_prefix("sandbox-")?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse().ok()
}

/// Static VMID -> IP plan on the `agentnet` VNet.
///
/// The control endpoint is `.1`; sandbox `base_vmid + n` gets host
/// `first_host + n - 1` for `n` in `1..=capacity`. Because the Proxmox
/// firewall's `ipfilter` pins each sandbox to its configured IP, the source
/// address of a connection identifies the VMID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddressPlan {
    pub network: Ipv4Addr,
    pub prefix: u8,
    pub control: Ipv4Addr,
    pub base_vmid: u32,
    pub first_host: u8,
    pub capacity: u32,
}

impl Default for AddressPlan {
    fn default() -> Self {
        AddressPlan {
            network: Ipv4Addr::new(10, 88, 0, 0),
            prefix: 24,
            control: Ipv4Addr::new(10, 88, 0, 1),
            base_vmid: 2000,
            first_host: 11,
            capacity: 200,
        }
    }
}

impl AddressPlan {
    pub fn contains_vmid(&self, vmid: u32) -> bool {
        vmid > self.base_vmid && vmid <= self.base_vmid + self.capacity
    }

    pub fn ip_for_vmid(&self, vmid: u32) -> Option<Ipv4Addr> {
        if !self.contains_vmid(vmid) {
            return None;
        }
        let host = self.first_host as u32 + (vmid - self.base_vmid - 1);
        if host >= 255 {
            return None;
        }
        let o = self.network.octets();
        Some(Ipv4Addr::new(o[0], o[1], o[2], host as u8))
    }

    pub fn vmid_for_ip(&self, ip: Ipv4Addr) -> Option<u32> {
        let o = ip.octets();
        let n = self.network.octets();
        if o[..3] != n[..3] || o[3] < self.first_host {
            return None;
        }
        let vmid = self.base_vmid + 1 + (o[3] - self.first_host) as u32;
        self.contains_vmid(vmid).then_some(vmid)
    }

    /// `ip=` value for a Proxmox `net0` line, e.g. `10.88.0.11/24`.
    pub fn cidr_for_vmid(&self, vmid: u32) -> Option<String> {
        self.ip_for_vmid(vmid).map(|ip| format!("{ip}/{}", self.prefix))
    }
}

// ---------------------------------------------------------------------------
// Workspace path handling
// ---------------------------------------------------------------------------

/// Lexically normalise `path` against `root` and refuse anything that leaves
/// it. Relative paths are taken relative to `root`. This is a first, purely
/// textual check; `sandboxd` additionally resolves symlinks and performs the
/// file operation with the agent's credentials.
pub fn resolve_in_root(root: &str, path: &str) -> Result<String, ProtoError> {
    if path.as_bytes().contains(&0) {
        return Err(ProtoError::new(ErrorCode::BadRequest, "path contains NUL"));
    }
    let root = root.trim_end_matches('/');
    let joined = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("{root}/{path}")
    };
    let mut parts: Vec<&str> = Vec::new();
    for seg in joined.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(outside(path));
                }
            }
            s => parts.push(s),
        }
    }
    let normalised = format!("/{}", parts.join("/"));
    let root_norm = if root.is_empty() { "/" } else { root };
    if normalised == root_norm
        || root_norm == "/"
        || normalised.starts_with(&format!("{root_norm}/"))
    {
        Ok(normalised)
    } else {
        Err(outside(path))
    }
}

fn outside(path: &str) -> ProtoError {
    ProtoError::new(
        ErrorCode::OutsideWorkspace,
        format!("path {path:?} is outside {WORKSPACE_ROOT}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_roundtrip_and_shape() {
        let req = ToSandbox {
            id: 7,
            op: Op::Exec(ExecRequest::shell("uname -a").timeout_ms(5000).stdin("hi")),
        };
        let s = encode(&req);
        assert!(s.contains(r#""op":"exec""#), "{s}");
        assert!(s.contains(r#""id":7"#));
        assert!(s.contains(r#""stdin":"aGk=""#), "stdin is base64: {s}");
        let back: ToSandbox = decode(&s).unwrap();
        assert_eq!(back, req);
    }

    #[test]
    fn unit_ops_roundtrip() {
        for op in [
            Op::Health,
            Op::Ping,
            Op::Cancel { target: 3 },
            Op::PtyResize { pty: 1, cols: 120, rows: 40 },
            Op::FileDelete { path: "a".into(), recursive: true },
        ] {
            let msg = ToSandbox { id: 1, op };
            let back: ToSandbox = decode(&encode(&msg)).unwrap();
            assert_eq!(back, msg);
        }
    }

    #[test]
    fn event_roundtrip_and_terminality() {
        let ev = FromSandbox {
            id: 9,
            event: Event::Stdout { data: Bytes(vec![0, 159, 146, 150]) },
        };
        let back: FromSandbox = decode(&encode(&ev)).unwrap();
        assert_eq!(back, ev);
        assert!(!ev.event.is_terminal());

        let exit = Event::Exited(ExitStatus { code: Some(0), ..Default::default() });
        assert!(exit.is_terminal());
        if let Event::Exited(st) = &exit {
            assert!(st.success());
        }
        let err = Event::Error(ProtoError::new(ErrorCode::NotFound, "nope"));
        assert!(err.is_terminal());
        let s = encode(&FromSandbox { id: 1, event: err.clone() });
        assert!(s.contains(r#""code":"not_found""#), "{s}");
    }

    #[test]
    fn welcome_and_enroll_shapes() {
        let w = Welcome::Rejected { reason: "x".into() };
        assert!(encode(&w).contains(r#""result":"rejected""#));
        let e = EnrollResponse::Issued { cert_pem: "PEM".into() };
        let back: EnrollResponse = decode(&encode(&e)).unwrap();
        assert_eq!(back, e);
    }

    #[test]
    fn rejects_bad_base64() {
        let s = r#"{"id":1,"event":"stdout","data":"***"}"#;
        assert!(decode::<FromSandbox>(s).is_err());
    }

    #[test]
    fn exec_clamps() {
        let r = ExecRequest { timeout_ms: Some(u64::MAX), max_output_bytes: Some(u64::MAX), ..Default::default() };
        assert_eq!(r.effective_timeout_ms(), MAX_EXEC_TIMEOUT_MS);
        assert_eq!(r.effective_max_output(), MAX_OUTPUT_BYTES);
        let d = ExecRequest::default();
        assert_eq!(d.effective_timeout_ms(), DEFAULT_EXEC_TIMEOUT_MS);
    }

    #[test]
    fn hostname_and_cn() {
        assert_eq!(sandbox_hostname(2001), "sbx-2001");
        assert_eq!(parse_sandbox_hostname("sbx-2001\n"), Some(2001));
        assert_eq!(parse_sandbox_hostname("sbx-"), None);
        assert_eq!(parse_sandbox_hostname("sbx-12a"), None);
        assert_eq!(parse_sandbox_hostname("ai"), None);
        assert_eq!(parse_client_cert_cn(&client_cert_cn(2042)), Some(2042));
        assert_eq!(parse_client_cert_cn("sandbox-+1"), None);
    }

    #[test]
    fn address_plan() {
        let p = AddressPlan::default();
        assert_eq!(p.ip_for_vmid(2001), Some(Ipv4Addr::new(10, 88, 0, 11)));
        assert_eq!(p.cidr_for_vmid(2001).as_deref(), Some("10.88.0.11/24"));
        assert_eq!(p.ip_for_vmid(2200), Some(Ipv4Addr::new(10, 88, 0, 210)));
        assert_eq!(p.ip_for_vmid(2000), None);
        assert_eq!(p.ip_for_vmid(2201), None);
        assert_eq!(p.ip_for_vmid(101), None);
        for vmid in 2001..=2200 {
            assert_eq!(p.vmid_for_ip(p.ip_for_vmid(vmid).unwrap()), Some(vmid));
        }
        assert_eq!(p.vmid_for_ip(Ipv4Addr::new(10, 88, 0, 1)), None);
        assert_eq!(p.vmid_for_ip(Ipv4Addr::new(10, 88, 0, 250)), None);
        assert_eq!(p.vmid_for_ip(Ipv4Addr::new(192, 168, 1, 11)), None);
    }

    #[test]
    fn path_resolution() {
        let r = |p| resolve_in_root("/workspace", p);
        assert_eq!(r("a/b.txt").unwrap(), "/workspace/a/b.txt");
        assert_eq!(r("./a/../b").unwrap(), "/workspace/b");
        assert_eq!(r("/workspace").unwrap(), "/workspace");
        assert_eq!(r("").unwrap(), "/workspace");
        assert_eq!(r("/workspace/x/").unwrap(), "/workspace/x");
        assert_eq!(r("..").unwrap_err().code, ErrorCode::OutsideWorkspace);
        assert_eq!(r("a/../../etc").unwrap_err().code, ErrorCode::OutsideWorkspace);
        assert_eq!(r("/etc/passwd").unwrap_err().code, ErrorCode::OutsideWorkspace);
        assert_eq!(r("/workspace2/x").unwrap_err().code, ErrorCode::OutsideWorkspace);
        assert_eq!(r("/workspace/../etc").unwrap_err().code, ErrorCode::OutsideWorkspace);
        assert_eq!(r("a\0b").unwrap_err().code, ErrorCode::BadRequest);
    }
}
