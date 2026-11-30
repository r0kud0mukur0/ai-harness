//! Folders, tags, the prompt library and model presets. Every function takes a
//! tenant transaction; RLS confines writes to the owner and lets granted users
//! read shared presets and prompts.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

use crate::{
    db::{self, Tx, new_id},
    store::{CONV_COLS, Conversation},
};

/// Serde helper: a missing field is `None`, an explicit `null` is `Some(None)`.
pub fn double_option<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

// ---------- folders ----------

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct Folder {
    pub id: Uuid,
    pub parent_id: Option<Uuid>,
    pub name: String,
    pub expanded: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const FOLDER_COLS: &str = "id, parent_id, name, expanded, created_at, updated_at";

pub fn clean_name(name: &str) -> Result<String, String> {
    let n = name.trim();
    if n.is_empty() || n.chars().count() > 200 {
        return Err("name must be 1 to 200 characters".into());
    }
    Ok(n.to_string())
}

pub async fn list_folders(tx: &mut Tx) -> sqlx::Result<Vec<Folder>> {
    sqlx::query_as(&format!("SELECT {FOLDER_COLS} FROM folders ORDER BY lower(name), id")).fetch_all(&mut **tx).await
}

pub async fn create_folder(tx: &mut Tx, owner: Uuid, name: &str, parent: Option<Uuid>) -> sqlx::Result<Folder> {
    sqlx::query_as(&format!(
        "INSERT INTO folders (id, owner_id, parent_id, name) VALUES ($1, $2, $3, $4) RETURNING {FOLDER_COLS}"
    ))
    .bind(new_id())
    .bind(owner)
    .bind(parent)
    .bind(name)
    .fetch_one(&mut **tx)
    .await
}

/// True if `candidate` is `folder` itself or one of its descendants (a move there would make a cycle).
pub async fn is_descendant(tx: &mut Tx, folder: Uuid, candidate: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "WITH RECURSIVE sub(id) AS (SELECT $1::uuid UNION SELECT f.id FROM folders f JOIN sub ON f.parent_id = sub.id)
         SELECT EXISTS (SELECT 1 FROM sub WHERE id = $2)",
    )
    .bind(folder)
    .bind(candidate)
    .fetch_one(&mut **tx)
    .await
}

pub async fn update_folder(
    tx: &mut Tx,
    id: Uuid,
    name: Option<&str>,
    parent: Option<Option<Uuid>>,
    expanded: Option<bool>,
) -> sqlx::Result<Folder> {
    sqlx::query_as(&format!(
        "UPDATE folders SET name = COALESCE($2, name), parent_id = CASE WHEN $3 THEN $4 ELSE parent_id END,
           expanded = COALESCE($5, expanded), updated_at = now()
         WHERE id = $1 RETURNING {FOLDER_COLS}"
    ))
    .bind(id)
    .bind(name)
    .bind(parent.is_some())
    .bind(parent.flatten())
    .bind(expanded)
    .fetch_one(&mut **tx)
    .await
}

pub async fn delete_folder(tx: &mut Tx, id: Uuid) -> sqlx::Result<bool> {
    // Sub-folders cascade; conversations fall back to "no folder" (ON DELETE SET NULL).
    let r = sqlx::query("DELETE FROM folders WHERE id = $1").bind(id).execute(&mut **tx).await?;
    Ok(r.rows_affected() > 0)
}

// ---------- tags ----------

pub fn clean_tags(tags: &[String]) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for t in tags {
        let t = t.trim().trim_start_matches('#').to_lowercase();
        if t.is_empty() {
            continue;
        }
        if t.chars().count() > 64 {
            return Err("tags are at most 64 characters".into());
        }
        if !out.contains(&t) {
            out.push(t);
        }
    }
    if out.len() > 30 {
        return Err("at most 30 tags per chat".into());
    }
    out.sort();
    Ok(out)
}

pub async fn set_tags(tx: &mut Tx, owner: Uuid, conversation: Uuid, tags: &[String]) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM conversation_tags WHERE conversation_id = $1 AND NOT (tag = ANY($2))")
        .bind(conversation)
        .bind(tags)
        .execute(&mut **tx)
        .await?;
    sqlx::query(
        "INSERT INTO conversation_tags (owner_id, conversation_id, tag) SELECT $1, $2, unnest($3::text[])
         ON CONFLICT DO NOTHING",
    )
    .bind(owner)
    .bind(conversation)
    .bind(tags)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[derive(Debug, Serialize, FromRow)]
pub struct TagCount {
    pub tag: String,
    pub count: i64,
}

pub async fn list_tags(tx: &mut Tx) -> sqlx::Result<Vec<TagCount>> {
    sqlx::query_as(
        "SELECT t.tag, count(*) AS count FROM conversation_tags t
         JOIN conversations c ON c.id = t.conversation_id AND c.deleted_at IS NULL
         GROUP BY t.tag ORDER BY count(*) DESC, t.tag",
    )
    .fetch_all(&mut **tx)
    .await
}

// ---------- prompts ----------

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct Prompt {
    pub id: Uuid,
    pub command: String,
    pub title: String,
    pub content: String,
    pub tags: Vec<String>,
    pub owned: bool,
    pub owner_name: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const PROMPT_COLS: &str = "p.id, p.command, p.title, p.content, p.tags, \
     p.owner_id = nullif(current_setting('harness.user_id', true), '')::uuid AS owned, \
     (SELECT u.name FROM users u WHERE u.id = p.owner_id) AS owner_name, p.created_at, p.updated_at";

pub fn clean_command(c: &str) -> Result<String, String> {
    let c = c.trim().trim_start_matches('/').to_lowercase();
    let ok = !c.is_empty()
        && c.len() <= 64
        && c.chars().next().is_some_and(|ch| ch.is_ascii_alphanumeric())
        && c.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_');
    if ok { Ok(c) } else { Err("command must be letters, digits, - or _ (at most 64)".into()) }
}

pub async fn list_prompts(tx: &mut Tx) -> sqlx::Result<Vec<Prompt>> {
    sqlx::query_as(&format!("SELECT {PROMPT_COLS} FROM prompts p ORDER BY owned DESC, p.command"))
        .fetch_all(&mut **tx)
        .await
}

pub async fn get_prompt(tx: &mut Tx, id: Uuid) -> sqlx::Result<Prompt> {
    sqlx::query_as(&format!("SELECT {PROMPT_COLS} FROM prompts p WHERE p.id = $1")).bind(id).fetch_one(&mut **tx).await
}

pub async fn create_prompt(
    tx: &mut Tx,
    owner: Uuid,
    command: &str,
    title: &str,
    content: &str,
    tags: &[String],
) -> sqlx::Result<Prompt> {
    let id = new_id();
    sqlx::query("INSERT INTO prompts (id, owner_id, command, title, content, tags) VALUES ($1, $2, $3, $4, $5, $6)")
        .bind(id)
        .bind(owner)
        .bind(command)
        .bind(title)
        .bind(content)
        .bind(tags)
        .execute(&mut **tx)
        .await?;
    add_prompt_version(tx, owner, id, title, content, "created").await?;
    get_prompt(tx, id).await
}

pub async fn add_prompt_version(tx: &mut Tx, owner: Uuid, prompt: Uuid, title: &str, content: &str, note: &str) -> sqlx::Result<()> {
    sqlx::query("INSERT INTO prompt_versions (id, owner_id, prompt_id, title, content, note) VALUES ($1, $2, $3, $4, $5, $6)")
        .bind(new_id())
        .bind(owner)
        .bind(prompt)
        .bind(title)
        .bind(content)
        .bind(note)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Update an owned prompt; a changed title or content is recorded as a version.
#[allow(clippy::too_many_arguments)]
pub async fn update_prompt(
    tx: &mut Tx,
    owner: Uuid,
    id: Uuid,
    command: Option<&str>,
    title: Option<&str>,
    content: Option<&str>,
    tags: Option<&[String]>,
    note: &str,
) -> sqlx::Result<Prompt> {
    let before = get_prompt(tx, id).await?;
    let r = sqlx::query(
        "UPDATE prompts SET command = COALESCE($2, command), title = COALESCE($3, title),
           content = COALESCE($4, content), tags = COALESCE($5, tags), updated_at = now()
         WHERE id = $1 AND owner_id = $6",
    )
    .bind(id)
    .bind(command)
    .bind(title)
    .bind(content)
    .bind(tags)
    .bind(owner)
    .execute(&mut **tx)
    .await?;
    if r.rows_affected() == 0 {
        return Err(sqlx::Error::RowNotFound);
    }
    let after = get_prompt(tx, id).await?;
    if after.title != before.title || after.content != before.content {
        add_prompt_version(tx, owner, id, &after.title, &after.content, note).await?;
    }
    Ok(after)
}

pub async fn delete_owned(tx: &mut Tx, table: &str, owner: Uuid, id: Uuid) -> sqlx::Result<bool> {
    debug_assert!(table == "prompts" || table == "model_presets");
    let r = sqlx::query(&format!("DELETE FROM {table} WHERE id = $1 AND owner_id = $2"))
        .bind(id)
        .bind(owner)
        .execute(&mut **tx)
        .await?;
    if r.rows_affected() > 0 {
        let rtype = if table == "prompts" { "prompt" } else { "preset" };
        sqlx::query("DELETE FROM grants WHERE resource_type = $1 AND resource_id = $2")
            .bind(rtype)
            .bind(id)
            .execute(&mut **tx)
            .await?;
    }
    Ok(r.rows_affected() > 0)
}

#[derive(Debug, Serialize, FromRow)]
pub struct PromptVersion {
    pub id: Uuid,
    pub title: String,
    pub content: String,
    pub note: String,
    pub created_at: DateTime<Utc>,
}

/// Versions are owner-only (RLS on prompt_versions).
pub async fn prompt_versions(tx: &mut Tx, id: Uuid) -> sqlx::Result<Vec<PromptVersion>> {
    sqlx::query_as(
        "SELECT id, title, content, note, created_at FROM prompt_versions WHERE prompt_id = $1 ORDER BY created_at DESC, id DESC",
    )
    .bind(id)
    .fetch_all(&mut **tx)
    .await
}

// ---------- presets ----------

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct Preset {
    pub id: Uuid,
    pub name: String,
    pub description: String,
    pub base_model: String,
    pub system_prompt: Option<String>,
    pub params: Value,
    pub owned: bool,
    pub owner_name: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const PRESET_COLS: &str = "p.id, p.name, p.description, p.base_model, p.system_prompt, p.params, \
     p.owner_id = nullif(current_setting('harness.user_id', true), '')::uuid AS owned, \
     (SELECT u.name FROM users u WHERE u.id = p.owner_id) AS owner_name, p.created_at, p.updated_at";

const PARAM_KEYS: &[&str] = &["temperature", "top_p", "max_tokens", "presence_penalty", "frequency_penalty", "seed", "stop"];

/// Keep only known sampling parameters with sane types; anything else is an error.
pub fn clean_params(v: &Value) -> Result<Value, String> {
    let Value::Object(m) = v else {
        return if v.is_null() { Ok(Value::Object(Map::new())) } else { Err("params must be an object".into()) };
    };
    let mut out = Map::new();
    for (k, val) in m {
        if val.is_null() {
            continue;
        }
        if !PARAM_KEYS.contains(&k.as_str()) {
            return Err(format!("unknown param {k:?} (allowed: {})", PARAM_KEYS.join(", ")));
        }
        let ok = match k.as_str() {
            "stop" => val.is_string() || val.as_array().is_some_and(|a| a.len() <= 4 && a.iter().all(Value::is_string)),
            "max_tokens" | "seed" => val.as_u64().is_some(),
            "temperature" => val.as_f64().is_some_and(|f| (0.0..=2.0).contains(&f)),
            "top_p" => val.as_f64().is_some_and(|f| (0.0..=1.0).contains(&f)),
            _ => val.as_f64().is_some_and(|f| (-2.0..=2.0).contains(&f)),
        };
        if !ok {
            return Err(format!("param {k:?} has an invalid value"));
        }
        out.insert(k.clone(), val.clone());
    }
    Ok(Value::Object(out))
}

pub async fn list_presets(tx: &mut Tx) -> sqlx::Result<Vec<Preset>> {
    sqlx::query_as(&format!("SELECT {PRESET_COLS} FROM model_presets p ORDER BY owned DESC, lower(p.name)"))
        .fetch_all(&mut **tx)
        .await
}

pub async fn get_preset(tx: &mut Tx, id: Uuid) -> sqlx::Result<Preset> {
    sqlx::query_as(&format!("SELECT {PRESET_COLS} FROM model_presets p WHERE p.id = $1")).bind(id).fetch_one(&mut **tx).await
}

pub struct PresetInput<'a> {
    pub name: Option<&'a str>,
    pub description: Option<&'a str>,
    pub base_model: Option<&'a str>,
    /// Some("") clears it.
    pub system_prompt: Option<&'a str>,
    pub params: Option<&'a Value>,
}

pub async fn create_preset(tx: &mut Tx, owner: Uuid, p: PresetInput<'_>) -> sqlx::Result<Preset> {
    let id = new_id();
    sqlx::query(
        "INSERT INTO model_presets (id, owner_id, name, description, base_model, system_prompt, params)
         VALUES ($1, $2, $3, $4, $5, NULLIF($6, ''), $7)",
    )
    .bind(id)
    .bind(owner)
    .bind(p.name.unwrap_or_default())
    .bind(p.description.unwrap_or_default())
    .bind(p.base_model.unwrap_or_default())
    .bind(p.system_prompt.unwrap_or_default())
    .bind(p.params.cloned().unwrap_or_else(|| Value::Object(Map::new())))
    .execute(&mut **tx)
    .await?;
    get_preset(tx, id).await
}

pub async fn update_preset(tx: &mut Tx, owner: Uuid, id: Uuid, p: PresetInput<'_>) -> sqlx::Result<Preset> {
    let r = sqlx::query(
        "UPDATE model_presets SET name = COALESCE($3, name), description = COALESCE($4, description),
           base_model = COALESCE($5, base_model),
           system_prompt = CASE WHEN $6::text IS NULL THEN system_prompt ELSE NULLIF($6, '') END,
           params = COALESCE($7, params), updated_at = now()
         WHERE id = $1 AND owner_id = $2",
    )
    .bind(id)
    .bind(owner)
    .bind(p.name)
    .bind(p.description)
    .bind(p.base_model)
    .bind(p.system_prompt)
    .bind(p.params)
    .execute(&mut **tx)
    .await?;
    if r.rows_affected() == 0 {
        return Err(sqlx::Error::RowNotFound);
    }
    get_preset(tx, id).await
}

// ---------- conversations <-> folders / presets ----------

/// After creating a conversation: put it in a folder and/or bind a preset (and its params).
pub async fn attach_new_conversation(
    tx: &mut Tx,
    id: Uuid,
    folder: Option<Uuid>,
    preset: Option<&Preset>,
) -> sqlx::Result<Conversation> {
    sqlx::query_as(&format!(
        "UPDATE conversations SET folder_id = $2, preset_id = $3, params = $4 WHERE id = $1 RETURNING {CONV_COLS}"
    ))
    .bind(id)
    .bind(folder)
    .bind(preset.map(|p| p.id))
    .bind(preset.map(|p| p.params.clone()).filter(|v| v.as_object().is_some_and(|o| !o.is_empty())))
    .fetch_one(&mut **tx)
    .await
}

/// Copy a preset's params onto a conversation (`preset` None clears them).
pub async fn set_conversation_params(tx: &mut Tx, id: Uuid, preset: Option<Uuid>) -> sqlx::Result<Conversation> {
    let params = match preset {
        Some(p) => Some(get_preset(tx, p).await?.params).filter(|v| v.as_object().is_some_and(|o| !o.is_empty())),
        None => None,
    };
    sqlx::query_as(&format!("UPDATE conversations SET params = $2 WHERE id = $1 RETURNING {CONV_COLS}"))
        .bind(id)
        .bind(params)
        .fetch_one(&mut **tx)
        .await
}

/// Sampling params for a run (None on any error: a reply should not fail over them).
pub async fn conversation_params(pool: &PgPool, owner: Uuid, conversation: Uuid) -> Option<Value> {
    let mut tx = db::tenant_tx(pool, owner).await.ok()?;
    let v: Option<Value> = sqlx::query_scalar("SELECT params FROM conversations WHERE id = $1")
        .bind(conversation)
        .fetch_optional(&mut *tx)
        .await
        .ok()
        .flatten();
    let _ = tx.commit().await;
    v.filter(|v| v.as_object().is_some_and(|o| !o.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn params_are_validated() {
        assert_eq!(clean_params(&json!({"temperature": 0.3, "max_tokens": 100})).unwrap(), json!({"temperature": 0.3, "max_tokens": 100}));
        assert!(clean_params(&json!({"temperature": 5})).is_err());
        assert!(clean_params(&json!({"model": "x"})).is_err());
        assert!(clean_params(&json!("x")).is_err());
        assert_eq!(clean_params(&Value::Null).unwrap(), json!({}));
        assert_eq!(clean_params(&json!({"seed": null})).unwrap(), json!({}));
    }

    #[test]
    fn commands_and_tags() {
        assert_eq!(clean_command("/Review-Code").unwrap(), "review-code");
        assert!(clean_command("-x").is_err());
        assert!(clean_command("a b").is_err());
        assert_eq!(clean_tags(&["Work".into(), "#work".into(), " ".into(), "b".into()]).unwrap(), vec!["b", "work"]);
    }
}
