use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Layout, Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap},
};
use unicode_width::UnicodeWidthStr;
use unicode_segmentation::UnicodeSegmentation;

use super::state::{Approval, Conversation, Remote, RunStatus, State, View, short_id, string};
use crate::terminal;

#[derive(Clone, Copy)]
struct Palette {
    accent: Color,
    muted: Color,
    error: Color,
    ok: Color,
}

impl Palette {
    fn new() -> Self {
        if std::env::var_os("NO_COLOR").is_some() {
            Self { accent: Color::Reset, muted: Color::Reset, error: Color::Reset, ok: Color::Reset }
        } else {
            Self { accent: Color::Cyan, muted: Color::DarkGray, error: Color::Red, ok: Color::Green }
        }
    }

    fn accent(self) -> Style { Style::default().fg(self.accent).add_modifier(Modifier::BOLD) }
    fn muted(self) -> Style { Style::default().fg(self.muted) }
    fn error(self) -> Style { Style::default().fg(self.error) }
    fn ok(self) -> Style { Style::default().fg(self.ok) }
}

pub fn render(frame: &mut Frame, state: &mut State) {
    let palette = Palette::new();
    let area = frame.area();
    if area.width < 24 || area.height < 5 {
        frame.render_widget(Paragraph::new("Harness\nEnlarge the terminal · Ctrl+Q detaches").alignment(Alignment::Center), area);
        return;
    }
    let composer_height = if state.view == View::Chat { composer_height(state, area.width.saturating_sub(4), area.height) } else { 0 };
    let menu = state.command_menu();
    let menu_height = menu.as_ref().map(|items| (items.len().max(1) as u16 + 2).min(9).min(area.height.saturating_sub(composer_height + 7))).unwrap_or(0);
    let rows = Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(1),
        Constraint::Length(menu_height),
        Constraint::Length(composer_height),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .split(area);
    render_header(frame, state, rows[0], palette);
    if area.width >= 90 && state.view != View::Chats {
        let columns = Layout::horizontal([Constraint::Length(28), Constraint::Min(20)]).split(rows[1]);
        render_sidebar(frame, state, columns[0], palette);
        render_main(frame, state, columns[1], palette);
    } else {
        render_main(frame, state, rows[1], palette);
    }
    if composer_height > 0 {
        render_composer(frame, state, rows[3], palette);
    }
    if menu_height > 0 {
        let commands = menu.as_ref().unwrap();
        let block = Block::default().borders(Borders::TOP).title(" Commands · ↑↓ select · Tab complete · Enter run · Esc close ");
        if commands.is_empty() {
            frame.render_widget(Paragraph::new("No matching commands").block(block), rows[2]);
        } else {
            let items = commands.iter().map(|c| ListItem::new(Line::from(vec![
                Span::styled(format!("{:<18}", c.name), palette.accent()),
                Span::raw(c.description),
            ]))).collect::<Vec<_>>();
            let mut selected = ListState::default(); selected.select(Some(state.command_selected.min(items.len()-1)));
            frame.render_stateful_widget(List::new(items).block(block).highlight_symbol("› ").highlight_style(Style::default().add_modifier(Modifier::REVERSED)), rows[2], &mut selected);
        }
    }
    let status_style = if state.error { palette.error() } else { palette.muted() };
    frame.render_widget(Paragraph::new(clean(&state.status)).style(status_style), rows[4]);
    let shortcuts = match state.view {
        View::Projects => "↑/↓ select · Enter open · /project-new NAME · Esc back",
        View::ProjectChats => "Enter resume · n new chat · m map · PgDn next page · Esc back",
        View::ProjectMap => "↑/↓ scroll · Esc back · harness-cli projects --help for edits",
        View::Chat if area.width < 110 => "Enter send · Ctrl+J newline · /chats · /help · Ctrl+C stop",
        View::Chat => "Enter send · Alt+Enter/Ctrl+J newline · PgUp/PgDn scroll · Ctrl+C stop/back · F1 help · /quit detach",
        View::Chats => "Type to search · ↑/↓ select · Enter resume · PgDn next page · Ctrl+N new · Esc back",
        View::Models => "↑/↓ select · Enter use model · Esc back",
        View::Workspaces => "↑/↓ select · Enter open bound chat · Esc back · read-only",
        View::Sessions => "↑/↓ select · Enter follow existing run · Esc back",
        View::Approvals => "↑/↓ select · PgUp/PgDn details · a approve once · d deny · Esc back",
        View::Connectors | View::Files => "Read-only status · Ctrl+R retry · Esc back · /help for detailed commands",
        View::Help => "Esc back · Ctrl+E activity details · Ctrl+Q quit (draft confirmation)",
    };
    frame.render_widget(Paragraph::new(shortcuts).style(palette.muted()), rows[5]);
}

fn render_header(frame: &mut Frame, state: &State, area: Rect, palette: Palette) {
    let account = if state.account.is_empty() { "checking account".into() } else { clean(&state.account) };
    let connection = if state.connected { "live" } else { "offline / reconnecting" };
    let first = Line::from(vec![
        Span::styled("Harness", palette.accent()),
        Span::raw("  "),
        Span::raw(account),
        Span::styled(format!("  ·  {}  ·  {connection}", clean(&state.server)), palette.muted()),
    ]);
    let title = state.current_chat().and_then(|c| c.conversation.as_ref()).map(|c| clean(c.title())).unwrap_or_else(|| "New chat".into());
    let execution = state.current_chat().and_then(|c| c.remote.as_ref()).map(|remote| {
        format!("{} · {} · {}", clean(&remote.host), clean(&remote.cwd), if remote.online { "remote online" } else { "remote offline" })
    }).unwrap_or_else(|| "Server chat".into());
    let second = Line::from(vec![
        Span::styled(title, Style::default().add_modifier(Modifier::BOLD)),
        Span::styled(format!("  ·  {}  ·  {}", state.model().map(clean).unwrap_or_else(|| "default model".into()), execution), palette.muted()),
    ]);
    frame.render_widget(Paragraph::new(vec![first, second]), area);
}

fn render_sidebar(frame: &mut Frame, state: &State, area: Rect, palette: Palette) {
    let mut items = vec![ListItem::new(Line::from(Span::styled("+ New chat", palette.accent())))];
    items.extend(state.chats.iter().map(|chat| {
        let active = state.active_runs.contains_key(&chat.id);
        let marker = if active { "● " } else { "  " };
        let selected = state.current.as_deref() == Some(chat.id.as_str());
        let title = clean(chat.title());
        ListItem::new(Line::from(vec![
            Span::styled(marker, if active { palette.ok() } else { palette.muted() }),
            Span::styled(title, if selected { palette.accent() } else { Style::default() }),
        ]))
    }));
    let mut list_state = ListState::default();
    list_state.select(state.current.as_ref().and_then(|id| state.chats.iter().position(|c| &c.id == id)).map(|i| i + 1).or(Some(0)));
    let list = List::new(items)
        .block(Block::default().borders(Borders::RIGHT).title(" Workspace "))
        .highlight_style(palette.accent())
        .highlight_symbol("› ");
    frame.render_stateful_widget(list, area, &mut list_state);
}

fn render_main(frame: &mut Frame, state: &mut State, area: Rect, palette: Palette) {
    match state.view {
        View::Projects | View::ProjectChats | View::ProjectMap => render_projects(frame, state, area, palette),
        View::Chat => render_transcript(frame, state, area, palette),
        View::Chats => render_chats(frame, state, area, palette),
        View::Models => render_models(frame, state, area, palette),
        View::Workspaces => render_workspaces(frame, state, area, palette),
        View::Sessions => render_sessions(frame, state, area, palette),
        View::Approvals => render_approvals(frame, state, area, palette),
        View::Connectors => render_connectors(frame, state, area, palette),
        View::Files => render_files(frame, state, area, palette),
        View::Help => render_help(frame, state, area, palette),
    }
}

fn render_chats(frame: &mut Frame, state: &State, area: Rect, palette: Palette) {
    let rows = Layout::vertical([Constraint::Length(2), Constraint::Min(1)]).split(area);
    let search = format!("Search chats: {}_", clean(&state.search));
    frame.render_widget(Paragraph::new(search).style(palette.accent()), rows[0]);
    if state.chats.is_empty() {
        frame.render_widget(Paragraph::new("No matching chats. Ctrl+N starts a new one.").style(palette.muted()), rows[1]);
        return;
    }
    let items = state.chats.iter().map(|chat| chat_line(chat, state.active_runs.contains_key(&chat.id), palette)).collect::<Vec<_>>();
    let mut selected = ListState::default();
    selected.select(Some(state.selected_chat.min(items.len() - 1)));
    frame.render_stateful_widget(List::new(items).highlight_style(palette.accent()).highlight_symbol("› "), rows[1], &mut selected);
}

fn chat_line(chat: &Conversation, active: bool, palette: Palette) -> ListItem<'static> {
    let title = clean(chat.title());
    let meta = format!("{} {}{}", if chat.pinned { "pinned · " } else { "" }, clean(&chat.updated_at).replace('T', " ").chars().take(16).collect::<String>(), if active { " · active" } else { "" });
    ListItem::new(vec![
        Line::from(vec![Span::styled(if active { "● " } else { "  " }, if active { palette.ok() } else { palette.muted() }), Span::raw(title)]),
        Line::from(Span::styled(format!("  {} · {}", short_id(&chat.id), meta), palette.muted())),
    ])
}

fn render_models(frame: &mut Frame, state: &State, area: Rect, palette: Palette) {
    if state.models.is_empty() {
        frame.render_widget(Paragraph::new("Loading models… Ctrl+R retries.").style(palette.muted()), area);
        return;
    }
    let current = state.model().unwrap_or("");
    let items = state.models.iter().map(|model| {
        let marker = if model.id == current { "● " } else { "  " };
        ListItem::new(format!("{marker}{}", clean(&model.id)))
    }).collect::<Vec<_>>();
    let mut selected = ListState::default();
    selected.select(Some(state.selected_item.min(items.len() - 1)));
    frame.render_stateful_widget(List::new(items).block(Block::default().title(" Models ")).highlight_style(palette.accent()).highlight_symbol("› "), area, &mut selected);
}

fn render_workspaces(frame: &mut Frame, state: &State, area: Rect, palette: Palette) {
    if state.workspaces.is_empty() {
        frame.render_widget(Paragraph::new("No remote workspaces. Create one with `harness-cli agent` outside this UI.\nThis workspace browser never starts a local agent."), area);
        return;
    }
    let items = state.workspaces.iter().map(|remote| workspace_line(remote, palette)).collect::<Vec<_>>();
    let mut selected = ListState::default();
    selected.select(Some(state.selected_item.min(items.len() - 1)));
    frame.render_stateful_widget(List::new(items).block(Block::default().title(" Remote workspaces · bound conversations ")).highlight_style(palette.accent()).highlight_symbol("› "), area, &mut selected);
}

fn workspace_line(remote: &Remote, palette: Palette) -> ListItem<'static> {
    let status = if remote.online { "online" } else { "offline" };
    let title = remote.title.as_deref().filter(|t| !t.is_empty()).unwrap_or("Remote workspace");
    ListItem::new(vec![
        Line::from(vec![Span::styled(if remote.online { "● " } else { "○ " }, if remote.online { palette.ok() } else { palette.error() }), Span::raw(clean(title))]),
        Line::from(Span::styled(format!("  {} · {} · {} · {status} · mode {}", clean(&remote.host), clean(&remote.cwd), clean(&remote.os), clean(&remote.mode)), palette.muted())),
        Line::from(Span::styled(format!("  conversation {}{}", short_id(&remote.conversation_id), remote.active_run_id.as_ref().map(|id| format!(" · active {}", short_id(id))).unwrap_or_default()), palette.muted())),
    ])
}

fn render_sessions(frame: &mut Frame, state: &State, area: Rect, palette: Palette) {
    let rows = state.session_rows();
    if rows.is_empty() { frame.render_widget(Paragraph::new("No active sessions. Ctrl+R refreshes."), area); return; }
    let items = rows.iter().map(|(conversation, run)| ListItem::new(format!("{} · run {} · chat {}",
        state.chats.iter().find(|c| &c.id == *conversation).map(|c| clean(c.title())).unwrap_or_else(|| "Active conversation".into()), short_id(run), short_id(conversation)))).collect::<Vec<_>>();
    let mut selected = ListState::default(); selected.select(Some(state.selected_item.min(items.len() - 1)));
    frame.render_stateful_widget(List::new(items).highlight_style(palette.accent()).highlight_symbol("› "), area, &mut selected);
}

fn render_approvals(frame: &mut Frame, state: &State, area: Rect, palette: Palette) {
    if state.approvals.is_empty() {
        frame.render_widget(Paragraph::new("No pending approvals. Other-client answers remove questions automatically."), area);
        return;
    }
    let columns = if area.width < 80 { Layout::vertical([Constraint::Length(3), Constraint::Min(1)]).split(area) }
        else { Layout::horizontal([Constraint::Percentage(38), Constraint::Percentage(62)]).split(area) };
    let items = state.approvals.iter().map(|a| {
        let waiting = if state.answering.contains(&a.approval_id) { " · answering" } else if state.answered.contains(&a.approval_id) { " · answer sent" } else { "" };
        ListItem::new(format!("{} · {}{}", clean(&a.tool), clean(&a.summary), waiting))
    }).collect::<Vec<_>>();
    let mut selected = ListState::default();
    selected.select(Some(state.selected_item.min(items.len() - 1)));
    frame.render_stateful_widget(List::new(items).block(Block::default().title(" Pending ")).highlight_style(palette.accent()).highlight_symbol("› "), columns[0], &mut selected);
    if let Some(approval) = state.approvals.get(state.selected_item) {
        let paragraph = Paragraph::new(approval_detail(approval)).wrap(Wrap { trim: false });
        let max = paragraph.line_count(columns[1].width).saturating_sub(columns[1].height as usize).min(u16::MAX as usize) as u16;
        frame.render_widget(paragraph.scroll((state.detail_scroll.min(max), 0)), columns[1]);
    }
}

fn approval_detail(approval: &Approval) -> Text<'static> {
    let pending = "a = approve once    d = deny    (neither is selected)";
    Text::from(vec![
        Line::from(clean(&approval.summary)),
        Line::from(""),
        Line::from(format!("Tool: {}", clean(&approval.tool))),
        Line::from(format!("Execution target: {}", clean(&approval.source))),
        Line::from(format!("Run: {}   Approval: {}", short_id(&approval.run_id), short_id(&approval.approval_id))),
        Line::from(""),
        Line::from("Arguments:"),
        Line::from(clean(&serde_json::to_string_pretty(&approval.arguments).unwrap_or_else(|_| "{}".into()))),
        Line::from(""),
        Line::from(pending),
    ])
}

fn render_connectors(frame: &mut Frame, state: &State, area: Rect, palette: Palette) {
    let rows = Layout::vertical([Constraint::Percentage(48), Constraint::Percentage(32), Constraint::Length(3)]).split(area);
    let connectors = if state.connectors.is_empty() {
        vec![ListItem::new("No connectors reported")]
    } else {
        state.connectors.iter().map(|server| {
            let tools = server["tools"].as_array().map(|t| t.len()).unwrap_or(0);
            let error = server["last_error"].as_str().filter(|e| !e.is_empty()).map(|e| format!(" · {}", clean(e))).unwrap_or_default();
            ListItem::new(vec![
                Line::from(format!("{} · {} · {}{}", clean(&string(server, "name")), clean(&string(server, "transport")), if server["enabled"].as_bool() == Some(true) { "enabled" } else { "disabled" }, error)),
                Line::from(Span::styled(format!("{} tools · scope {} · id {}", tools, clean(&string(server, "scope")), short_id(&string(server, "id"))), palette.muted())),
            ])
        }).collect()
    };
    let mut selected = ListState::default(); selected.select(Some(state.selected_item.min(connectors.len().saturating_sub(1))));
    frame.render_stateful_widget(List::new(connectors).block(Block::default().title(" Connectors ")).highlight_style(palette.accent()), rows[0], &mut selected);
    let tasks = if state.tasks.is_empty() {
        vec![ListItem::new("No connector tasks reported")]
    } else {
        state.tasks.iter().map(|task| ListItem::new(format!("{} · {} · {} · {}", clean(&string(task, "server_name")), clean(&string(task, "tool_name")), clean(&string(task, "status")), short_id(&string(task, "id"))))).collect()
    };
    let mut selected = ListState::default(); selected.select(Some(state.selected_item.min(tasks.len().saturating_sub(1))));
    frame.render_stateful_widget(List::new(tasks).block(Block::default().title(" Tasks ")).highlight_style(palette.accent()), rows[1], &mut selected);
    frame.render_widget(Paragraph::new("Read-only. Details: harness-cli mcp task get <id>\nManage: harness-cli mcp --help · Approvals: /approvals").style(palette.muted()), rows[2]);
}

fn render_files(frame: &mut Frame, state: &State, area: Rect, palette: Palette) {
    let rows = Layout::vertical([Constraint::Min(1), Constraint::Length(3)]).split(area);
    if state.files.is_empty() {
        frame.render_widget(Paragraph::new("No files reported, or file support is disabled. Ctrl+R retries."), rows[0]);
    } else {
        let files = state.files.iter().map(|file| {
            let size = file["size_bytes"].as_i64().unwrap_or(0);
            let error = file["error"].as_str().filter(|e| !e.is_empty()).map(|e| format!(" · {}", clean(e))).unwrap_or_default();
            ListItem::new(vec![
                Line::from(format!("{} · {} · {}", clean(&string(file, "name")), clean(&string(file, "status")), short_id(&string(file, "id")))),
                Line::from(Span::styled(format!("{} · {} bytes · {}{}", clean(&string(file, "kind")), size, clean(&string(file, "created_at")), error), palette.muted())),
            ])
        }).collect::<Vec<_>>();
        let mut selected = ListState::default();
        selected.select(Some(state.selected_item.min(files.len() - 1)));
        frame.render_stateful_widget(List::new(files).highlight_style(palette.accent()).highlight_symbol("› "), rows[0], &mut selected);
    }
    frame.render_widget(Paragraph::new("Read-only. Details: harness-cli file get <id>\nUpload/download/delete: harness-cli file --help").style(palette.muted()), rows[1]);
}

fn render_projects(frame: &mut Frame, state: &State, area: Rect, palette: Palette) {
    if state.view == View::ProjectMap {
        let mut lines = vec![Line::from("Known feature and file map · incomplete"), Line::from("")];
        if let Some(nodes) = state.project_data["nodes"].as_array() {
            for node in nodes {
                lines.push(Line::from(format!("{} · {}", clean(&string(node,"kind")), clean(&string(node,"label")))));
                lines.push(Line::from(format!("  {}  {}", clean(&string(node,"path")), clean(&string(node,"description")))));
            }
            if let Some(edges) = state.project_data["edges"].as_array() {
                lines.push(Line::from("Connections"));
                for e in edges {
                    let label = |key| nodes.iter().find(|n| n["id"] == e[key]).map(|n| clean(&string(n,"label"))).unwrap_or_default();
                    lines.push(Line::from(format!("{} → {} → {}", label("from_id"), clean(&string(e,"kind")), label("to_id"))));
                }
            }
        }
        frame.render_widget(Paragraph::new(lines).wrap(Wrap{trim:false}).scroll((state.selected_item.min(u16::MAX as usize) as u16,0)),area); return;
    }
    let rows = if state.view == View::Projects { Some(&state.projects) } else { state.project_data["data"].as_array() };
    let Some(rows) = rows.filter(|r| !r.is_empty()) else { frame.render_widget(Paragraph::new(if state.view == View::Projects { "No projects loaded. /project-new NAME creates a private project." } else { "No chats loaded. Press n to create a project chat, or m for its map." }).wrap(Wrap{trim:false}),area); return; };
    let items = rows.iter().map(|v| ListItem::new(vec![Line::from(clean(v["name"].as_str().or(v["title"].as_str()).unwrap_or("New chat"))),Line::from(Span::styled(format!("{}  {}",clean(&string(v,"id")),clean(v["execution"]["reason"].as_str().unwrap_or(""))),palette.muted()))])).collect::<Vec<_>>();
    let mut selection=ListState::default(); selection.select(Some(state.selected_item.min(items.len()-1)));
    frame.render_stateful_widget(List::new(items).highlight_style(palette.accent()).highlight_symbol("› "),area,&mut selection);
}

fn render_help(frame: &mut Frame, state: &State, area: Rect, palette: Palette) {
    let help = [
        ("Workspace", "/chats [query] or Ctrl+K search · /new or Ctrl+N new · /switch ID"),
        ("Commands", "Ctrl+P opens a command line while preserving your message draft"),
        ("Conversation", "Enter sends · Alt+Enter or Ctrl+J newline · pasted newlines never submit"),
        ("Live work", "/sessions follows existing work · /cancel or Ctrl+C requests cancellation"),
        ("Projects", "/projects browse · /project-new NAME · /project-connect AGENT_ID NAME"),
        ("Project edits", "harness-cli projects --help: maps, impact, archive, rename and chats"),
        ("Models", "/models picker · /model NAME selects directly"),
        ("Remote", "/workspaces opens the existing bound conversation; it never starts an agent"),
        ("Safety", "/approvals: a approves once, d denies; no always-allow action in this UI"),
        ("Read-only", "/connectors shows connectors/tasks · /files shows file status"),
        ("Recovery", "Ctrl+R retries; sends reuse the same idempotency key"),
        ("Activity", "Ctrl+E expands/collapses concise tool arguments and output"),
        ("Detach", "/exit, /quit or Ctrl+Q keeps remote work running; unsent drafts require confirmation"),
        ("Detailed CLI", "harness-cli --help · harness-cli mcp --help · harness-cli file --help"),
    ];
    let lines = help.into_iter().flat_map(|(name, text)| vec![
        Line::from(Span::styled(name, palette.accent())),
        Line::from(format!("  {text}")),
        Line::from(""),
    ]).collect::<Vec<_>>();
    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    let max = paragraph.line_count(area.width).saturating_sub(area.height as usize);
    frame.render_widget(paragraph.scroll((state.selected_item.min(max).min(u16::MAX as usize) as u16, 0)), area);
}

fn render_transcript(frame: &mut Frame, state: &mut State, area: Rect, palette: Palette) {
    let mut lines = Vec::new();
    let Some(current) = &state.current else {
        lines.push(Line::from(Span::styled("Start a conversation", palette.accent())));
        lines.push(Line::from(""));
        lines.push(Line::from("Write below, or /chats to resume an existing remote conversation."));
        lines.push(Line::from(Span::styled("This UI only uses server conversations and existing remote agents.", palette.muted())));
        finish_transcript(frame, state, area, lines);
        return;
    };
    let Some(chat) = state.chat_states.get(current) else { return };
    if chat.loading && chat.messages.is_empty() {
        lines.push(Line::from(Span::styled("Loading conversation…", palette.muted())));
    }
    for message in &chat.messages {
        if !matches!(message.role.as_str(), "user" | "assistant") {
            continue;
        }
        if message.role == "assistant" && matches!(message.status.as_str(), "queued" | "running" | "streaming") && chat.current_run.is_some() {
            continue;
        }
        if message.role == "user" {
            lines.push(Line::from(Span::styled("you", palette.accent())));
        } else {
            let model = message.model.as_deref().filter(|m| !m.is_empty()).map(|m| format!(" · {}", clean(m))).unwrap_or_default();
            lines.push(Line::from(Span::styled(format!("harness{model}"), palette.ok())));
        }
        push_content(&mut lines, &message.content);
        if message.status == "failed" {
            lines.push(Line::from(Span::styled("This reply did not complete.", palette.error())));
        }
        lines.push(Line::from(""));
    }
    if let Some(run) = chat.current_run.as_ref().and_then(|id| state.runs.get(id)) {
        if run.thinking {
            lines.push(Line::from(Span::styled("harness · thinking…", palette.muted())));
        }
        for activity in &run.activity {
            let symbol = match activity.status.as_str() { "running" => "…", "failed" => "×", _ => "·" };
            lines.push(Line::from(Span::styled(format!("{symbol} {}", clean(&activity.summary)), if activity.status == "failed" { palette.error() } else { palette.muted() })));
            if state.show_activity {
                for line in clean(&activity.detail).lines().take(12) {
                    lines.push(Line::from(Span::styled(format!("  {line}"), palette.muted())));
                }
                if activity.detail.lines().count() > 12 {
                    lines.push(Line::from(Span::styled("  … activity output clipped", palette.muted())));
                }
            }
        }
        let duplicate = chat.messages.iter().rev().any(|m| m.role == "assistant" && m.content == run.reply && !m.status.is_empty() && m.status != "running");
        if !run.reply.is_empty() && !duplicate {
            lines.push(Line::from(Span::styled("harness", palette.ok())));
            push_content(&mut lines, &run.reply);
            lines.push(Line::from(""));
        }
        match run.status {
            RunStatus::Cancelling => lines.push(Line::from(Span::styled("Cancellation requested; waiting for server confirmation…", palette.muted()))),
            RunStatus::Cancelled => lines.push(Line::from(Span::styled("Run cancelled.", palette.muted()))),
            RunStatus::Failed => lines.push(Line::from(Span::styled(clean(run.error.as_deref().unwrap_or("Run failed")), palette.error()))),
            RunStatus::Disconnected => lines.push(Line::from(Span::styled("Run stream disconnected. Ctrl+R resumes after the last event.", palette.error()))),
            _ => {}
        }
    }
    if let Some(error) = &chat.load_error {
        lines.push(Line::from(Span::styled(format!("Refresh failed: {} · Ctrl+R retries", clean(error)), palette.error())));
    }
    if lines.is_empty() {
        lines.push(Line::from(Span::styled("No messages yet. Write below to begin.", palette.muted())));
    }
    finish_transcript(frame, state, area, lines);
}

fn push_content(lines: &mut Vec<Line<'static>>, content: &str) {
    for line in clean(content).split('\n') {
        lines.push(Line::from(line.to_string()));
    }
}

fn finish_transcript(frame: &mut Frame, state: &mut State, area: Rect, lines: Vec<Line<'static>>) {
    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    let count = paragraph.line_count(area.width);
    state.transcript_height = area.height;
    state.transcript_max_scroll = count.saturating_sub(area.height as usize).min(u16::MAX as usize) as u16;
    if state.follow_output {
        state.scroll = state.transcript_max_scroll;
    } else {
        state.scroll = state.scroll.min(state.transcript_max_scroll);
    }
    let title = if state.follow_output { " Transcript · latest " } else { " Transcript · scrolled (PgDown to latest) " };
    frame.render_widget(paragraph.scroll((state.scroll, 0)).block(Block::default().title(title).title_style(Style::default().fg(Color::DarkGray))), area);
}

fn composer_height(state: &State, width: u16, terminal_height: u16) -> u16 {
    let (text, _, _) = editor_layout(&state.editor().text, state.editor().cursor, width as usize);
    (text.lines().count().min(8) as u16 + 2).clamp(3, terminal_height.saturating_sub(7).clamp(3, 8))
}

fn render_composer(frame: &mut Frame, state: &State, area: Rect, palette: Palette) {
    let editor = state.editor();
    let active = state.current_run().is_some_and(|r| !r.status.terminal());
    let title = if state.command_editor.is_some() { " command · Enter runs · Esc restores your draft " } else if state.send_in_flight.is_some() {
        " you · checking/sending; duplicate send disabled "
    } else if active {
        " you · run active; inspect, navigate or Ctrl+C to stop "
    } else {
        " you · Enter sends · Alt+Enter newline "
    };
    let block = Block::default().borders(Borders::TOP).title(title).border_style(palette.muted()).title_style(palette.accent());
    let inner = block.inner(area);
    let width = inner.width.max(1) as usize;
    let (text, cursor_row, col) = editor_layout(&editor.text, editor.cursor, width);
    let row = (cursor_row + 1).saturating_sub(inner.height as usize);
    frame.render_widget(Paragraph::new(text).scroll((row.min(u16::MAX as usize) as u16, 0)), inner);
    frame.render_widget(block, area);
    let visible_row = cursor_row.saturating_sub(row).min(inner.height.saturating_sub(1) as usize);
    frame.set_cursor_position(Position::new(inner.x + col.min(inner.width.saturating_sub(1) as usize) as u16, inner.y + visible_row as u16));
}

pub(super) fn editor_layout(text: &str, cursor: usize, width: usize) -> (String, usize, usize) {
    let width = width.max(1);
    let mut output = String::new(); let (mut row, mut column) = (0, 0); let mut position = (0, 0);
    for (index, grapheme) in text.grapheme_indices(true) {
        let shown = clean(grapheme);
        let size = shown.width();
        if grapheme != "\n" && column + size > width { output.push('\n'); row += 1; column = 0; }
        if index == cursor { position = (row, column); }
        output.push_str(&shown);
        if grapheme == "\n" { row += 1; column = 0; } else { column += size; }
        if index < cursor && cursor <= index + grapheme.len() { position = (row, column); }
    }
    if cursor == text.len() { position = (row, column); }
    if position.1 >= width { position = (position.0 + 1, 0); if cursor == text.len() { output.push('\n'); } }
    (output, position.0, position.1)
}

fn clean(text: &str) -> String {
    terminal::visible(text).replace('\t', "    ")
}
