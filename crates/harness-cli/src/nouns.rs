//! Product-named command groups built on the existing modules:
//! `automation`, `memory`, `skill` and `project`.

use clap::{Args, Subcommand};
use reqwest::Method;
use serde_json::{Value, json};

use crate::client::Client;
use crate::output::{self, emit};
use crate::{autonomy, context, lifeos, projects, resolve, s};

// ---------- Automations ----------

#[derive(Subcommand, Debug)]
pub enum AutomationCmd {
    /// List your automations and when each runs next.
    #[command(alias = "ls")]
    List,
    /// Show one automation and its recent runs (id, prefix or name).
    Get { automation: String },
    /// Create an automation that runs a prompt on a schedule.
    Create(autonomy::JobFields),
    /// Change an automation; options you leave out stay as they are.
    Update {
        automation: String,
        #[command(flatten)]
        fields: autonomy::JobFields,
    },
    /// Delete an automation.
    #[command(alias = "rm")]
    Delete {
        automation: String,
        #[arg(long)]
        yes: bool,
    },
    /// Run an automation now.
    Run { automation: String },
    /// List past runs of an automation.
    Runs {
        automation: String,
        #[arg(short = 'n', long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..=200))]
        limit: u32,
    },
    /// Preview when a schedule would run, before creating it.
    Preview {
        #[arg(long, value_parser = ["cron", "interval", "once", "rrule"])]
        kind: String,
        /// The schedule, e.g. "0 9 * * 1-5" for cron or "2h" for interval
        #[arg(long)]
        expr: String,
        /// Time zone, e.g. Europe/Berlin
        #[arg(long)]
        tz: Option<String>,
    },
    /// Turn an automation on.
    Enable { automation: String },
    /// Turn an automation off without deleting it.
    Disable { automation: String },
    /// Pause all background work on your account.
    Pause,
    /// Resume background work on your account.
    Resume,
    /// Stop every running reply on your account, chats included, and your sandbox.
    StopAll {
        #[arg(long)]
        yes: bool,
    },
    /// Show whether background work is paused and today's usage.
    Status,
}

pub async fn automation(c: &Client, cmd: AutomationCmd) -> anyhow::Result<()> {
    use autonomy::{Autonomy, Command as A, Job};
    let id = |x: String| async move { resolve::uuid(c, &resolve::AUTOMATION, &x).await };
    let command = match cmd {
        AutomationCmd::List => A::Job { command: Job::List },
        AutomationCmd::Get { automation } => A::Job { command: Job::Get { id: id(automation).await? } },
        AutomationCmd::Create(fields) => A::Job { command: Job::Create(fields) },
        AutomationCmd::Update { automation, fields } => A::Job { command: Job::Update { id: id(automation).await?, fields } },
        AutomationCmd::Delete { automation, yes } => {
            let i = id(automation.clone()).await?;
            crate::chats::confirm(yes, &format!("Delete automation {automation}?"))?;
            A::Job { command: Job::Delete { id: i, yes: true } }
        }
        AutomationCmd::Run { automation } => A::Job { command: Job::Run { id: id(automation).await? } },
        AutomationCmd::Runs { automation, limit } => A::Job { command: Job::Runs { id: id(automation).await?, limit } },
        AutomationCmd::Preview { kind, expr, tz } => A::Job { command: Job::Preview { kind, expr, tz } },
        AutomationCmd::Enable { automation } => A::Job { command: Job::Resume { id: id(automation).await? } },
        AutomationCmd::Disable { automation } => A::Job { command: Job::Pause { id: id(automation).await? } },
        AutomationCmd::Pause => A::Autonomy { command: Autonomy::Pause { global: false } },
        AutomationCmd::Resume => A::Autonomy { command: Autonomy::Resume { global: false } },
        AutomationCmd::StopAll { yes } => {
            crate::chats::confirm(yes, "Stop every running reply on your account, chats included?")?;
            A::Autonomy { command: Autonomy::Kill { yes: true, global: false } }
        }
        AutomationCmd::Status => A::Autonomy { command: Autonomy::Status },
    };
    autonomy::run(c, command, output::json()).await
}

// ---------- Memory ----------

#[derive(Subcommand)]
pub enum MemoryCmd {
    #[command(flatten)]
    Base(lifeos::Memory),
    /// Things the assistant learned that wait for your approval.
    #[command(subcommand)]
    Review(lifeos::Card),
    /// Whether the assistant remembers and learns from your chats.
    #[command(subcommand)]
    Options(MemoryOptions),
    /// Merge duplicates and clean up memories and skills now.
    Tidy,
}

#[derive(Subcommand)]
pub enum MemoryOptions {
    /// Show the memory and learning options.
    Get,
    /// Change the memory and learning options.
    Set(OptionFlags),
}

#[derive(Args)]
pub struct OptionFlags {
    /// Remember facts from your chats
    #[arg(long, action = clap::ArgAction::Set)]
    memory: Option<bool>,
    /// Review chats to learn skills and preferences
    #[arg(long, action = clap::ArgAction::Set)]
    review: Option<bool>,
    /// Apply what was learned without asking first
    #[arg(long, action = clap::ArgAction::Set)]
    auto_apply: Option<bool>,
}

pub async fn memory(c: &Client, cmd: MemoryCmd) -> anyhow::Result<()> {
    let json_out = output::json();
    match cmd {
        MemoryCmd::Base(m) => lifeos::run(c, lifeos::Command::Memory(m), json_out).await,
        MemoryCmd::Review(card) => lifeos::run(c, lifeos::Command::Learning(lifeos::Learning::Card(card)), json_out).await,
        MemoryCmd::Options(MemoryOptions::Get) => lifeos::run(c, lifeos::Command::Learning(lifeos::Learning::Settings), json_out).await,
        MemoryCmd::Options(MemoryOptions::Set(f)) => {
            let mut body = json!({});
            for (k, v) in [("memory_enabled", f.memory), ("review_enabled", f.review), ("auto_apply", f.auto_apply)] {
                if let Some(v) = v {
                    body[k] = json!(v);
                }
            }
            if body.as_object().is_some_and(|o| o.is_empty()) {
                return Err(output::usage("nothing to change: give --memory, --review or --auto-apply (true or false)"));
            }
            let v = c.call(Method::PATCH, "/v1/learning/settings", Some(&body)).await?;
            emit(&v);
            Ok(())
        }
        MemoryCmd::Tidy => {
            let v = c.post("/v1/learning/curate", &json!({})).await?;
            emit(&v);
            Ok(())
        }
    }
}

// ---------- Skills ----------

#[derive(Subcommand)]
pub enum SkillCmd {
    #[command(flatten)]
    Base(lifeos::Skill),
    /// Browse ready-made skills you can install, optionally filtered by a word.
    Catalog { query: Option<String> },
    /// Install a skill from the catalog (id or exact name).
    Install { skill: String },
}

pub async fn skill(c: &Client, cmd: SkillCmd) -> anyhow::Result<()> {
    match cmd {
        SkillCmd::Base(s) => lifeos::run(c, lifeos::Command::Skill(s), output::json()).await,
        SkillCmd::Catalog { query } => {
            let path = match query {
                Some(q) => format!("/v1/skills/catalog?q={}", crate::urlencode(&q)),
                None => "/v1/skills/catalog".into(),
            };
            let v = c.get(&path).await?;
            if output::json() {
                output::print_json(&v);
                return Ok(());
            }
            let rows: Vec<Vec<String>> = v["data"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|e| vec![s(&e["id"]), s(&e["name"]), if e["installed"] == json!(true) { "installed".into() } else { String::new() }, output::truncate(&s(&e["description"]), 60)])
                .collect();
            output::table(&["ID", "NAME", "", "DESCRIPTION"], rows);
            Ok(())
        }
        SkillCmd::Install { skill } => {
            let v = c.get("/v1/skills/catalog").await?;
            let items: Vec<&Value> = v["data"].as_array().map(|a| a.iter().collect()).unwrap_or_default();
            let src = resolve::Source { what: "catalog skill", path: "", list_keys: &[], id_key: "id", name_keys: &["name"] };
            let id = resolve::pick(&items, &src, &skill)?;
            let r = c.post("/v1/skills/catalog", &json!({ "id": id })).await?;
            let name = r["name"].as_str().or(r["skill"]["name"].as_str()).map(str::to_string).unwrap_or(skill);
            output::done_or_json(&r, format!("Installed skill {name}."));
            Ok(())
        }
    }
}

// ---------- Projects ----------

#[derive(Subcommand)]
pub enum ProjectCmd {
    #[command(flatten)]
    Base(projects::Projects),
    /// Instructions added to every chat in a project.
    #[command(subcommand)]
    Instructions(ProjectInstructions),
    /// Files and knowledge bases pinned to a project.
    #[command(subcommand)]
    Knowledge(ProjectKnowledge),
    /// The project's codebase diagram.
    #[command(subcommand)]
    Codebase(ProjectCodebase),
    /// Skills and connectors this project can use.
    Integrations { project: String },
}

#[derive(Subcommand)]
pub enum ProjectInstructions {
    /// Show a project's instructions.
    Get { project: String },
    /// Replace a project's instructions with TEXT or --file.
    Set {
        project: String,
        text: Vec<String>,
        #[arg(long, conflicts_with = "text")]
        file: Option<std::path::PathBuf>,
    },
    /// Remove a project's instructions.
    Clear { project: String },
}

#[derive(Subcommand)]
pub enum ProjectKnowledge {
    /// List what is pinned to a project.
    List { project: String },
    /// Pin a file (--file) or knowledge base (--kb) to a project.
    Add {
        project: String,
        #[arg(long, conflicts_with = "kb", required_unless_present = "kb")]
        file: Option<uuid::Uuid>,
        /// Knowledge base id, prefix or name
        #[arg(long)]
        kb: Option<String>,
    },
    /// Unpin by the pin id shown in `project knowledge list`.
    Remove { project: String, pin: uuid::Uuid },
}

#[derive(Subcommand)]
pub enum ProjectCodebase {
    /// Show the last scan of a project's repository.
    Show { project: String },
    /// Scan the project's workspace again (sandbox projects, owner only).
    Scan { project: String },
}

pub async fn project(c: &Client, cmd: ProjectCmd) -> anyhow::Result<()> {
    let json_out = output::json();
    let p = |x: String| async move { resolve::project(c, &x).await };
    match cmd {
        ProjectCmd::Base(cmd) => projects::run(c, cmd, json_out).await.map_err(|e| {
            let (code, _) = output::classify(&e);
            let msg = crate::terminal::visible(&format!("{e:#}"));
            if code == output::EXIT_FAIL { anyhow::anyhow!("{msg}") } else { e }
        }),
        ProjectCmd::Instructions(i) => {
            let cmd = match i {
                ProjectInstructions::Get { project } => context::Instructions::Get { project: Some(p(project).await?) },
                ProjectInstructions::Set { project, text, file } => context::Instructions::Set { text, file, project: Some(p(project).await?) },
                ProjectInstructions::Clear { project } => context::Instructions::Clear { project: Some(p(project).await?) },
            };
            context::instructions(c, cmd, json_out).await
        }
        ProjectCmd::Knowledge(k) => {
            let cmd = match k {
                ProjectKnowledge::List { project } => context::Pin::List { chat: None, project: Some(p(project).await?) },
                ProjectKnowledge::Add { project, file, kb } => {
                    let knowledge = match kb {
                        Some(kb) => Some(resolve::uuid(c, &resolve::KNOWLEDGE, &kb).await?),
                        None => None,
                    };
                    context::Pin::Add { chat: None, project: Some(p(project).await?), file, knowledge }
                }
                ProjectKnowledge::Remove { project, pin } => context::Pin::Remove { pin, chat: None, project: Some(p(project).await?) },
            };
            context::pin(c, cmd, json_out).await
        }
        ProjectCmd::Codebase(cb) => {
            let cmd = match cb {
                ProjectCodebase::Show { project } => context::Codebase::Show { project: p(project).await? },
                ProjectCodebase::Scan { project } => context::Codebase::Scan { project: p(project).await? },
            };
            context::codebase(c, cmd, json_out).await
        }
        ProjectCmd::Integrations { project } => context::codebase(c, context::Codebase::Integrations { project: p(project).await? }, json_out).await,
    }
}
