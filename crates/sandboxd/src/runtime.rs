//! Shared state for one daemon process: config, agent account, file worker.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use crate::config::Config;
use crate::files::FileWorker;
use crate::users::{self, Account};

pub struct Runtime {
    pub cfg: Config,
    /// `Some` when the daemon runs as root and must drop to this account.
    pub drop_to: Option<Account>,
    /// The agent account (for HOME/SHELL), even when not dropping.
    pub agent: Option<Account>,
    pub workspace: PathBuf,
    pub files: FileWorker,
    pub started: Instant,
    pub running_execs: AtomicU32,
    pub open_ptys: AtomicU32,
}

impl Runtime {
    pub fn new(cfg: Config) -> anyhow::Result<Self> {
        let agent = users::lookup(&cfg.agent_user);
        let drop_to = if is_root() {
            Some(agent.clone().ok_or_else(|| {
                anyhow::anyhow!("running as root but user {:?} does not exist", cfg.agent_user)
            })?)
        } else {
            None
        };
        let workspace = cfg.workspace.clone();
        let files = FileWorker::spawn(workspace.clone(), drop_to.clone())?;
        Ok(Runtime {
            cfg,
            drop_to,
            agent,
            workspace,
            files,
            started: Instant::now(),
            running_execs: AtomicU32::new(0),
            open_ptys: AtomicU32::new(0),
        })
    }

    /// Clean base environment for agent processes.
    pub fn base_env(&self, tty: bool) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        env.insert(
            "PATH".into(),
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into(),
        );
        env.insert("LANG".into(), "C.UTF-8".into());
        if let Some(a) = &self.agent {
            env.insert("HOME".into(), a.home.clone());
            env.insert("USER".into(), a.name.clone());
            env.insert("LOGNAME".into(), a.name.clone());
            env.insert("SHELL".into(), a.shell.clone());
        }
        env.insert("WORKSPACE".into(), self.workspace.display().to_string());
        if tty {
            env.insert("TERM".into(), "xterm-256color".into());
        }
        for (k, v) in &self.cfg.env {
            env.insert(k.clone(), v.clone());
        }
        env
    }

    pub fn login_shell(&self) -> String {
        self.agent
            .as_ref()
            .map(|a| a.shell.clone())
            .unwrap_or_else(|| "/bin/sh".into())
    }

    pub fn counter_guard(c: &AtomicU32) -> CounterGuard<'_> {
        c.fetch_add(1, Ordering::SeqCst);
        CounterGuard(c)
    }
}

pub struct CounterGuard<'a>(&'a AtomicU32);
impl Drop for CounterGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(unix)]
pub fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() == 0 }
}

#[cfg(not(unix))]
pub fn is_root() -> bool {
    false
}
