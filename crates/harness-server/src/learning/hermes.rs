//! Import of Hermes Agent memory and skills.
//!
//! Formats (Hermes Agent, MIT, (c) 2025 Nous Research):
//! * `~/.hermes/memories/MEMORY.md` (target `memory`) and `USER.md` (target
//!   `user`): entries joined by `"\n§\n"`, no headings, read as UTF-8 with BOM.
//! * `~/.hermes/skills/[<category>/]<name>/SKILL.md` with optional
//!   `references/`, `templates/`, `scripts/`, `assets/`; `.usage.json` holds
//!   `pinned`/`locked` per skill; `.bundled_manifest` lists bundled skills.
//!
//! Everything goes through [`changes::apply_or_stage`] with origin `import`,
//! so the threat scanner still applies: a flagged entry or skill is staged
//! for approval instead of imported straight away.

use std::{collections::BTreeMap, path::Path};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::{
    changes::{self, Card, Change, Source},
    skills,
    tools::validate_snapshot,
};
use crate::db;

pub const ENTRY_DELIMITER: &str = "\n§\n";

#[derive(Debug, Default, Deserialize)]
pub struct ImportSkill {
    /// Path of the skill directory relative to the skills root, e.g. `devops/deploy-k8s`.
    pub dir: String,
    pub skill_md: String,
    /// Supporting files: path relative to the skill dir -> text content.
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub locked: bool,
}

#[derive(Debug, Default, Deserialize)]
pub struct ImportRequest {
    pub memory_md: Option<String>,
    pub user_md: Option<String>,
    #[serde(default)]
    pub skills: Vec<ImportSkill>,
    /// Replace skills that already exist under the same name (default: skip them).
    #[serde(default)]
    pub overwrite: bool,
}

#[derive(Debug, Default, Serialize)]
pub struct ImportReport {
    pub memory_imported: usize,
    pub memory_pending: usize,
    pub memory_skipped: Vec<String>,
    pub skills_imported: Vec<String>,
    pub skills_pending: Vec<String>,
    pub skills_skipped: Vec<Value>,
    pub files_skipped: Vec<String>,
    #[serde(skip)]
    pub cards: Vec<Card>,
}

/// Split a Hermes memory file into entries (trimmed, empty and duplicate entries dropped).
pub fn parse_memory_file(raw: &str) -> Vec<String> {
    let raw = raw.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    let mut out: Vec<String> = Vec::new();
    for e in raw.split(ENTRY_DELIMITER) {
        let e = e.trim();
        if !e.is_empty() && !out.iter().any(|x| x == e) {
            out.push(e.to_string());
        }
    }
    out
}

/// Category from the skill's directory path (`a/b/name` -> `a-b`, `name` -> `general`).
pub fn category_from_dir(dir: &str) -> String {
    let parts: Vec<&str> = dir.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
    if parts.len() < 2 {
        return "general".into();
    }
    let c = skills::slugify(&parts[..parts.len() - 1].join("-"));
    if c.is_empty() { "general".into() } else { c }
}

fn source() -> Source {
    Source { origin: "import", ..Default::default() }
}

pub async fn import(db: &sqlx::PgPool, owner: Uuid, req: ImportRequest) -> anyhow::Result<ImportReport> {
    let mut rep = ImportReport::default();
    let mut tx = db::tenant_tx(db, owner).await?;
    for (store, raw) in [("memory", &req.memory_md), ("user", &req.user_md)] {
        let Some(raw) = raw else { continue };
        for entry in parse_memory_file(raw) {
            let change = Change::MemoryAdd { store: store.into(), content: entry.clone() };
            match changes::apply_or_stage(&mut tx, owner, change, &source()).await {
                Ok(o) => {
                    if o.applied { rep.memory_imported += 1 } else { rep.memory_pending += 1 }
                    rep.cards.push(o.card);
                }
                Err(e) => rep.memory_skipped.push(format!("{}: {e:#}", entry.chars().take(60).collect::<String>())),
            }
        }
    }
    for sk in req.skills {
        let doc = skills::parse_skill_md(&sk.skill_md);
        let dir_name = sk.dir.rsplit(['/', '\\']).find(|p| !p.is_empty()).unwrap_or("").to_string();
        let raw_name = doc.name.clone().unwrap_or(dir_name);
        let name = if skills::valid_name(&raw_name) { raw_name.clone() } else { skills::slugify(&raw_name) };
        let skip = |reason: String| serde_json::json!({ "name": raw_name, "dir": sk.dir, "reason": reason });
        let category = doc
            .category
            .clone()
            .or_else(|| doc.extra.get("metadata.category").and_then(|v| v.as_str()).map(str::to_string))
            .map(|c| skills::slugify(&c))
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| category_from_dir(&sk.dir));
        let mut extra = doc.extra.clone();
        extra.insert("source".into(), Value::String(format!("hermes:{}", sk.dir)));
        let snap = skills::Snapshot {
            name: name.clone(),
            category,
            description: doc.description.clone().unwrap_or_default(),
            triggers: doc.triggers.clone(),
            body: doc.body.clone(),
            license: doc.license.clone(),
            metadata: Value::Object(extra),
            files: BTreeMap::new(),
            state: "active".into(),
        };
        if let Err(e) = validate_snapshot(&snap) {
            rep.skills_skipped.push(skip(format!("{e:#}")));
            continue;
        }
        let exists = skills::get_by_name(&mut tx, &name).await?;
        if exists.as_ref().is_some_and(|s| s.locked) || (exists.is_some() && !req.overwrite) {
            rep.skills_skipped.push(skip("a skill with this name already exists".into()));
            continue;
        }
        let mut files = Vec::new();
        for (p, c) in &sk.files {
            let p = p.replace('\\', "/");
            if skills::valid_file_path(&p) && c.len() <= skills::MAX_FILE_BYTES && files.len() < skills::MAX_FILES {
                files.push((p, c.clone()));
            } else {
                rep.files_skipped.push(format!("{name}/{p}"));
            }
        }
        let action = if exists.is_some() { "edit" } else { "create" };
        match changes::apply_or_stage(&mut tx, owner, Change::SkillUpsert { action: action.into(), snapshot: snap, files }, &source()).await {
            Ok(o) => {
                if o.applied {
                    let actor = skills::Actor { kind: "import", evidence: serde_json::json!({ "source": "hermes" }) };
                    for (on, act) in [(sk.pinned, "pin"), (sk.locked, "lock")] {
                        if on {
                            if let Some(s) = skills::get_by_name(&mut tx, &name).await? {
                                skills::set_flag(&mut tx, owner, &s, &actor, act).await?;
                            }
                        }
                    }
                    rep.skills_imported.push(name);
                } else {
                    rep.skills_pending.push(name);
                }
                rep.cards.push(o.card);
            }
            Err(e) => rep.skills_skipped.push(skip(format!("{e:#}"))),
        }
    }
    tx.commit().await?;
    Ok(rep)
}

/// Read a Hermes home directory (`~/.hermes`) into an import request.
/// Bundled skills (listed in `skills/.bundled_manifest`) are left out unless `include_bundled`.
pub fn read_hermes_home(home: &Path, include_bundled: bool) -> anyhow::Result<ImportRequest> {
    let read = |p: &Path| -> Option<String> { std::fs::read_to_string(p).ok() };
    let mut req = ImportRequest {
        memory_md: read(&home.join("memories/MEMORY.md")),
        user_md: read(&home.join("memories/USER.md")),
        ..Default::default()
    };
    let root = home.join("skills");
    if !root.is_dir() {
        return Ok(req);
    }
    let bundled: Vec<String> = read(&root.join(".bundled_manifest"))
        .map(|m| {
            m.lines()
                .filter_map(|l| l.split([':', ' ', '\t', ',']).find(|t| !t.trim().is_empty()))
                .map(|t| t.trim().trim_matches('"').to_string())
                .collect()
        })
        .unwrap_or_default();
    let usage: Value = read(&root.join(".usage.json")).and_then(|u| serde_json::from_str(&u).ok()).unwrap_or(Value::Null);
    const EXCLUDED: &[&str] = &[".git", ".github", ".hub", ".archive", ".curator_backups", ".locks", ".hermes-dist", ".venv", "venv", "node_modules", "__pycache__"];
    const SUPPORT: &[&str] = &["references", "templates", "scripts", "assets"];

    fn walk(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            if p.is_dir() {
                if EXCLUDED.contains(&name.as_str()) || SUPPORT.contains(&name.as_str()) {
                    continue;
                }
                walk(&p, out);
            } else if name == "SKILL.md" {
                out.push(p);
            }
        }
    }
    fn files_under(dir: &Path, base: &Path, out: &mut BTreeMap<String, String>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                files_under(&p, base, out);
            } else if let (Ok(rel), Ok(text)) = (p.strip_prefix(base), std::fs::read_to_string(&p)) {
                out.insert(rel.to_string_lossy().replace('\\', "/"), text);
            }
        }
    }
    let mut found = Vec::new();
    walk(&root, &mut found);
    found.sort();
    for md in found {
        let sdir = md.parent().context("SKILL.md without a directory")?;
        let rel = sdir.strip_prefix(&root).unwrap_or(sdir).to_string_lossy().replace('\\', "/");
        let name = sdir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        if !include_bundled && bundled.iter().any(|b| *b == name || *b == rel) {
            continue;
        }
        let mut files = BTreeMap::new();
        for sub in SUPPORT {
            files_under(&sdir.join(sub), sdir, &mut files);
        }
        let rec = usage.get(&name).or_else(|| usage.get(&rel)).cloned().unwrap_or(Value::Null);
        req.skills.push(ImportSkill {
            dir: rel,
            skill_md: std::fs::read_to_string(&md).with_context(|| format!("reading {}", md.display()))?,
            files,
            pinned: rec["pinned"].as_bool().unwrap_or(false),
            locked: rec["locked"].as_bool().unwrap_or(false),
        });
    }
    Ok(req)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_memory_files() {
        let raw = "\u{feff}User's project is a Rust web service\n§\nThis machine runs Ubuntu 22.04\n§\n\n§\nThis machine runs Ubuntu 22.04";
        assert_eq!(parse_memory_file(raw), vec!["User's project is a Rust web service", "This machine runs Ubuntu 22.04"]);
        // A bare § inside an entry survives.
        assert_eq!(parse_memory_file("Price is § 5\n§\nsecond"), vec!["Price is § 5", "second"]);
    }

    #[test]
    fn categories() {
        assert_eq!(category_from_dir("deploy-k8s"), "general");
        assert_eq!(category_from_dir("devops/deploy-k8s"), "devops");
        assert_eq!(category_from_dir("a/b/x"), "a-b");
    }

    #[test]
    fn reads_a_hermes_home() {
        let d = std::env::temp_dir().join(format!("hermes-test-{}", Uuid::now_v7()));
        std::fs::create_dir_all(d.join("memories")).unwrap();
        std::fs::create_dir_all(d.join("skills/devops/deploy/references")).unwrap();
        std::fs::create_dir_all(d.join("skills/bundled-one")).unwrap();
        std::fs::write(d.join("memories/MEMORY.md"), "a\n§\nb").unwrap();
        std::fs::write(d.join("skills/devops/deploy/SKILL.md"), "---\nname: deploy\ndescription: Use when deploying.\n---\nSteps").unwrap();
        std::fs::write(d.join("skills/devops/deploy/references/notes.md"), "n").unwrap();
        std::fs::write(d.join("skills/bundled-one/SKILL.md"), "---\nname: bundled-one\ndescription: x\n---\ny").unwrap();
        std::fs::write(d.join("skills/.bundled_manifest"), "bundled-one:abc\n").unwrap();
        std::fs::write(d.join("skills/.usage.json"), r#"{"deploy": {"pinned": true}}"#).unwrap();
        let r = read_hermes_home(&d, false).unwrap();
        assert_eq!(r.memory_md.as_deref(), Some("a\n§\nb"));
        assert_eq!(r.skills.len(), 1);
        assert_eq!(r.skills[0].dir, "devops/deploy");
        assert!(r.skills[0].pinned);
        assert_eq!(r.skills[0].files.keys().collect::<Vec<_>>(), vec!["references/notes.md"]);
        assert_eq!(read_hermes_home(&d, true).unwrap().skills.len(), 2);
        let _ = std::fs::remove_dir_all(d);
    }
}
