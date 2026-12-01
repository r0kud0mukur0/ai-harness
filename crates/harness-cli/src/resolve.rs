//! Turn what people type (a full id, a unique id prefix or suffix, or a name)
//! into the id the API needs.

use serde_json::Value;

use crate::client::Client;
use crate::output;

/// Where a list of things lives and which fields identify each one.
pub struct Source<'a> {
    /// What to call one item in messages ("chat", "automation").
    pub what: &'a str,
    /// GET path of the list.
    pub path: &'a str,
    /// Keys that may hold the array, tried in order ("data", "servers").
    pub list_keys: &'a [&'a str],
    pub id_key: &'a str,
    /// Human names to match (exact, then unique prefix; case-insensitive).
    pub name_keys: &'a [&'a str],
}

fn rows<'v>(v: &'v Value, keys: &[&str]) -> Vec<&'v Value> {
    if let Some(a) = v.as_array() {
        return a.iter().collect();
    }
    keys.iter().find_map(|k| v[*k].as_array()).map(|a| a.iter().collect()).unwrap_or_default()
}

/// Pure matching, separate from the network for tests.
pub fn pick(items: &[&Value], src: &Source<'_>, input: &str) -> anyhow::Result<String> {
    let input = input.trim();
    let id_of = |r: &Value| r[src.id_key].as_str().map(str::to_string).or_else(|| r[src.id_key].as_i64().map(|n| n.to_string()));
    if items.iter().any(|r| id_of(r).as_deref() == Some(input)) {
        return Ok(input.to_string());
    }
    let lower = input.to_lowercase();
    let name_eq: Vec<String> = items
        .iter()
        .filter(|r| src.name_keys.iter().any(|k| r[*k].as_str().is_some_and(|n| n.to_lowercase() == lower)))
        .filter_map(|r| id_of(r))
        .collect();
    if name_eq.len() == 1 {
        return Ok(name_eq[0].clone());
    }
    let by_id: Vec<String> = items
        .iter()
        .filter_map(|r| id_of(r))
        .filter(|i| input.len() >= 4 && (i.starts_with(input) || i.ends_with(input)))
        .collect();
    let by_name: Vec<String> = items
        .iter()
        .filter(|r| src.name_keys.iter().any(|k| r[*k].as_str().is_some_and(|n| n.to_lowercase().starts_with(&lower))))
        .filter_map(|r| id_of(r))
        .collect();
    let mut hits = if !by_id.is_empty() { by_id } else if name_eq.len() > 1 { name_eq } else { by_name };
    hits.dedup();
    match hits.len() {
        1 => Ok(hits.remove(0)),
        0 => Err(output::not_found(format!("no {} matches {input}", src.what))),
        n => Err(output::usage(format!("{n} {}s match {input}; give more characters or the full id", src.what))),
    }
}

/// Resolve against one list endpoint.
pub async fn lookup(c: &Client, src: &Source<'_>, input: &str) -> anyhow::Result<String> {
    if uuid::Uuid::parse_str(input.trim()).is_ok() {
        return Ok(input.trim().to_string());
    }
    let v = c.get(src.path).await?;
    pick(&rows(&v, src.list_keys), src, input)
}

/// Same, returning a UUID (for modules whose commands are typed by UUID).
pub async fn uuid(c: &Client, src: &Source<'_>, input: &str) -> anyhow::Result<uuid::Uuid> {
    let id = lookup(c, src, input).await?;
    uuid::Uuid::parse_str(&id).map_err(|_| output::usage(format!("{} id {id} is not a UUID", src.what)))
}

pub const CHAT: Source<'static> = Source { what: "chat", path: "/v1/conversations?limit=200", list_keys: &["data"], id_key: "id", name_keys: &["title"] };
const ARCHIVED_CHAT: Source<'static> = Source { what: "chat", path: "/v1/conversations?limit=200&archived=true", list_keys: &["data"], id_key: "id", name_keys: &["title"] };
pub const AUTOMATION: Source<'static> = Source { what: "automation", path: "/v1/schedules", list_keys: &["data"], id_key: "id", name_keys: &["name"] };
pub const CONNECTOR: Source<'static> = Source { what: "connector", path: "/v1/mcp/servers", list_keys: &["servers", "data"], id_key: "id", name_keys: &["name"] };
pub const PROJECT: Source<'static> = Source { what: "project", path: "/v1/projects?limit=200", list_keys: &["data"], id_key: "id", name_keys: &["name"] };
pub const ARCHIVED_PROJECT: Source<'static> = Source { what: "project", path: "/v1/projects?limit=200&archived=true", list_keys: &["data"], id_key: "id", name_keys: &["name"] };
pub const DEVICE: Source<'static> = Source { what: "device", path: "/v1/auth/sessions", list_keys: &["data"], id_key: "id", name_keys: &["label"] };
pub const RUN: Source<'static> = Source { what: "active run", path: "/v1/runs", list_keys: &["data"], id_key: "run_id", name_keys: &["title"] };
pub const RULE: Source<'static> = Source { what: "rule", path: "/v1/sandbox/egress/rules", list_keys: &["mine", "global"], id_key: "id", name_keys: &["pattern"] };
pub const KNOWLEDGE: Source<'static> = Source { what: "knowledge base", path: "/v1/knowledge", list_keys: &["data"], id_key: "id", name_keys: &["name"] };

/// A chat by id, prefix, suffix or title; archived chats are searched too.
pub async fn chat(c: &Client, input: &str) -> anyhow::Result<String> {
    match lookup(c, &CHAT, input).await {
        Err(e) if output::classify(&e).0 == output::EXIT_NOT_FOUND => lookup(c, &ARCHIVED_CHAT, input).await,
        other => other,
    }
}

/// A project by id, prefix or name; archived projects are searched too.
pub async fn project(c: &Client, input: &str) -> anyhow::Result<uuid::Uuid> {
    match uuid(c, &PROJECT, input).await {
        Err(e) if output::classify(&e).0 == output::EXIT_NOT_FOUND => uuid(c, &ARCHIVED_PROJECT, input).await,
        other => other,
    }
}

/// A sandbox rule (the list has two arrays: "mine" and "global").
pub async fn rule(c: &Client, input: &str) -> anyhow::Result<String> {
    if uuid::Uuid::parse_str(input.trim()).is_ok() {
        return Ok(input.trim().to_string());
    }
    let v = c.get(RULE.path).await?;
    let all: Vec<&Value> = ["mine", "global"].iter().filter_map(|k| v[*k].as_array()).flatten().collect();
    pick(&all, &RULE, input)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ids_prefixes_and_names() {
        let list = json!([
            {"id": "0190a1b2-0000-7000-8000-00000000aaaa", "name": "Daily digest"},
            {"id": "0190a1b2-0000-7000-8000-00000000bbbb", "name": "Daily standup"},
            {"id": "0190ffff-0000-7000-8000-00000000cccc", "name": "Weekly review"},
        ]);
        let items: Vec<&Value> = list.as_array().unwrap().iter().collect();
        assert_eq!(pick(&items, &AUTOMATION, "weekly review").unwrap(), "0190ffff-0000-7000-8000-00000000cccc");
        assert_eq!(pick(&items, &AUTOMATION, "Week").unwrap(), "0190ffff-0000-7000-8000-00000000cccc");
        assert_eq!(pick(&items, &AUTOMATION, "bbbb").unwrap(), "0190a1b2-0000-7000-8000-00000000bbbb");
        let many = pick(&items, &AUTOMATION, "daily").unwrap_err();
        assert_eq!(output::classify(&many).0, output::EXIT_USAGE);
        let none = pick(&items, &AUTOMATION, "monthly").unwrap_err();
        assert_eq!(output::classify(&none).0, output::EXIT_NOT_FOUND);
    }
}
