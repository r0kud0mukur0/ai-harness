//! Path-restricted file RPCs.
//!
//! All file operations run on one dedicated OS thread whose *filesystem*
//! credentials (fsuid/fsgid, per-thread on Linux) are those of the agent
//! user, with no supplementary groups. So even though the daemon runs as
//! (container) root, the kernel checks every open/unlink as if the agent did
//! it, and a symlink planted in the workspace cannot expose root-only files
//! such as the daemon's private key. On top of that, every path is
//! normalised against the workspace root and, once resolved through
//! symlinks, must still be inside it.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use harness_sandbox_proto::{
    self as proto, Bytes, ErrorCode, Event, FileEntry, FileKind, FileReadRequest,
    FileWriteRequest, ProtoError, WriteMode,
};
use tokio::sync::oneshot;

use crate::runtime::Runtime;
use crate::users::Account;

pub enum FileOp {
    Scoped(String,Box<FileOp>),
    Read(FileReadRequest),
    Write(FileWriteRequest),
    List(String),
    Stat(String),
    Delete { path: String, recursive: bool },
}

type Job = (FileOp, oneshot::Sender<Event>);

pub struct FileWorker {
    tx: std::sync::mpsc::Sender<Job>,
}

impl FileWorker {
    pub fn spawn(root: PathBuf, drop_to: Option<Account>) -> anyhow::Result<Self> {
        let (tx, rx) = std::sync::mpsc::channel::<Job>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        std::thread::Builder::new()
            .name("sandboxd-files".into())
            .spawn(move || {
                if let Err(e) = drop_fs_creds(drop_to.as_ref()) {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
                let _ = ready_tx.send(Ok(()));
                let fs = Fs { root };
                while let Ok((op, reply)) = rx.recv() {
                    let ev = match fs.run(op) {
                        Ok(ev) => ev,
                        Err(e) => Event::Error(e),
                    };
                    let _ = reply.send(ev);
                }
            })?;
        ready_rx
            .recv()
            .map_err(|_| anyhow::anyhow!("file worker died"))?
            .map_err(|e| anyhow::anyhow!("file worker: {e}"))?;
        Ok(FileWorker { tx })
    }

    pub async fn call(&self, op: FileOp) -> Event {
        let (tx, rx) = oneshot::channel();
        if self.tx.send((op, tx)).is_err() {
            return Event::Error(ProtoError::new(ErrorCode::Internal, "file worker stopped"));
        }
        rx.await
            .unwrap_or_else(|_| Event::Error(ProtoError::new(ErrorCode::Internal, "file worker dropped request")))
    }
}

#[cfg(target_os = "linux")]
fn drop_fs_creds(a: Option<&Account>) -> Result<(), String> {
    let Some(a) = a else { return Ok(()) };
    // SAFETY: raw syscalls affecting only this thread. The libc wrappers for
    // setgroups would broadcast to all threads, so use the syscall directly.
    unsafe {
        if libc::syscall(libc::SYS_setgroups, 0usize, std::ptr::null::<libc::gid_t>()) != 0 {
            return Err(format!("setgroups: {}", std::io::Error::last_os_error()));
        }
        libc::setfsgid(a.gid);
        libc::setfsuid(a.uid);
        // setfs*id return the previous value; verify by calling with -1.
        if libc::setfsuid(u32::MAX) as u32 != a.uid || libc::setfsgid(u32::MAX) as u32 != a.gid {
            return Err("setfsuid/setfsgid did not take effect".into());
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn drop_fs_creds(a: Option<&Account>) -> Result<(), String> {
    if a.is_some() {
        return Err("dropping file credentials is only supported on Linux".into());
    }
    Ok(())
}

/// Resolve an exec/PTY working directory (default: the workspace root).
pub fn resolve_dir(rt: &Runtime, cwd: Option<&str>) -> Result<PathBuf, ProtoError> {
    let fs = Fs { root: rt.workspace.clone() };
    let p = fs.lexical(cwd.unwrap_or(""))?;
    let real = fs.contained(&p)?;
    if !real.is_dir() {
        return Err(ProtoError::new(ErrorCode::NotFound, format!("{} is not a directory", p.display())));
    }
    Ok(real)
}

struct Fs {
    root: PathBuf,
}

fn io_err(e: std::io::Error, what: &Path) -> ProtoError {
    use std::io::ErrorKind as K;
    #[cfg(unix)]
    if e.raw_os_error() == Some(libc::ELOOP) {
        // O_NOFOLLOW hit a symlink.
        return ProtoError::new(ErrorCode::PermissionDenied, format!("{}: refusing to follow a symlink", what.display()));
    }
    let code = match e.kind() {
        K::NotFound => ErrorCode::NotFound,
        K::PermissionDenied => ErrorCode::PermissionDenied,
        K::AlreadyExists => ErrorCode::AlreadyExists,
        K::InvalidInput => ErrorCode::BadRequest,
        _ => ErrorCode::Internal,
    };
    ProtoError::new(code, format!("{}: {e}", what.display()))
}

impl Fs {
    fn root_str(&self) -> String {
        self.root.to_string_lossy().replace('\\', "/")
    }

    /// Workspace-relative or absolute path, normalised, still lexical.
    fn lexical(&self, path: &str) -> Result<PathBuf, ProtoError> {
        let root = self.root_str();
        let norm = proto::resolve_in_root(&root, path)?;
        Ok(PathBuf::from(norm))
    }

    fn real_root(&self) -> Result<PathBuf, ProtoError> {
        std::fs::canonicalize(&self.root).map_err(|e| io_err(e, &self.root))
    }

    /// Resolve symlinks of an existing path and require it to be in the root.
    fn contained(&self, p: &Path) -> Result<PathBuf, ProtoError> {
        let real = std::fs::canonicalize(p).map_err(|e| io_err(e, p))?;
        let root = self.real_root()?;
        if real == root || real.starts_with(&root) {
            Ok(real)
        } else {
            Err(ProtoError::new(
                ErrorCode::OutsideWorkspace,
                format!("{} resolves outside the workspace", p.display()),
            ))
        }
    }

    /// For a path that may not exist: resolve the parent, keep the final name.
    fn contained_parent(&self, p: &Path) -> Result<(PathBuf, std::ffi::OsString), ProtoError> {
        let name = p
            .file_name()
            .ok_or_else(|| ProtoError::new(ErrorCode::BadRequest, "path has no file name"))?
            .to_owned();
        let parent = p.parent().unwrap_or(Path::new("/"));
        Ok((self.contained(parent)?, name))
    }

    fn run(&self, op: FileOp) -> Result<Event, ProtoError> {
        match op {
            FileOp::Scoped(root,op)=>{
                let root=self.lexical(&root)?;
                if root==self.root {return Err(ProtoError::new(ErrorCode::BadRequest,"scope must be a workspace subdirectory"));}
                // Reject pre-existing symlink ancestors before creating any
                // directories: a scope cannot alias another project folder.
                let mut ancestor=self.root.clone();
                for part in root.strip_prefix(&self.root).map_err(|_|ProtoError::new(ErrorCode::OutsideWorkspace,"scope outside workspace"))?.components() {
                    ancestor.push(part);
                    match std::fs::symlink_metadata(&ancestor) {
                        Ok(meta) if meta.file_type().is_symlink()=>return Err(ProtoError::new(ErrorCode::OutsideWorkspace,"scope root cannot follow a symlink")),
                        Ok(_)=>{}, Err(e) if e.kind()==std::io::ErrorKind::NotFound=>break,
                        Err(e)=>return Err(io_err(e,&ancestor)),
                    }
                }
                self.create_dirs(&root)?;
                let real=self.contained(&root)?;
                if real!=root {return Err(ProtoError::new(ErrorCode::OutsideWorkspace,"scope root cannot follow a symlink"));}
                Fs {root:real}.run(*op)
            }
            FileOp::Read(r) => self.read(r),
            FileOp::Write(w) => self.write(w),
            FileOp::List(p) => self.list(&p),
            FileOp::Stat(p) => self.stat(&p),
            FileOp::Delete { path, recursive } => self.delete(&path, recursive),
        }
    }

    fn read(&self, r: FileReadRequest) -> Result<Event, ProtoError> {
        let p = self.contained(&self.lexical(&r.path)?)?;
        let mut f = std::fs::File::open(&p).map_err(|e| io_err(e, &p))?;
        let meta = f.metadata().map_err(|e| io_err(e, &p))?;
        if !meta.is_file() {
            return Err(ProtoError::new(ErrorCode::BadRequest, format!("{} is not a regular file", p.display())));
        }
        let size = meta.len();
        let len = r.len.unwrap_or(proto::MAX_FILE_READ_CHUNK).min(proto::MAX_FILE_READ_CHUNK);
        f.seek(SeekFrom::Start(r.offset)).map_err(|e| io_err(e, &p))?;
        let mut buf = Vec::with_capacity(len.min(size.saturating_sub(r.offset)) as usize);
        f.take(len).read_to_end(&mut buf).map_err(|e| io_err(e, &p))?;
        let eof = r.offset + buf.len() as u64 >= size;
        Ok(Event::FileData { data: Bytes(buf), offset: r.offset, size, eof })
    }

    fn write(&self, w: FileWriteRequest) -> Result<Event, ProtoError> {
        if w.data.len() > proto::MAX_FILE_WRITE_BYTES {
            return Err(ProtoError::new(ErrorCode::TooLarge, "write payload too large"));
        }
        let lex = self.lexical(&w.path)?;
        if lex == self.root {
            return Err(ProtoError::new(ErrorCode::BadRequest, "cannot write the workspace root"));
        }
        if w.create_dirs {
            if let Some(parent) = lex.parent() {
                self.create_dirs(parent)?;
            }
        }
        let (dir, name) = self.contained_parent(&lex)?;
        let target = dir.join(&name);
        let perms = w.permissions.unwrap_or(0o644) & 0o777;
        match w.mode {
            WriteMode::Truncate => {
                // Write a temp file and rename over the target: rename replaces
                // a symlink instead of following it.
                let tmp = dir.join(format!(".{}.sandboxd-tmp-{}", name.to_string_lossy(), std::process::id()));
                let mut f = open_new(&tmp, perms).map_err(|e| io_err(e, &tmp))?;
                let res = f.write_all(w.data.as_slice()).and_then(|_| f.sync_all());
                if let Err(e) = res {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(io_err(e, &tmp));
                }
                std::fs::rename(&tmp, &target).map_err(|e| {
                    let _ = std::fs::remove_file(&tmp);
                    io_err(e, &target)
                })?;
            }
            WriteMode::CreateNew => {
                let mut f = open_new(&target, perms).map_err(|e| io_err(e, &target))?;
                f.write_all(w.data.as_slice()).map_err(|e| io_err(e, &target))?;
            }
            WriteMode::Append => {
                let mut f = open_append(&target, perms).map_err(|e| io_err(e, &target))?;
                f.write_all(w.data.as_slice()).map_err(|e| io_err(e, &target))?;
            }
        }
        Ok(Event::FileWritten { bytes: w.data.len() as u64 })
    }

    fn create_dirs(&self, dir: &Path) -> Result<(), ProtoError> {
        // Find the deepest existing ancestor and make sure it is contained
        // before creating anything below it.
        let mut existing = dir.to_path_buf();
        while !existing.exists() {
            match existing.parent() {
                Some(p) => existing = p.to_path_buf(),
                None => break,
            }
        }
        self.contained(&existing)?;
        std::fs::create_dir_all(dir).map_err(|e| io_err(e, dir))?;
        self.contained(dir)?;
        Ok(())
    }

    fn list(&self, path: &str) -> Result<Event, ProtoError> {
        let p = self.contained(&self.lexical(path)?)?;
        let rd = std::fs::read_dir(&p).map_err(|e| io_err(e, &p))?;
        let mut entries = Vec::new();
        for de in rd {
            let de = de.map_err(|e| io_err(e, &p))?;
            if let Ok(meta) = std::fs::symlink_metadata(de.path()) {
                entries.push(entry(de.file_name().to_string_lossy().into_owned(), &meta));
            }
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Event::Listing { entries })
    }

    fn stat(&self, path: &str) -> Result<Event, ProtoError> {
        let lex = self.lexical(path)?;
        // Contain the parent, then stat the final component without
        // following it, so a symlink reports as a symlink.
        let real = if lex == self.root {
            self.real_root()?
        } else {
            let (dir, name) = self.contained_parent(&lex)?;
            dir.join(name)
        };
        let meta = std::fs::symlink_metadata(&real).map_err(|e| io_err(e, &lex))?;
        Ok(Event::Stat(entry(lex.to_string_lossy().replace('\\', "/"), &meta)))
    }

    fn delete(&self, path: &str, recursive: bool) -> Result<Event, ProtoError> {
        let lex = self.lexical(path)?;
        if lex == self.root {
            return Err(ProtoError::new(ErrorCode::BadRequest, "cannot delete the workspace root"));
        }
        let (dir, name) = self.contained_parent(&lex)?;
        let target = dir.join(name);
        let meta = std::fs::symlink_metadata(&target).map_err(|e| io_err(e, &lex))?;
        if meta.is_dir() {
            if recursive {
                std::fs::remove_dir_all(&target)
            } else {
                std::fs::remove_dir(&target)
            }
        } else {
            std::fs::remove_file(&target)
        }
        .map_err(|e| io_err(e, &lex))?;
        Ok(Event::Done)
    }
}

fn open_new(p: &Path, perms: u32) -> std::io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(perms);
    }
    let _ = perms;
    o.open(p)
}

fn open_append(p: &Path, perms: u32) -> std::io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(perms).custom_flags(libc::O_NOFOLLOW);
    }
    let _ = perms;
    o.open(p)
}

fn entry(name: String, meta: &std::fs::Metadata) -> FileEntry {
    let ft = meta.file_type();
    let kind = if ft.is_symlink() {
        FileKind::Symlink
    } else if ft.is_dir() {
        FileKind::Dir
    } else if ft.is_file() {
        FileKind::File
    } else {
        FileKind::Other
    };
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o7777
    };
    #[cfg(not(unix))]
    let mode = if meta.permissions().readonly() { 0o444 } else { 0o644 };
    let modified_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    FileEntry { name, kind, size: meta.len(), mode, modified_ms }
}

// Paths in these tests are POSIX; sandboxd only runs on Linux.
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn fs(dir: &Path) -> Fs {
        Fs { root: std::fs::canonicalize(dir).unwrap() }
    }

    fn rel(fs: &Fs, p: &str) -> String {
        // Absolute paths in tests must be expressed under the (canonical) root.
        format!("{}/{}", fs.root_str(), p)
    }

    fn write(fs: &Fs, p: &str, data: &str, mode: WriteMode, create_dirs: bool) -> Result<Event, ProtoError> {
        fs.run(FileOp::Write(FileWriteRequest {
            path: rel(fs, p),
            data: data.into(),
            mode,
            create_dirs,
            permissions: None,
        }))
    }

    #[test]
    fn write_read_list_stat_delete() {
        let d = tempfile::tempdir().unwrap();
        let fs = fs(d.path());
        assert!(matches!(write(&fs, "a/b.txt", "hello", WriteMode::Truncate, true).unwrap(), Event::FileWritten { bytes: 5 }));
        write(&fs, "a/b.txt", " world", WriteMode::Append, false).unwrap();
        let e = write(&fs, "a/b.txt", "x", WriteMode::CreateNew, false).unwrap_err();
        assert_eq!(e.code, ErrorCode::AlreadyExists);

        match fs.run(FileOp::Read(FileReadRequest { path: rel(&fs, "a/b.txt"), offset: 6, len: Some(3) })).unwrap() {
            Event::FileData { data, size, eof, .. } => {
                assert_eq!(data.as_slice(), b"wor");
                assert_eq!(size, 11);
                assert!(!eof);
            }
            other => panic!("{other:?}"),
        }
        match fs.run(FileOp::List(rel(&fs, "a"))).unwrap() {
            Event::Listing { entries } => {
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].name, "b.txt");
                assert_eq!(entries[0].kind, FileKind::File);
            }
            other => panic!("{other:?}"),
        }
        match fs.run(FileOp::Stat(rel(&fs, "a"))).unwrap() {
            Event::Stat(e) => assert_eq!(e.kind, FileKind::Dir),
            other => panic!("{other:?}"),
        }
        let e = fs.run(FileOp::Delete { path: rel(&fs, "a"), recursive: false }).unwrap_err();
        assert_ne!(e.code, ErrorCode::OutsideWorkspace);
        assert!(matches!(fs.run(FileOp::Delete { path: rel(&fs, "a"), recursive: true }).unwrap(), Event::Done));
        let e = fs.run(FileOp::Stat(rel(&fs, "a"))).unwrap_err();
        assert_eq!(e.code, ErrorCode::NotFound);
    }

    #[test]
    fn refuses_escape() {
        let d = tempfile::tempdir().unwrap();
        let fs = fs(d.path());
        let e = fs.run(FileOp::Read(FileReadRequest { path: rel(&fs, "../x"), offset: 0, len: None })).unwrap_err();
        assert_eq!(e.code, ErrorCode::OutsideWorkspace);
        let e = fs.run(FileOp::Delete { path: rel(&fs, ""), recursive: true }).unwrap_err();
        assert_eq!(e.code, ErrorCode::BadRequest);
    }

    #[test]
    fn project_scope_rejects_traversal_and_symlink_aliases() {
        let d=tempfile::tempdir().unwrap();let fs=fs(d.path());let root=rel(&fs,"projects/a");
        let scoped=|op|FileOp::Scoped(root.clone(),Box::new(op));
        fs.run(scoped(FileOp::Write(FileWriteRequest{path:"src/main.rs".into(),data:"safe".into(),mode:WriteMode::Truncate,create_dirs:true,permissions:None}))).unwrap();
        assert_eq!(std::fs::read_to_string(d.path().join("projects/a/src/main.rs")).unwrap(),"safe");
        for path in ["../b/secret",&rel(&fs,"projects/b/secret")] {
            assert_eq!(fs.run(scoped(FileOp::Read(FileReadRequest{path:path.into(),offset:0,len:None}))).unwrap_err().code,ErrorCode::OutsideWorkspace);
        }
        std::fs::create_dir_all(d.path().join("projects/b")).unwrap();std::fs::write(d.path().join("projects/b/secret"),"other").unwrap();
        std::os::unix::fs::symlink(d.path().join("projects/b"),d.path().join("projects/a/link")).unwrap();
        assert_eq!(fs.run(scoped(FileOp::Read(FileReadRequest{path:"link/secret".into(),offset:0,len:None}))).unwrap_err().code,ErrorCode::OutsideWorkspace);
        assert_eq!(fs.run(scoped(FileOp::Write(FileWriteRequest{path:"link/secret".into(),data:"bad".into(),mode:WriteMode::Append,create_dirs:false,permissions:None}))).unwrap_err().code,ErrorCode::OutsideWorkspace);
        std::os::unix::fs::symlink(d.path().join("projects/b"),d.path().join("alias")).unwrap();
        assert_eq!(fs.run(FileOp::Scoped(rel(&fs,"alias/new"),Box::new(FileOp::List("".into())))).unwrap_err().code,ErrorCode::OutsideWorkspace);
        assert!(!d.path().join("projects/b/new").exists(),"invalid scope cannot create through an alias");
        assert_eq!(std::fs::read_to_string(d.path().join("projects/b/secret")).unwrap(),"other");
    }

    #[test]
    fn refuses_symlink_escape() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "s").unwrap();
        let d = tempfile::tempdir().unwrap();
        let fs = fs(d.path());
        std::os::unix::fs::symlink(outside.path().join("secret"), d.path().join("link")).unwrap();
        std::os::unix::fs::symlink(outside.path(), d.path().join("dirlink")).unwrap();
        let e = fs.run(FileOp::Read(FileReadRequest { path: rel(&fs, "link"), offset: 0, len: None })).unwrap_err();
        assert_eq!(e.code, ErrorCode::OutsideWorkspace);
        let e = write(&fs, "dirlink/new", "x", WriteMode::Truncate, false).unwrap_err();
        assert_eq!(e.code, ErrorCode::OutsideWorkspace);
        let e = write(&fs, "link", "x", WriteMode::Append, false).unwrap_err();
        assert_ne!(e.code, ErrorCode::Internal, "O_NOFOLLOW refuses: {e:?}");
        // Truncate replaces the link itself, leaving the outside file intact.
        write(&fs, "link", "new", WriteMode::Truncate, false).unwrap();
        assert_eq!(std::fs::read_to_string(outside.path().join("secret")).unwrap(), "s");
        match fs.run(FileOp::Stat(rel(&fs, "dirlink"))).unwrap() {
            Event::Stat(e) => assert_eq!(e.kind, FileKind::Symlink),
            other => panic!("{other:?}"),
        }
        // Deleting the link removes the link, not the target.
        fs.run(FileOp::Delete { path: rel(&fs, "dirlink"), recursive: true }).unwrap();
        assert!(outside.path().join("secret").exists());
    }
}
