//! Folders, tags, prompts and presets.

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    AppState,
    auth::AuthUser,
    db,
    error::{ApiError, ApiResult},
    store,
    workspace::{self, PresetInput, double_option},
};

fn unique_violation(e: sqlx::Error, what: &str) -> ApiError {
    match &e {
        sqlx::Error::Database(d) if d.is_unique_violation() => ApiError::Conflict(format!("{what} already exists")),
        sqlx::Error::Database(d) if d.is_foreign_key_violation() => ApiError::BadRequest("referenced item does not exist".into()),
        _ => e.into(),
    }
}

// ---------- folders ----------

pub async fn list_folders(State(st): State<AppState>, u: AuthUser) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let data = workspace::list_folders(&mut tx).await?;
    tx.commit().await?;
    Ok(Json(json!({ "data": data })))
}

#[derive(Deserialize)]
pub struct CreateFolder {
    name: String,
    parent_id: Option<Uuid>,
}

pub async fn create_folder(State(st): State<AppState>, u: AuthUser, Json(b): Json<CreateFolder>) -> ApiResult<(StatusCode, Json<Value>)> {
    let name = workspace::clean_name(&b.name).map_err(ApiError::BadRequest)?;
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    if let Some(p) = b.parent_id {
        // RLS hides other users' folders, so this also checks ownership.
        sqlx::query("SELECT 1 FROM folders WHERE id = $1").bind(p).fetch_one(&mut *tx).await?;
    }
    let f = workspace::create_folder(&mut tx, u.user.id, &name, b.parent_id).await.map_err(|e| unique_violation(e, "folder"))?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(json!(f))))
}

#[derive(Deserialize)]
pub struct PatchFolder {
    name: Option<String>,
    #[serde(default, deserialize_with = "double_option")]
    parent_id: Option<Option<Uuid>>,
    expanded: Option<bool>,
}

pub async fn patch_folder(
    State(st): State<AppState>,
    u: AuthUser,
    Path(id): Path<Uuid>,
    Json(b): Json<PatchFolder>,
) -> ApiResult<Json<Value>> {
    let name = b.name.as_deref().map(workspace::clean_name).transpose().map_err(ApiError::BadRequest)?;
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    if let Some(Some(p)) = b.parent_id {
        sqlx::query("SELECT 1 FROM folders WHERE id = $1").bind(p).fetch_one(&mut *tx).await?;
        if workspace::is_descendant(&mut tx, id, p).await? {
            return Err(ApiError::BadRequest("a folder cannot move into itself".into()));
        }
    }
    let f = workspace::update_folder(&mut tx, id, name.as_deref(), b.parent_id, b.expanded).await?;
    tx.commit().await?;
    Ok(Json(json!(f)))
}

pub async fn delete_folder(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let gone = workspace::delete_folder(&mut tx, id).await?;
    tx.commit().await?;
    if gone { Ok(StatusCode::NO_CONTENT) } else { Err(ApiError::NotFound) }
}

// ---------- tags ----------

#[derive(Deserialize)]
pub struct PutTags {
    tags: Vec<String>,
}

pub async fn put_tags(
    State(st): State<AppState>,
    u: AuthUser,
    Path(id): Path<Uuid>,
    Json(b): Json<PutTags>,
) -> ApiResult<Json<Value>> {
    let tags = workspace::clean_tags(&b.tags).map_err(ApiError::BadRequest)?;
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    store::get_conversation(&mut tx, id).await?;
    workspace::set_tags(&mut tx, u.user.id, id, &tags).await?;
    tx.commit().await?;
    Ok(Json(json!({ "tags": tags })))
}

pub async fn list_tags(State(st): State<AppState>, u: AuthUser) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let data = workspace::list_tags(&mut tx).await?;
    tx.commit().await?;
    Ok(Json(json!({ "data": data })))
}

// ---------- prompts ----------

pub async fn list_prompts(State(st): State<AppState>, u: AuthUser) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let data = workspace::list_prompts(&mut tx).await?;
    tx.commit().await?;
    Ok(Json(json!({ "data": data })))
}

#[derive(Deserialize)]
pub struct CreatePrompt {
    command: String,
    title: Option<String>,
    content: String,
    #[serde(default)]
    tags: Vec<String>,
}

pub async fn create_prompt(State(st): State<AppState>, u: AuthUser, Json(b): Json<CreatePrompt>) -> ApiResult<(StatusCode, Json<Value>)> {
    let command = workspace::clean_command(&b.command).map_err(ApiError::BadRequest)?;
    if b.content.trim().is_empty() {
        return Err(ApiError::BadRequest("content is empty".into()));
    }
    let title = b.title.as_deref().map(str::trim).filter(|t| !t.is_empty()).unwrap_or(&command).to_string();
    let tags = workspace::clean_tags(&b.tags).map_err(ApiError::BadRequest)?;
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let p = workspace::create_prompt(&mut tx, u.user.id, &command, &title, &b.content, &tags)
        .await
        .map_err(|e| unique_violation(e, "a prompt with this command"))?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(json!(p))))
}

pub async fn get_prompt(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let p = workspace::get_prompt(&mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(json!(p)))
}

#[derive(Deserialize)]
pub struct PatchPrompt {
    command: Option<String>,
    title: Option<String>,
    content: Option<String>,
    tags: Option<Vec<String>>,
    #[serde(default)]
    note: String,
}

pub async fn patch_prompt(
    State(st): State<AppState>,
    u: AuthUser,
    Path(id): Path<Uuid>,
    Json(b): Json<PatchPrompt>,
) -> ApiResult<Json<Value>> {
    let command = b.command.as_deref().map(workspace::clean_command).transpose().map_err(ApiError::BadRequest)?;
    let tags = b.tags.as_deref().map(workspace::clean_tags).transpose().map_err(ApiError::BadRequest)?;
    if b.content.as_deref().is_some_and(|c| c.trim().is_empty()) {
        return Err(ApiError::BadRequest("content is empty".into()));
    }
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let p = workspace::update_prompt(
        &mut tx,
        u.user.id,
        id,
        command.as_deref(),
        b.title.as_deref().map(str::trim).filter(|t| !t.is_empty()),
        b.content.as_deref(),
        tags.as_deref(),
        b.note.trim(),
    )
    .await
    .map_err(|e| unique_violation(e, "a prompt with this command"))?;
    tx.commit().await?;
    Ok(Json(json!(p)))
}

pub async fn delete_prompt(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let gone = workspace::delete_owned(&mut tx, "prompts", u.user.id, id).await?;
    tx.commit().await?;
    if gone { Ok(StatusCode::NO_CONTENT) } else { Err(ApiError::NotFound) }
}

pub async fn prompt_versions(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let data = workspace::prompt_versions(&mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(json!({ "data": data })))
}

// ---------- presets ----------

pub async fn list_presets(State(st): State<AppState>, u: AuthUser) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let data = workspace::list_presets(&mut tx).await?;
    tx.commit().await?;
    Ok(Json(json!({ "data": data })))
}

#[derive(Deserialize)]
pub struct PresetBody {
    name: Option<String>,
    description: Option<String>,
    base_model: Option<String>,
    system_prompt: Option<String>,
    params: Option<Value>,
}

impl PresetBody {
    fn validate(&self, create: bool) -> ApiResult<(Option<String>, Option<Value>)> {
        let name = self.name.as_deref().map(workspace::clean_name).transpose().map_err(ApiError::BadRequest)?;
        if create && name.is_none() {
            return Err(ApiError::BadRequest("name is required".into()));
        }
        let model_ok = |m: &str| !m.trim().is_empty() && m.len() <= 200;
        match self.base_model.as_deref() {
            None if create => return Err(ApiError::BadRequest("base_model is required".into())),
            Some(m) if !model_ok(m) => return Err(ApiError::BadRequest("base_model is invalid".into())),
            _ => {}
        }
        let params = self.params.as_ref().map(workspace::clean_params).transpose().map_err(ApiError::BadRequest)?;
        Ok((name, params))
    }
}

pub async fn create_preset(State(st): State<AppState>, u: AuthUser, Json(b): Json<PresetBody>) -> ApiResult<(StatusCode, Json<Value>)> {
    let (name, params) = b.validate(true)?;
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let p = workspace::create_preset(
        &mut tx,
        u.user.id,
        PresetInput {
            name: name.as_deref(),
            description: b.description.as_deref(),
            base_model: b.base_model.as_deref().map(str::trim),
            system_prompt: b.system_prompt.as_deref(),
            params: params.as_ref(),
        },
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(json!(p))))
}

pub async fn get_preset(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let p = workspace::get_preset(&mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(json!(p)))
}

pub async fn patch_preset(
    State(st): State<AppState>,
    u: AuthUser,
    Path(id): Path<Uuid>,
    Json(b): Json<PresetBody>,
) -> ApiResult<Json<Value>> {
    let (name, params) = b.validate(false)?;
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let p = workspace::update_preset(
        &mut tx,
        u.user.id,
        id,
        PresetInput {
            name: name.as_deref(),
            description: b.description.as_deref(),
            base_model: b.base_model.as_deref().map(str::trim),
            system_prompt: b.system_prompt.as_deref(),
            params: params.as_ref(),
        },
    )
    .await?;
    tx.commit().await?;
    Ok(Json(json!(p)))
}

pub async fn delete_preset(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let gone = workspace::delete_owned(&mut tx, "model_presets", u.user.id, id).await?;
    tx.commit().await?;
    if gone { Ok(StatusCode::NO_CONTENT) } else { Err(ApiError::NotFound) }
}
