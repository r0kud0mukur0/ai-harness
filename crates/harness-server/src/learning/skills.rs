//! Skill store with a content-addressed, append-only ledger.
//!
//! A skill is a markdown procedure (the agentskills.io / Hermes `SKILL.md`
//! format: YAML frontmatter with `name` and `description`, then the body).
//! Every change writes a `skill_ledger` row whose `before_hash`/`after_hash`
//! point at JSON snapshots in `blobs`, so any change can be rolled back.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::FromRow;
use uuid::Uuid;

use crate::db::{Tx, new_id};

pub const MAX_BODY_CHARS: usize = 40_000;
pub const MAX_DESCRIPTION_CHARS: usize = 1024;
pub const MAX_FILE_BYTES: usize = 256 * 1024;
pub const MAX_FILES: usize = 50;

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct Skill {
    pub id: Uuid,
    pub name: String,
    pub category: String,
    pub description: String,
    pub triggers: Vec<String>,
    pub body: String,
    pub version: i32,
    pub state: String,
    pub pinned: bool,
    pub locked: bool,
    pub origin: String,
    pub license: Option<String>,
    pub metadata: Value,
    pub tainted: bool,
    pub source_conversation_id: Option<Uuid>,
    pub use_count: i32,
    pub last_used_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const COLS: &str = "id, name, category, description, triggers, body, version, state, pinned, locked, origin, license, \
                    metadata, tainted, source_conversation_id, use_count, last_used_at, created_at, updated_at";

/// The content of a skill at one point in time (what the ledger snapshots).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Snapshot {
    pub name: String,
    pub category: String,
    pub description: String,
    pub triggers: Vec<String>,
    pub body: String,
    #[serde(default)]
    pub license: Option<String>,
    #[serde(default)]
    pub metadata: Value,
    /// path -> blob sha256
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    #[serde(default)]
    pub state: String,
}

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct LedgerEntry {
    pub id: Uuid,
    pub skill_id: Option<Uuid>,
    pub skill_name: String,
    pub version: i32,
    pub actor: String,
    pub action: String,
    pub before_hash: Option<String>,
    pub after_hash: Option<String>,
    pub evidence: Value,
    pub created_at: DateTime<Utc>,
}

pub fn sha256_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

/// Hermes's rule: `^[a-z0-9][a-z0-9._-]*$`, at most 64 characters.
pub fn valid_name(n: &str) -> bool {
    let b = n.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(*c, b'-' | b'_' | b'.'))
}

/// Turn any title into a valid name ("Deploy to VM!" -> "deploy-to-vm").
pub fn slugify(s: &str) -> String {
    let mut out = String::new();
    for c in s.trim().to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let out = out.trim_matches('-').to_string();
    out.chars().take(64).collect::<String>().trim_end_matches('-').to_string()
}

/// Supporting files live under references/, templates/, scripts/ or assets/ (Hermes's layout).
pub fn valid_file_path(p: &str) -> bool {
    let top = p.split('/').next().unwrap_or("");
    matches!(top, "references" | "templates" | "scripts" | "assets")
        && p.contains('/')
        && !p.is_empty()
        && p.len() <= 256
        && !p.starts_with('/')
        && !p.contains('\\')
        && !p.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..")
        && p != "SKILL.md"
}

// ---------- blobs ----------

pub async fn put_blob(tx: &mut Tx, owner: Uuid, content: &str) -> sqlx::Result<String> {
    let h = sha256_hex(content);
    sqlx::query("INSERT INTO blobs (owner_id, sha256, content) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING")
        .bind(owner)
        .bind(&h)
        .bind(content)
        .execute(&mut **tx)
        .await?;
    Ok(h)
}

pub async fn get_blob(tx: &mut Tx, hash: &str) -> sqlx::Result<String> {
    sqlx::query_scalar("SELECT content FROM blobs WHERE sha256 = $1").bind(hash).fetch_one(&mut **tx).await
}

// ---------- reads ----------

pub async fn list(tx: &mut Tx, include_archived: bool) -> sqlx::Result<Vec<Skill>> {
    sqlx::query_as(&format!(
        "SELECT {COLS} FROM skills WHERE $1 OR state <> 'archived' ORDER BY category, name"
    ))
    .bind(include_archived)
    .fetch_all(&mut **tx)
    .await
}

pub async fn get_by_name(tx: &mut Tx, name: &str) -> sqlx::Result<Option<Skill>> {
    sqlx::query_as(&format!("SELECT {COLS} FROM skills WHERE name = $1")).bind(name).fetch_optional(&mut **tx).await
}

pub async fn files(tx: &mut Tx, skill_id: Uuid) -> sqlx::Result<BTreeMap<String, String>> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT path, sha256 FROM skill_files WHERE skill_id = $1 ORDER BY path")
            .bind(skill_id)
            .fetch_all(&mut **tx)
            .await?;
    Ok(rows.into_iter().collect())
}

pub async fn read_file(tx: &mut Tx, skill_id: Uuid, path: &str) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(
        "SELECT b.content FROM skill_files f JOIN blobs b ON b.owner_id = f.owner_id AND b.sha256 = f.sha256
         WHERE f.skill_id = $1 AND f.path = $2",
    )
    .bind(skill_id)
    .bind(path)
    .fetch_optional(&mut **tx)
    .await
}

/// Skills ranked by relevance to `query` (active and stale; never archived).
pub async fn ranked(tx: &mut Tx, query: &str, limit: i64, conversation: Uuid) -> sqlx::Result<Vec<(Skill, f32)>> {
    let terms: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() >= 3)
        .take(40)
        .map(str::to_lowercase)
        .collect();
    let q = terms.join(" or ");
    let rows: Vec<(Uuid, f32)> = sqlx::query_as(
        "SELECT s.id, ts_rank(s.search, websearch_to_tsquery('english', $1)) AS r FROM skills s
         JOIN conversations c ON c.id=$3 AND c.deleted_at IS NULL
         LEFT JOIN integration_scopes scope ON scope.kind='skill' AND scope.resource_id=s.id
         WHERE s.state <> 'archived' AND (COALESCE(scope.all_projects,true) OR c.project_id=ANY(scope.project_ids))
         ORDER BY r DESC, s.pinned DESC, s.use_count DESC, s.name LIMIT $2",
    )
    .bind(&q)
    .bind(limit)
    .bind(conversation)
    .fetch_all(&mut **tx)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for (id, r) in rows {
        let s: Skill = sqlx::query_as(&format!("SELECT {COLS} FROM skills WHERE id = $1")).bind(id).fetch_one(&mut **tx).await?;
        out.push((s, r));
    }
    Ok(out)
}

/// Does a trigger phrase of `s` appear in `text` (case-insensitive)?
pub fn trigger_hit(s: &Skill, text: &str) -> bool {
    let t = text.to_lowercase();
    s.triggers.iter().any(|tr| {
        let tr = tr.trim().to_lowercase();
        tr.len() >= 3 && t.contains(&tr)
    })
}

pub async fn mark_used(tx: &mut Tx, ids: &[Uuid]) -> sqlx::Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "UPDATE skills SET use_count = use_count + 1, last_used_at = now(),
                state = CASE WHEN state = 'stale' THEN 'active' ELSE state END WHERE id = ANY($1)",
    )
    .bind(ids)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn ledger(tx: &mut Tx, name: Option<&str>, limit: i64) -> sqlx::Result<Vec<LedgerEntry>> {
    sqlx::query_as(
        "SELECT id, skill_id, skill_name, version, actor, action, before_hash, after_hash, evidence, created_at
         FROM skill_ledger WHERE ($1::text IS NULL OR skill_name = $1) ORDER BY created_at DESC, id DESC LIMIT $2",
    )
    .bind(name)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await
}

pub async fn ledger_entry(tx: &mut Tx, id: Uuid) -> sqlx::Result<LedgerEntry> {
    sqlx::query_as(
        "SELECT id, skill_id, skill_name, version, actor, action, before_hash, after_hash, evidence, created_at
         FROM skill_ledger WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&mut **tx)
    .await
}

// ---------- snapshots ----------

pub async fn snapshot_of(tx: &mut Tx, s: &Skill) -> sqlx::Result<Snapshot> {
    Ok(Snapshot {
        name: s.name.clone(),
        category: s.category.clone(),
        description: s.description.clone(),
        triggers: s.triggers.clone(),
        body: s.body.clone(),
        license: s.license.clone(),
        metadata: s.metadata.clone(),
        files: files(tx, s.id).await?,
        state: s.state.clone(),
    })
}

pub async fn store_snapshot(tx: &mut Tx, owner: Uuid, snap: &Snapshot) -> sqlx::Result<String> {
    put_blob(tx, owner, &serde_json::to_string(snap).expect("snapshot serialises")).await
}

/// Store the skill's current snapshot and return its hash.
pub async fn snapshot_hash(tx: &mut Tx, owner: Uuid, s: &Skill) -> sqlx::Result<String> {
    let snap = snapshot_of(tx, s).await?;
    store_snapshot(tx, owner, &snap).await
}

pub async fn load_snapshot(tx: &mut Tx, hash: &str) -> anyhow::Result<Snapshot> {
    Ok(serde_json::from_str(&get_blob(tx, hash).await?)?)
}

// ---------- writes ----------

#[derive(Debug, Clone)]
pub struct Actor {
    /// user | agent | review | curator | import
    pub kind: &'static str,
    pub evidence: Value,
}

impl Actor {
    pub fn user() -> Self {
        Self { kind: "user", evidence: json!({}) }
    }
}

async fn append_ledger(
    tx: &mut Tx,
    owner: Uuid,
    skill_id: Option<Uuid>,
    name: &str,
    version: i32,
    actor: &Actor,
    action: &str,
    before: Option<&str>,
    after: Option<&str>,
) -> sqlx::Result<Uuid> {
    let id = new_id();
    sqlx::query(
        "INSERT INTO skill_ledger (id, owner_id, skill_id, skill_name, version, actor, action, before_hash, after_hash, evidence)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
    )
    .bind(id)
    .bind(owner)
    .bind(skill_id)
    .bind(name)
    .bind(version)
    .bind(actor.kind)
    .bind(action)
    .bind(before)
    .bind(after)
    .bind(&actor.evidence)
    .execute(&mut **tx)
    .await?;
    Ok(id)
}

/// Make the skill named `snap.name` look exactly like `snap` (creating it if needed).
/// Returns the skill and the ledger id. `origin`/`tainted` apply when it is created.
pub async fn apply_snapshot(
    tx: &mut Tx,
    owner: Uuid,
    snap: &Snapshot,
    actor: &Actor,
    action: &str,
    origin: &str,
    tainted: bool,
    conversation_id: Option<Uuid>,
) -> anyhow::Result<(Skill, Uuid)> {
    let existing = get_by_name(tx, &snap.name).await?;
    let before = match &existing {
        Some(s) => Some(snapshot_hash(tx, owner, s).await?),
        None => None,
    };
    let state = if snap.state.is_empty() { "active" } else { snap.state.as_str() };
    let skill: Skill = match &existing {
        Some(s) => {
            sqlx::query_as(&format!(
                "UPDATE skills SET category = $2, description = $3, triggers = $4, body = $5, license = $6, metadata = $7,
                        state = $8, version = version + 1, updated_at = now(), tainted = tainted OR $9
                 WHERE id = $1 RETURNING {COLS}"
            ))
            .bind(s.id)
            .bind(&snap.category)
            .bind(&snap.description)
            .bind(&snap.triggers)
            .bind(&snap.body)
            .bind(&snap.license)
            .bind(if snap.metadata.is_null() { json!({}) } else { snap.metadata.clone() })
            .bind(state)
            .bind(tainted)
            .fetch_one(&mut **tx)
            .await?
        }
        None => {
            sqlx::query_as(&format!(
                "INSERT INTO skills (id, owner_id, name, category, description, triggers, body, license, metadata, state,
                                     origin, tainted, source_conversation_id)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13) RETURNING {COLS}"
            ))
            .bind(new_id())
            .bind(owner)
            .bind(&snap.name)
            .bind(&snap.category)
            .bind(&snap.description)
            .bind(&snap.triggers)
            .bind(&snap.body)
            .bind(&snap.license)
            .bind(if snap.metadata.is_null() { json!({}) } else { snap.metadata.clone() })
            .bind(state)
            .bind(origin)
            .bind(tainted)
            .bind(conversation_id)
            .fetch_one(&mut **tx)
            .await?
        }
    };
    // Files: make the set equal to snap.files (blobs must already exist).
    let current = files(tx, skill.id).await?;
    for p in current.keys().filter(|p| !snap.files.contains_key(*p)) {
        sqlx::query("DELETE FROM skill_files WHERE skill_id = $1 AND path = $2").bind(skill.id).bind(p).execute(&mut **tx).await?;
    }
    for (p, h) in &snap.files {
        if current.get(p) == Some(h) {
            continue;
        }
        let size: i32 = sqlx::query_scalar("SELECT length(content) FROM blobs WHERE sha256 = $1").bind(h).fetch_one(&mut **tx).await?;
        sqlx::query(
            "INSERT INTO skill_files (owner_id, skill_id, path, sha256, size) VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (skill_id, path) DO UPDATE SET sha256 = EXCLUDED.sha256, size = EXCLUDED.size",
        )
        .bind(owner)
        .bind(skill.id)
        .bind(p)
        .bind(h)
        .bind(size)
        .execute(&mut **tx)
        .await?;
    }
    let after = snapshot_hash(tx, owner, &skill).await?;
    let lid = append_ledger(tx, owner, Some(skill.id), &skill.name, skill.version, actor, action, before.as_deref(), Some(&after)).await?;
    Ok((skill, lid))
}

/// Delete a skill entirely (the ledger keeps its last snapshot, so it can be restored).
pub async fn delete(tx: &mut Tx, owner: Uuid, s: &Skill, actor: &Actor) -> anyhow::Result<Uuid> {
    let before = snapshot_hash(tx, owner, s).await?;
    sqlx::query("DELETE FROM skills WHERE id = $1").bind(s.id).execute(&mut **tx).await?;
    Ok(append_ledger(tx, owner, Some(s.id), &s.name, s.version, actor, "delete", Some(&before), None).await?)
}

/// Flip a flag (pinned/locked) or the state, with a ledger row.
pub async fn set_flag(tx: &mut Tx, owner: Uuid, s: &Skill, actor: &Actor, action: &str) -> anyhow::Result<Skill> {
    let set = match action {
        "pin" => "pinned = TRUE",
        "unpin" => "pinned = FALSE",
        "lock" => "locked = TRUE",
        "unlock" => "locked = FALSE",
        "archive" => "state = 'archived'",
        "restore" => "state = 'active'",
        "stale" => "state = 'stale'",
        other => anyhow::bail!("unknown flag action {other}"),
    };
    let before = snapshot_hash(tx, owner, s).await?;
    // Lifecycle moves are not activity: they must not reset the curator's clock.
    let touch = if matches!(action, "stale" | "archive" | "restore") { "" } else { ", updated_at = now()" };
    let skill: Skill = sqlx::query_as(&format!("UPDATE skills SET {set}{touch} WHERE id = $1 RETURNING {COLS}"))
        .bind(s.id)
        .fetch_one(&mut **tx)
        .await?;
    let after = snapshot_hash(tx, owner, &skill).await?;
    append_ledger(tx, owner, Some(skill.id), &skill.name, skill.version, actor, action, Some(&before), Some(&after)).await?;
    Ok(skill)
}

/// Undo one ledger entry: put the skill back the way it was before that change
/// (deleting it if the change created it). Returns the skill as it now is.
pub async fn rollback(tx: &mut Tx, owner: Uuid, entry_id: Uuid, actor: &Actor) -> anyhow::Result<Option<Skill>> {
    let e = ledger_entry(tx, entry_id).await?;
    let mut actor = actor.clone();
    if let Value::Object(o) = &mut actor.evidence {
        o.insert("rolled_back".into(), json!(entry_id));
    }
    match &e.before_hash {
        Some(h) => {
            let snap = load_snapshot(tx, h).await?;
            let (s, _) = apply_snapshot(tx, owner, &snap, &actor, "rollback", "user", false, None).await?;
            Ok(Some(s))
        }
        None => {
            // The change created the skill: rolling back removes it.
            if let Some(s) = get_by_name(tx, &e.skill_name).await? {
                let before = snapshot_hash(tx, owner, &s).await?;
                sqlx::query("DELETE FROM skills WHERE id = $1").bind(s.id).execute(&mut **tx).await?;
                append_ledger(tx, owner, Some(s.id), &s.name, s.version, &actor, "rollback", Some(&before), None).await?;
            }
            Ok(None)
        }
    }
}

// ---------- SKILL.md ----------

/// Parsed `SKILL.md`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SkillDoc {
    pub name: Option<String>,
    pub description: Option<String>,
    pub category: Option<String>,
    pub triggers: Vec<String>,
    pub license: Option<String>,
    /// Every other frontmatter key, as raw strings (or lists of strings).
    pub extra: serde_json::Map<String, Value>,
    pub body: String,
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2 && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\''))) {
        s[1..s.len() - 1].replace("\\\"", "\"").replace("''", "'")
    } else {
        s.to_string()
    }
}

fn inline_list(s: &str) -> Option<Vec<String>> {
    let s = s.trim();
    let inner = s.strip_prefix('[')?.strip_suffix(']')?;
    Some(inner.split(',').map(unquote).filter(|x| !x.is_empty()).collect())
}

/// Parse frontmatter (a forgiving YAML subset: scalars, inline and block lists,
/// one level of nested maps flattened as `parent.key`) and the markdown body.
pub fn parse_skill_md(text: &str) -> SkillDoc {
    let text = text.trim_start_matches('\u{feff}');
    let mut doc = SkillDoc::default();
    let rest = match text.strip_prefix("---") {
        Some(r) if r.starts_with('\n') || r.starts_with("\r\n") => r,
        _ => {
            doc.body = text.trim().to_string();
            return doc;
        }
    };
    let Some(end) = rest.find("\n---") else {
        doc.body = text.trim().to_string();
        return doc;
    };
    let front = &rest[..end];
    let after = &rest[end + 4..];
    doc.body = after.trim_start_matches(['-']).trim_start_matches(['\r', '\n']).trim().to_string();

    let mut map: Vec<(String, Value)> = Vec::new();
    let mut parent: Option<String> = None;
    let mut list_key: Option<String> = None;
    for raw in front.lines() {
        let line = raw.trim_end();
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        let t = line.trim_start();
        if let Some(item) = t.strip_prefix("- ") {
            if let Some(k) = &list_key {
                if let Some((_, Value::Array(a))) = map.iter_mut().rev().find(|(kk, _)| kk == k) {
                    a.push(Value::String(unquote(item)));
                }
            }
            continue;
        }
        let Some((k, v)) = t.split_once(':') else { continue };
        let k = k.trim().to_string();
        let v = v.trim();
        if indent == 0 {
            parent = None;
        }
        let key = match (&parent, indent > 0) {
            (Some(p), true) => format!("{p}.{k}"),
            _ => k.clone(),
        };
        if v.is_empty() {
            // Either a nested map or a block list follows.
            if indent == 0 {
                parent = Some(k.clone());
            }
            map.push((key.clone(), Value::Array(vec![])));
            list_key = Some(key);
        } else if let Some(l) = inline_list(v) {
            map.push((key, json!(l)));
            list_key = None;
        } else {
            map.push((key, Value::String(unquote(v))));
            list_key = None;
        }
    }
    for (k, v) in map {
        // Empty arrays left behind by nested-map parents carry nothing.
        if v.as_array().is_some_and(|a| a.is_empty()) {
            continue;
        }
        let last = k.rsplit('.').next().unwrap_or(&k).to_string();
        let as_list = |v: &Value| -> Vec<String> {
            match v {
                Value::Array(a) => a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect(),
                Value::String(s) => s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect(),
                _ => vec![],
            }
        };
        match (k.as_str(), last.as_str()) {
            ("name", _) => doc.name = v.as_str().map(str::to_string),
            ("description", _) => doc.description = v.as_str().map(str::to_string),
            ("category", _) => doc.category = v.as_str().map(str::to_string),
            ("license", _) => doc.license = v.as_str().map(str::to_string),
            (_, "triggers" | "tags") => {
                for t in as_list(&v) {
                    if !doc.triggers.contains(&t) {
                        doc.triggers.push(t);
                    }
                }
                doc.extra.insert(k, v);
            }
            _ => {
                doc.extra.insert(k, v);
            }
        }
    }
    doc
}

fn yaml_str(s: &str) -> String {
    if s.is_empty() || s.contains([':', '#', '"', '\'', '[', ']', '{', '}', ',', '\n']) || s.starts_with([' ', '-', '*', '&', '!', '|', '>', '%', '@']) {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', " "))
    } else {
        s.to_string()
    }
}

/// Render a skill back to `SKILL.md`.
pub fn render_skill_md(s: &Snapshot) -> String {
    let mut f = format!("---\nname: {}\ndescription: {}\n", s.name, yaml_str(&s.description));
    if !s.category.is_empty() && s.category != "general" {
        f.push_str(&format!("category: {}\n", yaml_str(&s.category)));
    }
    if !s.triggers.is_empty() {
        f.push_str(&format!("triggers: [{}]\n", s.triggers.iter().map(|t| yaml_str(t)).collect::<Vec<_>>().join(", ")));
    }
    if let Some(l) = &s.license {
        f.push_str(&format!("license: {}\n", yaml_str(l)));
    }
    f.push_str("---\n\n");
    f.push_str(s.body.trim());
    f.push('\n');
    f
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(valid_name("deploy-to-vm") && valid_name("a1"));
        assert!(valid_name("a_b.c"));
        assert!(!valid_name("Deploy") && !valid_name("-x") && !valid_name("a b") && !valid_name(""));
        assert_eq!(slugify("Deploy to VM!"), "deploy-to-vm");
        assert!(valid_file_path("references/api.md"));
        assert!(!valid_file_path("notes.md") && !valid_file_path("references/../x"));
        assert!(!valid_file_path("../x") && !valid_file_path("/etc/passwd") && !valid_file_path("a//b") && !valid_file_path("SKILL.md"));
    }

    #[test]
    fn parses_hermes_style_frontmatter() {
        let md = "---\nname: arxiv\ndescription: \"Search arXiv: papers\"\nversion: 1.0.0\nlicense: MIT\nmetadata:\n  hermes:\n    tags: [research, papers]\n  author: x\nplatforms:\n  - linux\n  - macos\n---\n\n# arXiv\n\nSteps.\n";
        let d = parse_skill_md(md);
        assert_eq!(d.name.as_deref(), Some("arxiv"));
        assert_eq!(d.description.as_deref(), Some("Search arXiv: papers"));
        assert_eq!(d.license.as_deref(), Some("MIT"));
        assert_eq!(d.body, "# arXiv\n\nSteps.");
        assert_eq!(d.extra["platforms"], json!(["linux", "macos"]));
        assert_eq!(d.extra["version"], json!("1.0.0"));
    }

    #[test]
    fn round_trips() {
        let s = Snapshot {
            name: "make-tea".into(),
            category: "home".into(),
            description: "How to make tea: properly".into(),
            triggers: vec!["tea".into(), "brew".into()],
            body: "1. Boil water.".into(),
            license: Some("MIT".into()),
            ..Default::default()
        };
        let d = parse_skill_md(&render_skill_md(&s));
        assert_eq!(d.name.as_deref(), Some("make-tea"));
        assert_eq!(d.description.as_deref(), Some("How to make tea: properly"));
        assert_eq!(d.category.as_deref(), Some("home"));
        assert_eq!(d.triggers, vec!["tea", "brew"]);
        assert_eq!(d.body, "1. Boil water.");
    }
}
