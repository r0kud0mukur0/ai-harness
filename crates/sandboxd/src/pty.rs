//! Interactive terminals (Linux only).

use std::sync::Arc;

use harness_sandbox_proto::{ErrorCode, FromSandbox, ProtoError, PtyOpenRequest};
use tokio::sync::mpsc;

use crate::runtime::Runtime;

/// Control handle kept by the session for one open PTY.
pub struct PtyHandle {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    inner: imp::Inner,
}

impl PtyHandle {
    pub fn write(&self, data: &[u8]) -> Result<(), ProtoError> {
        imp::write(&self.inner, data)
    }
    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), ProtoError> {
        imp::resize(&self.inner, cols, rows)
    }
    pub fn kill(&self) {
        imp::kill(&self.inner)
    }
}

/// Open a PTY; output and the final `PtyExited` are sent under `id`.
/// `on_exit` runs (on a blocking thread) after `PtyExited` was sent.
pub fn open(
    rt: Arc<Runtime>,
    id: u64,
    req: PtyOpenRequest,
    out: mpsc::Sender<FromSandbox>,
    on_exit: Box<dyn FnOnce() + Send>,
) -> Result<(PtyHandle, u32), ProtoError> {
    let (inner, pid) = imp::open(rt, id, req, out, on_exit)?;
    Ok((PtyHandle { inner }, pid))
}

#[allow(dead_code)]
fn unsupported() -> ProtoError {
    ProtoError::new(ErrorCode::Unsupported, "PTYs are only supported on Linux")
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use super::*;
    pub struct Inner;
    pub fn open(
        _rt: Arc<Runtime>,
        _id: u64,
        _req: PtyOpenRequest,
        _out: mpsc::Sender<FromSandbox>,
        _on_exit: Box<dyn FnOnce() + Send>,
    ) -> Result<(Inner, u32), ProtoError> {
        Err(unsupported())
    }
    pub fn write(_: &Inner, _: &[u8]) -> Result<(), ProtoError> {
        Err(unsupported())
    }
    pub fn resize(_: &Inner, _: u16, _: u16) -> Result<(), ProtoError> {
        Err(unsupported())
    }
    pub fn kill(_: &Inner) {}
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Command, Stdio};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use harness_sandbox_proto::{self as proto, Bytes, Event, ExitStatus};

    pub struct Inner {
        master: Mutex<File>,
        pid: u32,
    }

    fn winsize(cols: u16, rows: u16) -> libc::winsize {
        libc::winsize { ws_row: rows.max(1), ws_col: cols.max(1), ws_xpixel: 0, ws_ypixel: 0 }
    }

    fn os_err(what: &str) -> ProtoError {
        ProtoError::new(ErrorCode::Internal, format!("{what}: {}", std::io::Error::last_os_error()))
    }

    pub fn open(
        rt: Arc<Runtime>,
        id: u64,
        req: PtyOpenRequest,
        out: mpsc::Sender<FromSandbox>,
        on_exit: Box<dyn FnOnce() + Send>,
    ) -> Result<(Inner, u32), ProtoError> {
        let cwd = crate::files::resolve_dir(&rt, req.cwd.as_deref())?;
        let argv = req.argv.clone().unwrap_or_else(|| vec![rt.login_shell(), "-l".into()]);
        let Some(program) = argv.first() else {
            return Err(ProtoError::new(ErrorCode::BadRequest, "argv is empty"));
        };

        let mut master_fd: libc::c_int = -1;
        let mut slave_fd: libc::c_int = -1;
        let ws = winsize(req.cols, req.rows);
        // SAFETY: out-pointers are valid; name/termios are optional (null).
        let rc = unsafe {
            libc::openpty(&mut master_fd, &mut slave_fd, std::ptr::null_mut(), std::ptr::null(), &ws)
        };
        if rc != 0 {
            return Err(os_err("openpty"));
        }
        // SAFETY: openpty returned two fresh descriptors we now own.
        let master = unsafe { OwnedFd::from_raw_fd(master_fd) };
        let slave = unsafe { OwnedFd::from_raw_fd(slave_fd) };
        // Keep the master out of the child.
        unsafe {
            libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
        }

        let mut cmd = Command::new(program);
        cmd.args(&argv[1..])
            .env_clear()
            .envs(rt.base_env(true))
            .envs(&req.env)
            .current_dir(&cwd)
            .stdin(Stdio::from(slave.try_clone().map_err(|e| internal("dup", e))?))
            .stdout(Stdio::from(slave.try_clone().map_err(|e| internal("dup", e))?))
            .stderr(Stdio::from(slave));
        if let Some(a) = &rt.drop_to {
            cmd.uid(a.uid).gid(a.gid);
        }
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn().map_err(|e| {
            let code = if e.kind() == std::io::ErrorKind::NotFound { ErrorCode::NotFound } else { ErrorCode::Internal };
            ProtoError::new(code, format!("spawn {program:?}: {e}"))
        })?;
        drop(cmd); // closes our copies of the slave
        let pid = child.id();

        let master_file = File::from(master);
        let mut reader = master_file.try_clone().map_err(|e| internal("dup", e))?;
        let inner = Inner { master: Mutex::new(master_file), pid };

        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let out_r = out.clone();
        std::thread::Builder::new()
            .name(format!("pty-{id}-read"))
            .spawn(move || {
                let mut buf = vec![0u8; proto::STREAM_CHUNK_BYTES];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let ev = FromSandbox { id, event: Event::PtyOutput { data: Bytes(buf[..n].to_vec()) } };
                            if out_r.blocking_send(ev).is_err() {
                                break;
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break, // EIO once every slave fd is closed
                    }
                }
                let _ = done_tx.send(());
            })
            .map_err(|e| internal("thread", e))?;

        let started = Instant::now();
        std::thread::Builder::new()
            .name(format!("pty-{id}-wait"))
            .spawn(move || {
                let _g = Runtime::counter_guard(&rt.open_ptys);
                let st = child.wait();
                // Let the reader flush the tail of the output.
                let _ = done_rx.recv_timeout(Duration::from_secs(1));
                let mut status = ExitStatus { duration_ms: started.elapsed().as_millis() as u64, ..Default::default() };
                if let Ok(st) = st {
                    status.code = st.code();
                    status.signal = st.signal();
                }
                let _ = out.blocking_send(FromSandbox { id, event: Event::PtyExited(status) });
                on_exit();
            })
            .map_err(|e| internal("thread", e))?;

        Ok((inner, pid))
    }

    fn internal(what: &str, e: std::io::Error) -> ProtoError {
        ProtoError::new(ErrorCode::Internal, format!("{what}: {e}"))
    }

    pub fn write(inner: &Inner, data: &[u8]) -> Result<(), ProtoError> {
        let mut m = inner.master.lock().unwrap_or_else(|p| p.into_inner());
        m.write_all(data).map_err(|e| internal("pty write", e))
    }

    pub fn resize(inner: &Inner, cols: u16, rows: u16) -> Result<(), ProtoError> {
        let m = inner.master.lock().unwrap_or_else(|p| p.into_inner());
        let ws = winsize(cols, rows);
        // SAFETY: valid fd and pointer to an initialised winsize.
        if unsafe { libc::ioctl(m.as_raw_fd(), libc::TIOCSWINSZ as _, &ws) } < 0 {
            return Err(os_err("TIOCSWINSZ"));
        }
        Ok(())
    }

    pub fn kill(inner: &Inner) {
        if inner.pid > 1 {
            // SAFETY: signals the session/process group led by the child.
            unsafe {
                libc::kill(-(inner.pid as i32), libc::SIGHUP);
                libc::kill(-(inner.pid as i32), libc::SIGKILL);
            }
        }
    }
}
