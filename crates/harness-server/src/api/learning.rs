//! HTTP API for memory, skills, learned cards and the learning loop.

use std::convert::Infallible;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    AppState,
    auth::AuthUser,
    db,
    error::{ApiError, ApiResult},
    learning::{self, changes, curator, hermes, memory, review, skills, tools::validate_snapshot},
};

fn bad(e: impl std::fmt::Display) -> ApiError {
    ApiError::BadRequest(e.to_string())
}

/// anyhow errors from the learning layer: missing rows are 404, the rest are the caller's fault.
fn learn_err(e: anyhow::Error) -> ApiError {
    match e.downcast_ref::<sqlx::Error>() {
        Some(sqlx::Error::RowNotFound) => ApiError::NotFound,
        Some(_) => ApiError::Internal(e),
        None => ApiError::BadRequest(format!("{e:#}")),
    }
}

// ---------- settings ----------

pub async fn get_settings(State(st): State<AppState>, u: AuthUser) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let s = learning::settings(&mut tx).await?;
    tx.commit().await?;
    Ok(Json(json!(s)))
}

#[derive(Deserialize)]
pub struct SettingsPatch {
    memory_enabled: Option<bool>,
    review_enabled: Option<bool>,
    auto_apply: Option<bool>,
}

pub async fn patch_settings(State(st): State<AppState>, u: AuthUser, Json(b): Json<SettingsPatch>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let s = learning::update_settings(&mut tx, u.user.id, b.memory_enabled, b.review_enabled, b.auto_apply).await?;
    tx.commit().await?;
    Ok(Json(json!(s)))
}

// ---------- memory ----------

#[derive(Deserialize)]
pub struct MemoryQuery {
    store: Option<String>,
    status: Option<String>,
    q: Option<String>,
    #[serde(default)]
    compact: bool,
    limit: Option<i64>,
}

pub async fn list_memory(State(st): State<AppState>, u: AuthUser, Query(q): Query<MemoryQuery>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let search = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let data = if q.compact {
        json!(memory::search_cards(&mut tx, q.store.as_deref(), search, q.limit.unwrap_or(30)).await?)
    } else {
        json!(memory::list(&mut tx, q.store.as_deref(), q.status.as_deref(), search).await?)
    };
    tx.commit().await?;
    Ok(Json(json!({ "data": data })))
}

pub async fn get_memory(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let entry = memory::get(&mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(json!(entry)))
}

pub async fn export_memory(State(st): State<AppState>, u: AuthUser) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let data = memory::list(&mut tx, None, None, None).await?;
    tx.commit().await?;
    Ok(Json(json!({ "version": 1, "data": data })))
}

#[derive(Deserialize)]
pub struct NewMemory {
    #[serde(default = "default_store")]
    store: String,
    content: String,
    valid_from: Option<chrono::DateTime<chrono::Utc>>,
    valid_until: Option<chrono::DateTime<chrono::Utc>>,
}
fn default_store() -> String {
    "memory".into()
}

pub async fn create_memory(State(st): State<AppState>, u: AuthUser, Json(b): Json<NewMemory>) -> ApiResult<(StatusCode, Json<Value>)> {
    if !memory::valid_store(&b.store) {
        return Err(bad("store must be \"memory\" or \"user\""));
    }
    if !memory::valid_interval(b.valid_from, b.valid_until) {
        return Err(bad("valid_from must be earlier than valid_until"));
    }
    let content = memory::clean(&b.content).map_err(bad)?;
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    if memory::find_duplicate(&mut tx, &b.store, &content).await?.is_some() {
        return Err(ApiError::Conflict("that is already remembered".into()));
    }
    let mut e = memory::insert(&mut tx, u.user.id, &b.store, &content, &memory::Provenance::user()).await?;
    if b.valid_from.is_some() || b.valid_until.is_some() {
        e = memory::set_validity(&mut tx, e.id, b.valid_from, b.valid_until).await?;
    }
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(json!(e))))
}

#[derive(Deserialize)]
pub struct MemoryPatch {
    content: Option<String>,
    store: Option<String>,
    /// "active" or "archived"
    status: Option<String>,
    #[serde(default, deserialize_with = "super::nullable")]
    valid_from: Option<Option<chrono::DateTime<chrono::Utc>>>,
    #[serde(default, deserialize_with = "super::nullable")]
    valid_until: Option<Option<chrono::DateTime<chrono::Utc>>>,
}

pub async fn patch_memory(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>, Json(b): Json<MemoryPatch>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let mut e = memory::get(&mut tx, id).await?;
    if let Some(c) = &b.content {
        e = memory::set_content(&mut tx, id, &memory::clean(c).map_err(bad)?).await?;
    }
    if let Some(s) = &b.store {
        if !memory::valid_store(s) {
            return Err(bad("store must be \"memory\" or \"user\""));
        }
        e = memory::set_store(&mut tx, id, s).await?;
    }
    if let Some(s) = &b.status {
        if s != "active" && s != "archived" {
            return Err(bad("status must be \"active\" or \"archived\""));
        }
        e = memory::set_status(&mut tx, id, s).await?;
    }
    if b.valid_from.is_some() || b.valid_until.is_some() {
        let from = b.valid_from.unwrap_or(e.valid_from);
        let until = b.valid_until.unwrap_or(e.valid_until);
        if !memory::valid_interval(from, until) {
            return Err(bad("valid_from must be earlier than valid_until"));
        }
        e = memory::set_validity(&mut tx, id, from, until).await?;
    }
    // A user edit is the user vouching for the text.
    if b.content.is_some() {
        sqlx::query("UPDATE memory_entries SET tainted = FALSE, taint_reasons = '[]' WHERE id = $1").bind(id).execute(&mut *tx).await?;
        e = memory::get(&mut tx, id).await?;
    }
    tx.commit().await?;
    Ok(Json(json!(e)))
}

#[derive(Deserialize)]
pub struct MemoryDeleteQuery {
    #[serde(default)]
    permanent: bool,
}

pub async fn delete_memory(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>, Query(q): Query<MemoryDeleteQuery>) -> ApiResult<StatusCode> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let gone = if q.permanent { memory::forget(&mut tx, id).await? } else { memory::remove(&mut tx, id).await? };
    tx.commit().await?;
    if gone { Ok(StatusCode::NO_CONTENT) } else { Err(ApiError::NotFound) }
}

// ---------- skills ----------

#[derive(Deserialize)]
pub struct SkillsQuery {
    #[serde(default)]
    archived: bool,
    /// Leave out each skill's body and metadata (list screens; hundreds of skills stay small).
    #[serde(default)]
    summary: bool,
}

pub async fn list_skills(State(st): State<AppState>, u: AuthUser, Query(q): Query<SkillsQuery>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let data = skills::list(&mut tx, q.archived).await?;
    tx.commit().await?;
    let mut data = serde_json::to_value(data).map_err(|e| ApiError::Internal(e.into()))?;
    if q.summary {
        for s in data.as_array_mut().into_iter().flatten() {
            if let Some(o) = s.as_object_mut() {
                o.remove("body");
                o.remove("metadata");
            }
        }
    }
    Ok(Json(json!({ "data": data })))
}

async fn skill_json(tx: &mut db::Tx, s: &skills::Skill) -> ApiResult<Value> {
    let snap = skills::snapshot_of(tx, s).await?;
    Ok(json!({ "skill": s, "files": snap.files.keys().collect::<Vec<_>>(), "skill_md": skills::render_skill_md(&snap) }))
}

pub async fn get_skill(State(st): State<AppState>, u: AuthUser, Path(name): Path<String>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let s = skills::get_by_name(&mut tx, &name).await?.ok_or(ApiError::NotFound)?;
    let v = skill_json(&mut tx, &s).await?;
    tx.commit().await?;
    Ok(Json(v))
}

#[derive(Deserialize)]
pub struct SkillFileQuery {
    path: String,
}

pub async fn get_skill_file(State(st): State<AppState>, u: AuthUser, Path(name): Path<String>, Query(q): Query<SkillFileQuery>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let s = skills::get_by_name(&mut tx, &name).await?.ok_or(ApiError::NotFound)?;
    let c = skills::read_file(&mut tx, s.id, &q.path).await?.ok_or(ApiError::NotFound)?;
    tx.commit().await?;
    Ok(Json(json!({ "path": q.path, "content": c })))
}

#[derive(Deserialize, Default)]
pub struct SkillBody {
    name: Option<String>,
    description: Option<String>,
    category: Option<String>,
    triggers: Option<Vec<String>>,
    body: Option<String>,
    /// A whole SKILL.md (frontmatter + body) instead of the separate fields.
    skill_md: Option<String>,
    pinned: Option<bool>,
    locked: Option<bool>,
    /// "active" | "archived"
    state: Option<String>,
}

fn merge(snap: &mut skills::Snapshot, b: &SkillBody) {
    if let Some(md) = &b.skill_md {
        let d = skills::parse_skill_md(md);
        snap.body = d.body;
        if let Some(x) = d.description {
            snap.description = x;
        }
        if let Some(x) = d.category {
            snap.category = skills::slugify(&x);
        }
        if !d.triggers.is_empty() {
            snap.triggers = d.triggers;
        }
        if d.license.is_some() {
            snap.license = d.license;
        }
    }
    if let Some(x) = &b.description {
        snap.description = x.trim().to_string();
    }
    if let Some(x) = &b.category {
        snap.category = skills::slugify(x);
    }
    if let Some(x) = &b.triggers {
        snap.triggers = x.iter().map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect();
    }
    if let Some(x) = &b.body {
        snap.body = x.trim().to_string();
    }
    if snap.category.is_empty() {
        snap.category = "general".into();
    }
}

pub async fn create_skill(State(st): State<AppState>, u: AuthUser, Json(b): Json<SkillBody>) -> ApiResult<(StatusCode, Json<Value>)> {
    let md_name = b.skill_md.as_deref().and_then(|m| skills::parse_skill_md(m).name);
    let name = b.name.clone().or(md_name).ok_or_else(|| bad("name is required"))?;
    let mut snap = skills::Snapshot { name: skills::slugify(&name), state: "active".into(), ..Default::default() };
    merge(&mut snap, &b);
    validate_snapshot(&snap).map_err(bad)?;
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    if skills::get_by_name(&mut tx, &snap.name).await?.is_some() {
        return Err(ApiError::Conflict(format!("a skill named {} already exists", snap.name)));
    }
    let (s, _) = skills::apply_snapshot(&mut tx, u.user.id, &snap, &skills::Actor::user(), "create", "user", false, None).await.map_err(learn_err)?;
    let v = skill_json(&mut tx, &s).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(v)))
}

pub async fn patch_skill(State(st): State<AppState>, u: AuthUser, Path(name): Path<String>, Json(b): Json<SkillBody>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let mut s = skills::get_by_name(&mut tx, &name).await?.ok_or(ApiError::NotFound)?;
    let actor = skills::Actor::user();
    let content_change = b.skill_md.is_some() || b.description.is_some() || b.category.is_some() || b.triggers.is_some() || b.body.is_some();
    if content_change {
        let mut snap = skills::snapshot_of(&mut tx, &s).await?;
        merge(&mut snap, &b);
        validate_snapshot(&snap).map_err(bad)?;
        s = skills::apply_snapshot(&mut tx, u.user.id, &snap, &actor, "edit", "user", false, None).await.map_err(learn_err)?.0;
        // The user's own edit clears the taint mark.
        sqlx::query("UPDATE skills SET tainted = FALSE WHERE id = $1").bind(s.id).execute(&mut *tx).await?;
    }
    for (flag, on, off) in [(b.pinned, "pin", "unpin"), (b.locked, "lock", "unlock")] {
        if let Some(v) = flag {
            let now = if on == "pin" { s.pinned } else { s.locked };
            if v != now {
                s = skills::set_flag(&mut tx, u.user.id, &s, &actor, if v { on } else { off }).await.map_err(learn_err)?;
            }
        }
    }
    if let Some(state) = &b.state {
        let action = match state.as_str() {
            "archived" => "archive",
            "active" => "restore",
            _ => return Err(bad("state must be \"active\" or \"archived\"")),
        };
        if &s.state != state {
            s = skills::set_flag(&mut tx, u.user.id, &s, &actor, action).await.map_err(learn_err)?;
            // A restore counts as use, or the curator would archive it again on its next pass.
            if action == "restore" {
                sqlx::query("UPDATE skills SET last_used_at = now() WHERE id = $1").bind(s.id).execute(&mut *tx).await?;
            }
        }
    }
    let s = skills::get_by_name(&mut tx, &s.name).await?.ok_or(ApiError::NotFound)?;
    let v = skill_json(&mut tx, &s).await?;
    tx.commit().await?;
    Ok(Json(v))
}

pub async fn delete_skill(State(st): State<AppState>, u: AuthUser, Path(name): Path<String>) -> ApiResult<StatusCode> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let s = skills::get_by_name(&mut tx, &name).await?.ok_or(ApiError::NotFound)?;
    skills::delete(&mut tx, u.user.id, &s, &skills::Actor::user()).await.map_err(learn_err)?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct LedgerQuery {
    name: Option<String>,
    limit: Option<i64>,
}

pub async fn ledger(State(st): State<AppState>, u: AuthUser, Query(q): Query<LedgerQuery>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let data = skills::ledger(&mut tx, q.name.as_deref(), q.limit.unwrap_or(100).clamp(1, 500)).await?;
    tx.commit().await?;
    Ok(Json(json!({ "data": data })))
}

pub async fn skill_ledger(State(st): State<AppState>, u: AuthUser, Path(name): Path<String>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let data = skills::ledger(&mut tx, Some(&name), 200).await?;
    tx.commit().await?;
    Ok(Json(json!({ "data": data })))
}

/// One ledger entry with the skill's text before and after (for a diff view).
pub async fn ledger_entry(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let e = skills::ledger_entry(&mut tx, id).await?;
    let before = match &e.before_hash {
        Some(h) => Some(skills::render_skill_md(&skills::load_snapshot(&mut tx, h).await.map_err(learn_err)?)),
        None => None,
    };
    let after = match &e.after_hash {
        Some(h) => Some(skills::render_skill_md(&skills::load_snapshot(&mut tx, h).await.map_err(learn_err)?)),
        None => None,
    };
    tx.commit().await?;
    Ok(Json(json!({ "entry": e, "before": before, "after": after })))
}

pub async fn rollback(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let entry = skills::ledger_entry(&mut tx, id).await?;
    let s = skills::rollback(&mut tx, u.user.id, id, &skills::Actor::user()).await.map_err(learn_err)?;
    // Cards for this change and any later ones on the same skill no longer describe
    // what is there, so they can't be undone on their own any more.
    let superseded = changes::supersede_skill_cards(&mut tx, &entry.skill_name, entry.created_at).await?;
    let v = match &s {
        Some(s) => skill_json(&mut tx, s).await?,
        None => json!({ "skill": null }),
    };
    tx.commit().await?;
    for c in superseded {
        st.learning.publish(u.user.id, "learning.updated", json!(c));
    }
    Ok(Json(v))
}

// ---------- learned cards ----------

#[derive(Deserialize)]
pub struct CardsQuery {
    status: Option<String>,
    conversation_id: Option<Uuid>,
    limit: Option<i64>,
}

pub async fn list_cards(State(st): State<AppState>, u: AuthUser, Query(q): Query<CardsQuery>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let data = changes::list(&mut tx, q.status.as_deref(), q.conversation_id, q.limit.unwrap_or(100).clamp(1, 500)).await?;
    let pending: i64 = sqlx::query_scalar("SELECT count(*) FROM learning_events WHERE status = 'pending'").fetch_one(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(json!({ "data": data, "pending": pending })))
}

async fn card_action(st: &AppState, u: &AuthUser, id: Uuid, what: &str) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let card = match what {
        "approve" => changes::approve(&mut tx, u.user.id, id).await,
        "reject" => changes::reject(&mut tx, id).await,
        _ => changes::undo(&mut tx, u.user.id, id).await,
    }
    .map_err(learn_err)?;
    tx.commit().await?;
    st.learning.publish(u.user.id, "learning.updated", json!(card));
    Ok(Json(json!(card)))
}

pub async fn approve_card(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    card_action(&st, &u, id, "approve").await
}
pub async fn reject_card(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    card_action(&st, &u, id, "reject").await
}
pub async fn undo_card(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    card_action(&st, &u, id, "undo").await
}

/// Live learned cards for this user (background review results, approvals from other devices).
pub async fn events(State(st): State<AppState>, u: AuthUser) -> Response {
    let mut rx = st.learning.subscribe(u.user.id);
    let s = async_stream::stream! {
        yield Ok::<_, Infallible>(Event::default().event("learning.hello").data("{}"));
        loop {
            match rx.recv().await {
                Ok(v) => {
                    let kind = v["event"].as_str().unwrap_or("learning.learned").to_string();
                    yield Ok(Event::default().event(kind).data(v["data"].to_string()));
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
    };
    Sse::new(s).keep_alive(KeepAlive::default()).into_response()
}

// ---------- loop controls ----------

/// Review a conversation now, regardless of the turn counter.
pub async fn review_now(State(st): State<AppState>, u: AuthUser, Path(conversation_id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    crate::store::get_conversation(&mut tx, conversation_id).await?;
    tx.commit().await?;
    let cards = review::review_conversation(&st, u.user.id, conversation_id, true).await.map_err(|e| ApiError::Upstream(format!("{e:#}")))?;
    Ok(Json(json!({ "data": cards })))
}

pub async fn curate_now(State(st): State<AppState>, u: AuthUser) -> ApiResult<Json<Value>> {
    let report = curator::curate_user(&st.db, u.user.id).await.map_err(ApiError::Internal)?;
    Ok(Json(report))
}

pub async fn import_hermes(State(st): State<AppState>, u: AuthUser, Json(b): Json<hermes::ImportRequest>) -> ApiResult<Json<Value>> {
    let report = hermes::import(&st.db, u.user.id, b).await.map_err(learn_err)?;
    for c in report.cards.iter() {
        st.learning.publish(u.user.id, "learning.learned", json!(c));
    }
    Ok(Json(json!(report)))
}

/// Owner-private evidence for bounded answer comparisons; never shared with project members.
#[derive(Deserialize)] pub struct ExperimentQuery { card_id: Option<Uuid> }
pub async fn experiments(State(st): State<AppState>, u: AuthUser, Query(q): Query<ExperimentQuery>) -> ApiResult<Json<Value>> {
    let mut tx=db::tenant_tx(&st.db,u.user.id).await?;
    let rows:Vec<Value>=sqlx::query_scalar("SELECT jsonb_build_object('id',e.id,'conversation_id',e.conversation_id,'project_id',e.project_id,'card_id',e.card_id,'created_at',e.created_at,'evidence',e.evidence) FROM learning_experiments e WHERE ($1::uuid IS NULL OR e.card_id=$1) ORDER BY created_at DESC LIMIT 50").bind(q.card_id).fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(json!({"data":rows})))
}

// ---------- built-in skill catalog ----------
//
// A folder of ready-made skills the server offers to every user
// (`HARNESS_SKILL_CATALOG_DIR`, laid out as `<source>/<skill>/SKILL.md` with an
// `index.json` listing them). Adding one copies its SKILL.md into the user's own
// skills, where it can be edited like any other.

fn catalog_dir() -> Option<std::path::PathBuf> {
    std::env::var("HARNESS_SKILL_CATALOG_DIR").ok().filter(|s| !s.trim().is_empty()).map(std::path::PathBuf::from)
}

fn catalog_index() -> ApiResult<Vec<Value>> {
    let Some(dir) = catalog_dir() else { return Ok(Vec::new()) };
    let raw = match std::fs::read_to_string(dir.join("index.json")) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(ApiError::Internal(e.into())),
    };
    let v: Value = serde_json::from_str(&raw).map_err(|e| ApiError::Internal(e.into()))?;
    Ok(v["skills"].as_array().cloned().unwrap_or_default())
}

#[derive(Deserialize)]
pub struct CatalogQuery {
    q: Option<String>,
}

pub async fn skill_catalog(State(st): State<AppState>, u: AuthUser, Query(q): Query<CatalogQuery>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let mine: std::collections::HashSet<String> = skills::list(&mut tx, true).await?.into_iter().map(|s| s.name).collect();
    tx.commit().await?;
    let needle = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_lowercase);
    let data: Vec<Value> = catalog_index()?
        .into_iter()
        .filter(|e| {
            needle.as_ref().is_none_or(|n| {
                e["name"].as_str().unwrap_or("").to_lowercase().contains(n) || e["description"].as_str().unwrap_or("").to_lowercase().contains(n)
            })
        })
        .map(|e| {
            let installed = mine.contains(&skills::slugify(e["name"].as_str().unwrap_or("")));
            json!({
                "id": e["id"], "name": e["name"], "description": e["description"], "source": e["source"], "collection": e["collection"],
                "featured": e["featured"].as_bool().unwrap_or(false), "license": e["license"], "installed": installed,
            })
        })
        .collect();
    Ok(Json(json!({ "data": data })))
}

#[derive(Deserialize)]
pub struct CatalogInstall {
    id: String,
}

pub async fn install_catalog_skill(State(st): State<AppState>, u: AuthUser, Json(b): Json<CatalogInstall>) -> ApiResult<(StatusCode, Json<Value>)> {
    let dir = catalog_dir().ok_or_else(|| bad("this server has no skill catalog"))?;
    let entry = catalog_index()?.into_iter().find(|e| e["id"].as_str() == Some(b.id.as_str())).ok_or(ApiError::NotFound)?;
    // The path comes from the server's own index, never from the request.
    let rel = entry["path"].as_str().ok_or(ApiError::NotFound)?;
    if rel.split(['/', '\\']).any(|p| p == ".." || p.is_empty()) {
        return Err(ApiError::NotFound);
    }
    let md = std::fs::read_to_string(dir.join(rel).join("SKILL.md")).map_err(|_| ApiError::NotFound)?;
    let body = SkillBody { skill_md: Some(md), name: entry["name"].as_str().map(str::to_owned), ..Default::default() };
    create_skill(State(st), u, Json(body)).await
}
