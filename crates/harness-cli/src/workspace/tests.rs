use super::{render, state::*, transport};
use crate::{client::{Client, Event}, store::Config};
use crossterm::event::{Event as Input, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use ratatui::{backend::TestBackend, Terminal};

fn state() -> State { State::new("https://fixture.test".into(), None, true) }
fn conversation(id: &str) -> Conversation { Conversation { id: id.into(), model: "fixture-model".into(), ..Default::default() } }
fn key(state: &mut State, code: KeyCode, modifiers: KeyModifiers) -> Vec<Effect> { state.handle(Msg::Input(Input::Key(KeyEvent::new(code, modifiers)))) }
fn command(state: &mut State, command: &str) -> Vec<Effect> {
    key(state, KeyCode::Char('p'), KeyModifiers::CONTROL);
    state.command_editor = Some(Editor { text: command.into(), cursor: command.len() });
    key(state, KeyCode::Enter, KeyModifiers::NONE)
}
fn event(id: u64, kind: &str, data: Value) -> Event { Event { id: Some(id), kind: kind.into(), data } }
fn open(state: &mut State, id: &str) {
    state.select_chat(id);
    let generation = state.chat_states[id].generation;
    state.handle(Msg::Detail { id: id.into(), generation, result: Ok(Detail { conversation: conversation(id), ..Default::default() }) });
}

#[test]
fn pages_append_from_requested_cursor_and_new_search_replaces() {
    let mut s = state();
    for (before, ids, next) in [(None, vec!["a"], Some("cursor1")), (Some("cursor1"), vec!["b"], Some("cursor2")), (Some("cursor2"), vec!["c"], None)] {
        s.handle(Msg::Chats { generation: 0, before: before.map(str::to_string), result: Ok((ids.into_iter().map(conversation).collect(), next.map(str::to_string))) });
    }
    assert_eq!(s.chats.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["a", "b", "c"]);
    s.list_generation = 1;
    s.handle(Msg::Chats { generation: 1, before: None, result: Ok((vec![conversation("d")], Some("more".into()))) });
    s.handle(Msg::Chats { generation: 0, before: None, result: Ok((vec![conversation("stale")], None)) });
    assert_eq!(s.chats, vec![conversation("d")]);
}

#[test]
fn commands_remain_available_during_a_run_and_preserve_draft() {
    let mut s = state(); open(&mut s, "c1"); s.editor_mut().insert("Unsent draft");
    s.handle(Msg::Account(event(1, "run.started", json!({"run_id":"r1","conversation_id":"c1"}))));
    command(&mut s, "/help"); assert_eq!(s.view, View::Help);
    assert_eq!(s.editor().text, "Unsent draft");
    command(&mut s, "/sessions"); assert_eq!(s.view, View::Sessions);
    let effects = command(&mut s, "/cancel"); assert_eq!(effects, vec![Effect::Cancel("r1".into())]);
    assert!(command(&mut s, "/cancel").is_empty());
    assert_eq!(s.editor().text, "Unsent draft");
    s.view = View::Chat; s.editor_mut().text = "/model".into(); s.editor_mut().cursor = 6;
    key(&mut s, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(s.view, View::Models); assert!(s.editor().text.is_empty());
}

#[test]
fn late_detail_never_changes_visible_model_and_navigation_keeps_drafts() {
    let mut s = state(); s.select_chat("a"); let old = s.chat_states["a"].generation;
    s.editor_mut().insert("Draft A"); open(&mut s, "b"); s.editor_mut().insert("Draft B");
    s.handle(Msg::Detail { id: "a".into(), generation: old, result: Ok(Detail { conversation: Conversation { model: "wrong-model".into(), ..conversation("a") }, ..Default::default() }) });
    assert_eq!(s.model(), Some("fixture-model")); assert_eq!(s.selected_model.as_deref(), Some("fixture-model"));
    s.select_chat("a"); assert_eq!(s.editor().text, "Draft A");
    s.select_chat("b"); assert_eq!(s.editor().text, "Draft B");
}

#[test]
fn unrelated_refresh_does_not_lose_send_identity_or_retry_another_chat() {
    let mut s = state(); open(&mut s, "a"); s.editor_mut().insert("Same message");
    let Effect::Send(request) = key(&mut s, KeyCode::Enter, KeyModifiers::NONE).remove(0) else { panic!() };
    s.handle(Msg::SendFailed { request: request.clone(), error: "Lost response".into() });
    s.handle(Msg::Models(Ok((vec![], None)))); s.handle(Msg::Files(Ok(vec![])));
    open(&mut s, "b");
    assert!(!key(&mut s, KeyCode::Char('r'), KeyModifiers::CONTROL).iter().any(|e| matches!(e, Effect::Send(_))));
    open(&mut s, "a");
    let retried = key(&mut s, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(retried, vec![Effect::Send(request)]);
}

#[test]
fn cancelled_response_cannot_reopen_a_terminal_run_or_fake_failure_success() {
    let mut s = state(); open(&mut s, "c1");
    s.handle(Msg::Account(event(1, "run.started", json!({"run_id":"r1","conversation_id":"c1"}))));
    command(&mut s, "/cancel");
    s.handle(Msg::Run { run_id: "r1".into(), event: event(2, "run.ended", json!({"status":"done"})) });
    s.handle(Msg::Cancelled { run_id: "r1".into(), result: Ok(()) });
    assert_eq!(s.runs["r1"].status, RunStatus::Done);
    s.handle(Msg::Account(event(3, "run.started", json!({"run_id":"r2","conversation_id":"c1"}))));
    command(&mut s, "/cancel"); s.handle(Msg::Cancelled { run_id: "r2".into(), result: Err("offline".into()) });
    assert_eq!(s.runs["r2"].status, RunStatus::Running); assert!(!s.runs["r2"].cancel_in_flight);
}

#[test]
fn run_events_deduplicate_snapshots_and_navigation_only_detaches() {
    let mut s = state(); open(&mut s, "c1");
    let started = || Msg::Account(event(1, "run.started", json!({"run_id":"r1","conversation_id":"c1"})));
    assert_eq!(s.handle(started()).iter().filter(|e| matches!(e, Effect::Attach { .. })).count(), 1);
    assert!(s.handle(started()).is_empty());
    for _ in 0..2 { s.handle(Msg::Run { run_id: "r1".into(), event: event(1, "message.delta", json!({"text":"Hello"})) }); }
    assert_eq!(s.runs["r1"].reply, "Hello");
    s.handle(Msg::Run { run_id: "r1".into(), event: event(2, "message.snapshot", json!({"message":{"content":"Complete"}})) });
    assert_eq!(s.runs["r1"].reply, "Complete");
    let effects = s.select_chat("c2"); assert!(effects.contains(&Effect::Detach("r1".into())));
    assert!(!effects.iter().any(|e| matches!(e, Effect::Cancel(_))));
}

#[test]
fn approval_answers_are_explicit_once_and_failures_remain_retryable() {
    let mut s = state(); s.approvals = vec![Approval { approval_id: "a".into(), run_id: "r".into(), ..Default::default() }]; s.view = View::Approvals;
    assert!(key(&mut s, KeyCode::Enter, KeyModifiers::NONE).is_empty());
    assert!(matches!(&key(&mut s, KeyCode::Char('a'), KeyModifiers::NONE)[0], Effect::Answer { decision, .. } if decision == "approve"));
    assert!(key(&mut s, KeyCode::Char('a'), KeyModifiers::NONE).is_empty());
    s.handle(Msg::Answered { approval_id: "a".into(), result: Err("offline".into()) }); assert_eq!(s.approvals.len(), 1);
    assert_eq!(key(&mut s, KeyCode::Char('d'), KeyModifiers::NONE).len(), 1);
    s.handle(Msg::Account(event(1, "approval.resolved", json!({"approval_id":"a"})))); assert!(s.approvals.is_empty());
}

#[test]
fn paste_release_keys_unicode_columns_and_scroll_are_safe() {
    let mut s = state();
    s.handle(Msg::Input(Input::Paste("猫\r\ne\u{301}\r\0\x1b]52;secret\x07\x7f".into())));
    assert!(s.editor().text.starts_with("猫\ne\u{301}\n")); assert!(!s.editor().text.chars().any(|c| c.is_control() && c != '\n'));
    let mut release = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE); release.kind = KeyEventKind::Release;
    assert!(s.handle(Msg::Input(Input::Key(release))).is_empty()); assert!(s.send_in_flight.is_none());
    let mut editor = Editor { text: "猫a\ne\u{301}xy".into(), cursor: "猫".len() };
    editor.down(); assert_eq!(&editor.text[..editor.cursor], "猫a\ne\u{301}x"); editor.up(); assert_eq!(editor.cursor, "猫".len());
    assert_eq!(render::editor_layout("ab猫e\u{301}", "ab猫e\u{301}".len(), 4), ("ab猫\ne\u{301}".into(), 1, 1));
    s.transcript_max_scroll = 100; s.scroll_up(10); assert_eq!(s.scroll, 90); s.scroll_up(10); assert_eq!(s.scroll, 80);
    assert_eq!(short_id("猫猫猫"), "猫猫猫");
}

#[test]
fn drafts_require_exit_confirmation_but_exit_does_not_cancel_work() {
    let mut s = state(); s.editor_mut().insert("Draft");
    assert!(command(&mut s, "/exit").is_empty()); assert!(!s.quit); assert!(s.quit_armed);
    key(&mut s, KeyCode::Esc, KeyModifiers::NONE); assert!(!s.quit_armed); assert_eq!(s.editor().text, "Draft");
    command(&mut s, "/quit"); key(&mut s, KeyCode::Enter, KeyModifiers::NONE); assert!(s.quit);
}

#[test]
fn every_view_renders_at_narrow_and_normal_sizes_without_terminal_escapes() {
    for (width, height) in [(20, 4), (40, 12), (80, 24), (120, 36)] {
        for view in [View::Chat, View::Chats, View::Models, View::Workspaces, View::Sessions, View::Approvals, View::Connectors, View::Files, View::Help] {
            let mut state = state(); state.view = view; state.account = "name\x1b]52;bad\x07".into(); state.new_draft.insert("猫 e\u{301}\nsecond line");
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| render::render(frame, &mut state)).unwrap();
            let output = terminal.backend().buffer().content.iter().map(|cell| cell.symbol()).collect::<String>();
            assert!(!output.contains('\x1b')); assert!(!output.contains('\x07'));
            if width >= 40 { assert!(output.contains("Burrow")); }
        }
    }
}

#[derive(Clone, Debug)]
struct Recorded { method: String, path: String, key: Option<String>, after: Option<String>, body: Value }
async fn fixture(handler: impl Fn(&Recorded) -> (u16, &'static str, String) + Send + Sync + 'static) -> (Client, Arc<Mutex<Vec<Recorded>>>, tokio::task::JoinHandle<()>) {
    let calls = Arc::new(Mutex::new(Vec::new())); let recorded = calls.clone(); let handler = Arc::new(handler);
    let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
        let recorded = recorded.clone(); let handler = handler.clone();
        async move {
            let (parts, body) = request.into_parts();
            assert_eq!(parts.headers.get("authorization").unwrap(), "Bearer fixture-token");
            let bytes = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
            let call = Recorded { method: parts.method.to_string(), path: parts.uri.to_string(), key: parts.headers.get("idempotency-key").map(|h| h.to_str().unwrap().into()), after: parts.headers.get("last-event-id").map(|h| h.to_str().unwrap().into()), body: if bytes.is_empty() { Value::Null } else { serde_json::from_slice(&bytes).unwrap() } };
            let (status, content_type, body) = handler(&call); recorded.lock().unwrap().push(call);
            (axum::http::StatusCode::from_u16(status).unwrap(), [(axum::http::header::CONTENT_TYPE, content_type)], body)
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = Client::fixture(format!("http://{}", listener.local_addr().unwrap()));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    (client, calls, server)
}

fn send_request() -> SendRequest { SendRequest { operation: 1, conversation: Some("c1".into()), text: "Public fixture".into(), model: Some("fixture-model".into()), key: "same-key".into(), creation_uncertain: false } }

#[tokio::test]
async fn transport_preflight_attaches_existing_run_and_controls_exact_ids() {
    let (client, calls, server) = fixture(|call| (200, "application/json", if call.path == "/v1/conversations/c1" { json!({"active_run_id":"r1"}) } else { json!({}) }.to_string())).await;
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    transport::effect(client.clone(), Config::default(), tx.clone(), Effect::Send(send_request())).await;
    assert!(matches!(rx.recv().await.unwrap(), Msg::SendBusy { active: Some(id), .. } if id == "r1"));
    transport::effect(client.clone(), Config::default(), tx.clone(), Effect::Answer { run_id: "r1".into(), approval_id: "a1".into(), decision: "approve".into() }).await;
    transport::effect(client, Config::default(), tx, Effect::Cancel("r1".into())).await;
    let rows = calls.lock().unwrap();
    assert!(!rows.iter().any(|c| c.path.ends_with("/messages")));
    assert_eq!(rows[1].path, "/v1/runs/r1/approvals/a1"); assert_eq!(rows[1].body, json!({"decision":"approve"}));
    assert_eq!(rows[2].path, "/v1/runs/r1/cancel"); assert_eq!(rows[2].method, "POST"); server.abort();
}

#[tokio::test]
async fn interrupted_send_retry_retains_key_and_json_message_contract() {
    let posts = Arc::new(std::sync::atomic::AtomicUsize::new(0)); let counter = posts.clone();
    let (client, calls, server) = fixture(move |call| {
        if call.path.ends_with("/messages") {
            if counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 { return (503, "application/json", json!({"error":{"message":"Response lost"}}).to_string()); }
            return (202, "application/json", json!({"run_id":"r1"}).to_string());
        }
        (200, "application/json", json!({"active_run_id":null}).to_string())
    }).await;
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    transport::effect(client.clone(), Config::default(), tx.clone(), Effect::Send(send_request())).await;
    let Msg::SendFailed { request, .. } = rx.recv().await.unwrap() else { panic!() };
    transport::effect(client, Config::default(), tx, Effect::Send(request)).await;
    assert!(matches!(rx.recv().await.unwrap(), Msg::Sent { run_id, .. } if run_id == "r1"));
    let posts = calls.lock().unwrap().iter().filter(|c| c.method == "POST").cloned().collect::<Vec<_>>();
    assert_eq!(posts.len(), 2); assert_eq!(posts[0].key, posts[1].key); assert_eq!(posts[0].body["stream"], false); server.abort();
}

#[tokio::test]
async fn sse_reconnect_uses_cursor_and_state_deduplicates_replayed_text() {
    let (client, calls, server) = fixture(|call| {
        let body = if call.after.as_deref() == Some("0") { "id: 1\nevent: message.delta\ndata: {\"text\":\"A\"}\n\n" }
        else { "id: 1\nevent: message.delta\ndata: {\"text\":\"A\"}\n\nid: 2\nevent: message.delta\ndata: {\"text\":\"B\"}\n\nid: 3\nevent: run.ended\ndata: {\"status\":\"done\"}\n\n" };
        (200, "text/event-stream", body.into())
    }).await;
    let (tx, mut rx) = tokio::sync::mpsc::channel(16); let mut s = state(); open(&mut s, "c1");
    s.handle(Msg::Account(event(1, "run.started", json!({"run_id":"r1","conversation_id":"c1"}))));
    transport::effect(client, Config::default(), tx, Effect::Attach { run_id: "r1".into(), after: 0 }).await;
    while let Some(msg) = rx.recv().await { s.handle(msg); }
    assert_eq!(s.runs["r1"].reply, "AB"); assert_eq!(s.runs["r1"].status, RunStatus::Done);
    assert_eq!(calls.lock().unwrap().iter().map(|c| c.after.as_deref().unwrap().to_string()).collect::<Vec<_>>(), ["0", "1"]); server.abort();
}

#[tokio::test]
async fn expired_session_is_fatal_to_workspace_before_more_private_state() {
    let (client, _, server) = fixture(|_| (401, "application/json", json!({"error":{"code":"unauthorized","message":"Expired"}}).to_string())).await;
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    transport::effect(client, Config::default(), tx, Effect::Bootstrap).await;
    assert!(matches!(rx.recv().await.unwrap(), Msg::Fatal(error) if error.contains("burrow login"))); server.abort();
}

#[test]
fn ordinary_commands_and_new_workspace_arguments_keep_parsing() {
    use clap::Parser;
    assert!(crate::Cli::try_parse_from(["harness-cli"]).unwrap().cmd.is_none());
    assert!(matches!(crate::Cli::try_parse_from(["harness", "ui", "--conv", "abc"]).unwrap().cmd, Some(crate::Cmd::Ui { conv: Some(id) }) if id == "abc"));
    assert!(matches!(crate::Cli::try_parse_from(["harness-cli", "chat", "hello"]).unwrap().cmd, Some(crate::Cmd::Chat { .. })));
    // --json is a root flag now, accepted before or after the command.
    for args in [["harness-cli", "sessions", "--json"], ["harness-cli", "--json", "sessions"]] {
        let cli = crate::Cli::try_parse_from(args).unwrap();
        assert!(cli.json && matches!(cli.cmd, Some(crate::Cmd::Sessions { .. })));
    }
    assert!(crate::Cli::try_parse_from(["harness-cli", "agent", "--help"]).is_err_and(|e| e.kind() == clap::error::ErrorKind::DisplayHelp));
}

#[test]
fn projects_preserve_drafts_bind_chats_and_do_not_repeat_creation() {
    let mut s = state(); open(&mut s, "old"); s.editor_mut().insert("Keep my draft");
    assert_eq!(command(&mut s, "/projects"), vec![Effect::LoadView(View::Projects)]);
    s.handle(Msg::Projects(Ok(vec![json!({"id":"project-1","name":"Demo"})])));
    assert_eq!(key(&mut s, KeyCode::Enter, KeyModifiers::NONE), vec![Effect::ProjectRead{id:"project-1".into(),map:false,before:None}]);
    assert!(key(&mut s, KeyCode::Enter, KeyModifiers::NONE).is_empty());
    assert_eq!(key(&mut s, KeyCode::Char('n'), KeyModifiers::NONE),vec![Effect::ProjectChat("project-1".into())]);
    assert!(key(&mut s, KeyCode::Char('n'), KeyModifiers::NONE).is_empty());
    s.handle(Msg::ProjectChatCreated(Ok(json!({"id":"new-chat"}))));
    assert_eq!(s.current.as_deref(),Some("new-chat"));
    assert_eq!(s.chat_states["old"].draft.text,"Keep my draft");
}

#[test]
fn slash_menu_filters_selects_completes_and_never_sends_unknown_commands() {
    let mut s=state(); s.initial_pending=false;
    key(&mut s,KeyCode::Char('/'),KeyModifiers::NONE);
    assert!(s.command_menu().unwrap().len()>10);
    key(&mut s,KeyCode::Down,KeyModifiers::NONE);
    assert_eq!(s.command_selected,1);
    key(&mut s,KeyCode::Enter,KeyModifiers::NONE);
    assert!(s.editor().text.is_empty());
    s.editor_mut().insert("/proj");
    assert_eq!(s.command_menu().unwrap().len(),3);
    key(&mut s,KeyCode::Tab,KeyModifiers::NONE);
    assert_eq!(s.editor().text,"/projects ");
    assert!(s.command_menu().is_none());
    key(&mut s,KeyCode::Enter,KeyModifiers::NONE);
    assert_eq!(s.view,View::Projects);
    key(&mut s,KeyCode::Char('/'),KeyModifiers::NONE);
    assert_eq!(s.view,View::Chat);
    assert!(s.command_menu().is_some());
    *s.editor_mut()=Editor{text:"/project-new".into(),cursor:12};
    assert!(key(&mut s,KeyCode::Enter,KeyModifiers::NONE).is_empty());
    assert_eq!(s.editor().text,"/project-new ");
    *s.editor_mut()=Editor{text:"/not-a-command".into(),cursor:14};
    assert!(key(&mut s,KeyCode::Enter,KeyModifiers::NONE).is_empty());
    assert_eq!(s.editor().text,"/not-a-command");
}

#[test]
fn command_palette_escape_restores_draft_and_renders_at_small_sizes() {
    let mut s=state();open(&mut s,"saved");s.editor_mut().insert("Keep this message");
    key(&mut s,KeyCode::Char('p'),KeyModifiers::CONTROL);
    for (width,height) in [(80,24),(40,12),(24,5)] {
        let mut terminal=Terminal::new(TestBackend::new(width,height)).unwrap();
        terminal.draw(|f|render::render(f,&mut s)).unwrap();
        if height>12 {
            let text=terminal.backend().buffer().content.iter().map(|cell|cell.symbol()).collect::<String>();
            assert!(text.contains("/chats"));assert!(text.contains("Find and resume"));
        }
    }
    key(&mut s,KeyCode::Esc,KeyModifiers::NONE);
    assert_eq!(s.editor().text,"Keep this message");
    assert!(s.command_menu().is_none());
}
