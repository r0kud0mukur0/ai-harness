//! Groups, grants, share links and the admin audit log.
//!
//! Every command prints the server's JSON envelope unchanged with `--json`.
//! Human output escapes C0/C1 control characters (newline and tab excepted)
//! in every server-origin string, key and value.

use std::collections::HashSet;

use anyhow::{Context, bail};
use clap::{Args, Subcommand, ValueEnum};
use reqwest::Method;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::client::Client;

/// Largest JSON body this module will send (2 MiB).
const MAX_BODY: usize = 2 * 1024 * 1024;
/// Server bound on group names (`workspace::clean_name`).
const MAX_NAME_CHARS: usize = 200;

// ---------- escaping ----------

/// Escape C0/C1 control characters, keeping ordinary newline and tab.
fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' | '\t' => out.push(c),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 || (0x7f..=0x9f).contains(&(c as u32)) => {
                out.push_str(&format!("\\u{{{:x}}}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

fn esc_opt(s: Option<&str>) -> String {
    s.map(esc).unwrap_or_default()
}

/// Render a JSON value for humans, escaping every string and key.
fn human(v: &Value) -> String {
    match v {
        Value::Null => "-".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => esc(s),
        Value::Array(a) => {
            if a.is_empty() {
                "[]".into()
            } else {
                let parts: Vec<String> = a.iter().map(human).collect();
                format!("[{}]", parts.join(", "))
            }
        }
        Value::Object(o) => {
            if o.is_empty() {
                "{}".into()
            } else {
                let parts: Vec<String> = o.iter().map(|(k, v)| format!("{}={}", esc(k), human(v))).collect();
                format!("{{{}}}", parts.join(", "))
            }
        }
    }
}

fn field(v: &Value, key: &str) -> String {
    human(v.get(key).unwrap_or(&Value::Null))
}

fn rows(v: &Value) -> &[Value] {
    v.get("data").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[])
}

fn print_json(v: &Value) -> anyhow::Result<()> {
    println!("{}", serde_json::to_string(v)?);
    Ok(())
}

fn body_ok(body: &Value) -> anyhow::Result<()> {
    let n = serde_json::to_vec(body)?.len();
    if n > MAX_BODY {
        bail!("request body is {n} bytes; the limit is {MAX_BODY}");
    }
    Ok(())
}

fn parse_uuid(s: &str, what: &str) -> anyhow::Result<Uuid> {
    Uuid::parse_str(s.trim()).with_context(|| format!("invalid {what} UUID: {s}"))
}

fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn clean_name(name: &str) -> anyhow::Result<String> {
    let n = name.trim();
    if n.is_empty() {
        bail!("group name must not be blank");
    }
    if n.chars().count() > MAX_NAME_CHARS {
        bail!("group name must be at most {MAX_NAME_CHARS} characters");
    }
    Ok(n.to_string())
}

// ---------- command tree ----------

#[derive(Subcommand)]
pub enum GroupCmd {
    /// List groups you belong to (admin: --all lists every group)
    List {
        /// Admin: list all groups instead of only your memberships
        #[arg(long)]
        all: bool,
    },
    /// Admin: create a group
    Create {
        #[arg(long)]
        name: String,
        #[arg(long, default_value = "")]
        description: String,
    },
    /// Admin: update a group's name and/or description
    Update {
        id: String,
        #[arg(long)]
        name: Option<String>,
        /// New description; an empty value clears it
        #[arg(long)]
        description: Option<String>,
    },
    /// Admin: delete a group (and its grants)
    Delete {
        id: String,
        #[arg(long)]
        yes: bool,
    },
    /// Admin: replace a group's entire membership
    Members {
        id: String,
        /// Member user UUID (repeatable)
        #[arg(long = "user")]
        user: Vec<String>,
        /// Replace membership with the empty set
        #[arg(long, conflicts_with = "user")]
        clear: bool,
        /// Confirm the whole-membership replacement
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum ResourceType {
    Preset,
    Prompt,
    Kb,
}

impl ResourceType {
    fn as_str(self) -> &'static str {
        match self {
            ResourceType::Preset => "preset",
            ResourceType::Prompt => "prompt",
            ResourceType::Kb => "kb",
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
pub enum PrincipalType {
    User,
    Group,
}

impl PrincipalType {
    fn as_str(self) -> &'static str {
        match self {
            PrincipalType::User => "user",
            PrincipalType::Group => "group",
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Permission {
    Read,
    Write,
}

impl Permission {
    fn as_str(self) -> &'static str {
        match self {
            Permission::Read => "read",
            Permission::Write => "write",
        }
    }
}

#[derive(Subcommand)]
pub enum GrantCmd {
    /// List grants on a resource you own (or any resource, as admin)
    List {
        #[arg(long, value_enum)]
        resource_type: ResourceType,
        #[arg(long)]
        resource: String,
    },
    /// Grant a user or group access to a resource
    Create {
        #[arg(long, value_enum)]
        resource_type: ResourceType,
        #[arg(long)]
        resource: String,
        #[arg(long, value_enum)]
        principal_type: PrincipalType,
        #[arg(long)]
        principal: String,
        #[arg(long, value_enum, default_value = "read")]
        permission: Permission,
    },
    /// Delete a grant (owners/admins; you may remove your own direct user grant)
    Delete {
        id: String,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
pub enum ShareCmd {
    /// List your active share links
    List,
    /// Show the share link for a conversation
    Get { conversation: String },
    /// Create a share link, or refresh the existing snapshot
    Create {
        conversation: String,
        #[arg(long)]
        yes: bool,
    },
    /// Revoke a conversation's share link
    Revoke {
        conversation: String,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
pub enum AuditCmd {
    /// Admin: list recent audit entries
    List {
        #[arg(long, default_value_t = 100)]
        limit: i64,
    },
}

#[derive(Args)]
pub struct GroupArgs {
    #[command(subcommand)]
    pub command: GroupCmd,
}

#[derive(Args)]
pub struct GrantArgs {
    #[command(subcommand)]
    pub command: GrantCmd,
}

#[derive(Args)]
pub struct ShareArgs {
    #[command(subcommand)]
    pub command: ShareCmd,
}

#[derive(Args)]
pub struct AuditArgs {
    #[command(subcommand)]
    pub command: AuditCmd,
}

// ---------- dispatch ----------

pub async fn run_group(c: &Client, a: GroupArgs, json: bool) -> anyhow::Result<()> {
    match a.command {
        GroupCmd::List { all } => {
            let path = if all { "/v1/admin/groups" } else { "/v1/groups" };
            let v = c.get(path).await?;
            if json {
                return print_json(&v);
            }
            let d = rows(&v);
            if d.is_empty() {
                crate::output::done("no groups");
                return Ok(());
            }
            for g in d {
                if all {
                    println!("{}  {}  members={}  {}", field(g, "id"), field(g, "name"), field(g, "members"), field(g, "description"));
                } else {
                    println!("{}  {}  member={}  {}", field(g, "id"), field(g, "name"), field(g, "member"), field(g, "description"));
                }
            }
            Ok(())
        }
        GroupCmd::Create { name, description } => {
            let name = clean_name(&name)?;
            let body = json!({ "name": name, "description": description.trim() });
            body_ok(&body)?;
            let v = c.post("/v1/admin/groups", &body).await?;
            if json {
                return print_json(&v);
            }
            crate::output::done(format!("created group {}  {}", field(&v, "id"), field(&v, "name")));
            Ok(())
        }
        GroupCmd::Update { id, name, description } => {
            let id = parse_uuid(&id, "group")?;
            if name.is_none() && description.is_none() {
                bail!("nothing to update: pass --name and/or --description");
            }
            let mut body = Map::new();
            if let Some(n) = name {
                body.insert("name".into(), json!(clean_name(&n)?));
            }
            if let Some(d) = description {
                body.insert("description".into(), json!(d.trim()));
            }
            let body = Value::Object(body);
            body_ok(&body)?;
            let v = c.call(Method::PATCH, &format!("/v1/admin/groups/{id}"), Some(&body)).await?;
            if json {
                return print_json(&v);
            }
            crate::output::done(format!("updated group {}  {}", field(&v, "id"), field(&v, "name")));
            Ok(())
        }
        GroupCmd::Delete { id, yes } => {
            let id = parse_uuid(&id, "group")?;
            if !yes {
                bail!("deleting a group also deletes its grants; pass --yes to confirm");
            }
            let v = c.delete(&format!("/v1/admin/groups/{id}"), None).await?;
            if json {
                return print_json(&v);
            }
            crate::output::done(format!("deleted group {id}"));
            Ok(())
        }
        GroupCmd::Members { id, user, clear, yes } => {
            let id = parse_uuid(&id, "group")?;
            if !yes {
                bail!("this replaces the entire membership; pass --yes to confirm");
            }
            let mut seen = HashSet::new();
            let mut ids = Vec::new();
            for u in &user {
                let u = parse_uuid(u, "user")?;
                if seen.insert(u) {
                    ids.push(u);
                }
            }
            if ids.is_empty() && !clear {
                bail!("no members given: pass --user UUID (repeatable) or --clear");
            }
            let body = json!({ "user_ids": ids.iter().map(Uuid::to_string).collect::<Vec<_>>() });
            body_ok(&body)?;
            let v = c.call(Method::PUT, &format!("/v1/admin/groups/{id}/members"), Some(&body)).await?;
            if json {
                return print_json(&v);
            }
            println!("members of {}: {}", field(&v, "id"), field(&v, "members"));
            Ok(())
        }
    }
}

pub async fn run_grant(c: &Client, a: GrantArgs, json: bool) -> anyhow::Result<()> {
    match a.command {
        GrantCmd::List { resource_type, resource } => {
            let rid = parse_uuid(&resource, "resource")?;
            let path = format!("/v1/grants?resource_type={}&resource_id={rid}", enc(resource_type.as_str()));
            let v = c.get(&path).await?;
            if json {
                return print_json(&v);
            }
            let d = rows(&v);
            if d.is_empty() {
                crate::output::done("no grants");
                return Ok(());
            }
            for g in d {
                println!(
                    "{}  {}:{}  {} {}  {}",
                    field(g, "id"),
                    field(g, "principal_type"),
                    field(g, "principal_name"),
                    field(g, "permission"),
                    field(g, "principal_id"),
                    field(g, "created_at"),
                );
            }
            Ok(())
        }
        GrantCmd::Create { resource_type, resource, principal_type, principal, permission } => {
            let rid = parse_uuid(&resource, "resource")?;
            let pid = parse_uuid(&principal, "principal")?;
            if resource_type.as_str() == "kb" && !matches!(permission, Permission::Read) {
                bail!("knowledge base grants are read-only");
            }
            let body = json!({
                "resource_type": resource_type.as_str(),
                "resource_id": rid.to_string(),
                "principal_type": principal_type.as_str(),
                "principal_id": pid.to_string(),
                "permission": permission.as_str(),
            });
            body_ok(&body)?;
            let v = c.post("/v1/grants", &body).await?;
            if json {
                return print_json(&v);
            }
            println!(
                "granted {} {} {} on {} {}",
                field(&v, "principal_type"),
                field(&v, "principal_name"),
                field(&v, "permission"),
                field(&v, "resource_type"),
                field(&v, "resource_id"),
            );
            Ok(())
        }
        GrantCmd::Delete { id, yes } => {
            let id = parse_uuid(&id, "grant")?;
            if !yes {
                bail!("pass --yes to confirm deleting this grant");
            }
            let v = c.delete(&format!("/v1/grants/{id}"), None).await?;
            if json {
                return print_json(&v);
            }
            crate::output::done(format!("deleted grant {id}"));
            Ok(())
        }
    }
}

fn print_share(v: &Value) -> anyhow::Result<()> {
    let s = v.get("share").unwrap_or(&Value::Null);
    println!("conversation {}  {}", field(s, "conversation_id"), esc_opt(s.get("title").and_then(Value::as_str)));
    println!("url: {}", field(s, "url"));
    crate::output::done(format!("created: {}  updated: {}", field(s, "created_at"), field(s, "updated_at")));
    Ok(())
}

pub async fn run_share(c: &Client, a: ShareArgs, json: bool) -> anyhow::Result<()> {
    match a.command {
        ShareCmd::List => {
            let v = c.get("/v1/shares").await?;
            if json {
                return print_json(&v);
            }
            let d = rows(&v);
            if d.is_empty() {
                crate::output::done("no share links");
                return Ok(());
            }
            for s in d {
                println!(
                    "{}  {}  {}  updated {}",
                    field(s, "conversation_id"),
                    esc_opt(s.get("title").and_then(Value::as_str)),
                    field(s, "url"),
                    field(s, "updated_at"),
                );
            }
            Ok(())
        }
        ShareCmd::Get { conversation } => {
            let id = parse_uuid(&conversation, "conversation")?;
            let v = c.get(&format!("/v1/conversations/{id}/share")).await?;
            if json {
                return print_json(&v);
            }
            print_share(&v)
        }
        ShareCmd::Create { conversation, yes } => {
            let id = parse_uuid(&conversation, "conversation")?;
            if !yes {
                bail!(
                    "creating a share publishes a readable snapshot to anyone who can reach the server with the link; \
                     it also refreshes an existing snapshot, and later chat is not included automatically. Pass --yes to confirm"
                );
            }
            let v = c.post(&format!("/v1/conversations/{id}/share"), &json!({})).await?;
            if json {
                return print_json(&v);
            }
            print_share(&v)
        }
        ShareCmd::Revoke { conversation, yes } => {
            let id = parse_uuid(&conversation, "conversation")?;
            if !yes {
                bail!("revoking a share link makes it stop working; pass --yes to confirm");
            }
            let v = c.delete(&format!("/v1/conversations/{id}/share"), None).await?;
            if json {
                return print_json(&v);
            }
            crate::output::done(format!("revoked share for conversation {id}"));
            Ok(())
        }
    }
}

pub async fn run_audit(c: &Client, a: AuditArgs, json: bool) -> anyhow::Result<()> {
    match a.command {
        AuditCmd::List { limit } => {
            if !(1..=500).contains(&limit) {
                bail!("--limit must be between 1 and 500");
            }
            let v = c.get(&format!("/v1/admin/audit?limit={limit}")).await?;
            if json {
                return print_json(&v);
            }
            let d = rows(&v);
            if d.is_empty() {
                crate::output::done("no audit entries");
                return Ok(());
            }
            for e in d {
                println!(
                    "{}  {}  {}  actor={}  target={}",
                    field(e, "id"),
                    field(e, "time"),
                    field(e, "action"),
                    field(e, "actor"),
                    field(e, "target"),
                );
                if let Some(details) = e.get("details") {
                    println!("  details: {}", human(details));
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct T {
        #[command(subcommand)]
        cmd: C,
    }

    #[derive(Subcommand)]
    enum C {
        Group(GroupArgs),
        Grant(GrantArgs),
        Share(ShareArgs),
        Audit(AuditArgs),
    }

    fn p(args: &[&str]) -> T {
        T::try_parse_from(args).unwrap()
    }

    #[test]
    fn group_list_defaults_and_all() {
        match p(&["t", "group", "list"]).cmd {
            C::Group(GroupArgs { command: GroupCmd::List { all } }) => assert!(!all),
            _ => panic!(),
        }
        match p(&["t", "group", "list", "--all"]).cmd {
            C::Group(GroupArgs { command: GroupCmd::List { all } }) => assert!(all),
            _ => panic!(),
        }
    }

    #[test]
    fn group_create_fields() {
        match p(&["t", "group", "create", "--name", "eng", "--description", "d"]).cmd {
            C::Group(GroupArgs { command: GroupCmd::Create { name, description } }) => {
                assert_eq!(name, "eng");
                assert_eq!(description, "d");
            }
            _ => panic!(),
        }
    }

    #[test]
    fn group_update_optional_fields() {
        match p(&["t", "group", "update", "abc", "--description", ""]).cmd {
            C::Group(GroupArgs { command: GroupCmd::Update { id, name, description } }) => {
                assert_eq!(id, "abc");
                assert!(name.is_none());
                assert_eq!(description.as_deref(), Some(""));
            }
            _ => panic!(),
        }
    }

    #[test]
    fn group_members_clear_conflicts_with_user() {
        assert!(T::try_parse_from(["t", "group", "members", "g", "--clear", "--user", "u"]).is_err());
        match p(&["t", "group", "members", "g", "--clear", "--yes"]).cmd {
            C::Group(GroupArgs { command: GroupCmd::Members { user, clear, yes, .. } }) => {
                assert!(user.is_empty());
                assert!(clear);
                assert!(yes);
            }
            _ => panic!(),
        }
    }

    #[test]
    fn group_members_repeated_user() {
        match p(&["t", "group", "members", "g", "--user", "a", "--user", "b", "--yes"]).cmd {
            C::Group(GroupArgs { command: GroupCmd::Members { user, clear, .. } }) => {
                assert_eq!(user, vec!["a", "b"]);
                assert!(!clear);
            }
            _ => panic!(),
        }
    }

    #[test]
    fn group_delete_yes() {
        match p(&["t", "group", "delete", "g", "--yes"]).cmd {
            C::Group(GroupArgs { command: GroupCmd::Delete { yes, .. } }) => assert!(yes),
            _ => panic!(),
        }
    }

    #[test]
    fn grant_all_enums() {
        for (rt, want) in [("preset", "preset"), ("prompt", "prompt"), ("kb", "kb")] {
            match p(&["t", "grant", "list", "--resource-type", rt, "--resource", "r"]).cmd {
                C::Grant(GrantArgs { command: GrantCmd::List { resource_type, .. } }) => assert_eq!(resource_type.as_str(), want),
                _ => panic!(),
            }
        }
        for (pt, want) in [("user", "user"), ("group", "group")] {
            match p(&["t", "grant", "create", "--resource-type", "preset", "--resource", "r", "--principal-type", pt, "--principal", "p"]).cmd {
                C::Grant(GrantArgs { command: GrantCmd::Create { principal_type, .. } }) => assert_eq!(principal_type.as_str(), want),
                _ => panic!(),
            }
        }
        for (perm, want) in [("read", "read"), ("write", "write")] {
            match p(&["t", "grant", "create", "--resource-type", "preset", "--resource", "r", "--principal-type", "user", "--principal", "p", "--permission", perm]).cmd {
                C::Grant(GrantArgs { command: GrantCmd::Create { permission, .. } }) => assert_eq!(permission.as_str(), want),
                _ => panic!(),
            }
        }
    }

    #[test]
    fn grant_permission_defaults_read() {
        match p(&["t", "grant", "create", "--resource-type", "kb", "--resource", "r", "--principal-type", "group", "--principal", "p"]).cmd {
            C::Grant(GrantArgs { command: GrantCmd::Create { permission, .. } }) => assert_eq!(permission.as_str(), "read"),
            _ => panic!(),
        }
    }

    #[test]
    fn grant_delete_yes() {
        match p(&["t", "grant", "delete", "g", "--yes"]).cmd {
            C::Grant(GrantArgs { command: GrantCmd::Delete { yes, .. } }) => assert!(yes),
            _ => panic!(),
        }
    }

    #[test]
    fn share_commands() {
        match p(&["t", "share", "list"]).cmd {
            C::Share(ShareArgs { command: ShareCmd::List }) => {}
            _ => panic!(),
        }
        match p(&["t", "share", "create", "c", "--yes"]).cmd {
            C::Share(ShareArgs { command: ShareCmd::Create { yes, .. } }) => assert!(yes),
            _ => panic!(),
        }
        match p(&["t", "share", "revoke", "c", "--yes"]).cmd {
            C::Share(ShareArgs { command: ShareCmd::Revoke { yes, .. } }) => assert!(yes),
            _ => panic!(),
        }
    }

    #[test]
    fn audit_limit_default_and_bounds() {
        match p(&["t", "audit", "list"]).cmd {
            C::Audit(AuditArgs { command: AuditCmd::List { limit } }) => assert_eq!(limit, 100),
            _ => panic!(),
        }
        match p(&["t", "audit", "list", "--limit", "500"]).cmd {
            C::Audit(AuditArgs { command: AuditCmd::List { limit } }) => assert_eq!(limit, 500),
            _ => panic!(),
        }
        assert!(T::try_parse_from(["t", "audit", "list", "--limit", "0"]).is_ok());
        assert!(T::try_parse_from(["t", "audit", "list", "--limit", "501"]).is_ok());
    }

    #[test]
    fn name_bounds() {
        assert!(clean_name("  ").is_err());
        assert!(clean_name(&"x".repeat(200)).is_ok());
        assert!(clean_name(&"x".repeat(201)).is_err());
        assert_eq!(clean_name("  eng  ").unwrap(), "eng");
    }

    #[test]
    fn body_bound() {
        let big = json!({ "description": "x".repeat(MAX_BODY) });
        assert!(body_ok(&big).is_err());
        assert!(body_ok(&json!({ "name": "a" })).is_ok());
    }

    #[test]
    fn uuid_parsing() {
        let id = Uuid::nil();
        assert_eq!(parse_uuid(&id.to_string(), "group").unwrap(), id);
        assert!(parse_uuid("nope", "group").is_err());
    }

    #[test]
    fn encoded_query() {
        assert_eq!(enc("preset"), "preset");
        assert_eq!(enc("a b&c"), "a%20b%26c");
    }

    #[test]
    fn escaping_keeps_newline_tab() {
        assert_eq!(esc("a\nb\tc\rd\u{1}\u{85}"), "a\nb\tc\\rd\\u{1}\\u{85}");
        assert_eq!(esc_opt(None), "");
    }

    #[test]
    fn human_escapes_keys_and_values() {
        let v = json!({ "k\u{1}": "v\u{2}" });
        assert_eq!(human(&v), "{k\\u{1}=v\\u{2}}");
        assert_eq!(human(&json!([])), "[]");
    }
}

