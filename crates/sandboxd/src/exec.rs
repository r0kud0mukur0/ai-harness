//! `Exec`: run one command as the agent user, stream output, enforce caps.

use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use harness_sandbox_proto::{self as proto, Bytes, ErrorCode, Event, ExecRequest, ExitStatus, FromSandbox, ProtoError};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::runtime::Runtime;

/// How long to keep draining pipes after the main process exits (background
/// children may hold them open).
const DRAIN_GRACE: Duration = Duration::from_secs(2);

pub async fn run(
    rt: Arc<Runtime>,
    id: u64,
    req: ExecRequest,
    out: mpsc::Sender<FromSandbox>,
    cancel: CancellationToken,
) {
    let _g = Runtime::counter_guard(&rt.running_execs);
    let event = match run_inner(&rt, id, &req, &out, &cancel).await {
        Ok(st) => Event::Exited(st),
        Err(e) => Event::Error(e),
    };
    let _ = out.send(FromSandbox { id, event }).await;
}

async fn run_inner(
    rt: &Runtime,
    id: u64,
    req: &ExecRequest,
    out: &mpsc::Sender<FromSandbox>,
    cancel: &CancellationToken,
) -> Result<ExitStatus, ProtoError> {
    let Some(program) = req.argv.first() else {
        return Err(ProtoError::new(ErrorCode::BadRequest, "argv is empty"));
    };
    let cwd = crate::files::resolve_dir(rt, req.cwd.as_deref())?;
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(&req.argv[1..])
        .env_clear()
        .envs(rt.base_env(false))
        .envs(&req.env)
        .current_dir(&cwd)
        .stdin(if req.stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        cmd.process_group(0);
        if let Some(a) = &rt.drop_to {
            // std clears supplementary groups when dropping from root.
            cmd.uid(a.uid).gid(a.gid);
        }
    }

    let started = Instant::now();
    let mut child = cmd.spawn().map_err(|e| {
        let code = match e.kind() {
            std::io::ErrorKind::NotFound => ErrorCode::NotFound,
            std::io::ErrorKind::PermissionDenied => ErrorCode::PermissionDenied,
            _ => ErrorCode::Internal,
        };
        ProtoError::new(code, format!("spawn {program:?}: {e}"))
    })?;
    let pid = child.id().unwrap_or(0);
    let _ = out.send(FromSandbox { id, event: Event::ExecStarted { pid } }).await;

    if let (Some(data), Some(mut stdin)) = (req.stdin.clone(), child.stdin.take()) {
        tokio::spawn(async move {
            let _ = stdin.write_all(data.as_slice()).await;
            let _ = stdin.shutdown().await;
        });
    }

    let cap = req.effective_max_output();
    let stdout = child.stdout.take().expect("piped");
    let stderr = child.stderr.take().expect("piped");
    let mut out_task = tokio::spawn(pump(stdout, cap, id, out.clone(), false));
    let mut err_task = tokio::spawn(pump(stderr, cap, id, out.clone(), true));

    let timeout = Duration::from_millis(req.effective_timeout_ms());
    let mut status = ExitStatus::default();
    let wait = tokio::select! {
        r = child.wait() => Some(r),
        _ = tokio::time::sleep(timeout) => { status.timed_out = true; None }
        _ = cancel.cancelled() => { status.cancelled = true; None }
    };
    let exit = match wait {
        Some(r) => r,
        None => {
            kill_group(pid);
            let _ = child.start_kill();
            child.wait().await
        }
    }
    .map_err(|e| ProtoError::new(ErrorCode::Internal, format!("wait: {e}")))?;

    // Drain what is left; if a background child still holds the pipe, stop
    // waiting after a grace period (and kill the group if we already killed).
    let drained = tokio::time::timeout(DRAIN_GRACE, async {
        let a = (&mut out_task).await.unwrap_or(false);
        let b = (&mut err_task).await.unwrap_or(false);
        (a, b)
    })
    .await;
    let (t_out, t_err) = match drained {
        Ok(v) => v,
        Err(_) => {
            out_task.abort();
            err_task.abort();
            (false, false)
        }
    };

    status.code = exit.code();
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal = exit.signal();
    }
    status.stdout_truncated = t_out;
    status.stderr_truncated = t_err;
    status.duration_ms = started.elapsed().as_millis() as u64;
    Ok(status)
}

/// Forward a pipe in chunks up to `cap` bytes; keep draining past the cap.
/// Returns whether output was truncated.
async fn pump<R: AsyncRead + Unpin>(
    mut r: R,
    cap: u64,
    id: u64,
    out: mpsc::Sender<FromSandbox>,
    is_err: bool,
) -> bool {
    let mut buf = vec![0u8; proto::STREAM_CHUNK_BYTES];
    let mut sent: u64 = 0;
    let mut truncated = false;
    loop {
        let n = match r.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let room = cap.saturating_sub(sent) as usize;
        if room == 0 {
            truncated = true;
            continue;
        }
        let take = n.min(room);
        if take < n {
            truncated = true;
        }
        sent += take as u64;
        let data = Bytes(buf[..take].to_vec());
        let event = if is_err { Event::Stderr { data } } else { Event::Stdout { data } };
        if out.send(FromSandbox { id, event }).await.is_err() {
            break;
        }
    }
    truncated
}

#[cfg(unix)]
pub fn kill_group(pid: u32) {
    if pid > 1 {
        // SAFETY: plain syscall; negative pid targets the process group we
        // created with process_group(0).
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
}

#[cfg(not(unix))]
pub fn kill_group(_pid: u32) {}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::config::Config;

    fn rt(dir: &std::path::Path) -> Arc<Runtime> {
        let mut cfg = Config::default();
        cfg.workspace = dir.to_path_buf();
        cfg.agent_user = "definitely-not-a-user".into();
        // Tests run unprivileged, so no drop is attempted.
        Arc::new(Runtime::new(cfg).unwrap())
    }

    async fn collect(rt: Arc<Runtime>, req: ExecRequest) -> (Vec<u8>, Vec<u8>, ExitStatus) {
        let (tx, mut rx) = mpsc::channel(64);
        tokio::spawn(run(rt, 1, req, tx, CancellationToken::new()));
        let (mut o, mut e) = (Vec::new(), Vec::new());
        while let Some(m) = rx.recv().await {
            match m.event {
                Event::Stdout { data } => o.extend(data.0),
                Event::Stderr { data } => e.extend(data.0),
                Event::Exited(st) => return (o, e, st),
                Event::ExecStarted { .. } => {}
                other => panic!("unexpected {other:?}"),
            }
        }
        panic!("no exit");
    }

    #[tokio::test]
    async fn runs_and_streams() {
        if crate::runtime::is_root() {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let (o, e, st) = collect(rt(d.path()), ExecRequest::shell("echo hi; echo err >&2; exit 3")).await;
        assert_eq!(o, b"hi\n");
        assert_eq!(e, b"err\n");
        assert_eq!(st.code, Some(3));
    }

    #[tokio::test]
    async fn stdin_cap_and_timeout() {
        if crate::runtime::is_root() {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let r = rt(d.path());
        let (o, _, st) = collect(r.clone(), ExecRequest::new(["cat"]).stdin("abc")).await;
        assert_eq!(o, b"abc");
        assert!(st.success());

        let mut req = ExecRequest::shell("head -c 100000 /dev/zero");
        req.max_output_bytes = Some(10);
        let (o, _, st) = collect(r.clone(), req).await;
        assert_eq!(o.len(), 10);
        assert!(st.stdout_truncated);

        let (_, _, st) = collect(r, ExecRequest::shell("sleep 5").timeout_ms(200)).await;
        assert!(st.timed_out);
        assert!(st.duration_ms < 4000);
    }
}
