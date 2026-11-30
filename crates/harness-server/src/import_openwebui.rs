//! `harness import-openwebui`: one-shot, re-runnable import from a database
//! restored from OpenWebUI's `pg_dump` (never the live one).
//!
//! - The source is opened read-only (`default_transaction_read_only`) and rows
//!   are read generically with `row_to_json`, so small schema drift between
//!   OpenWebUI versions does not break the import.
//! - Everything is written in ONE target transaction, switching
//!   `harness.user_id` per user so RLS still checks every row. `--dry-run`
//!   rolls that transaction back after building the full report.
//! - Every imported row keeps its OpenWebUI id in `legacy_id`; a re-run updates
//!   rows instead of duplicating them.
//! - Not imported: password hashes, OAuth session tokens, API keys, config
//!   (excluded from the dump), vectors. Skills, memories, knowledge and file
//!   metadata are kept verbatim in `legacy_imports` for later workstreams.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{Context, bail};
use chrono::{DateTime, TimeZone, Utc};
use serde::Serialize;
use serde_json::{Map, Value, json};
use sqlx::{
    PgPool, Postgres, Transaction,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use uuid::Uuid;

use crate::{db, db::new_id, workspace};

const SOURCE: &str = "openwebui";

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

/// Default rebase of OpenWebUI model ids onto the four Mac aliases.
fn default_model_map() -> HashMap<String, String> {
    [
        ("fast", "deepseek-instant"),
        ("coder", "deepseek-low"),
        ("reasoning", "deepseek-deep"),
        ("agent-coding", "deepseek-low"),
        ("agent-research", "deepseek-deep"),
    ]
    .into_iter()
    .map(|(a, b)| (a.to_string(), b.to_string()))
    .collect()
}

const ALIASES: &[&str] = &["deepseek-instant", "deepseek-low", "deepseek-deep", "deepseek-max"];
const FALLBACK_MODEL: &str = "deepseek-low";

#[derive(Default, Serialize, Clone)]
pub struct Count {
    pub source: usize,
    pub created: usize,
    pub updated: usize,
    pub skipped: usize,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub skip_reasons: BTreeMap<String, usize>,
}

impl Count {
    fn skip(&mut self, why: &str) {
        self.skipped += 1;
        *self.skip_reasons.entry(why.to_string()).or_default() += 1;
    }
    fn wrote(&mut self, created: bool) {
        if created { self.created += 1 } else { self.updated += 1 }
    }
}

#[derive(Default, Serialize)]
pub struct Report {
    pub dry_run: bool,
    pub counts: BTreeMap<&'static str, Count>,
    /// Per user: source vs Harness counts after the import (same transaction).
    pub verification: Vec<Value>,
    pub users: Vec<Value>,
    pub notes: Vec<String>,
    pub ok: bool,
}

impl Report {
    fn c(&mut self, k: &'static str) -> &mut Count {
        self.counts.entry(k).or_default()
    }
}

/// Seconds, milliseconds or nanoseconds since the epoch → timestamp.
pub fn ts(v: Option<&Value>) -> Option<DateTime<Utc>> {
    let n = match v? {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.parse::<f64>().ok()?,
        _ => return None,
    };
    if n <= 0.0 {
        return None;
    }
    let secs = if n > 1e17 { n / 1e9 } else if n > 1e14 { n / 1e6 } else if n > 1e11 { n / 1e3 } else { n };
    Utc.timestamp_opt(secs as i64, ((secs.fract()) * 1e9) as u32).single()
}

fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

/// JSON columns may arrive as JSON or as a JSON-encoded string (`params`/`meta` are TEXT in some versions).
fn obj(v: Option<&Value>) -> Value {
    match v {
        Some(Value::String(t)) => serde_json::from_str(t).unwrap_or(Value::Null),
        Some(v) => v.clone(),
        None => Value::Null,
    }
}

/// Text of an OpenWebUI message: `content` (string or parts), else Responses-style `output` blocks.
pub fn message_text(m: &Value) -> (String, Option<String>) {
    let mut thinking = String::new();
    let content = match m.get("content") {
        Some(Value::String(t)) => t.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str).or_else(|| p.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };
    let mut from_output = String::new();
    if let Some(Value::Array(items)) = m.get("output") {
        for it in items {
            match s(it, "type") {
                Some("message") => {
                    if let Some(Value::Array(parts)) = it.get("content") {
                        for p in parts {
                            if let Some(t) = s(p, "text") {
                                if !from_output.is_empty() {
                                    from_output.push('\n');
                                }
                                from_output.push_str(t);
                            }
                        }
                    }
                }
                Some("reasoning") => {
                    for key in ["summary", "content"] {
                        if let Some(Value::Array(parts)) = it.get(key) {
                            for p in parts {
                                if let Some(t) = s(p, "text") {
                                    thinking.push_str(t);
                                    thinking.push('\n');
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let text = if content.trim().is_empty() { from_output } else { content };
    let thinking = thinking.trim().to_string();
    (text, (!thinking.is_empty()).then_some(thinking))
}

struct Source {
    pool: PgPool,
}

impl Source {
    async fn exists(&self, table: &str) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar::<_, bool>("SELECT to_regclass($1) IS NOT NULL")
            .bind(format!("public.\"{table}\""))
            .fetch_one(&self.pool)
            .await?)
    }
    /// All rows of a table as JSON objects (empty if the table does not exist).
    async fn rows(&self, table: &str) -> anyhow::Result<Vec<Value>> {
        if !self.exists(table).await? {
            return Ok(vec![]);
        }
        let q = format!("SELECT row_to_json(t)::jsonb FROM \"{table}\" t");
        Ok(sqlx::query_scalar::<_, Value>(&q).fetch_all(&self.pool).await.with_context(|| format!("reading {table}"))?)
    }
}

pub async fn run(args: &[String]) -> anyhow::Result<()> {
    let source_url = flag(args, "--source-url").context("--source-url is required (a database restored from OpenWebUI's pg_dump)")?;
    let dry_run = args.iter().any(|a| a == "--dry-run");
    let report_path = flag(args, "--report");
    let mut map = default_model_map();
    if let Some(m) = flag(args, "--model-map") {
        for pair in m.split(',').filter(|p| !p.trim().is_empty()) {
            let (a, b) = pair.split_once('=').context("--model-map entries look like from=to")?;
            map.insert(a.trim().to_string(), b.trim().to_string());
        }
    }

    let opts: PgConnectOptions = source_url.parse().context("--source-url is not a postgres URL")?;
    let host = opts.get_host().to_string();
    if !(host == "localhost" || host.starts_with("127.") || host == "::1" || host.starts_with('/'))
        && !args.iter().any(|a| a == "--allow-remote-source")
    {
        bail!(
            "refusing source host {host:?}: restore the pg_dump into a local database and point --source-url there \
             (never the live OpenWebUI database). --allow-remote-source overrides."
        );
    }
    let opts = opts.options([("default_transaction_read_only", "on")]);
    let src = Source { pool: PgPoolOptions::new().max_connections(2).connect_with(opts).await.context("connecting to the source")? };
    if !src.exists("chat").await? || !src.exists("user").await? {
        bail!("the source does not look like an OpenWebUI database (no user/chat tables)");
    }
    let target_url = std::env::var("DATABASE_URL").context("DATABASE_URL (the Harness database) is required")?;
    let target = db::connect(&target_url).await?;

    let mut report = Report { dry_run, ..Default::default() };
    let mut tx = target.begin().await?;
    import(&src, &mut tx, &map, &mut report).await?;
    verify(&src, &mut tx, &mut report).await?;
    if dry_run {
        tx.rollback().await?;
    } else {
        tx.commit().await?;
    }
    let json_report = serde_json::to_value(&report)?;
    sqlx::query("INSERT INTO import_runs (id, source, dry_run, report, finished_at) VALUES ($1, $2, $3, $4, now())")
        .bind(new_id())
        .bind(SOURCE)
        .bind(dry_run)
        .bind(&json_report)
        .execute(&target)
        .await?;
    print_report(&report);
    if let Some(p) = report_path {
        std::fs::write(&p, serde_json::to_string_pretty(&json_report)?)?;
        println!("report written to {p}");
    }
    if !report.ok {
        bail!("verification found mismatches (see above)");
    }
    Ok(())
}

async fn as_user(tx: &mut Transaction<'static, Postgres>, user: Uuid) -> sqlx::Result<()> {
    sqlx::query("SELECT set_config('harness.user_id', $1, true)").bind(user.to_string()).execute(&mut **tx).await?;
    Ok(())
}

fn map_model(map: &HashMap<String, String>, id: Option<&str>) -> String {
    match id {
        Some(m) if ALIASES.contains(&m) => m.to_string(),
        Some(m) => map.get(m).cloned().unwrap_or_else(|| FALLBACK_MODEL.to_string()),
        None => FALLBACK_MODEL.to_string(),
    }
}

/// Split OpenWebUI model params into (system prompt, Harness params, dropped keys).
fn split_params(p: &Value) -> (Option<String>, Value, Vec<String>) {
    let mut system = None;
    let mut keep = Map::new();
    let mut dropped = vec![];
    if let Value::Object(m) = p {
        for (k, v) in m {
            match k.as_str() {
                "system" => system = v.as_str().map(str::to_string).filter(|t| !t.trim().is_empty()),
                "max_tokens" | "num_predict" => {
                    keep.insert("max_tokens".into(), v.clone());
                }
                _ => {
                    if workspace::clean_params(&json!({ k: v })).is_ok() {
                        keep.insert(k.clone(), v.clone());
                    } else {
                        dropped.push(k.clone());
                    }
                }
            }
        }
    }
    let keep = workspace::clean_params(&Value::Object(keep)).unwrap_or_else(|_| json!({}));
    (system, keep, dropped)
}

#[allow(clippy::too_many_lines)]
async fn import(src: &Source, tx: &mut Transaction<'static, Postgres>, map: &HashMap<String, String>, r: &mut Report) -> anyhow::Result<()> {
    // ---------- users ----------
    let users = src.rows("user").await?;
    let mut user_map: HashMap<String, Uuid> = HashMap::new();
    r.c("users").source = users.len();
    for u in &users {
        let legacy = s(u, "id").unwrap_or_default().to_string();
        let Some(email) = s(u, "email").map(|e| e.trim().to_lowercase()).filter(|e| e.contains('@')) else {
            r.c("users").skip("no email");
            continue;
        };
        let oauth = obj(u.get("oauth"));
        let sub = oauth
            .pointer("/google/sub")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| s(u, "oauth_sub").and_then(|x| x.strip_prefix("google@")).map(str::to_string));
        let name = s(u, "name").map(str::trim).filter(|n| !n.is_empty()).unwrap_or(email.split('@').next().unwrap_or("user")).to_string();
        let role = match s(u, "role") {
            Some("admin") => "admin",
            Some("pending") => "pending",
            _ => "user",
        };
        let avatar = s(u, "profile_image_url").filter(|p| p.starts_with("https://")).map(str::to_string);

        let existing: Option<(Uuid, Option<String>, bool)> = sqlx::query_as(
            "SELECT id, google_sub, placeholder FROM users
             WHERE legacy_id = $1 OR ($2::text IS NOT NULL AND google_sub = $2) OR email = $3
             ORDER BY (legacy_id = $1) DESC NULLS LAST, (google_sub = $2) DESC NULLS LAST LIMIT 1",
        )
        .bind(&legacy)
        .bind(&sub)
        .bind(&email)
        .fetch_optional(&mut **tx)
        .await?;
        let (uid, created, placeholder) = match existing {
            Some((uid, gsub, placeholder)) => {
                // Never touch an existing account's role or password; only add the links.
                let conflict = matches!((&gsub, &sub), (Some(a), Some(b)) if a != b);
                if conflict {
                    r.notes.push(format!("{email}: Harness account is linked to a different Google account; Google link left as is"));
                }
                sqlx::query(
                    "UPDATE users SET legacy_id = COALESCE(legacy_id, $2),
                       google_sub = CASE WHEN google_sub IS NULL AND $3::text IS NOT NULL
                                          AND NOT EXISTS (SELECT 1 FROM users o WHERE o.google_sub = $3) THEN $3 ELSE google_sub END,
                       avatar_url = COALESCE(avatar_url, $4)
                     WHERE id = $1",
                )
                .bind(uid)
                .bind(&legacy)
                .bind(&sub)
                .bind(&avatar)
                .execute(&mut **tx)
                .await?;
                if placeholder {
                    sqlx::query("UPDATE users SET name = $2, role = $3 WHERE id = $1").bind(uid).bind(&name).bind(role).execute(&mut **tx).await?;
                }
                (uid, false, placeholder)
            }
            None => {
                let uid = new_id();
                sqlx::query(
                    "INSERT INTO users (id, email, name, role, google_sub, placeholder, legacy_id, avatar_url, created_at)
                     VALUES ($1, $2, $3, $4, $5, TRUE, $6, $7, COALESCE($8, now()))",
                )
                .bind(uid)
                .bind(&email)
                .bind(&name)
                .bind(role)
                .bind(&sub)
                .bind(&legacy)
                .bind(&avatar)
                .bind(ts(u.get("created_at")))
                .execute(&mut **tx)
                .await?;
                (uid, true, true)
            }
        };
        r.c("users").wrote(created);
        r.users.push(json!({
            "legacy_id": legacy, "email": email, "harness_id": uid,
            "status": if created { "placeholder created" } else if placeholder { "placeholder updated" } else { "matched existing account" },
            "google_sub": sub.is_some(),
        }));
        user_map.insert(legacy, uid);
    }

    // ---------- groups ----------
    let groups = src.rows("group").await?;
    let mut group_map: HashMap<String, Uuid> = HashMap::new();
    r.c("groups").source = groups.len();
    for g in &groups {
        let legacy = s(g, "id").unwrap_or_default().to_string();
        let name = s(g, "name").unwrap_or("group").trim().to_string();
        let existing: Option<Uuid> = sqlx::query_scalar("SELECT id FROM groups WHERE legacy_id = $1 OR name = $2 ORDER BY (legacy_id = $1) DESC NULLS LAST LIMIT 1")
            .bind(&legacy)
            .bind(&name)
            .fetch_optional(&mut **tx)
            .await?;
        let perms = obj(g.get("permissions"));
        let gid = match existing {
            Some(id) => {
                sqlx::query("UPDATE groups SET legacy_id = $2, description = $3, permissions = $4 WHERE id = $1")
                    .bind(id)
                    .bind(&legacy)
                    .bind(s(g, "description").unwrap_or_default())
                    .bind(if perms.is_object() { perms.clone() } else { json!({}) })
                    .execute(&mut **tx)
                    .await?;
                r.c("groups").wrote(false);
                id
            }
            None => {
                let id = new_id();
                sqlx::query("INSERT INTO groups (id, name, description, permissions, legacy_id, created_at) VALUES ($1, $2, $3, $4, $5, COALESCE($6, now()))")
                    .bind(id)
                    .bind(&name)
                    .bind(s(g, "description").unwrap_or_default())
                    .bind(if perms.is_object() { perms.clone() } else { json!({}) })
                    .bind(&legacy)
                    .bind(ts(g.get("created_at")))
                    .execute(&mut **tx)
                    .await?;
                r.c("groups").wrote(true);
                id
            }
        };
        group_map.insert(legacy, gid);
    }
    // Members: from group_member (newer) or the group's user_ids array (older).
    let mut members: Vec<(String, String)> = src
        .rows("group_member")
        .await?
        .iter()
        .filter_map(|m| Some((s(m, "group_id")?.to_string(), s(m, "user_id")?.to_string())))
        .collect();
    for g in &groups {
        if let Some(Value::Array(ids)) = g.get("user_ids") {
            for id in ids.iter().filter_map(Value::as_str) {
                members.push((s(g, "id").unwrap_or_default().to_string(), id.to_string()));
            }
        }
    }
    r.c("group_members").source = members.len();
    for (g, u) in &members {
        match (group_map.get(g), user_map.get(u)) {
            (Some(gid), Some(uid)) => {
                let res = sqlx::query("INSERT INTO group_members (group_id, user_id) VALUES ($1, $2) ON CONFLICT DO NOTHING")
                    .bind(gid)
                    .bind(uid)
                    .execute(&mut **tx)
                    .await?;
                r.c("group_members").wrote(res.rows_affected() > 0);
            }
            _ => r.c("group_members").skip("unknown group or user"),
        }
    }

    // ---------- folders ----------
    let folders = src.rows("folder").await?;
    let mut folder_map: HashMap<String, Uuid> = HashMap::new();
    r.c("folders").source = folders.len();
    for f in &folders {
        let Some(uid) = s(f, "user_id").and_then(|u| user_map.get(u)).copied() else {
            r.c("folders").skip("owner not imported");
            continue;
        };
        as_user(tx, uid).await?;
        let legacy = s(f, "id").unwrap_or_default().to_string();
        let name = s(f, "name").map(str::trim).filter(|n| !n.is_empty()).unwrap_or("Folder").chars().take(200).collect::<String>();
        let (id, created): (Uuid, bool) = sqlx::query_as(
            "INSERT INTO folders (id, owner_id, name, expanded, legacy_id, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, COALESCE($6, now()), COALESCE($7, now()))
             ON CONFLICT (owner_id, legacy_id) DO UPDATE SET name = EXCLUDED.name, expanded = EXCLUDED.expanded
             RETURNING id, (xmax = 0)",
        )
        .bind(new_id())
        .bind(uid)
        .bind(&name)
        .bind(f.get("is_expanded").and_then(Value::as_bool).unwrap_or(true))
        .bind(&legacy)
        .bind(ts(f.get("created_at")))
        .bind(ts(f.get("updated_at")))
        .fetch_one(&mut **tx)
        .await?;
        r.c("folders").wrote(created);
        folder_map.insert(legacy, id);
    }
    for f in &folders {
        let (Some(id), Some(parent)) = (s(f, "id").and_then(|i| folder_map.get(i)), s(f, "parent_id").and_then(|p| folder_map.get(p))) else { continue };
        if let Some(uid) = s(f, "user_id").and_then(|u| user_map.get(u)) {
            as_user(tx, *uid).await?;
            sqlx::query("UPDATE folders SET parent_id = $2 WHERE id = $1").bind(id).bind(parent).execute(&mut **tx).await?;
        }
    }

    // ---------- model presets ----------
    let models = src.rows("model").await?;
    let mut preset_map: HashMap<String, (Uuid, Option<String>)> = HashMap::new();
    r.c("presets").source = models.len();
    for m in &models {
        let legacy = s(m, "id").unwrap_or_default().to_string();
        if s(m, "base_model_id").is_none_or(str::is_empty) {
            // A bare provider model entry (Gemini/Groq id); Harness has its own four aliases.
            r.c("presets").skip("provider model entry, not a preset");
            continue;
        }
        let Some(uid) = s(m, "user_id").and_then(|u| user_map.get(u)).copied() else {
            r.c("presets").skip("owner not imported");
            continue;
        };
        as_user(tx, uid).await?;
        let params = obj(m.get("params"));
        let meta = obj(m.get("meta"));
        let (system, keep, dropped) = split_params(&params);
        if !dropped.is_empty() {
            r.notes.push(format!("preset {legacy}: dropped params {}", dropped.join(", ")));
        }
        let base = map.get(&legacy).cloned().unwrap_or_else(|| map_model(map, s(m, "base_model_id")));
        let name = s(m, "name").unwrap_or(&legacy).chars().take(200).collect::<String>();
        let (id, created): (Uuid, bool) = sqlx::query_as(
            "INSERT INTO model_presets (id, owner_id, name, description, base_model, system_prompt, params, legacy_id, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, COALESCE($9, now()), COALESCE($10, now()))
             ON CONFLICT (owner_id, legacy_id) DO UPDATE SET name = EXCLUDED.name, description = EXCLUDED.description,
               base_model = EXCLUDED.base_model, system_prompt = EXCLUDED.system_prompt, params = EXCLUDED.params
             RETURNING id, (xmax = 0)",
        )
        .bind(new_id())
        .bind(uid)
        .bind(&name)
        .bind(meta.get("description").and_then(Value::as_str).unwrap_or_default())
        .bind(&base)
        .bind(&system)
        .bind(&keep)
        .bind(&legacy)
        .bind(ts(m.get("created_at")))
        .bind(ts(m.get("updated_at")))
        .fetch_one(&mut **tx)
        .await?;
        r.c("presets").wrote(created);
        preset_map.insert(legacy, (id, system));
    }

    // ---------- prompts + history ----------
    let prompts = src.rows("prompt").await?;
    let history = src.rows("prompt_history").await?;
    let mut prompt_map: HashMap<String, Uuid> = HashMap::new();
    r.c("prompts").source = prompts.len();
    for p in &prompts {
        let Some(uid) = s(p, "user_id").and_then(|u| user_map.get(u)).copied() else {
            r.c("prompts").skip("owner not imported");
            continue;
        };
        as_user(tx, uid).await?;
        // Older OpenWebUI keys prompts by command (no id column).
        let legacy = s(p, "id").or(s(p, "command")).unwrap_or_default().to_string();
        let Ok(mut command) = workspace::clean_command(s(p, "command").unwrap_or_default()) else {
            r.c("prompts").skip("command not usable as a slash command");
            continue;
        };
        let taken: Option<String> = sqlx::query_scalar("SELECT legacy_id FROM prompts WHERE owner_id = $1 AND command = $2")
            .bind(uid)
            .bind(&command)
            .fetch_optional(&mut **tx)
            .await?
            .flatten();
        if sqlx::query_scalar::<_, bool>("SELECT EXISTS (SELECT 1 FROM prompts WHERE owner_id = $1 AND command = $2)")
            .bind(uid)
            .bind(&command)
            .fetch_one(&mut **tx)
            .await?
            && taken.as_deref() != Some(legacy.as_str())
        {
            r.notes.push(format!("prompt /{command} already exists in Harness; imported as /{command}-owui"));
            command = format!("{command}-owui");
        }
        let title = s(p, "name").or(s(p, "title")).unwrap_or(&command).to_string();
        let content = s(p, "content").unwrap_or_default().to_string();
        let tags: Vec<String> = match obj(p.get("tags")) {
            Value::Array(a) => workspace::clean_tags(&a.iter().filter_map(|t| t.as_str().or_else(|| s(t, "name")).map(str::to_string)).collect::<Vec<_>>()).unwrap_or_default(),
            _ => vec![],
        };
        let (id, created): (Uuid, bool) = sqlx::query_as(
            "INSERT INTO prompts (id, owner_id, command, title, content, tags, legacy_id, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, COALESCE($8, now()), COALESCE($9, now()))
             ON CONFLICT (owner_id, legacy_id) DO UPDATE SET title = EXCLUDED.title, content = EXCLUDED.content, tags = EXCLUDED.tags
             RETURNING id, (xmax = 0)",
        )
        .bind(new_id())
        .bind(uid)
        .bind(&command)
        .bind(&title)
        .bind(&content)
        .bind(&tags)
        .bind(&legacy)
        .bind(ts(p.get("created_at")).or(ts(p.get("timestamp"))))
        .bind(ts(p.get("updated_at")).or(ts(p.get("timestamp"))))
        .fetch_one(&mut **tx)
        .await?;
        r.c("prompts").wrote(created);
        prompt_map.insert(legacy.clone(), id);

        // Versions: OpenWebUI history if there is any, else the current text as version 1.
        let mine: Vec<&Value> = history.iter().filter(|h| s(h, "prompt_id") == Some(legacy.as_str())).collect();
        let versions: Vec<(String, String, String, String, Option<DateTime<Utc>>)> = if mine.is_empty() {
            vec![(format!("{legacy}:current"), title.clone(), content.clone(), "imported from OpenWebUI".into(), ts(p.get("updated_at")))]
        } else {
            mine.iter()
                .map(|h| {
                    let snap = obj(h.get("snapshot"));
                    (
                        s(h, "id").unwrap_or_default().to_string(),
                        snap.get("name").and_then(Value::as_str).unwrap_or(&title).to_string(),
                        snap.get("content").and_then(Value::as_str).unwrap_or(&content).to_string(),
                        s(h, "commit_message").unwrap_or("imported from OpenWebUI").to_string(),
                        ts(h.get("created_at")),
                    )
                })
                .collect()
        };
        for (vlegacy, vtitle, vcontent, note, at) in versions {
            r.c("prompt_versions").source += 1;
            let res: (bool,) = sqlx::query_as(
                "INSERT INTO prompt_versions (id, owner_id, prompt_id, title, content, note, legacy_id, created_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, COALESCE($8, now()))
                 ON CONFLICT (prompt_id, legacy_id) DO UPDATE SET content = EXCLUDED.content, title = EXCLUDED.title
                 RETURNING (xmax = 0)",
            )
            .bind(new_id())
            .bind(uid)
            .bind(id)
            .bind(&vtitle)
            .bind(&vcontent)
            .bind(&note)
            .bind(&vlegacy)
            .bind(at)
            .fetch_one(&mut **tx)
            .await?;
            r.c("prompt_versions").wrote(res.0);
        }
    }

    // ---------- grants ----------
    let grants = src.rows("access_grant").await?;
    r.c("grants").source = grants.len();
    for g in &grants {
        let rid = s(g, "resource_id").unwrap_or_default();
        let (rtype, target) = match s(g, "resource_type") {
            Some("model") => ("preset", preset_map.get(rid).map(|p| p.0)),
            Some("prompt") => ("prompt", prompt_map.get(rid).copied()),
            Some(other) => {
                r.c("grants").skip(&format!("{other} grants (kept with the item in legacy_imports)"));
                continue;
            }
            None => {
                r.c("grants").skip("no resource type");
                continue;
            }
        };
        let Some(target) = target else {
            r.c("grants").skip("grant on a provider model entry or unimported item");
            continue;
        };
        let pid = s(g, "principal_id").unwrap_or_default();
        let principal = match s(g, "principal_type") {
            Some("group") => group_map.get(pid).map(|id| ("group", *id)),
            Some("user") => user_map.get(pid).map(|id| ("user", *id)),
            _ => None,
        };
        let Some((ptype, pid)) = principal else {
            r.c("grants").skip("unknown principal (or a public '*' grant)");
            continue;
        };
        let perm = if s(g, "permission") == Some("write") { "write" } else { "read" };
        let res = sqlx::query(
            "INSERT INTO grants (id, resource_type, resource_id, principal_type, principal_id, permission)
             VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING",
        )
        .bind(new_id())
        .bind(rtype)
        .bind(target)
        .bind(ptype)
        .bind(pid)
        .bind(perm)
        .execute(&mut **tx)
        .await?;
        r.c("grants").wrote(res.rows_affected() > 0);
    }

    // ---------- chats ----------
    let chats = src.rows("chat").await?;
    let mut chat_messages: HashMap<String, Vec<Value>> = HashMap::new();
    for m in src.rows("chat_message").await? {
        if let Some(c) = s(&m, "chat_id") {
            chat_messages.entry(c.to_string()).or_default().push(m);
        }
    }
    let mut tag_rows: HashMap<String, Vec<String>> = HashMap::new();
    for t in src.rows("chatidtag").await? {
        if let (Some(c), Some(n)) = (s(&t, "chat_id"), s(&t, "tag_name")) {
            tag_rows.entry(c.to_string()).or_default().push(n.to_string());
        }
    }
    r.c("conversations").source = chats.len();
    for c in &chats {
        let legacy = s(c, "id").unwrap_or_default().to_string();
        let Some(uid) = s(c, "user_id").and_then(|u| user_map.get(u)).copied() else {
            r.c("conversations").skip("owner not imported");
            continue;
        };
        as_user(tx, uid).await?;
        let body = obj(c.get("chat"));
        let meta = obj(c.get("meta"));

        // Message tree: the chat JSON's history, overlaid with chat_message rows.
        let mut msgs: BTreeMap<String, Value> = BTreeMap::new();
        if let Some(Value::Object(h)) = body.pointer("/history/messages") {
            for (id, m) in h {
                msgs.insert(id.clone(), m.clone());
            }
        }
        for row in chat_messages.get(&legacy).into_iter().flatten() {
            let id = s(row, "id").map(|i| i.strip_prefix(&format!("{legacy}-")).unwrap_or(i).to_string()).unwrap_or_default();
            let entry = msgs.entry(id.clone()).or_insert_with(|| json!({ "id": id }));
            let (text, _) = message_text(row);
            let (old, _) = message_text(entry);
            let Value::Object(e) = entry else { continue };
            if !text.trim().is_empty() || old.trim().is_empty() {
                for k in ["content", "output"] {
                    if let Some(v) = row.get(k).filter(|v| !v.is_null()) {
                        e.insert(k.into(), v.clone());
                    }
                }
            }
            for (k, ek) in [("parent_id", "parentId"), ("role", "role"), ("model_id", "model"), ("usage", "usage"), ("done", "done"), ("created_at", "timestamp")] {
                if let Some(v) = row.get(k).filter(|v| !v.is_null()) {
                    e.entry(ek.to_string()).or_insert(v.clone());
                }
            }
        }
        if msgs.is_empty() {
            if let Some(Value::Array(list)) = body.get("messages") {
                for m in list {
                    if let Some(id) = s(m, "id") {
                        msgs.insert(id.to_string(), m.clone());
                    }
                }
            }
        }

        let first_model = body.pointer("/models/0").and_then(Value::as_str).map(str::to_string);
        let preset = first_model.as_ref().and_then(|m| preset_map.get(m)).cloned();
        let model = map_model(map, first_model.as_deref());
        let system = body.pointer("/params/system").and_then(Value::as_str).map(str::to_string).filter(|s| !s.trim().is_empty()).or(preset.as_ref().and_then(|p| p.1.clone()));
        let title = s(c, "title").or(s(&body, "title")).map(str::to_string).filter(|t| !t.trim().is_empty());
        let folder = s(c, "folder_id").and_then(|f| folder_map.get(f)).copied();
        let params = preset.as_ref().and_then(|(pid, _)| {
            // Fetched below from the stored preset to keep one source of truth.
            Some(*pid)
        });
        let (cid, created): (Uuid, bool) = sqlx::query_as(
            "INSERT INTO conversations (id, owner_id, title, model, system_prompt, pinned, archived, folder_id, preset_id,
                                        params, legacy_id, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9,
                     (SELECT NULLIF(params, '{}'::jsonb) FROM model_presets WHERE id = $9), $10, COALESCE($11, now()), COALESCE($12, now()))
             ON CONFLICT (owner_id, legacy_id) DO UPDATE SET title = EXCLUDED.title, pinned = EXCLUDED.pinned,
               archived = EXCLUDED.archived, folder_id = EXCLUDED.folder_id, preset_id = EXCLUDED.preset_id,
               model = EXCLUDED.model, system_prompt = EXCLUDED.system_prompt, params = EXCLUDED.params
             RETURNING id, (xmax = 0)",
        )
        .bind(new_id())
        .bind(uid)
        .bind(&title)
        .bind(&model)
        .bind(&system)
        .bind(c.get("pinned").and_then(Value::as_bool).unwrap_or(false))
        .bind(c.get("archived").and_then(Value::as_bool).unwrap_or(false))
        .bind(folder)
        .bind(params)
        .bind(&legacy)
        .bind(ts(c.get("created_at")))
        .bind(ts(c.get("updated_at")))
        .fetch_one(&mut **tx)
        .await?;
        r.c("conversations").wrote(created);
        if s(c, "share_id").is_some_and(|x| !x.is_empty()) {
            r.notes.push(format!("chat {legacy} had an OpenWebUI share link; share it again in Harness"));
        }

        // Insert parents before children.
        let ids: HashSet<String> = msgs.keys().cloned().collect();
        let parent_of = |m: &Value| -> Option<String> { s(m, "parentId").or(s(m, "parent_id")).filter(|p| ids.contains(*p)).map(str::to_string) };
        let mut done: HashMap<String, Uuid> = HashMap::new();
        let mut pending: Vec<String> = msgs.keys().cloned().collect();
        pending.sort_by_key(|id| (ts(msgs[id].get("timestamp")), id.clone()));
        while !pending.is_empty() {
            let before = pending.len();
            let mut rest = vec![];
            for id in pending {
                let m = &msgs[&id];
                let parent = parent_of(m);
                if parent.as_ref().is_some_and(|p| !done.contains_key(p)) {
                    rest.push(id);
                    continue;
                }
                r.c("messages").source += 1;
                if s(m, "parentId").or(s(m, "parent_id")).is_some_and(|p| !ids.contains(p)) {
                    r.notes.push(format!("chat {legacy}: message {id} points at a missing parent; imported as a root"));
                }
                let role = match s(m, "role") {
                    Some(x @ ("user" | "assistant" | "system")) => x,
                    _ => {
                        r.c("messages").skip("unknown role");
                        // Children of a skipped message attach to its parent.
                        if let Some(p) = parent.as_ref().and_then(|p| done.get(p)).copied() {
                            done.insert(id.clone(), p);
                        }
                        continue;
                    }
                };
                let (text, thinking) = message_text(m);
                let status = if role == "assistant" && text.trim().is_empty() { "failed" } else { "done" };
                let usage = m.get("usage").filter(|u| u.is_object()).cloned();
                let mmodel = s(m, "model").map(|x| map_model(map, Some(x)));
                let (mid, created): (Uuid, bool) = sqlx::query_as(
                    "INSERT INTO messages (id, owner_id, conversation_id, parent_id, role, content, thinking, model, usage, status,
                                           legacy_id, created_at)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, COALESCE($12, now()))
                     ON CONFLICT (conversation_id, legacy_id) DO UPDATE SET content = EXCLUDED.content,
                       thinking = EXCLUDED.thinking, parent_id = EXCLUDED.parent_id, usage = EXCLUDED.usage, status = EXCLUDED.status
                     RETURNING id, (xmax = 0)",
                )
                .bind(new_id())
                .bind(uid)
                .bind(cid)
                .bind(parent.as_ref().and_then(|p| done.get(p)).copied())
                .bind(role)
                .bind(&text)
                .bind(&thinking)
                .bind(&mmodel)
                .bind(&usage)
                .bind(status)
                .bind(&id)
                .bind(ts(m.get("timestamp")).or(ts(m.get("created_at"))))
                .fetch_one(&mut **tx)
                .await?;
                r.c("messages").wrote(created);
                done.insert(id, mid);
            }
            if rest.len() == before {
                // A cycle in the source tree: import the rest as roots rather than loop forever.
                r.notes.push(format!("chat {legacy}: {} messages form a parent cycle; imported as roots", rest.len()));
                for id in &rest {
                    if let Some(Value::Object(m)) = msgs.get_mut(id) {
                        m.remove("parentId");
                        m.remove("parent_id");
                    }
                }
            }
            pending = rest;
        }

        // Active leaf: OpenWebUI's current message, else the newest leaf.
        let current = s(c, "current_message_id").or(body.pointer("/history/currentId").and_then(Value::as_str)).and_then(|id| done.get(id)).copied();
        sqlx::query(
            "UPDATE conversations SET active_leaf = COALESCE($2, (
                 SELECT m.id FROM messages m WHERE m.conversation_id = $1
                   AND NOT EXISTS (SELECT 1 FROM messages k WHERE k.parent_id = m.id)
                 ORDER BY m.created_at DESC, m.id DESC LIMIT 1)) WHERE id = $1",
        )
        .bind(cid)
        .bind(current)
        .execute(&mut **tx)
        .await?;

        // Tags: chat.meta.tags, the chat JSON's tags, and the chatidtag table.
        let mut tags: Vec<String> = vec![];
        for v in [meta.get("tags"), body.get("tags")].into_iter().flatten() {
            if let Value::Array(a) = v {
                tags.extend(a.iter().filter_map(|t| t.as_str().or_else(|| s(t, "name"))).map(str::to_string));
            }
        }
        tags.extend(tag_rows.get(&legacy).cloned().unwrap_or_default());
        let tags = workspace::clean_tags(&tags).unwrap_or_default();
        r.c("tags").source += tags.len();
        for t in &tags {
            let res = sqlx::query("INSERT INTO conversation_tags (owner_id, conversation_id, tag) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING")
                .bind(uid)
                .bind(cid)
                .bind(t)
                .execute(&mut **tx)
                .await?;
            r.c("tags").wrote(res.rows_affected() > 0);
        }
    }

    // ---------- items without a Harness home yet ----------
    for (table, kind) in [("skill", "skill"), ("memory", "memory"), ("knowledge", "knowledge"), ("file", "file"), ("note", "note")] {
        let rows = src.rows(table).await?;
        let key: &'static str = match kind {
            "skill" => "legacy_skills",
            "memory" => "legacy_memories",
            "knowledge" => "legacy_knowledge",
            "file" => "legacy_files",
            _ => "legacy_notes",
        };
        r.c(key).source = rows.len();
        for row in &rows {
            let legacy = s(row, "id").unwrap_or_default().to_string();
            let owner = s(row, "user_id").and_then(|u| user_map.get(u)).copied();
            let mut payload = row.clone();
            if let Value::Object(p) = &mut payload {
                // Files: metadata only (no blobs, no paths into the old container).
                if kind == "file" {
                    p.remove("data");
                }
                p.insert("provenance".into(), json!("migrated:openwebui"));
                p.insert("review".into(), json!(kind == "memory"));
                let grants_for: Vec<Value> = grants.iter().filter(|g| s(g, "resource_id") == Some(legacy.as_str())).cloned().collect();
                if !grants_for.is_empty() {
                    p.insert("access_grants".into(), json!(grants_for));
                }
            }
            let res: (bool,) = sqlx::query_as(
                "INSERT INTO legacy_imports (source, kind, legacy_id, owner_id, payload) VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT (source, kind, legacy_id) DO UPDATE SET payload = EXCLUDED.payload, owner_id = EXCLUDED.owner_id, updated_at = now()
                 RETURNING (xmax = 0)",
            )
            .bind(SOURCE)
            .bind(kind)
            .bind(&legacy)
            .bind(owner)
            .bind(&payload)
            .fetch_one(&mut **tx)
            .await?;
            r.c(key).wrote(res.0);
        }
    }
    r.notes.push("not imported by design: password hashes, OAuth session tokens, API keys, server config, vectors".into());
    Ok(())
}

/// Compare per-user counts in the source with what Harness now holds under the same legacy ids.
async fn verify(src: &Source, tx: &mut Transaction<'static, Postgres>, r: &mut Report) -> anyhow::Result<()> {
    let mut ok = true;
    for (key, c) in &r.counts {
        if c.source != c.created + c.updated + c.skipped {
            ok = false;
            r.notes.push(format!("{key}: {} source rows but {} accounted for", c.source, c.created + c.updated + c.skipped));
        }
    }
    let users: Vec<(Uuid, String, String)> =
        sqlx::query_as("SELECT id, email, legacy_id FROM users WHERE legacy_id IS NOT NULL ORDER BY email").fetch_all(&mut **tx).await?;
    for (uid, email, legacy) in users {
        let src_chats: i64 = sqlx::query_scalar("SELECT count(*) FROM chat WHERE user_id = $1").bind(&legacy).fetch_one(&src.pool).await?;
        let src_folders: i64 = if src.exists("folder").await? {
            sqlx::query_scalar("SELECT count(*) FROM folder WHERE user_id = $1").bind(&legacy).fetch_one(&src.pool).await?
        } else {
            0
        };
        let src_prompts: i64 = if src.exists("prompt").await? {
            sqlx::query_scalar("SELECT count(*) FROM prompt WHERE user_id = $1").bind(&legacy).fetch_one(&src.pool).await?
        } else {
            0
        };
        as_user(tx, uid).await?;
        let (h_chats, h_msgs, h_folders, h_prompts, h_presets): (i64, i64, i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM conversations WHERE owner_id = $1 AND legacy_id IS NOT NULL),
                    (SELECT count(*) FROM messages WHERE owner_id = $1 AND legacy_id IS NOT NULL),
                    (SELECT count(*) FROM folders WHERE owner_id = $1 AND legacy_id IS NOT NULL),
                    (SELECT count(*) FROM prompts WHERE owner_id = $1 AND legacy_id IS NOT NULL),
                    (SELECT count(*) FROM model_presets WHERE owner_id = $1 AND legacy_id IS NOT NULL)",
        )
        .bind(uid)
        .fetch_one(&mut **tx)
        .await?;
        let matches = h_chats == src_chats && h_folders == src_folders && h_prompts == src_prompts;
        ok &= matches;
        r.verification.push(json!({
            "email": email, "chats": [src_chats, h_chats], "folders": [src_folders, h_folders],
            "prompts": [src_prompts, h_prompts], "messages_in_harness": h_msgs, "presets_in_harness": h_presets, "match": matches,
        }));
    }
    sqlx::query("SELECT set_config('harness.user_id', '', true)").execute(&mut **tx).await?;
    r.ok = ok;
    Ok(())
}

fn print_report(r: &Report) {
    println!("OpenWebUI import {}", if r.dry_run { "(DRY RUN: nothing was written)" } else { "(committed)" });
    println!("{:<18} {:>7} {:>8} {:>8} {:>8}", "item", "source", "create", "update", "skip");
    for (k, c) in &r.counts {
        println!("{k:<18} {:>7} {:>8} {:>8} {:>8}", c.source, c.created, c.updated, c.skipped);
        for (why, n) in &c.skip_reasons {
            println!("{:<18}   skipped {n}: {why}", "");
        }
    }
    println!("\nusers:");
    for u in &r.users {
        println!("  {} -> {} ({})", u["email"].as_str().unwrap_or(""), u["harness_id"], u["status"].as_str().unwrap_or(""));
    }
    println!("\nverification (source, harness):");
    for v in &r.verification {
        println!(
            "  {:<32} chats {:?} folders {:?} prompts {:?} messages {} presets {} {}",
            v["email"].as_str().unwrap_or(""),
            (v["chats"][0].as_i64().unwrap_or(0), v["chats"][1].as_i64().unwrap_or(0)),
            (v["folders"][0].as_i64().unwrap_or(0), v["folders"][1].as_i64().unwrap_or(0)),
            (v["prompts"][0].as_i64().unwrap_or(0), v["prompts"][1].as_i64().unwrap_or(0)),
            v["messages_in_harness"],
            v["presets_in_harness"],
            if v["match"].as_bool() == Some(true) { "OK" } else { "MISMATCH" }
        );
    }
    if !r.notes.is_empty() {
        println!("\nnotes:");
        for n in &r.notes {
            println!("  - {n}");
        }
    }
    println!("\nresult: {}", if r.ok { "counts match" } else { "MISMATCH" });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps() {
        let s = ts(Some(&json!(1786900557))).unwrap();
        assert_eq!(ts(Some(&json!(1786900557000_i64))).unwrap(), s);
        assert_eq!(ts(Some(&json!(1786900557000000000_i64))).unwrap(), s);
        assert!(ts(Some(&json!(0))).is_none());
        assert!(ts(None).is_none());
    }

    #[test]
    fn responses_output_text() {
        let m = json!({"content": "", "output": [
            {"type": "reasoning", "summary": [{"type": "summary_text", "text": "thinking"}]},
            {"type": "message", "content": [{"type": "output_text", "text": "Test received!"}]}]});
        assert_eq!(message_text(&m), ("Test received!".to_string(), Some("thinking".to_string())));
        assert_eq!(message_text(&json!({"content": "hi"})).0, "hi");
        assert_eq!(message_text(&json!({"content": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]})).0, "a\nb");
    }

    #[test]
    fn params_split_and_models() {
        let (sys, keep, dropped) = split_params(&json!({"system": "be brief", "temperature": 0.2, "function_calling": "legacy", "num_predict": 512}));
        assert_eq!(sys.as_deref(), Some("be brief"));
        assert_eq!(keep, json!({"temperature": 0.2, "max_tokens": 512}));
        assert_eq!(dropped, vec!["function_calling"]);
        let map = default_model_map();
        assert_eq!(map_model(&map, Some("fast")), "deepseek-instant");
        assert_eq!(map_model(&map, Some("deepseek-max")), "deepseek-max");
        assert_eq!(map_model(&map, Some("models/gemini-3.5-flash")), FALLBACK_MODEL);
    }
}
