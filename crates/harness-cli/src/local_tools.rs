//! The agent tools, executed on this computer for `harness-cli agent`.
//!
//! File tools are confined to the session directory (a path that leaves it is
//! refused). Shell commands run in that directory with the system shell;
//! the server asks the user before sending one unless the session is in yolo
//! mode or the command was allowed "always".

use std::{
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, anyhow, bail};
use serde_json::Value;
use tokio::{io::AsyncReadExt, process::Command, sync::mpsc};
use tokio_util::sync::CancellationToken;

const MAX_READ_BYTES: u64 = 2 * 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 256 * 1024;
const SKIP_DIRS: [&str; 6] = [".git", "target", "node_modules", ".venv", "__pycache__", ".build"];

pub struct Workspace {
    pub root: PathBuf,
    pub shell: Shell,
}

#[derive(Clone, Debug)]
pub enum Shell {
    PowerShell,
    Sh(String),
    Cmd,
}

impl Shell {
    pub fn detect(choice: Option<&str>) -> Shell {
        match choice {
            Some("powershell" | "pwsh") => Shell::PowerShell,
            Some("cmd") => Shell::Cmd,
            Some(other) => Shell::Sh(other.to_string()),
            None if cfg!(windows) => Shell::PowerShell,
            None => Shell::Sh(std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/sh".into())),
        }
    }

    pub fn name(&self) -> String {
        match self {
            Shell::PowerShell => "Windows PowerShell".into(),
            Shell::Cmd => "cmd.exe".into(),
            Shell::Sh(p) => Path::new(p).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_else(|| p.clone()),
        }
    }

    fn command(&self, line: &str) -> Command {
        match self {
            Shell::PowerShell => {
                let mut c = Command::new("powershell.exe");
                c.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", line]);
                c
            }
            Shell::Cmd => {
                let mut c = Command::new("cmd.exe");
                c.args(["/C", line]);
                c
            }
            Shell::Sh(p) => {
                let mut c = Command::new(p);
                c.args(["-c", line]);
                c
            }
        }
    }
}

/// Live output of a running command goes here (sent to the server in batches).
pub type OutputSink = mpsc::UnboundedSender<String>;

impl Workspace {
    /// Resolve `p` inside the root, refusing anything that leaves it.
    pub fn resolve(&self, p: &str) -> anyhow::Result<PathBuf> {
        let p = p.trim();
        let candidate = if p.is_empty() || p == "." {
            self.root.clone()
        } else if Path::new(p).is_absolute() {
            PathBuf::from(p)
        } else {
            self.root.join(p)
        };
        let norm = normalize(&candidate);
        if !norm.starts_with(&self.root) {
            bail!("{p} is outside the session directory {}", self.root.display());
        }
        // A symlink inside the root must not lead out of it either.
        if let Ok(real) = norm.canonicalize() {
            let root = self.root.canonicalize().unwrap_or_else(|_| self.root.clone());
            if !real.starts_with(&root) {
                bail!("{p} points outside the session directory");
            }
        }
        Ok(norm)
    }

    fn rel(&self, p: &Path) -> String {
        p.strip_prefix(&self.root).unwrap_or(p).to_string_lossy().replace('\\', "/")
    }

    pub async fn run(&self, name: &str, args: &Value, out: OutputSink, cancel: CancellationToken) -> anyhow::Result<String> {
        let s = |k: &str| args[k].as_str().unwrap_or("");
        match name {
            "run_shell" => self.shell(s("command"), args["timeout_s"].as_u64().unwrap_or(120), out, cancel).await,
            "read_file" => self.read_file(s("path"), args["offset"].as_u64(), args["limit"].as_u64()),
            "write_file" => self.write_file(s("path"), s("content")),
            "edit_file" => self.edit_file(s("path"), s("old_string"), s("new_string"), args["replace_all"].as_bool().unwrap_or(false)),
            "list_files" => self.list_files(s("path"), args["recursive"].as_bool().unwrap_or(false)),
            "search_files" => self.search_files(s("pattern"), s("path"), s("glob")),
            other => bail!("this computer does not know the tool {other:?}"),
        }
    }

    async fn shell(&self, line: &str, timeout_s: u64, out: OutputSink, cancel: CancellationToken) -> anyhow::Result<String> {
        if line.trim().is_empty() {
            bail!("missing argument \"command\"");
        }
        let secs = timeout_s.clamp(1, 1800);
        let mut cmd = self.shell.command(line);
        cmd.current_dir(&self.root).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        // Own process group on Unix, so a stop or timeout can kill everything the command started.
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd.spawn().with_context(|| format!("starting {}", self.shell.name()))?;
        let (so, se) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
        let (tx, mut rx) = mpsc::unbounded_channel::<(bool, Vec<u8>)>();
        let pump = |mut r: Box<dyn tokio::io::AsyncRead + Unpin + Send>, err: bool, tx: mpsc::UnboundedSender<(bool, Vec<u8>)>| {
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                while let Ok(n) = r.read(&mut buf).await {
                    if n == 0 || tx.send((err, buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
            })
        };
        pump(Box::new(so), false, tx.clone());
        pump(Box::new(se), true, tx);
        let mut combined = Vec::new();
        let mut truncated = false;
        let deadline = tokio::time::sleep(Duration::from_secs(secs));
        tokio::pin!(deadline);
        let status = loop {
            tokio::select! {
                Some((_err, chunk)) = rx.recv() => {
                    let _ = out.send(String::from_utf8_lossy(&chunk).into_owned());
                    if combined.len() < MAX_OUTPUT_BYTES {
                        combined.extend_from_slice(&chunk);
                    } else {
                        truncated = true;
                    }
                }
                st = child.wait() => {
                    // Drain what is left in the pipes.
                    while let Ok(Some((_e, chunk))) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await {
                        let _ = out.send(String::from_utf8_lossy(&chunk).into_owned());
                        if combined.len() < MAX_OUTPUT_BYTES { combined.extend_from_slice(&chunk); } else { truncated = true; }
                    }
                    break Some(st?);
                }
                _ = &mut deadline => { kill_tree(&mut child).await; break None; }
                _ = cancel.cancelled() => { kill_tree(&mut child).await; bail!("stopped"); }
            }
        };
        let mut text = String::from_utf8_lossy(&combined).into_owned();
        if truncated {
            text.push_str("\n…[output truncated]");
        }
        let head = match status {
            None => format!("timed out after {secs} s"),
            Some(s) => match s.code() {
                Some(c) => format!("exit code {c}"),
                None => "killed by a signal".into(),
            },
        };
        Ok(if text.is_empty() { head } else { format!("{head}\n{text}") })
    }

    fn read_file(&self, path: &str, offset: Option<u64>, limit: Option<u64>) -> anyhow::Result<String> {
        if path.trim().is_empty() {
            bail!("missing argument \"path\"");
        }
        let p = self.resolve(path)?;
        let meta = std::fs::metadata(&p).with_context(|| format!("{path}: not found"))?;
        if meta.is_dir() {
            bail!("{path} is a folder; use list_files");
        }
        if meta.len() > MAX_READ_BYTES {
            bail!("{path} is {} bytes, too big to read whole; use search_files or run_shell", meta.len());
        }
        let bytes = std::fs::read(&p)?;
        if bytes.iter().take(8000).any(|b| *b == 0) {
            bail!("{path} looks like a binary file");
        }
        let text = String::from_utf8_lossy(&bytes);
        let start = offset.unwrap_or(1).max(1) as usize;
        let count = limit.unwrap_or(2000).clamp(1, 5000) as usize;
        let lines: Vec<&str> = text.lines().collect();
        if lines.is_empty() {
            return Ok(format!("{path} is empty"));
        }
        let end = (start - 1 + count).min(lines.len());
        let mut out = String::new();
        for (i, l) in lines.iter().enumerate().take(end).skip(start - 1) {
            out.push_str(&format!("{:>6}\t{l}\n", i + 1));
        }
        if end < lines.len() {
            out.push_str(&format!("… {} more lines (use offset {})\n", lines.len() - end, end + 1));
        }
        Ok(out)
    }

    fn write_file(&self, path: &str, content: &str) -> anyhow::Result<String> {
        if path.trim().is_empty() {
            bail!("missing argument \"path\"");
        }
        let p = self.resolve(path)?;
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let existed = p.exists();
        std::fs::write(&p, content)?;
        Ok(format!("{} {} ({} bytes)", if existed { "overwrote" } else { "created" }, self.rel(&p), content.len()))
    }

    fn edit_file(&self, path: &str, old: &str, new: &str, all: bool) -> anyhow::Result<String> {
        let p = self.resolve(path)?;
        let text = std::fs::read_to_string(&p).with_context(|| format!("{path}: cannot read"))?;
        if old.is_empty() {
            bail!("old_string is empty");
        }
        // Files with Windows line endings: match the model's \n text against \r\n too.
        let (text_n, crlf) = if text.contains("\r\n") { (text.replace("\r\n", "\n"), true) } else { (text.clone(), false) };
        let n = text_n.matches(old).count();
        if n == 0 {
            bail!("old_string was not found in {path}; read the file again and copy the text exactly");
        }
        if n > 1 && !all {
            bail!("old_string appears {n} times in {path}; add more context or set replace_all");
        }
        let mut updated = if all { text_n.replace(old, new) } else { text_n.replacen(old, new, 1) };
        if crlf {
            updated = updated.replace('\n', "\r\n");
        }
        std::fs::write(&p, updated)?;
        Ok(format!("edited {} ({} replacement{})", self.rel(&p), if all { n } else { 1 }, if all && n > 1 { "s" } else { "" }))
    }

    fn list_files(&self, path: &str, recursive: bool) -> anyhow::Result<String> {
        let p = self.resolve(path)?;
        let mut out = Vec::new();
        if recursive {
            walk(&p, &mut |f, is_dir| {
                if out.len() < 1000 {
                    out.push(format!("{}{}", self.rel(f), if is_dir { "/" } else { "" }));
                }
                out.len() < 1000
            });
        } else {
            let mut entries: Vec<_> = std::fs::read_dir(&p).with_context(|| format!("{path}: not a folder"))?.flatten().collect();
            entries.sort_by_key(|e| e.file_name());
            for e in entries.into_iter().take(1000) {
                let md = e.metadata().ok();
                let is_dir = md.as_ref().is_some_and(|m| m.is_dir());
                let size = md.map(|m| m.len()).unwrap_or(0);
                out.push(if is_dir { format!("{}/", e.file_name().to_string_lossy()) } else { format!("{}\t{size}", e.file_name().to_string_lossy()) });
            }
        }
        if out.is_empty() {
            return Ok(format!("{} is empty", if path.is_empty() { "the directory" } else { path }));
        }
        if out.len() >= 1000 {
            out.push("… (stopped at 1000 entries)".into());
        }
        Ok(out.join("\n"))
    }

    fn search_files(&self, pattern: &str, path: &str, glob: &str) -> anyhow::Result<String> {
        if pattern.is_empty() {
            bail!("missing argument \"pattern\"");
        }
        let re = regex::Regex::new(pattern).map_err(|e| anyhow!("bad regular expression: {e}"))?;
        let base = self.resolve(path)?;
        let mut hits = Vec::new();
        let mut files = 0usize;
        walk(&base, &mut |f, is_dir| {
            if is_dir {
                return true;
            }
            let name = f.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if !glob.is_empty() && !glob_match(glob, &name) {
                return true;
            }
            files += 1;
            if std::fs::metadata(f).map(|m| m.len() > MAX_READ_BYTES).unwrap_or(true) {
                return true;
            }
            if let Ok(text) = std::fs::read_to_string(f) {
                for (i, line) in text.lines().enumerate() {
                    if re.is_match(line) {
                        let l: String = line.trim().chars().take(240).collect();
                        hits.push(format!("{}:{}: {l}", self.rel(f), i + 1));
                        if hits.len() >= 300 {
                            return false;
                        }
                    }
                }
            }
            files < 20_000
        });
        if hits.is_empty() {
            return Ok(format!("no matches in {files} files"));
        }
        let more = if hits.len() >= 300 { "\n… (stopped at 300 matches)" } else { "" };
        Ok(format!("{}{more}", hits.join("\n")))
    }
}

/// Depth-first walk that skips build and VCS folders. `f` returns false to stop.
fn walk(dir: &Path, f: &mut dyn FnMut(&Path, bool) -> bool) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else { return true };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let p = e.path();
        let ft = match e.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            if SKIP_DIRS.contains(&e.file_name().to_string_lossy().as_ref()) {
                continue;
            }
            if !f(&p, true) || !walk(&p, f) {
                return false;
            }
        } else if !f(&p, false) {
            return false;
        }
    }
    true
}

/// `*` and `?` file-name patterns, e.g. `*.rs`, `test_?.py`. Case-insensitive.
pub fn glob_match(pat: &str, name: &str) -> bool {
    let (p, n): (Vec<char>, Vec<char>) = (pat.to_lowercase().chars().collect(), name.to_lowercase().chars().collect());
    let (mut pi, mut ni, mut star, mut mark) = (0, 0, None, 0);
    while ni < n.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ni;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ni = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Lexical normalisation: resolve `.` and `..` without touching the disk.
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ws() -> (Workspace, PathBuf) {
        let d = std::env::temp_dir().join(format!("harness-cli-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        let root = d.canonicalize().unwrap();
        (Workspace { root: root.clone(), shell: Shell::detect(None) }, root)
    }

    #[test]
    fn paths_stay_inside() {
        let (w, root) = ws();
        assert!(w.resolve("a/b.txt").unwrap().starts_with(&root));
        assert!(w.resolve("../escape.txt").is_err());
        assert!(w.resolve("a/../../escape.txt").is_err());
        let outside = std::env::temp_dir().join("elsewhere.txt");
        assert!(w.resolve(outside.to_str().unwrap()).is_err());
        assert_eq!(w.resolve("").unwrap(), root);
    }

    #[test]
    fn write_edit_read_search() {
        let (w, _) = ws();
        w.write_file("src/main.rs", "fn main() {\n    println!(\"hi\");\n}\n").unwrap();
        assert!(w.edit_file("src/main.rs", "\"hi\"", "\"hello\"", false).is_ok());
        assert!(w.edit_file("src/main.rs", "missing", "x", false).is_err());
        let r = w.read_file("src/main.rs", None, None).unwrap();
        assert!(r.contains("     2\t    println!(\"hello\");"));
        let s = w.search_files("hello", "", "*.rs").unwrap();
        assert!(s.starts_with("src/main.rs:2:"), "{s}");
        assert_eq!(w.search_files("hello", "", "*.py").unwrap(), "no matches in 0 files");
        let l = w.list_files("", true).unwrap();
        assert!(l.contains("src/") && l.contains("src/main.rs"));
    }

    #[test]
    fn edit_needs_unique_match_and_keeps_crlf() {
        let (w, root) = ws();
        std::fs::write(root.join("a.txt"), "x\r\nx\r\n").unwrap();
        assert!(w.edit_file("a.txt", "x", "y", false).is_err());
        w.edit_file("a.txt", "x\nx", "y\nz", false).unwrap();
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "y\r\nz\r\n");
    }

    #[test]
    fn globs() {
        assert!(glob_match("*.rs", "main.rs"));
        assert!(glob_match("*.RS", "main.rs"));
        assert!(!glob_match("*.rs", "main.rs.bak"));
        assert!(glob_match("test_?.py", "test_1.py"));
        assert!(glob_match("*", "anything"));
    }

    #[tokio::test]
    async fn shell_runs_in_the_root_and_streams() {
        let (w, _) = ws();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let out = w.shell("echo harness-ok", 30, tx, CancellationToken::new()).await.unwrap();
        assert!(out.starts_with("exit code 0"), "{out}");
        assert!(out.contains("harness-ok"));
        assert!(rx.recv().await.unwrap().contains("harness-ok"));
    }

    #[tokio::test]
    async fn stop_kills_what_the_command_started() {
        let (w, root) = ws();
        // A grandchild of the shell that would write a file after ~3 s if it survived the stop.
        let line = if cfg!(windows) && matches!(w.shell, Shell::PowerShell | Shell::Cmd) {
            r#"cmd /c "ping -n 4 127.0.0.1 >nul & echo late> late.txt""#
        } else {
            "sh -c 'sleep 3; echo late > late.txt'"
        };
        let cancel = CancellationToken::new();
        let c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(800)).await;
            c.cancel();
        });
        let (tx, _rx) = mpsc::unbounded_channel();
        assert!(w.shell(line, 30, tx, cancel).await.is_err());
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(!root.join("late.txt").exists(), "the command kept running after stop");
    }
}

/// Kill a shell and everything it started (killing only the shell would leave
/// e.g. `ping` or a dev server running after a stop).
async fn kill_tree(child: &mut tokio::process::Child) {
    if let Some(pid) = child.id() {
        #[cfg(windows)]
        let _ = tokio::process::Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        #[cfg(unix)]
        let _ = tokio::process::Command::new("kill")
            .args(["-KILL", "--", &format!("-{pid}")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    let _ = child.kill().await;
}
