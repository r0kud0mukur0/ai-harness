//! Grouped root help and an example on every command's long help.

use clap::{Command, CommandFactory};

use crate::Cli;

/// Root help groups, in the order people meet them.
pub const GROUPS: &[(&str, &[&str])] = &[
    ("Start", &["login", "logout", "register", "whoami", "check", "ui"]),
    ("Chat", &["chat", "model", "agent"]),
    ("Projects", &["project"]),
    ("Library", &["artifact", "knowledge", "file", "prompt", "preset", "folder", "tag"]),
    ("Automations", &["automation", "notification", "activity"]),
    ("Memory", &["memory", "skill", "note", "plan", "criteria", "feedback"]),
    ("Integrations", &["connector", "approval", "secret", "sandbox", "provider", "ship", "meeting", "advisor"]),
    ("Account", &["account", "device"]),
    ("Admin", &["admin"]),
];

/// Hand-written examples, keyed by the command path after `burrow`.
const EXAMPLES: &[(&str, &str)] = &[
    ("login", "burrow login --server https://ai.example.com"),
    ("logout", "burrow logout"),
    ("register", "burrow register --invite hi_abc123 --server https://ai.example.com"),
    ("whoami", "burrow whoami"),
    ("check", "burrow check"),
    ("ui", "burrow ui --conv 1a2b3c4d"),
    ("chat", "burrow chat \"Explain this error\"\n  git diff | burrow chat Review this diff\n  burrow chat -c \"And in Python?\"\n  burrow chat --attach report.pdf \"Summarize the findings\"\n  burrow chat --project Website --mode plan \"Plan the redesign\""),
    ("chat list", "burrow chat list --pinned\n  burrow chat list -s invoice --archived\n  burrow --json chat list -n 100"),
    ("chat get", "burrow chat get 1a2b3c4d\n  burrow chat get \"Trip plan\" --format md > trip.md"),
    ("chat rename", "burrow chat rename 1a2b3c4d Trip plan for May"),
    ("chat pin", "burrow chat pin 1a2b3c4d"),
    ("chat unpin", "burrow chat unpin 1a2b3c4d"),
    ("chat archive", "burrow chat archive \"Old notes\""),
    ("chat restore", "burrow chat restore \"Old notes\""),
    ("chat delete", "burrow chat delete 1a2b3c4d --yes"),
    ("chat mode", "burrow chat mode 1a2b3c4d plan"),
    ("chat move", "burrow chat move 1a2b3c4d --folder Work\n  burrow chat move 1a2b3c4d --folder none"),
    ("chat tag", "burrow chat tag 1a2b3c4d work urgent"),
    ("chat share", "burrow chat share 1a2b3c4d --yes"),
    ("chat unshare", "burrow chat unshare 1a2b3c4d --yes"),
    ("chat shares", "burrow chat shares"),
    ("chat regenerate", "burrow chat regenerate 1a2b3c4d\n  burrow chat regenerate 1a2b3c4d -m another-model"),
    ("chat edit", "burrow chat edit 1a2b3c4d Make it shorter, please"),
    ("chat knowledge list", "burrow chat knowledge list 1a2b3c4d"),
    ("chat knowledge add", "burrow chat knowledge add 1a2b3c4d --kb \"Product docs\""),
    ("chat knowledge remove", "burrow chat knowledge remove 1a2b3c4d 0190a1b2-0000-7000-8000-000000000001"),
    ("chat artifacts", "burrow chat artifacts 1a2b3c4d"),
    ("chat stop", "burrow chat stop\n  burrow chat stop 9f8e7d6c --yes"),
    ("chat runs", "burrow chat runs"),
    ("model list", "burrow model list"),
    ("model use", "burrow model use gpt-oss-120b"),
    ("agent", "burrow agent ~/code/site -p \"Fix the failing test\""),
    ("project list", "burrow project list --archived"),
    ("project create", "burrow project create Website"),
    ("project get", "burrow project get Website"),
    ("project rename", "burrow project rename Website \"Website 2027\""),
    ("project chats", "burrow project chats Website"),
    ("project new-chat", "burrow project new-chat Website"),
    ("project share", "burrow project share Website ann@example.com --all"),
    ("project instructions set", "burrow project instructions set Website Answer in British English."),
    ("project knowledge add", "burrow project knowledge add Website --kb \"Brand guide\""),
    ("automation list", "burrow automation list"),
    ("automation create", "burrow automation create --name \"Morning brief\" --kind cron --expr \"0 7 * * *\" --tz Europe/Berlin --prompt \"Summarize my unread notifications\""),
    ("automation update", "burrow automation update \"Morning brief\" --expr \"30 7 * * *\""),
    ("automation get", "burrow automation get \"Morning brief\""),
    ("automation run", "burrow automation run \"Morning brief\""),
    ("automation runs", "burrow automation runs \"Morning brief\" -n 10"),
    ("automation preview", "burrow automation preview --kind cron --expr \"0 9 * * 1-5\" --tz Europe/London"),
    ("automation delete", "burrow automation delete \"Morning brief\" --yes"),
    ("automation pause", "burrow automation pause"),
    ("automation stop-all", "burrow automation stop-all --yes"),
    ("notification list", "burrow notification list --unread true"),
    ("notification read-all", "burrow notification read-all"),
    ("memory list", "burrow memory list --query coffee"),
    ("memory create", "burrow memory create --body '{\"content\":\"I prefer metric units\",\"store\":\"user\"}'"),
    ("memory review list", "burrow memory review list"),
    ("memory review approve", "burrow memory review approve 0190a1b2"),
    ("memory options get", "burrow memory options get"),
    ("memory options set", "burrow memory options set --review false"),
    ("memory tidy", "burrow memory tidy"),
    ("skill list", "burrow skill list"),
    ("skill get", "burrow skill get pdf-reports"),
    ("skill catalog", "burrow skill catalog pdf"),
    ("skill install", "burrow skill install pdf"),
    ("note list", "burrow note list"),
    ("note add", "burrow note add --text \"Call the plumber on Monday\""),
    ("connector list", "burrow connector list"),
    ("connector catalog", "burrow connector catalog"),
    ("connector add", "burrow connector add --from-catalog linear\n  burrow connector add --name docs --url https://mcp.example.com/mcp --header \"Authorization=Bearer {{secret:DOCS_KEY}}\""),
    ("connector signin", "burrow connector signin linear"),
    ("connector signout", "burrow connector signout linear --yes"),
    ("connector update", "burrow connector update linear --enabled false"),
    ("connector delete", "burrow connector delete linear --yes"),
    ("approval list", "burrow approval list"),
    ("approval approve", "burrow approval approve 0190a1b2"),
    ("approval deny", "burrow approval deny 0190a1b2"),
    ("secret list", "burrow secret list"),
    ("secret set", "burrow secret set GITHUB_TOKEN --host api.github.com\n  printf %s \"$TOKEN\" | burrow secret set GITHUB_TOKEN --host api.github.com --value-stdin"),
    ("secret delete", "burrow secret delete GITHUB_TOKEN --yes"),
    ("sandbox status", "burrow sandbox status"),
    ("sandbox rule list", "burrow sandbox rule list"),
    ("sandbox rule add", "burrow sandbox rule add api.github.com allow"),
    ("sandbox rule delete", "burrow sandbox rule delete api.github.com --yes"),
    ("sandbox log", "burrow sandbox log -n 20"),
    ("account get", "burrow account get"),
    ("account password", "burrow account password"),
    ("account delete", "burrow account delete --confirm ann@example.com"),
    ("account instructions set", "burrow account instructions set Keep answers short."),
    ("account google-unlink", "burrow account google-unlink --yes"),
    ("device list", "burrow device list"),
    ("device revoke", "burrow device revoke \"CLI on old-laptop\" --yes"),
    ("admin stats", "burrow admin stats --days 7"),
    ("admin auth get", "burrow admin auth get"),
    ("admin auth set", "burrow admin auth set --signup pending --domain example.com"),
    ("admin invite list", "burrow admin invite list"),
    ("admin invite create", "burrow admin invite create --email ann@example.com --days 3"),
    ("admin user list", "burrow admin user list -s ann"),
    ("admin user add", "burrow admin user add ann@example.com --name Ann"),
    ("admin automation pause", "burrow admin automation pause"),
    ("admin automation budget", "burrow admin automation budget ann@example.com --daily-runs 20"),
];

/// Sample values for arguments in generated examples, by argument id.
fn sample(arg: &clap::Arg) -> String {
    if let Some(v) = arg.get_possible_values().first() {
        return v.get_name().to_string();
    }
    let id = arg.get_id().as_str();
    match id {
        "chat" | "conv" | "conversation" | "target" => "1a2b3c4d".into(),
        "automation" => "\"Morning brief\"".into(),
        "connector" | "server" => "linear".into(),
        "project" => "Website".into(),
        "device" => "\"CLI on laptop\"".into(),
        "message" | "text" => "\"Make it shorter\"".into(),
        "title" => "\"Trip plan\"".into(),
        "name" => "notes".into(),
        "email" | "user" => "ann@example.com".into(),
        "pattern" => "api.github.com".into(),
        "skill" => "pdf".into(),
        "query" => "notes".into(),
        "path" | "file" | "output" => "notes.md".into(),
        "kind" => "document".into(),
        "uri" => "skill://example".into(),
        "body" => "'{}'".into(),
        "body_file" => "body.json".into(),
        "role" => "user".into(),
        "revision" => "3".into(),
        "days" | "limit" => "7".into(),
        _ => "0190a1b2".into(),
    }
}

fn generated(path: &str, cmd: &Command) -> String {
    let mut parts = vec![format!("burrow {path}")];
    for a in cmd.get_arguments() {
        if a.is_hide_set() || a.get_id() == "help" || a.get_id() == "version" {
            continue;
        }
        if a.is_positional() && a.is_required_set() {
            parts.push(sample(a));
        } else if let Some(l) = a.get_long().filter(|_| a.is_required_set()) {
            parts.push(format!("--{l} {}", sample(a)));
        }
    }
    parts.join(" ")
}

fn decorate(cmd: Command, path: &str) -> Command {
    let mut cmd = cmd;
    let names: Vec<String> = cmd.get_subcommands().map(|s| s.get_name().to_string()).collect();
    for n in names {
        let sub_path = if path.is_empty() { n.clone() } else { format!("{path} {n}") };
        let p = sub_path.clone();
        cmd = cmd.mut_subcommand(&n, move |s| decorate(s, &p));
    }
    if path.is_empty() {
        return cmd;
    }
    let example = EXAMPLES.iter().find(|(p, _)| *p == path).map(|(_, e)| e.to_string());
    let is_leaf = cmd.get_subcommands().next().is_none();
    let example = match example {
        Some(e) => Some(e),
        None if is_leaf => Some(generated(path, &cmd)),
        // A group: borrow the first visible child's example.
        None => cmd.get_subcommands().find(|s| !s.is_hide_set() && s.get_name() != "help").and_then(|s| {
            s.get_after_long_help().map(|h| h.to_string().trim_start_matches("Example:
  ").to_string())
        }),
    };
    match example {
        Some(e) if cmd.get_after_long_help().is_none() => cmd.after_long_help(format!("Example:\n  {e}")),
        _ => cmd,
    }
}

/// The full command with grouped root help and examples.
pub fn build() -> Command {
    let cmd = Cli::command();
    let mut list = String::new();
    for (heading, names) in GROUPS {
        list.push_str(&format!("{heading}:\n"));
        for n in *names {
            let about = cmd.find_subcommand(n).and_then(|s| s.get_about()).map(|a| a.to_string()).unwrap_or_default();
            list.push_str(&format!("  {n:<13} {about}\n"));
        }
        list.push('\n');
    }
    let template = format!(
        "{{about-with-newline}}\n{{usage-heading}} {{usage}}\n\nRun with no command to open the interactive workspace (same as `burrow ui`).\n\n{list}Options:\n{{options}}{{after-help}}"
    );
    decorate(cmd.bin_name("burrow").help_template(template), "")
}

/// Every visible command path, for tests and docs.
#[cfg(test)]
fn walk(cmd: &Command, path: &str, out: &mut Vec<(String, bool, bool, bool)>) {
    for s in cmd.get_subcommands() {
        if s.is_hide_set() || s.get_name() == "help" {
            continue;
        }
        let p = if path.is_empty() { s.get_name().to_string() } else { format!("{path} {}", s.get_name()) };
        let leaf = s.get_subcommands().all(|x| x.get_name() == "help");
        out.push((p.clone(), leaf, s.get_about().is_some(), s.get_after_long_help().is_some()));
        walk(s, &p, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_tree_is_valid() {
        build().debug_assert();
    }

    #[test]
    fn every_visible_root_command_is_grouped_once() {
        let cmd = Cli::command();
        let grouped: Vec<&str> = GROUPS.iter().flat_map(|(_, n)| n.iter().copied()).collect();
        for s in cmd.get_subcommands().filter(|s| !s.is_hide_set() && s.get_name() != "help") {
            assert!(grouped.contains(&s.get_name()), "{} is not in a help group", s.get_name());
        }
        for n in &grouped {
            let s = cmd.find_subcommand(n).unwrap_or_else(|| panic!("{n} is grouped but missing"));
            assert!(!s.is_hide_set(), "{n} is hidden but grouped");
        }
        let mut sorted = grouped.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), grouped.len(), "a command is in two groups");
    }

    #[test]
    fn every_visible_command_has_a_description_and_example() {
        let mut all = Vec::new();
        walk(&build(), "", &mut all);
        let missing_about: Vec<&String> = all.iter().filter(|(_, _, about, _)| !about).map(|(p, ..)| p).collect();
        assert!(missing_about.is_empty(), "commands without a description: {missing_about:?}");
        let missing_example: Vec<&String> = all.iter().filter(|(_, _, _, ex)| !ex).map(|(p, ..)| p).collect();
        assert!(missing_example.is_empty(), "commands without an example: {missing_example:?}");
        for (e, _) in EXAMPLES {
            assert!(all.iter().any(|(q, ..)| q == e), "example for a command that does not exist: {e}");
        }
    }

    #[test]
    fn root_help_groups_commands_under_headings() {
        let help = build().render_help().to_string();
        let start = help.find("Start:").unwrap();
        let chat = help.find("Chat:").unwrap();
        let admin = help.find("Admin:").unwrap();
        assert!(start < chat && chat < admin);
        assert!(help.contains("  connector "));
        assert!(!help.contains("  job "), "hidden aliases stay out of help");
        assert!(help.contains("--json"));
    }
}
