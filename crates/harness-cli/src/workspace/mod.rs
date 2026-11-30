mod render;
mod state;
mod transport;

use std::{collections::HashMap, io::{self, IsTerminal}, sync::atomic::{AtomicBool, Ordering}, time::Duration};
use anyhow::Context;
use crossterm::{event::{DisableBracketedPaste, EnableBracketedPaste, EventStream}, execute, terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen}};
use futures::StreamExt;
use ratatui::{backend::CrosstermBackend, Terminal};
use tokio::{sync::mpsc, task::{AbortHandle, JoinSet}};
use crate::{client::Client, store::Config};
use state::{Effect, Msg, State};

static TERMINAL_ACTIVE: AtomicBool = AtomicBool::new(false);
struct TerminalGuard;
impl TerminalGuard {
    fn enter() -> anyhow::Result<Self> {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| { restore_terminal(); previous(info); }));
        enable_raw_mode()?;
        TERMINAL_ACTIVE.store(true, Ordering::SeqCst);
        let guard = Self;
        execute!(io::stdout(), EnterAlternateScreen, EnableBracketedPaste)?;
        Ok(guard)
    }
}
fn restore_terminal() {
    if TERMINAL_ACTIVE.swap(false, Ordering::SeqCst) {
        let _ = execute!(io::stdout(), DisableBracketedPaste, LeaveAlternateScreen, crossterm::cursor::Show);
        let _ = disable_raw_mode();
    }
}
impl Drop for TerminalGuard { fn drop(&mut self) { restore_terminal(); } }

pub async fn run(client: &Client, cfg: &Config, initial: Option<String>) -> anyhow::Result<()> {
    anyhow::ensure!(io::stdin().is_terminal() && io::stdout().is_terminal(), "workspace requires an interactive terminal; use `harness-cli chat` or a detailed command for pipes");
    // Authentication errors reach the ordinary terminal before raw mode starts.
    let account = client.get("/v1/me").await?;
    let _guard = TerminalGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    terminal.clear()?;
    let mut state = State::new(client.base.clone(), cfg.model.clone(), initial.is_some());
    state.account = format!("{} · {}", transport::account_name(&account), client.connection_label().await);
    let (tx, mut rx) = mpsc::channel(256);
    let mut runtime = Runtime::new(client.clone(), cfg.clone(), tx.clone());
    runtime.tasks.spawn(transport::account_events(client.clone(), tx));
    runtime.effects(state.bootstrap());
    if let Some(id) = initial { runtime.effects(vec![Effect::ResolveInitial(id)]); }
    let mut input = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(33));
    let mut dirty = true;
    let result = loop {
        tokio::select! {
            _ = tick.tick() => if dirty {
                if let Err(error) = terminal.draw(|frame| render::render(frame, &mut state)) { break Err(error.into()); }
                dirty = false;
            },
            event = input.next() => match event {
                Some(Ok(event)) => { runtime.effects(state.handle(Msg::Input(event))); dirty = true; }
                Some(Err(error)) => break Err(error.into()),
                None => break Ok(()),
            },
            Some(msg) = rx.recv() => {
                if let Msg::Fatal(error) = msg { break Err(anyhow::anyhow!("{}", crate::terminal::visible(&error))); }
                runtime.effects(state.handle(msg)); dirty = true;
            },
            Some(result) = runtime.tasks.join_next(), if !runtime.tasks.is_empty() => {
                if let Err(error) = result { if error.is_panic() { break Err(anyhow::anyhow!("workspace worker failed")); } }
                runtime.reads.retain(|_, task| !task.is_finished());
            }
        }
        if state.quit { break Ok(()); }
    };
    // Dropping HTTP futures detaches only; no cancellation endpoint is called on exit.
    runtime.tasks.abort_all();
    while runtime.tasks.join_next().await.is_some() {}
    drop(input);
    result.context("interactive workspace")
}

struct Runtime {
    client: Client,
    cfg: Config,
    tx: mpsc::Sender<Msg>,
    tasks: JoinSet<()>,
    reads: HashMap<String, AbortHandle>,
}
impl Runtime {
    fn new(client: Client, cfg: Config, tx: mpsc::Sender<Msg>) -> Self { Self { client, cfg, tx, tasks: JoinSet::new(), reads: HashMap::new() } }
    fn effects(&mut self, effects: Vec<Effect>) {
        for effect in effects {
            if let Effect::Detach(run_id) = effect {
                if let Some(task) = self.reads.remove(&format!("run:{run_id}")) { task.abort(); }
                continue;
            }
            let key = match &effect {
                Effect::LoadChats { .. } => Some("chats".to_string()),
                Effect::LoadConversation { id, .. } => Some(format!("detail:{id}")),
                Effect::ProjectRead { .. } => Some("project".to_string()),
                Effect::LoadView(view) => Some(format!("view:{view:?}")),
                Effect::Bootstrap => Some("account".to_string()),
                Effect::ResolveInitial(_) => Some("resolve".to_string()),
                Effect::Attach { run_id, .. } => Some(format!("run:{run_id}")),
                _ => None,
            };
            if let Some(key) = &key { if let Some(old) = self.reads.remove(key) { old.abort(); } }
            let (client, cfg, tx) = (self.client.clone(), self.cfg.clone(), self.tx.clone());
            let task = self.tasks.spawn(async move { transport::effect(client, cfg, tx, effect).await; });
            if let Some(key) = key { self.reads.insert(key, task); }
        }
    }
}

#[cfg(test)]
mod tests;
