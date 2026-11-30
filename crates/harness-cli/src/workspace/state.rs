use std::collections::{HashMap, HashSet};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde::Deserialize;
use serde_json::Value;
use unicode_width::UnicodeWidthStr;

use crate::{client::Event, terminal};

pub struct SlashCommand {
    pub name: &'static str,
    pub description: &'static str,
    pub arguments: &'static str,
}

pub fn effort_rank(id: &str) -> u8 { match id { "deepseek-max" => 4, "deepseek-deep" => 3, "deepseek-low" => 2, "deepseek-instant" => 1, _ => 0 } }

pub const COMMANDS: &[SlashCommand] = &[
    SlashCommand { name: "/chats", description: "Find and resume a chat", arguments: "" },
    SlashCommand { name: "/new", description: "Start a new chat", arguments: "" },
    SlashCommand { name: "/model", description: "Choose your model", arguments: "" },
    SlashCommand { name: "/projects", description: "Browse project chats and maps", arguments: "" },
    SlashCommand { name: "/sessions", description: "Follow running work", arguments: "" },
    SlashCommand { name: "/approvals", description: "Review pending tool requests", arguments: "" },
    SlashCommand { name: "/workspaces", description: "Open a connected coding workspace", arguments: "" },
    SlashCommand { name: "/connectors", description: "View connectors and tasks", arguments: "" },
    SlashCommand { name: "/files", description: "Browse stored files", arguments: "" },
    SlashCommand { name: "/project-new", description: "Create a private project", arguments: "NAME" },
    SlashCommand { name: "/project-connect", description: "Connect an existing workspace", arguments: "AGENT_ID NAME" },
    SlashCommand { name: "/switch", description: "Resume a chat by ID", arguments: "CHAT_ID" },
    SlashCommand { name: "/cancel", description: "Stop the current run", arguments: "" },
    SlashCommand { name: "/retry", description: "Retry the last failed action", arguments: "" },
    SlashCommand { name: "/help", description: "Show shortcuts and detailed commands", arguments: "" },
    SlashCommand { name: "/exit", description: "Leave while remote work continues", arguments: "" },
    SlashCommand { name: "/models", description: "Choose your model", arguments: "" },
    SlashCommand { name: "/stop", description: "Stop the current run", arguments: "" },
    SlashCommand { name: "/quit", description: "Leave while remote work continues", arguments: "" },
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum View {
    #[default]
    Chat,
    Chats,
    Models,
    Workspaces,
    Sessions,
    Approvals,
    Connectors,
    Files,
    Projects,
    ProjectChats,
    ProjectMap,
    Help,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Conversation {
    pub id: String,
    pub title: Option<String>,
    pub model: String,
    pub updated_at: String,
    pub pinned: bool,
}

impl Conversation {
    pub fn title(&self) -> &str {
        self.title.as_deref().filter(|t| !t.trim().is_empty()).unwrap_or("New chat")
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Message {
    pub id: String,
    pub role: String,
    pub content: String,
    pub model: Option<String>,
    pub status: String,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Remote {
    pub id: String,
    pub conversation_id: String,
    pub host: String,
    pub cwd: String,
    pub os: String,
    pub mode: String,
    pub online: bool,
    pub active_run_id: Option<String>,
    pub title: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Approval {
    pub approval_id: String,
    pub run_id: String,
    pub conversation_id: String,
    pub tool: String,
    pub summary: String,
    pub arguments: Value,
    pub source: String,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct ActiveRun {
    pub run_id: String,
    pub conversation_id: String,
    pub title: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Model {
    pub id: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Detail {
    pub conversation: Conversation,
    pub messages: Vec<Message>,
    pub active_run_id: Option<String>,
    pub remote: Option<Remote>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChatState {
    pub conversation: Option<Conversation>,
    pub messages: Vec<Message>,
    pub remote: Option<Remote>,
    pub draft: Editor,
    pub current_run: Option<String>,
    pub generation: u64,
    pub loading: bool,
    pub load_error: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Activity {
    pub id: String,
    pub name: String,
    pub summary: String,
    pub detail: String,
    pub status: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum RunStatus {
    #[default]
    Running,
    Cancelling,
    Done,
    Cancelled,
    Failed,
    Disconnected,
}

impl RunStatus {
    pub fn terminal(&self) -> bool {
        matches!(self, Self::Done | Self::Cancelled | Self::Failed)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LiveRun {
    pub id: String,
    pub conversation_id: String,
    pub reply: String,
    pub thinking: bool,
    pub activity: Vec<Activity>,
    pub last_id: u64,
    pub status: RunStatus,
    pub error: Option<String>,
    pub cancel_in_flight: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Editor {
    pub text: String,
    pub cursor: usize,
}

impl Editor {
    pub fn insert(&mut self, text: &str) {
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
    }

    pub fn paste(&mut self, text: &str) {
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        self.insert(&terminal::visible(&normalized).replace('\t', "    "));
    }

    pub fn backspace(&mut self) {
        if let Some((start, _)) = self.text[..self.cursor].char_indices().next_back() {
            self.text.replace_range(start..self.cursor, "");
            self.cursor = start;
        }
    }

    pub fn delete(&mut self) {
        if let Some(c) = self.text[self.cursor..].chars().next() {
            self.text.drain(self.cursor..self.cursor + c.len_utf8());
        }
    }

    pub fn left(&mut self) {
        self.cursor = self.text[..self.cursor].char_indices().next_back().map(|(i, _)| i).unwrap_or(0);
    }

    pub fn right(&mut self) {
        self.cursor += self.text[self.cursor..].chars().next().map(char::len_utf8).unwrap_or(0);
    }

    pub fn home(&mut self) {
        self.cursor = self.text[..self.cursor].rfind('\n').map(|i| i + 1).unwrap_or(0);
    }

    pub fn end(&mut self) {
        self.cursor = self.text[self.cursor..].find('\n').map(|i| self.cursor + i).unwrap_or(self.text.len());
    }

    pub fn up(&mut self) {
        let start = self.text[..self.cursor].rfind('\n').map(|i| i + 1).unwrap_or(0);
        if start == 0 {
            self.cursor = 0;
            return;
        }
        let column = self.text[start..self.cursor].width();
        let previous_start = self.text[..start - 1].rfind('\n').map(|i| i + 1).unwrap_or(0);
        self.cursor = byte_at_column(&self.text[previous_start..start - 1], column) + previous_start;
    }

    pub fn down(&mut self) {
        let start = self.text[..self.cursor].rfind('\n').map(|i| i + 1).unwrap_or(0);
        let Some(relative_end) = self.text[self.cursor..].find('\n') else {
            self.cursor = self.text.len();
            return;
        };
        let end = self.cursor + relative_end;
        let column = self.text[start..self.cursor].width();
        let next_start = end + 1;
        let next_end = self.text[next_start..].find('\n').map(|i| next_start + i).unwrap_or(self.text.len());
        self.cursor = next_start + byte_at_column(&self.text[next_start..next_end], column);
    }

    pub fn remove_sent(&mut self, sent: &str) {
        if self.text.starts_with(sent) {
            self.text.drain(..sent.len());
            self.cursor = self.cursor.saturating_sub(sent.len()).min(self.text.len());
            while !self.text.is_char_boundary(self.cursor) {
                self.cursor -= 1;
            }
        }
    }
}

fn byte_at_column(text: &str, column: usize) -> usize {
    text.char_indices().find(|(i, c)| text[..i + c.len_utf8()].width() > column).map(|(i, _)| i).unwrap_or(text.len())
}

#[derive(Clone, Debug, PartialEq)]
pub struct SendRequest {
    pub operation: u64,
    pub conversation: Option<String>,
    pub text: String,
    pub model: Option<String>,
    pub key: String,
    pub creation_uncertain: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    Bootstrap,
    ResolveInitial(String),
    LoadChats { generation: u64, query: Option<String>, before: Option<String> },
    LoadConversation { id: String, generation: u64 },
    LoadView(View),
    ProjectRead { id: String, map: bool, before: Option<String> },
    ProjectCreate { name: String, agent: Option<String> },
    ProjectChat(String),
    Attach { run_id: String, after: u64 },
    Detach(String),
    Send(SendRequest),
    Cancel(String),
    Answer { run_id: String, approval_id: String, decision: String },
    SaveModel { conversation: Option<String>, model: String },
}

#[derive(Debug)]
pub enum Msg {
    Input(crossterm::event::Event),
    Account(Event),
    Connection { online: bool, error: Option<String> },
    AccountName(Result<String, String>),
    Chats { generation: u64, before: Option<String>, result: Result<(Vec<Conversation>, Option<String>), String> },
    Models(Result<(Vec<Model>, Option<String>), String>),
    Runs(Result<Vec<ActiveRun>, String>),
    Workspaces(Result<Vec<Remote>, String>),
    Approvals(Result<Vec<Approval>, String>),
    Connectors(Result<(Vec<Value>, Vec<Value>), String>),
    Files(Result<Vec<Value>, String>),
    Projects(Result<Vec<Value>, String>),
    ProjectData { id: String, map: bool, result: Result<Value, String> },
    ProjectCreated(Result<Value, String>),
    ProjectChatCreated(Result<Value, String>),
    Initial(Result<String, String>),
    Detail { id: String, generation: u64, result: Result<Detail, String> },
    Run { run_id: String, event: Event },
    RunClosed { run_id: String, error: Option<String> },
    Prepared { operation: u64, conversation: Conversation },
    Sent { request: SendRequest, conversation: String, run_id: String },
    SendBusy { request: SendRequest, conversation: String, active: Option<String>, error: String },
    SendFailed { request: SendRequest, error: String },
    Cancelled { run_id: String, result: Result<(), String> },
    Answered { approval_id: String, result: Result<(), String> },
    ModelSaved { conversation: Option<String>, model: String, result: Result<(), String> },
    Fatal(String),
}

pub struct State {
    pub server: String,
    pub account: String,
    pub connected: bool,
    pub view: View,
    pub chats: Vec<Conversation>,
    pub chat_states: HashMap<String, ChatState>,
    pub current: Option<String>,
    pub new_draft: Editor,
    pub command_editor: Option<Editor>,
    pub command_selected: usize,
    pub command_dismissed: Option<String>,
    pub search: String,
    pub next_before: Option<String>,
    pub list_generation: u64,
    pub initial_pending: bool,
    pub models: Vec<Model>,
    pub default_model: Option<String>,
    pub selected_model: Option<String>,
    pub workspaces: Vec<Remote>,
    pub approvals: Vec<Approval>,
    pub connectors: Vec<Value>,
    pub tasks: Vec<Value>,
    pub files: Vec<Value>,
    pub projects: Vec<Value>,
    pub project_id: Option<String>,
    pub project_data: Value,
    pub project_busy: bool,
    pub selected_chat: usize,
    pub selected_item: usize,
    pub detail_scroll: u16,
    pub active_runs: HashMap<String, String>,
    pub runs: HashMap<String, LiveRun>,
    pub attached: HashMap<String, bool>,
    pub answering: HashSet<String>,
    pub answered: HashSet<String>,
    pub send_in_flight: Option<SendRequest>,
    pub retry: Option<Effect>,
    pub failed_sends: HashMap<String, SendRequest>,
    pub next_operation: u64,
    pub status: String,
    pub error: bool,
    pub show_activity: bool,
    pub follow_output: bool,
    pub scroll: u16,
    pub transcript_max_scroll: u16,
    pub transcript_height: u16,
    pub quit: bool,
    pub quit_armed: bool,
}

impl State {
    pub fn new(server: String, model: Option<String>, initial_pending: bool) -> Self {
        Self {
            server,
            selected_model: model,
            initial_pending,
            status: "Connecting to your workspace…".into(),
            follow_output: true,
            ..Self::empty()
        }
    }

    fn empty() -> Self {
        Self {
            server: String::new(),
            account: String::new(),
            connected: false,
            view: View::Chat,
            chats: Vec::new(),
            chat_states: HashMap::new(),
            current: None,
            new_draft: Editor::default(),
            command_editor: None,
            command_selected: 0,
            command_dismissed: None,
            search: String::new(),
            next_before: None,
            list_generation: 0,
            initial_pending: false,
            models: Vec::new(),
            default_model: None,
            selected_model: None,
            workspaces: Vec::new(),
            approvals: Vec::new(),
            connectors: Vec::new(),
            tasks: Vec::new(),
            files: Vec::new(),
            projects: Vec::new(),
            project_id: None,
            project_data: Value::Null,
            project_busy: false,
            selected_chat: 0,
            selected_item: 0,
            detail_scroll: 0,
            active_runs: HashMap::new(),
            runs: HashMap::new(),
            attached: HashMap::new(),
            answering: HashSet::new(),
            answered: HashSet::new(),
            send_in_flight: None,
            retry: None,
            failed_sends: HashMap::new(),
            next_operation: 0,
            status: String::new(),
            error: false,
            show_activity: false,
            follow_output: true,
            scroll: 0,
            transcript_max_scroll: 0,
            transcript_height: 0,
            quit: false,
            quit_armed: false,
        }
    }

    pub fn editor(&self) -> &Editor {
        if let Some(command) = &self.command_editor { return command; }
        self.current.as_ref().and_then(|id| self.chat_states.get(id)).map(|c| &c.draft).unwrap_or(&self.new_draft)
    }

    pub fn editor_mut(&mut self) -> &mut Editor {
        if let Some(command) = &mut self.command_editor { return command; }
        if let Some(id) = self.current.clone() {
            return &mut self.chat_states.entry(id).or_default().draft;
        }
        &mut self.new_draft
    }

    pub fn current_chat(&self) -> Option<&ChatState> {
        self.current.as_ref().and_then(|id| self.chat_states.get(id))
    }

    pub fn current_run(&self) -> Option<&LiveRun> {
        self.current_chat()?.current_run.as_ref().and_then(|id| self.runs.get(id))
    }

    pub fn model(&self) -> Option<&str> {
        self.current_chat()
            .and_then(|c| c.conversation.as_ref())
            .map(|c| c.model.as_str())
            .filter(|m| !m.is_empty())
            .or(self.selected_model.as_deref())
            .or(self.default_model.as_deref())
    }

    fn status(&mut self, text: impl Into<String>) {
        self.status = terminal::visible(&text.into());
        self.error = false;
    }

    fn fail(&mut self, text: impl Into<String>, retry: Option<Effect>) {
        self.status = terminal::visible(&text.into());
        self.error = true;
        self.retry = retry;
    }

    pub fn has_draft(&self) -> bool {
        !self.new_draft.text.is_empty() || self.chat_states.values().any(|c| !c.draft.text.is_empty())
    }

    pub fn bootstrap(&self) -> Vec<Effect> {
        vec![Effect::Bootstrap,
            Effect::LoadChats { generation: self.list_generation, query: Some(self.search.clone()).filter(|q| !q.is_empty()), before: None },
            Effect::LoadView(View::Models), Effect::LoadView(View::Sessions),
            Effect::LoadView(View::Workspaces), Effect::LoadView(View::Approvals)]
    }

    pub fn select_chat(&mut self, id: &str) -> Vec<Effect> {
        if id.is_empty() {
            return vec![];
        }
        let mut effects = if self.current.as_deref() != Some(id) { self.detach() } else { vec![] };
        self.quit_armed = false;
        self.current = Some(id.to_string());
        self.view = View::Chat;
        self.follow_output = true;
        self.scroll = 0;
        self.selected_model = self.chat_states.get(id).and_then(|c| c.conversation.as_ref()).map(|c| c.model.clone()).filter(|m| !m.is_empty()).or(self.selected_model.clone());
        effects.extend(self.refresh_chat(id));
        effects
    }

    fn detach(&mut self) -> Vec<Effect> {
        let id = self.current_run().map(|r| r.id.clone());
        if let Some(id) = id { self.attached.insert(id.clone(), false); vec![Effect::Detach(id)] } else { vec![] }
    }

    pub fn new_chat(&mut self) -> Vec<Effect> {
        let effects = self.detach();
        self.quit_armed = false;
        self.current = None;
        self.command_editor = None;
        // A failed metadata-only creation never submitted a message. /new is an explicit fresh attempt.
        self.failed_sends.remove("");
        self.view = View::Chat;
        self.follow_output = true;
        self.scroll = 0;
        self.selected_model = self.default_model.clone().or(self.selected_model.clone());
        self.status("New chat · your draft is kept while you browse");
        effects
    }

    fn refresh_chat(&mut self, id: &str) -> Vec<Effect> {
        let chat = self.chat_states.entry(id.to_string()).or_default();
        chat.generation = chat.generation.wrapping_add(1);
        chat.loading = true;
        chat.load_error = None;
        let generation = chat.generation;
        let mut effects = vec![Effect::LoadConversation { id: id.to_string(), generation }];
        if let Some(run) = self.active_runs.get(id).cloned() {
            effects.extend(self.attach(&run, &id.to_string()));
        }
        effects
    }

    fn attach(&mut self, run_id: &str, conversation: &str) -> Vec<Effect> {
        if run_id.is_empty() || conversation.is_empty() {
            return vec![];
        }
        let after = self.runs.get(run_id).map(|r| r.last_id).unwrap_or(0);
        let run = self.runs.entry(run_id.to_string()).or_insert_with(|| LiveRun {
            id: run_id.to_string(),
            conversation_id: conversation.to_string(),
            ..Default::default()
        });
        run.conversation_id = conversation.to_string();
        if run.status.terminal() || self.attached.get(run_id).copied().unwrap_or(false) {
            return vec![];
        }
        self.attached.insert(run_id.to_string(), true);
        self.active_runs.insert(conversation.to_string(), run_id.to_string());
        self.chat_states.entry(conversation.to_string()).or_default().current_run = Some(run_id.to_string());
        vec![Effect::Attach { run_id: run_id.to_string(), after }]
    }

    pub fn command_menu(&self) -> Option<Vec<&'static SlashCommand>> {
        let editor = self.editor();
        let query = &editor.text;
        if self.view != View::Chat || !query.starts_with('/') || query.chars().any(char::is_whitespace)
            || editor.cursor != query.len() || self.command_dismissed.as_ref() == Some(query) { return None; }
        let mut commands: Vec<_> = COMMANDS.iter().filter(|c| c.name.starts_with(query.as_str())).collect();
        commands.sort_by_key(|c| c.name != query.as_str());
        Some(commands)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if self.quit_armed && key.code == KeyCode::Enter { self.quit = true; return vec![]; }
        if (control && key.code == KeyCode::Char('p')) || (self.view != View::Chat && !control && !alt && key.code == KeyCode::Char('/')) {
            self.command_selected = 0; self.command_dismissed = None;
            self.command_editor = Some(Editor { text: "/".into(), cursor: 1 });
            self.view = View::Chat;
            return vec![];
        }
        if let Some(matches) = self.command_menu() {
            if !control && !alt {
                match key.code {
                    KeyCode::Up | KeyCode::BackTab => {
                        self.command_selected = if matches.is_empty() { 0 } else { (self.command_selected + matches.len() - 1) % matches.len() };
                        return vec![];
                    }
                    KeyCode::Down => {
                        self.command_selected = if matches.is_empty() { 0 } else { (self.command_selected + 1) % matches.len() };
                        return vec![];
                    }
                    KeyCode::Esc => {
                        self.command_dismissed = Some(self.editor().text.clone());
                        if self.command_editor.is_some() { self.command_editor = None; }
                        return vec![];
                    }
                    KeyCode::Enter | KeyCode::Tab => {
                        if let Some(command) = matches.get(self.command_selected.min(matches.len().saturating_sub(1))) {
                            let text = format!("{}{}", command.name, if key.code == KeyCode::Tab || !command.arguments.is_empty() { " " } else { "" });
                            *self.editor_mut() = Editor { cursor: text.len(), text };
                            self.command_selected = 0;
                            if key.code == KeyCode::Enter && command.arguments.is_empty() { return self.begin_send(); }
                            if !command.arguments.is_empty() { self.status(format!("{} {}", command.name, command.arguments)); }
                        } else { self.status("No matching command. Edit the name or press Esc."); }
                        return vec![];
                    }
                    _ => { self.command_selected = 0; }
                }
            }
        }
        if matches!(key.code, KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete) && !control && !alt { self.command_dismissed = None; }
        if control && key.code == KeyCode::Char('k') { return self.open_view(View::Chats); }
        if control && key.code == KeyCode::Char('c') {
            return self.ctrl_c();
        }
        if control && key.code == KeyCode::Char('q') {
            self.request_quit();
            return vec![];
        }
        if control && key.code == KeyCode::Char('e') {
            self.show_activity = !self.show_activity;
            self.status(if self.show_activity { "Activity details expanded" } else { "Activity details collapsed" });
            return vec![];
        }
        if control && key.code == KeyCode::Char('r') {
            return self.retry();
        }
        if control && key.code == KeyCode::Char('n') {
            return self.new_chat();
        }
        if key.code == KeyCode::F(1) {
            return self.open_view(View::Help);
        }
        if key.code == KeyCode::Esc {
            self.back();
            return vec![];
        }
        match self.view {
            View::Projects | View::ProjectChats => self.project_key(key),
            View::ProjectMap => self.browse_key(key),
            View::Chat => self.chat_key(key, control, alt),
            View::Chats => self.chats_key(key, control),
            View::Models => self.models_key(key),
            View::Workspaces => self.workspaces_key(key),
            View::Sessions => self.sessions_key(key),
            View::Approvals => self.approvals_key(key),
            View::Connectors | View::Files | View::Help => self.browse_key(key),
        }
    }

    fn project_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let rows: &[Value] = if self.view == View::Projects { &self.projects } else { self.project_data["data"].as_array().map(Vec::as_slice).unwrap_or(&[]) };
        match key.code {
            KeyCode::Up => self.selected_item = self.selected_item.saturating_sub(1),
            KeyCode::Down => self.selected_item = (self.selected_item + 1).min(rows.len().saturating_sub(1)),
            KeyCode::Enter => if let Some(row) = rows.get(self.selected_item) {
                let id = string(row, "id");
                if self.view == View::Projects { return self.open_project(id, false, None); }
                return self.select_chat(&id);
            },
            KeyCode::Char('m') if self.view == View::ProjectChats => if let Some(id) = self.project_id.clone() { return self.open_project(id, true, None); },
            KeyCode::Char('n') if self.view == View::ProjectChats && !self.project_busy => if let Some(id) = self.project_id.clone() {
                self.project_busy = true; self.status("Creating project chat…"); return vec![Effect::ProjectChat(id)];
            },
            KeyCode::PageDown if self.view == View::ProjectChats => if let Some(before) = self.project_data["next_before"].as_str().map(str::to_string) {
                if let Some(id) = self.project_id.clone() { return self.open_project(id, false, Some(before)); }
            },
            _ => {}
        }
        vec![]
    }

    fn open_project(&mut self, id: String, map: bool, before: Option<String>) -> Vec<Effect> {
        self.project_id = Some(id.clone()); self.project_data = Value::Null; self.selected_item = 0;
        self.view = if map { View::ProjectMap } else { View::ProjectChats };
        self.status("Loading project…");
        vec![Effect::ProjectRead { id, map, before }]
    }

    fn chat_key(&mut self, key: KeyEvent, control: bool, alt: bool) -> Vec<Effect> {
        match key.code {
            KeyCode::Enter if alt || key.modifiers.contains(KeyModifiers::SHIFT) || control => {
                self.editor_mut().insert("\n");
                vec![]
            }
            KeyCode::Char('j') if control => {
                self.editor_mut().insert("\n");
                vec![]
            }
            KeyCode::Enter => self.begin_send(),
            KeyCode::Backspace => { self.editor_mut().backspace(); vec![] }
            KeyCode::Delete => { self.editor_mut().delete(); vec![] }
            KeyCode::Tab => { self.editor_mut().insert("    "); vec![] }
            KeyCode::Left => { self.editor_mut().left(); vec![] }
            KeyCode::Right => { self.editor_mut().right(); vec![] }
            KeyCode::Up => { self.editor_mut().up(); vec![] }
            KeyCode::Down => { self.editor_mut().down(); vec![] }
            KeyCode::Home if control => { self.editor_mut().cursor = 0; vec![] }
            KeyCode::End if control => { self.editor_mut().cursor = self.editor().text.len(); vec![] }
            KeyCode::Home => { self.editor_mut().home(); vec![] }
            KeyCode::End => { self.editor_mut().end(); vec![] }
            KeyCode::PageUp => { self.scroll_up(self.transcript_height.max(1)); vec![] }
            KeyCode::PageDown => { self.scroll_down(self.transcript_height.max(1)); vec![] }
            KeyCode::Char('u') if control => {
                let start = { let e = self.editor(); e.text[..e.cursor].rfind('\n').map(|i| i + 1).unwrap_or(0) };
                let cursor = self.editor().cursor;
                self.editor_mut().text.drain(start..cursor);
                self.editor_mut().cursor = start;
                vec![]
            }
            KeyCode::Char(c) if !control && !alt => { self.quit_armed = false; self.editor_mut().insert(&c.to_string()); vec![] }
            _ => vec![],
        }
    }

    fn chats_key(&mut self, key: KeyEvent, control: bool) -> Vec<Effect> {
        match key.code {
            KeyCode::Up => { self.selected_chat = self.selected_chat.saturating_sub(1); vec![] }
            KeyCode::Down => { self.selected_chat = (self.selected_chat + 1).min(self.chats.len().saturating_sub(1)); vec![] }
            KeyCode::Enter => self.chats.get(self.selected_chat).map(|c| c.id.clone()).map(|id| self.select_chat(&id)).unwrap_or_default(),
            KeyCode::PageDown if self.next_before.is_some() => {
                self.list_generation += 1;
                vec![Effect::LoadChats { generation: self.list_generation, query: Some(self.search.clone()).filter(|q| !q.is_empty()), before: self.next_before.clone() }]
            }
            KeyCode::Backspace => { self.search.pop(); self.search_chats() }
            KeyCode::Char(c) if !control => { self.search.push(c); self.search_chats() }
            _ => vec![],
        }
    }

    fn search_chats(&mut self) -> Vec<Effect> {
        self.list_generation += 1;
        self.selected_chat = 0;
        vec![Effect::LoadChats { generation: self.list_generation, query: Some(self.search.clone()).filter(|q| !q.is_empty()), before: None }]
    }

    fn models_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        match key.code {
            KeyCode::Up => { self.selected_item = self.selected_item.saturating_sub(1); }
            KeyCode::Down => { self.selected_item = (self.selected_item + 1).min(self.models.len().saturating_sub(1)); }
            KeyCode::Enter => {
                if let Some(model) = self.models.get(self.selected_item).map(|m| m.id.clone()) {
                    return self.choose_model(model);
                }
            }
            _ => {}
        }
        vec![]
    }

    fn choose_model(&mut self, model: String) -> Vec<Effect> {
        self.selected_model = Some(model.clone());
        self.view = View::Chat;
        self.status(format!("Model: {model}"));
        vec![Effect::SaveModel { conversation: self.current.clone(), model }]
    }

    fn workspaces_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        match key.code {
            KeyCode::Up => { self.selected_item = self.selected_item.saturating_sub(1); }
            KeyCode::Down => { self.selected_item = (self.selected_item + 1).min(self.workspaces.len().saturating_sub(1)); }
            KeyCode::Enter => {
                if let Some(remote) = self.workspaces.get(self.selected_item) {
                    let id = remote.conversation_id.clone();
                    if remote.online {
                        self.status(format!("Opening {} on {}", remote.cwd, remote.host));
                    } else {
                        self.status(format!("Remote {} is offline; history is available, tools wait for its agent", remote.host));
                    }
                    return self.select_chat(&id);
                }
            }
            _ => {}
        }
        vec![]
    }

    pub fn session_rows(&self) -> Vec<(&String, &String)> {
        let mut rows = self.active_runs.iter().collect::<Vec<_>>();
        rows.sort_by_key(|(conversation, _)| *conversation);
        rows
    }

    fn sessions_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        match key.code {
            KeyCode::Up => self.selected_item = self.selected_item.saturating_sub(1),
            KeyCode::Down => self.selected_item = (self.selected_item + 1).min(self.active_runs.len().saturating_sub(1)),
            KeyCode::Enter => if let Some((id, _)) = self.session_rows().get(self.selected_item) { return self.select_chat(&(*id).clone()); },
            _ => {}
        }
        vec![]
    }

    fn approvals_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        if matches!(key.code, KeyCode::Up | KeyCode::Down) { self.detail_scroll = 0; }
        match key.code {
            KeyCode::PageDown => self.detail_scroll = self.detail_scroll.saturating_add(8),
            KeyCode::PageUp => self.detail_scroll = self.detail_scroll.saturating_sub(8),
            KeyCode::Up => { self.selected_item = self.selected_item.saturating_sub(1); }
            KeyCode::Down => { self.selected_item = (self.selected_item + 1).min(self.approvals.len().saturating_sub(1)); }
            KeyCode::Char('a') | KeyCode::Char('d') => {
                let decision = if key.code == KeyCode::Char('a') { "approve" } else { "deny" };
                return self.answer_selected(decision);
            }
            _ => {}
        }
        vec![]
    }

    fn answer_selected(&mut self, decision: &str) -> Vec<Effect> {
        let Some(approval) = self.approvals.get(self.selected_item).cloned() else { return vec![] };
        if approval.approval_id.is_empty() || approval.run_id.is_empty() {
            self.fail("Approval is missing its server identifiers; refresh before answering", Some(Effect::LoadView(View::Approvals)));
            return vec![];
        }
        if self.answering.contains(&approval.approval_id) || self.answered.contains(&approval.approval_id) {
            self.status("This approval already has an answer in flight; waiting for the server");
            return vec![];
        }
        self.answering.insert(approval.approval_id.clone());
        self.status(format!("Sending {decision} once…"));
        vec![Effect::Answer { run_id: approval.run_id, approval_id: approval.approval_id, decision: decision.to_string() }]
    }

    fn browse_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.selected_item = self.selected_item.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.selected_item += 1,
            _ => {}
        }
        vec![]
    }

    pub fn open_view(&mut self, view: View) -> Vec<Effect> {
        self.quit_armed = false;
        self.view = view;
        self.selected_item = 0;
        self.detail_scroll = 0;
        match view {
            View::Chat => vec![],
            View::Chats => {
                self.list_generation += 1;
                vec![Effect::LoadChats { generation: self.list_generation, query: Some(self.search.clone()).filter(|q| !q.is_empty()), before: None }]
            }
            _ => vec![Effect::LoadView(view)],
        }
    }

    fn back(&mut self) {
        self.quit_armed = false;
        if self.command_editor.take().is_some() { return; }
        if self.view != View::Chat {
            self.view = View::Chat;
        } else {
            self.view = View::Chats;
        }
    }

    fn request_quit(&mut self) {
        if self.has_draft() && !self.quit_armed {
            self.quit_armed = true;
            self.fail("Unsent drafts will be lost. Enter or Ctrl+Q detaches; Esc keeps editing. Remote work continues.", None);
        } else {
            self.quit = true;
        }
    }

    fn ctrl_c(&mut self) -> Vec<Effect> {
        if let Some(run) = self.current_run().cloned() {
            if run.status.terminal() {
                self.status("Run already ended; refreshing the conversation");
                return self.current.clone().map(|id| self.refresh_chat(&id)).unwrap_or_default();
            }
            if run.cancel_in_flight || run.status == RunStatus::Cancelling {
                self.status("Cancellation is already pending; waiting for the server");
                return vec![];
            }
            if let Some(state) = self.runs.get_mut(&run.id) {
                state.cancel_in_flight = true;
            }
            self.status("Requesting cancellation…");
            return vec![Effect::Cancel(run.id)];
        }
        self.back();
        self.status("Drafts preserved. /quit detaches without stopping remote work");
        vec![]
    }

    fn begin_send(&mut self) -> Vec<Effect> {
        let text = self.editor().text.clone();
        if text.trim().is_empty() {
            return vec![];
        }
        if text.trim_start().starts_with('/') && !text.contains('\n') {
            if self.command_editor.take().is_none() { *self.editor_mut() = Editor::default(); }
            return self.command(text.trim());
        }
        if self.send_in_flight.is_some() {
            self.status("A message is already being sent; your draft is preserved");
            return vec![];
        }
        if let Some(run) = self.current_run().filter(|r| !r.status.terminal()) {
            self.status(format!("Run {} is active; wait or press Ctrl+C to cancel", short_id(&run.id)));
            return vec![];
        }
        self.send_text(text)
    }

    fn command(&mut self, command: &str) -> Vec<Effect> {
        let mut words = command.split_whitespace();
        let name = words.next().unwrap_or("");
        let argument = command[name.len()..].trim();
        match name {
            "/help" => self.open_view(View::Help),
            "/chats" => {
                self.search = argument.to_string();
                self.open_view(View::Chats)
            }
            "/new" => self.new_chat(),
            "/models" => self.open_view(View::Models),
            "/model" if argument.is_empty() => self.open_view(View::Models),
            "/sessions" => self.open_view(View::Sessions),
            "/switch" => {
                let id = if argument.is_empty() { self.chats.get(self.selected_chat).map(|c| c.id.clone()) }
                    else { Some(argument.to_string()) };
                if let Some(id) = id { self.initial_pending = true; vec![Effect::ResolveInitial(id)] } else { self.open_view(View::Chats) }
            }
            "/projects" => self.open_view(View::Projects),
            "/project-new" | "/project-connect" => {
                if self.project_busy { self.status("Project request is still running"); return vec![]; }
                let (agent, name) = if name == "/project-connect" {
                    match argument.split_once(' ') { Some((id, title)) if uuid::Uuid::parse_str(id).is_ok() => (Some(id.to_string()), title.trim()), _ => { self.fail("Use /project-connect AGENT_ID project name", None); return vec![]; } }
                } else { (None, argument) };
                if name.is_empty() { self.fail("Enter a project name", None); return vec![]; }
                self.project_busy = true; self.status("Creating project…");
                vec![Effect::ProjectCreate { name: name.to_string(), agent }]
            },
            "/workspaces" => self.open_view(View::Workspaces),
            "/approvals" => self.open_view(View::Approvals),
            "/connectors" => self.open_view(View::Connectors),
            "/files" => self.open_view(View::Files),
            "/quit" | "/exit" => { self.request_quit(); vec![] }
            "/stop" | "/cancel" => self.ctrl_c(),
            "/retry" => self.retry(),
            "/model" if !argument.is_empty() => self.choose_model(argument.to_string()),
            _ if command.starts_with('/') => {
                self.fail("Unknown command. /help lists workspace commands; the draft was not sent.", None);
                vec![]
            }
            _ => self.send_text(command.to_string()),
        }
    }

    fn send_text(&mut self, text: String) -> Vec<Effect> {
        let model = self.model().map(str::to_string);
        let request = match self.failed_sends.get(self.current.as_deref().unwrap_or("")).cloned() {
            Some(old) if old.text == text && !old.creation_uncertain => old,
            Some(_) => { self.fail("Resolve the earlier send with Ctrl+R first. Your edited draft is preserved; /new explicitly starts fresh after uncertain conversation creation.", None); return vec![]; }
            None => {
                self.next_operation += 1;
                SendRequest {
                    operation: self.next_operation,
                    conversation: self.current.clone(),
                    text,
                    model,
                    key: uuid::Uuid::new_v4().to_string(),
                    creation_uncertain: false,
                }
            }
        };
        self.status("Checking for active work, then sending…");
        self.send_in_flight = Some(request.clone());
        vec![Effect::Send(request)]
    }

    fn retry(&mut self) -> Vec<Effect> {
        if self.view == View::Chat {
            if let Some(request) = self.failed_sends.get(self.current.as_deref().unwrap_or("")).cloned() {
                if request.creation_uncertain { self.fail("Conversation creation may have succeeded. Check /chats before /new; no message was submitted.", None); return vec![]; }
                if self.send_in_flight.is_some() { return vec![]; }
                self.send_in_flight = Some(request.clone());
                return vec![Effect::Send(request)];
            }
        }
        if self.retry.as_ref().is_some_and(|effect| !self.retry_visible(effect)) { self.retry = None; }
        let Some(effect) = self.retry.take() else {
            self.status("Nothing needs retrying; refreshing this view");
            return match self.view {
                View::Chat => self.current.clone().map(|id| self.refresh_chat(&id)).unwrap_or_else(|| vec![Effect::Bootstrap]),
                view => vec![Effect::LoadView(view)],
            };
        };
        if let Effect::Send(request) = &effect {
            if self.send_in_flight.is_some() {
                self.retry = Some(effect);
                return vec![];
            }
            self.send_in_flight = Some(request.clone());
        }
        if let Effect::Attach { run_id, .. } = &effect {
            return self.attach(&run_id.clone(), &self.runs.get(run_id).map(|r| r.conversation_id.clone()).unwrap_or_default());
        }
        if matches!(effect, Effect::Cancel(_)) { return self.ctrl_c(); }
        self.status("Retrying…");
        vec![effect]
    }

    fn retry_visible(&self, effect: &Effect) -> bool {
        match effect {
            Effect::Send(r) => self.view == View::Chat && r.conversation == self.current,
            Effect::Attach { run_id, .. } | Effect::Cancel(run_id) => self.view == View::Chat && self.current_run().is_some_and(|r| r.id == *run_id && !r.status.terminal()),
            Effect::LoadConversation { id, .. } => self.view == View::Chat && self.current.as_ref() == Some(id),
            Effect::SaveModel { conversation, .. } => self.view == View::Chat && conversation == &self.current,
            Effect::LoadView(view) => *view == self.view,
            Effect::LoadChats { .. } => self.view == View::Chats,
            _ => true,
        }
    }

    pub fn handle(&mut self, msg: Msg) -> Vec<Effect> {
        match msg {
            Msg::Input(crossterm::event::Event::Key(key)) if matches!(key.kind, crossterm::event::KeyEventKind::Press | crossterm::event::KeyEventKind::Repeat) => self.handle_key(key),
            Msg::Input(crossterm::event::Event::Paste(text)) if self.view == View::Chat => { self.quit_armed = false; self.editor_mut().paste(&text); vec![] }
            Msg::Input(_) => vec![],
            Msg::Account(event) => self.account_event(event),
            Msg::Connection { online, error } => {
                self.connected = online;
                if online {
                    if !self.error { self.status("Connected"); }
                } else {
                    self.fail(format!("Disconnected: {} · reconnecting; Retry checks now", error.unwrap_or_else(|| "event stream closed".into())), Some(Effect::Bootstrap));
                }
                vec![]
            }
            Msg::AccountName(result) => {
                match result {
                    Ok(account) => { self.account = account; self.retry = None; }
                    Err(error) => self.fail(error, Some(Effect::Bootstrap)),
                }
                vec![]
            }
            Msg::Chats { generation, before, result } => self.apply_chats(generation, before, result),
            Msg::Models(result) => {
                match result {
                    Ok((models, default)) => { self.models = models; self.models.sort_by_key(|m| std::cmp::Reverse(effort_rank(&m.id))); self.default_model = default.or(self.default_model.clone()); self.retry = None; }
                    Err(error) => self.fail(format!("Models: {error}"), Some(Effect::LoadView(View::Models))),
                }
                vec![]
            }
            Msg::Runs(result) => {
                match result {
                    Ok(runs) => return self.apply_runs(runs),
                    Err(error) => self.fail(format!("Active runs: {error}"), Some(Effect::Bootstrap)),
                }
                vec![]
            }
            Msg::Workspaces(result) => {
                match result {
                    Ok(workspaces) => { self.workspaces = workspaces; self.retry = None; }
                    Err(error) => self.fail(format!("Workspaces: {error}"), Some(Effect::LoadView(View::Workspaces))),
                }
                vec![]
            }
            Msg::Approvals(result) => {
                match result {
                    Ok(approvals) => { self.approvals = approvals; self.answered.retain(|id| self.approvals.iter().any(|a| &a.approval_id == id)); self.retry = None; }
                    Err(error) => self.fail(format!("Approvals: {error}"), Some(Effect::LoadView(View::Approvals))),
                }
                vec![]
            }
            Msg::Connectors(result) => {
                match result {
                    Ok((connectors, tasks)) => { self.connectors = connectors; self.tasks = tasks; self.retry = None; }
                    Err(error) => self.fail(format!("Connectors/tasks: {error}"), Some(Effect::LoadView(View::Connectors))),
                }
                vec![]
            }
            Msg::Projects(result) => {
                match result { Ok(rows) => { self.projects = rows; self.status("Choose a project · /project-new NAME creates one"); }, Err(e) => self.fail(e, Some(Effect::LoadView(View::Projects))) }
                vec![]
            }
            Msg::ProjectData { id, map, result } => {
                if self.project_id.as_ref() != Some(&id) || self.view != (if map { View::ProjectMap } else { View::ProjectChats }) { return vec![]; }
                match result { Ok(v) => { self.project_data = v; self.status(if map { "Known map · connections may be missing" } else { "Enter opens chat · n new chat · m map · PgDn next page" }); }, Err(e) => self.fail(e, Some(Effect::ProjectRead { id, map, before: None })) }
                vec![]
            }
            Msg::ProjectCreated(result) => {
                self.project_busy = false;
                match result { Ok(v) => self.open_project(string(&v, "id"), false, None), Err(e) => { self.fail(format!("{e}. Check /projects before creating again."), None); vec![] } }
            }
            Msg::ProjectChatCreated(result) => {
                self.project_busy = false;
                match result { Ok(v) => self.select_chat(&string(&v, "id")), Err(e) => { self.fail(format!("{e}. Refresh project chats before trying again."), None); vec![] } }
            }
            Msg::Files(result) => {
                match result {
                    Ok(files) => { self.files = files; self.retry = None; }
                    Err(error) => self.fail(format!("Files: {error}"), Some(Effect::LoadView(View::Files))),
                }
                vec![]
            }
            Msg::Initial(result) => {
                self.initial_pending = false;
                match result {
                    Ok(id) => return self.select_chat(&id),
                    Err(error) => self.fail(format!("Cannot open conversation: {error}"), Some(Effect::Bootstrap)),
                }
                vec![]
            }
            Msg::Detail { id, generation, result } => self.apply_detail(&id, generation, result),
            Msg::Run { run_id, event } => self.run_event(&run_id, event),
            Msg::RunClosed { run_id, error } => {
                self.attached.insert(run_id.clone(), false);
                let terminal = self.runs.get(&run_id).is_some_and(|r| r.status.terminal());
                if !terminal {
                    if let Some(run) = self.runs.get_mut(&run_id) {
                        run.status = RunStatus::Disconnected;
                        run.error = error.clone();
                    }
                    let after = self.runs.get(&run_id).map(|r| r.last_id).unwrap_or(0);
                    if self.current_run().is_some_and(|r| r.id == run_id) {
                        self.fail(format!("Run stream interrupted: {} · Retry resumes without repeating text", error.unwrap_or_else(|| "connection closed".into())), Some(Effect::Attach { run_id, after }));
                    }
                }
                vec![]
            }
            Msg::Prepared { operation, conversation } => self.prepared(operation, conversation),
            Msg::Sent { request, conversation, run_id } => {
                if self.send_in_flight.as_ref().is_none_or(|p| p.operation != request.operation) {
                    return vec![];
                }
                self.send_in_flight = None;
                self.failed_sends.remove(&conversation);
                self.failed_sends.remove("");
                self.retry = None;
                if let Some(chat) = self.chat_states.get_mut(&conversation) {
                    chat.draft.remove_sent(&request.text);
                    chat.current_run = Some(run_id.clone());
                } else if self.current.is_none() {
                    self.new_draft.remove_sent(&request.text);
                }
                self.status("Message accepted · remote run started");
                self.start_run(&run_id, &conversation)
            }
            Msg::SendBusy { request, conversation, active, error } => {
                if self.send_in_flight.as_ref().is_some_and(|p| p.operation == request.operation) {
                    self.send_in_flight = None;
                }
                self.failed_sends.insert(request.conversation.clone().unwrap_or_default(), request.clone());
                self.fail(format!("{error} · draft preserved; retry after the active run ends"), Some(Effect::Send(request)));
                active.map(|run| self.start_run(&run, &conversation)).unwrap_or_default()
            }
            Msg::SendFailed { request, error } => {
                if self.send_in_flight.as_ref().is_some_and(|p| p.operation == request.operation) {
                    self.send_in_flight = None;
                }
                self.failed_sends.insert(request.conversation.clone().unwrap_or_default(), request.clone());
                self.fail(format!("Send failed: {error} · draft preserved; Ctrl+R retries with the same idempotency key"), Some(Effect::Send(request)));
                vec![]
            }
            Msg::Cancelled { run_id, result } => {
                if let Some(run) = self.runs.get_mut(&run_id) {
                    run.cancel_in_flight = false;
                    if run.status.terminal() { return vec![]; }
                    match result {
                        Ok(()) => { run.status = RunStatus::Cancelling; self.status("Cancellation requested · waiting for the terminal run event"); }
                        Err(error) => self.fail(format!("Cancel failed: {error} · Retry remains available"), Some(Effect::Cancel(run_id))),
                    }
                }
                vec![]
            }
            Msg::Answered { approval_id, result } => {
                self.answering.remove(&approval_id);
                match result {
                    Ok(()) => { self.answered.insert(approval_id); self.status("Answer sent once · waiting for approval.resolved"); }
                    Err(error) => self.fail(format!("Approval answer failed: {error} · the question remains pending"), Some(Effect::LoadView(View::Approvals))),
                }
                vec![]
            }
            Msg::ModelSaved { conversation, model, result } => {
                match result {
                    Ok(()) => {
                        if let Some(chat) = conversation.and_then(|id| self.chat_states.get_mut(&id)) {
                            if let Some(c) = &mut chat.conversation { c.model = model; }
                        }
                        self.status("Model selection saved");
                        self.retry = None;
                    }
                    Err(error) => self.fail(format!("Model was not saved: {error}"), Some(Effect::SaveModel { conversation, model })),
                }
                vec![]
            }
            Msg::Fatal(error) => { self.quit = true; self.fail(error, None); vec![] }
        }
    }

    fn apply_chats(&mut self, generation: u64, before: Option<String>, result: Result<(Vec<Conversation>, Option<String>), String>) -> Vec<Effect> {
        if generation != self.list_generation {
            return vec![];
        }
        match result {
            Ok((chats, next)) => {
                let append = before.is_some();
                for chat in &chats {
                    let state = self.chat_states.entry(chat.id.clone()).or_default();
                    if state.conversation.is_none() {
                        state.conversation = Some(chat.clone());
                    }
                }
                if append {
                    let known: HashSet<String> = self.chats.iter().map(|c| c.id.clone()).collect();
                    self.chats.extend(chats.into_iter().filter(|c| !known.contains(&c.id)));
                } else {
                    self.chats = chats;
                }
                self.next_before = next;
                self.selected_chat = self.selected_chat.min(self.chats.len().saturating_sub(1));
                self.retry = None;
                if self.current.is_none() && !self.initial_pending && !self.has_draft() {
                    if let Some(chat) = self.chats.first().cloned() {
                        return self.select_chat(&chat.id);
                    }
                }
                if self.account.is_empty() {
                    self.status("Connected");
                }
            }
            Err(error) => self.fail(format!("Chats: {error}"), Some(Effect::LoadChats { generation, query: Some(self.search.clone()).filter(|q| !q.is_empty()), before })),
        }
        vec![]
    }

    fn apply_detail(&mut self, id: &str, generation: u64, result: Result<Detail, String>) -> Vec<Effect> {
        if self.chat_states.get(id).is_none_or(|c| c.generation != generation) {
            return vec![];
        }
        match result {
            Ok(detail) => {
                let chat = self.chat_states.entry(id.to_string()).or_default();
                chat.loading = false;
                chat.load_error = None;
                chat.conversation = Some(detail.conversation.clone());
                chat.messages = detail.messages;
                chat.remote = detail.remote;
                chat.current_run = detail.active_run_id.clone();
                if self.current.as_deref() == Some(id) { self.selected_model = Some(detail.conversation.model.clone()); }
                if let Some(listed) = self.chats.iter_mut().find(|c| c.id == id) {
                    *listed = detail.conversation;
                }
                self.active_runs.remove(id);
                self.retry = None;
                detail.active_run_id.map(|run| self.attach(&run, id)).unwrap_or_default()
            }
            Err(error) => {
                if let Some(chat) = self.chat_states.get_mut(id) {
                    chat.loading = false;
                    chat.load_error = Some(error.clone());
                }
                self.fail(format!("Could not load chat: {error} · Retry; drafts preserved"), Some(Effect::LoadConversation { id: id.to_string(), generation }));
                vec![]
            }
        }
    }

    fn apply_runs(&mut self, runs: Vec<ActiveRun>) -> Vec<Effect> {
        self.active_runs.clear();
        let mut effects = vec![];
        for active in runs {
            self.active_runs.insert(active.conversation_id.clone(), active.run_id.clone());
            effects.extend(self.start_run(&active.run_id, &active.conversation_id));
        }
        effects
    }

    fn start_run(&mut self, run_id: &str, conversation: &str) -> Vec<Effect> {
        self.active_runs.insert(conversation.to_string(), run_id.to_string());
        self.chat_states.entry(conversation.to_string()).or_default().current_run = Some(run_id.to_string());
        if self.current.as_deref() == Some(conversation) { self.attach(run_id, conversation) } else { vec![] }
    }

    fn account_event(&mut self, event: Event) -> Vec<Effect> {
        self.connected = true;
        let d = &event.data;
        match event.kind.as_str() {
            "hello" | "resync" => {
                if event.kind == "hello" {
                    let approvals = parse(d["approvals"].clone()).unwrap_or_default();
                    self.approvals = approvals;
                    let online: HashSet<String> = d["agents_online"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
                    for workspace in &mut self.workspaces {
                        workspace.online = online.contains(&workspace.id);
                    }
                    let runs = parse(d["active_runs"].clone()).unwrap_or_default();
                    return self.apply_runs(runs);
                }
                let mut effects = vec![Effect::Bootstrap];
                if let Some(id) = self.current.clone() {
                    effects.extend(self.refresh_chat(&id));
                }
                effects
            }
            "run.started" => {
                let conversation = string(d, "conversation_id");
                let run = string(d, "run_id");
                let changed = self.active_runs.get(&conversation) != Some(&run);
                let mut effects = self.start_run(&run, &conversation);
                // Invalidate snapshots requested before the committed run-start event.
                if changed && self.current.as_deref() == Some(&conversation) { effects.extend(self.refresh_chat(&conversation)); }
                effects
            },
            "run.ended" => {
                let run_id = string(d, "run_id");
                let conversation = string(d, "conversation_id");
                if self.active_runs.get(&conversation).is_some_and(|id| id == &run_id) {
                    self.active_runs.remove(&conversation);
                }
                if let Some(run) = self.runs.get_mut(&run_id) {
                    run.status = match d["status"].as_str() {
                        Some("cancelled") => RunStatus::Cancelled,
                        Some("failed") => RunStatus::Failed,
                        _ => RunStatus::Done,
                    };
                }
                if self.current.as_deref() == Some(conversation.as_str()) {
                    self.refresh_chat(&conversation)
                } else {
                    vec![]
                }
            }
            "conversation.updated" => {
                let id = string(d, "conversation_id");
                if d["deleted"].as_bool() == Some(true) {
                    self.chats.retain(|c| c.id != id);
                    self.active_runs.remove(&id);
                    if self.current.as_deref() == Some(id.as_str()) {
                        if let Some(mut old) = self.chat_states.remove(&id) {
                            if !old.draft.text.is_empty() {
                                self.new_draft = std::mem::take(&mut old.draft);
                            }
                        }
                        self.current = None;
                        self.status("Chat deleted on another client; its unsent draft moved to a new chat");
                    }
                    vec![]
                } else {
                    let mut effects = vec![Effect::LoadChats { generation: { self.list_generation += 1; self.list_generation }, query: Some(self.search.clone()).filter(|q| !q.is_empty()), before: None }];
                    if self.current.as_deref() == Some(id.as_str()) {
                        effects.extend(self.refresh_chat(&id));
                    }
                    effects
                }
            }
            "approval.requested" => {
                if let Ok(approval) = serde_json::from_value::<Approval>(d.clone()) {
                    if let Some(old) = self.approvals.iter_mut().find(|a| a.approval_id == approval.approval_id) {
                        *old = approval;
                    } else {
                        self.approvals.push(approval);
                    }
                }
                vec![]
            }
            "approval.resolved" => {
                let id = string(d, "approval_id");
                self.approvals.retain(|a| a.approval_id != id);
                self.answering.remove(&id);
                self.answered.remove(&id);
                vec![]
            }
            "agent.presence" | "agent.updated" => {
                let session = string(d, "session_id");
                let online = d["online"].as_bool();
                for workspace in &mut self.workspaces {
                    if workspace.id == session {
                        if let Some(online) = online { workspace.online = online; }
                        if let Some(mode) = d["mode"].as_str() { workspace.mode = mode.to_string(); }
                    }
                }
                for chat in self.chat_states.values_mut() {
                    if let Some(remote) = &mut chat.remote {
                        if remote.id == session {
                            if let Some(online) = online { remote.online = online; }
                            if let Some(mode) = d["mode"].as_str() { remote.mode = mode.to_string(); }
                        }
                    }
                }
                if d["deleted"].as_bool() == Some(true) {
                    self.workspaces.retain(|w| w.id != session);
                }
                vec![]
            }
            _ => vec![],
        }
    }

    fn run_event(&mut self, run_id: &str, event: Event) -> Vec<Effect> {
        let conversation = self.runs.get(run_id).map(|r| r.conversation_id.clone()).unwrap_or_else(|| string(&event.data, "conversation_id"));
        {
            let run = self.runs.entry(run_id.to_string()).or_insert_with(|| LiveRun { id: run_id.to_string(), conversation_id: conversation.clone(), ..Default::default() });
            if event.id.is_some_and(|id| id <= run.last_id) {
                return vec![];
            }
            if let Some(id) = event.id {
                run.last_id = id;
            }
        }
        let d = &event.data;
        match event.kind.as_str() {
            "message.created" => {
                if let Ok(message) = serde_json::from_value::<Message>(d["user_message"].clone()) {
                    let chat = self.chat_states.entry(conversation.clone()).or_default();
                    if !message.id.is_empty() && !chat.messages.iter().any(|m| m.id == message.id) {
                        chat.messages.push(message);
                    }
                }
            }
            "run.queued" => self.status("Waiting for the model…"),
            "thinking.delta" => {
                if let Some(run) = self.runs.get_mut(run_id) { run.thinking = true; }
            }
            "message.delta" => {
                if let Some(run) = self.runs.get_mut(run_id) {
                    run.thinking = false;
                    run.reply.push_str(d["text"].as_str().unwrap_or(""));
                }
            }
            "run.preempted" => {
                if let Some(run) = self.runs.get_mut(run_id) {
                    run.reply = string(d, "content");
                }
            }
            "message.snapshot" => {
                if let Some(run) = self.runs.get_mut(run_id) {
                    run.reply = d["message"]["content"].as_str().unwrap_or("").to_string();
                    run.thinking = false;
                    if let Some(error) = d["error"].as_str() { run.error = Some(error.to_string()); }
                }
            }
            "tool.started" => {
                let name = string(d, "name");
                let activity = Activity {
                    id: string(d, "id"),
                    summary: tool_summary(&name, &d["arguments"]),
                    detail: bounded(&d["arguments"].to_string(), 16_000),
                    name,
                    status: "running".into(),
                };
                if let Some(run) = self.runs.get_mut(run_id) { run.activity.push(activity); }
            }
            "tool.output" => {
                if let Some(run) = self.runs.get_mut(run_id) {
                    if let Some(activity) = run.activity.iter_mut().rev().find(|a| a.id == string(d, "id")) {
                        activity.detail = bounded(&format!("{}\n{}", activity.detail, string(d, "text")), 16_000);
                    }
                }
            }
            "tool.completed" | "tool.failed" | "tool.cancelled" => {
                if let Some(run) = self.runs.get_mut(run_id) {
                    if let Some(activity) = run.activity.iter_mut().rev().find(|a| a.id == string(d, "id")) {
                        activity.status = if d["ok"].as_bool() == Some(false) || event.kind != "tool.completed" { "failed".into() } else { "done".into() };
                        let output = d["output"].as_str().or_else(|| d["preview"].as_str()).unwrap_or("");
                        if !output.is_empty() { activity.detail = bounded(output, 16_000); }
                    }
                }
            }
            "approval.requested" => {
                self.account_event(Event { id: None, kind: event.kind.clone(), data: d.clone() });
            }
            "approval.resolved" => {
                self.account_event(Event { id: None, kind: event.kind.clone(), data: d.clone() });
            }
            "title.updated" => {
                let title = string(d, "title");
                if let Some(chat) = self.chat_states.get_mut(&conversation) {
                    if let Some(c) = &mut chat.conversation { c.title = Some(title.clone()); }
                }
                if let Some(chat) = self.chats.iter_mut().find(|c| c.id == conversation) { chat.title = Some(title); }
            }
            "run.failed" => {
                if let Some(run) = self.runs.get_mut(run_id) { run.error = Some(string(d, "message")); }
            }
            "run.ended" => {
                let status = match d["status"].as_str() {
                    Some("cancelled") => RunStatus::Cancelled,
                    Some("failed") => RunStatus::Failed,
                    _ => RunStatus::Done,
                };
                if let Some(run) = self.runs.get_mut(run_id) {
                    run.status = status;
                    run.thinking = false;
                    run.cancel_in_flight = false;
                }
                if self.active_runs.get(&conversation).is_some_and(|id| id == run_id) {
                    self.active_runs.remove(&conversation);
                }
                self.status("Run ended · conversation refreshed");
                return self.refresh_chat(&conversation);
            }
            _ => {}
        }
        vec![]
    }

    fn prepared(&mut self, operation: u64, conversation: Conversation) -> Vec<Effect> {
        if self.send_in_flight.as_ref().is_none_or(|p| p.operation != operation) {
            return vec![];
        }
        let id = conversation.id.clone();
        if self.send_in_flight.as_ref().is_some_and(|p| p.conversation.is_none()) {
            let draft = std::mem::take(&mut self.new_draft);
            let chat = self.chat_states.entry(id.clone()).or_default();
            chat.draft = draft;
            if self.current.is_none() { self.current = Some(id.clone()); }
        }
        self.chat_states.entry(id.clone()).or_default().conversation = Some(conversation.clone());
        if !self.chats.iter().any(|c| c.id == id) {
            self.chats.insert(0, conversation);
        }
        if let Some(pending) = &mut self.send_in_flight {
            pending.conversation = Some(id);
        }
        vec![]
    }

    pub fn scroll_up(&mut self, amount: u16) {
        if !self.follow_output {
            self.scroll = self.scroll.saturating_sub(amount);
        } else {
            self.scroll = self.transcript_max_scroll.saturating_sub(amount);
            self.follow_output = false;
        }
    }

    pub fn scroll_down(&mut self, amount: u16) {
        if self.follow_output {
            return;
        }
        self.scroll = self.scroll.saturating_add(amount).min(self.transcript_max_scroll);
        if self.scroll >= self.transcript_max_scroll {
            self.follow_output = true;
        }
    }
}

pub fn short_id(id: &str) -> &str {
    let start = id.char_indices().rev().nth(7).map(|(i, _)| i).unwrap_or(0);
    &id[start..]
}

pub fn string(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or("").to_string()
}

pub fn parse<T: for<'de> Deserialize<'de>>(value: Value) -> Result<T, String> {
    serde_json::from_value(value).map_err(|e| format!("unexpected server response: {e}"))
}

fn bounded(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    text.chars().take(max_chars).collect::<String>() + "\n… output clipped"
}

fn tool_summary(name: &str, args: &Value) -> String {
    match name {
        "web_search" => format!("Search web · {}", string(args, "query")),
        "fetch_url" => format!("Read URL · {}", string(args, "url")),
        "run_shell" => format!("Shell · {}", string(args, "command").lines().next().unwrap_or("")),
        "read_file" => format!("Read · {}", string(args, "path")),
        "write_file" => format!("Write · {}", string(args, "path")),
        "edit_file" => format!("Edit · {}", string(args, "path")),
        "list_files" => format!("List · {}", if string(args, "path").is_empty() { ".".into() } else { string(args, "path") }),
        other => format!("Tool · {other}"),
    }
}
