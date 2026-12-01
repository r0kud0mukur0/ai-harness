use axum::{Json, extract::{Path, Query, State}, http::StatusCode};
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    AppState,
    auth::AuthUser,
    db,
    error::{ApiError, ApiResult},
    lifeos::{self, ItemInput, capture, feedback},
};

fn domain_error(error: anyhow::Error) -> ApiError {
    match error.downcast_ref::<sqlx::Error>() {
        Some(sqlx::Error::RowNotFound) => ApiError::NotFound,
        Some(sqlx::Error::Database(db)) if db.code().as_deref() == Some("23503") => {
            ApiError::Conflict("a linked record prevents that change; archive it or remove the link first".into())
        }
        Some(_) => ApiError::Internal(error),
        None => ApiError::BadRequest(format!("{error:#}")),
    }
}

#[derive(Deserialize)]
pub struct ProfileBody {
    #[serde(default)]
    mission: String,
    #[serde(default, rename = "values")]
    values: String,
    #[serde(default)]
    current_situation: String,
    #[serde(default)]
    desired_state: String,
    #[serde(default)]
    constraints: String,
    #[serde(default)]
    include_in_chat: bool,
}

#[derive(Default,Deserialize)]
pub struct PlanQuery { project_id:Option<Uuid> }
pub async fn get_plan(State(state): State<AppState>, user: AuthUser, Query(query):Query<PlanQuery>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&state.db, user.user.id).await?;
    let mut data = plan_data(&mut tx).await?;
    if let Some(id)=query.project_id {
        crate::projects::get(&mut tx,id).await?;
    }
    if let Some(items)=data["items"].as_array_mut() {
        let project=query.project_id.map(|id|id.to_string());
        items.retain(|item|item["project_id"].as_str()==project.as_deref());
    }
    tx.commit().await?;
    Ok(Json(data))
}

async fn plan_data(tx: &mut db::Tx) -> ApiResult<Value> {
    let profile = lifeos::profile(tx).await?;
    let items = lifeos::list_items(tx, true).await?;
    let mut data = Vec::with_capacity(items.len());
    for item in items {
        let (criteria_total, criteria_passed) = lifeos::item_counts(tx, item.id).await?;
        let mut value = json!(item);
        value["criteria_total"] = json!(criteria_total);
        value["criteria_passed"] = json!(criteria_passed);
        data.push(value);
    }
    Ok(json!({ "profile": profile, "items": data }))
}

pub async fn put_profile(State(state): State<AppState>, user: AuthUser, Json(body): Json<ProfileBody>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&state.db, user.user.id).await?;
    let profile = lifeos::save_profile(
        &mut tx,
        user.user.id,
        &body.mission,
        &body.values,
        &body.current_situation,
        &body.desired_state,
        &body.constraints,
        body.include_in_chat,
    )
    .await
    .map_err(domain_error)?;
    tx.commit().await?;
    Ok(Json(json!(profile)))
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct ItemBody {
    #[serde(default, deserialize_with = "super::nullable")]
    project_id: Option<Option<Uuid>>,
    kind: Option<String>,
    title: Option<String>,
    current_state: Option<String>,
    desired_state: Option<String>,
    #[serde(default, deserialize_with = "super::nullable")]
    actual_value: Option<Option<f64>>,
    #[serde(default, deserialize_with = "super::nullable")]
    target_value: Option<Option<f64>>,
    unit: Option<String>,
    #[serde(default, deserialize_with = "super::nullable")]
    due_date: Option<Option<NaiveDate>>,
    status: Option<String>,
    #[serde(default, deserialize_with = "super::nullable")]
    parent_id: Option<Option<Uuid>>,
    include_in_chat: Option<bool>,
}

impl ItemBody {
    fn merge(self, current: Option<&lifeos::Item>) -> ItemInput {
        let mut input = current.map(ItemInput::from_item).unwrap_or_default();
        if let Some(value) = self.project_id { input.project_id = value; }
        if let Some(value) = self.kind { input.kind = value; }
        if let Some(value) = self.title { input.title = value; }
        if let Some(value) = self.current_state { input.current_state = value; }
        if let Some(value) = self.desired_state { input.desired_state = value; }
        if let Some(value) = self.actual_value { input.actual_value = value; }
        if let Some(value) = self.target_value { input.target_value = value; }
        if let Some(value) = self.unit { input.unit = value; }
        if let Some(value) = self.due_date { input.due_date = value; }
        if let Some(value) = self.status { input.status = value; }
        if let Some(value) = self.parent_id { input.parent_id = value; }
        if let Some(value) = self.include_in_chat { input.include_in_chat = value; }
        input
    }
}

pub async fn create_item(State(state): State<AppState>, user: AuthUser, Json(body): Json<ItemBody>) -> ApiResult<(StatusCode, Json<Value>)> {
    let mut tx = db::tenant_tx(&state.db, user.user.id).await?;
    let item = lifeos::create_item(&mut tx, user.user.id, body.merge(None)).await.map_err(domain_error)?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(json!(item))))
}

pub async fn patch_item(State(state): State<AppState>, user: AuthUser, Path(id): Path<Uuid>, Json(body): Json<ItemBody>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&state.db, user.user.id).await?;
    lifeos::lock_plan(&mut tx).await?;
    let current = lifeos::get_item(&mut tx, id).await?;
    let item = lifeos::update_item(&mut tx, id, body.merge(Some(&current))).await.map_err(domain_error)?;
    tx.commit().await?;
    Ok(Json(json!(item)))
}

pub async fn delete_item(State(state): State<AppState>, user: AuthUser, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    let mut tx = db::tenant_tx(&state.db, user.user.id).await?;
    let deleted = lifeos::delete_item(&mut tx, id).await.map_err(|error| domain_error(error.into()))?;
    tx.commit().await?;
    if deleted { Ok(StatusCode::NO_CONTENT) } else { Err(ApiError::NotFound) }
}

#[derive(Serialize, Deserialize)]
struct ImportCriterion {
    #[serde(default = "criterion_kind")]
    kind: String,
    text: String,
}

fn criterion_kind() -> String { "criterion".into() }

#[derive(Serialize, Deserialize)]
struct ImportItem {
    id: Option<Uuid>,
    #[serde(flatten)]
    input: ItemInput,
    #[serde(default)]
    criteria: Vec<ImportCriterion>,
}

pub async fn export_plan(State(state): State<AppState>, user: AuthUser) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&state.db, user.user.id).await?;
    let profile = lifeos::profile(&mut tx).await?;
    let items = lifeos::list_items(&mut tx, true).await?;
    let mut output = Vec::with_capacity(items.len());
    for item in items {
        let criteria = lifeos::list_criteria(&mut tx, item.id).await?
            .into_iter()
            .map(|criterion| ImportCriterion { kind: criterion.kind, text: criterion.text })
            .collect();
        output.push(ImportItem { id: Some(item.id), input: ItemInput::from_item(&item), criteria });
    }
    tx.commit().await?;
    Ok(Json(json!({ "version": 1, "profile": profile, "items": output })))
}

#[derive(Deserialize)]
pub struct ImportBody {
    profile: Option<ProfileBody>,
    #[serde(default)]
    items: Vec<ImportItem>,
}

pub async fn import_plan(State(state): State<AppState>, user: AuthUser, Json(body): Json<ImportBody>) -> ApiResult<Json<Value>> {
    if body.items.len() > lifeos::MAX_ITEMS || body.items.iter().map(|item| item.criteria.len()).sum::<usize>() > 10_000 {
        return Err(ApiError::BadRequest("import exceeds 1000 items or 10000 criteria".into()));
    }
    let mut tx = db::tenant_tx(&state.db, user.user.id).await?;
    lifeos::lock_plan(&mut tx).await?;
    let prior_opt_in = lifeos::profile(&mut tx).await?.include_in_chat;
    let profile = match body.profile {
        Some(profile) => Some(lifeos::save_profile(
            &mut tx, user.user.id, &profile.mission, &profile.values, &profile.current_situation,
            &profile.desired_state, &profile.constraints, prior_opt_in,
        ).await.map_err(domain_error)?),
        None => None,
    };
    let mut ids = std::collections::HashMap::new();
    let mut created = Vec::new();
    for mut item in body.items {
        let old_parent = item.input.parent_id;
        item.input.include_in_chat = false;
        item.input.parent_id = None;
        let new = lifeos::create_item(&mut tx, user.user.id, item.input.clone()).await.map_err(domain_error)?;
        if let Some(old) = item.id {
            if ids.insert(old, new.id).is_some() {
                return Err(ApiError::BadRequest("import contains a duplicate item id".into()));
            }
        }
        created.push((new, item, old_parent));
    }
    let item_count = created.len();
    let mut criteria_count = 0;
    for (mut new, item, old_parent) in created {
        if let Some(old_parent) = old_parent {
            let parent = ids.get(&old_parent).copied().ok_or_else(|| ApiError::BadRequest("an imported parent id is missing".into()))?;
            let mut input = ItemInput::from_item(&new);
            input.parent_id = Some(parent);
            new = lifeos::update_item(&mut tx, new.id, input).await.map_err(domain_error)?;
        }
        for criterion in item.criteria {
            lifeos::create_criterion(&mut tx, user.user.id, new.id, None, &criterion.kind, &criterion.text).await.map_err(domain_error)?;
            criteria_count += 1;
        }
    }
    tx.commit().await?;
    Ok(Json(json!({ "profile": profile, "items": item_count, "criteria": criteria_count, "item_opt_ins_reset": true, "profile_opt_in_preserved": true, "evidence_reset": true })))
}

pub async fn list_criteria(State(state): State<AppState>, user: AuthUser, Path(item_id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&state.db, user.user.id).await?;
    lifeos::get_item(&mut tx, item_id).await?;
    let data = lifeos::list_criteria(&mut tx, item_id).await?;
    tx.commit().await?;
    Ok(Json(json!({ "data": data })))
}

pub async fn conversation_criteria(State(state): State<AppState>, user: AuthUser, Path(conversation_id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&state.db, user.user.id).await?;
    crate::store::get_conversation(&mut tx, conversation_id).await?;
    let data = lifeos::conversation_criteria(&mut tx, conversation_id).await?;
    tx.commit().await?;
    Ok(Json(json!({ "data": data })))
}

#[derive(Deserialize)]
pub struct CriterionBody {
    conversation_id: Option<Uuid>,
    #[serde(default = "criterion_kind")]
    kind: String,
    text: String,
}

pub async fn create_criterion(State(state): State<AppState>, user: AuthUser, Path(item_id): Path<Uuid>, Json(body): Json<CriterionBody>) -> ApiResult<(StatusCode, Json<Value>)> {
    let mut tx = db::tenant_tx(&state.db, user.user.id).await?;
    let criterion = lifeos::create_criterion(&mut tx, user.user.id, item_id, body.conversation_id, &body.kind, &body.text).await.map_err(domain_error)?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(json!(criterion))))
}

#[derive(Deserialize)]
pub struct CriterionPatch {
    #[serde(default, deserialize_with = "super::nullable")]
    conversation_id: Option<Option<Uuid>>,
    kind: Option<String>,
    text: Option<String>,
}

pub async fn patch_criterion(State(state): State<AppState>, user: AuthUser, Path(id): Path<Uuid>, Json(body): Json<CriterionPatch>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&state.db, user.user.id).await?;
    lifeos::lock_plan(&mut tx).await?;
    let old = lifeos::get_criterion(&mut tx, id).await?;
    let criterion = lifeos::edit_criterion(
        &mut tx,
        id,
        body.conversation_id.unwrap_or(old.conversation_id),
        body.kind.as_deref().unwrap_or(&old.kind),
        body.text.as_deref().unwrap_or(&old.text),
    ).await.map_err(domain_error)?;
    tx.commit().await?;
    Ok(Json(json!(criterion)))
}

#[derive(Deserialize)]
pub struct ReviewBody {
    status: String,
    evidence: String,
    #[serde(default = "attested_kind")]
    source_kind: String,
    observed_at: Option<DateTime<Utc>>,
    message_id: Option<Uuid>,
    run_id: Option<Uuid>,
}

fn attested_kind() -> String { "user_attested".into() }

pub async fn review_criterion(State(state): State<AppState>, user: AuthUser, Path(id): Path<Uuid>, Json(body): Json<ReviewBody>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&state.db, user.user.id).await?;
    let criterion = lifeos::review_criterion(&mut tx, id, lifeos::ReviewInput {
        status: body.status,
        evidence: body.evidence,
        source_kind: body.source_kind,
        observed_at: body.observed_at,
        message_id: body.message_id,
        run_id: body.run_id,
    }).await.map_err(domain_error)?;
    tx.commit().await?;
    Ok(Json(json!(criterion)))
}

pub async fn reset_criterion(State(state): State<AppState>, user: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&state.db, user.user.id).await?;
    let criterion = lifeos::reset_criterion(&mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(json!(criterion)))
}

pub async fn delete_criterion(State(state): State<AppState>, user: AuthUser, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    let mut tx = db::tenant_tx(&state.db, user.user.id).await?;
    let deleted = lifeos::delete_criterion(&mut tx, id).await?;
    tx.commit().await?;
    if deleted { Ok(StatusCode::NO_CONTENT) } else { Err(ApiError::NotFound) }
}

#[derive(Deserialize)]
pub struct CaptureQuery {
    state: Option<String>,
    limit: Option<i64>,
}

pub async fn list_captures(State(state): State<AppState>, user: AuthUser, Query(query): Query<CaptureQuery>) -> ApiResult<Json<Value>> {
    if query.state.as_deref().is_some_and(|state| !matches!(state, "new" | "processing" | "ready" | "quarantined" | "failed" | "routed")) {
        return Err(ApiError::BadRequest("invalid capture state".into()));
    }
    let mut tx = db::tenant_tx(&state.db, user.user.id).await?;
    let data = capture::list(&mut tx, query.state.as_deref(), query.limit.unwrap_or(50)).await?;
    tx.commit().await?;
    Ok(Json(json!({ "data": data })))
}

#[derive(Deserialize)]
pub struct CaptureBody {
    #[serde(default = "paste_source")]
    source: String,
    #[serde(default)]
    content: String,
    source_url: Option<String>,
    source_timestamp: Option<DateTime<Utc>>,
    valid_from: Option<DateTime<Utc>>,
    valid_until: Option<DateTime<Utc>>,
}

fn paste_source() -> String { "paste".into() }

pub async fn create_capture(State(state): State<AppState>, user: AuthUser, Json(body): Json<CaptureBody>) -> ApiResult<(StatusCode, Json<Value>)> {
    let owner = user.user.id;
    let mut tx = db::tenant_tx(&state.db, owner).await?;
    let (saved, deduplicated) = capture::create(&mut tx, owner, capture::NewCapture {
        source: body.source,
        content: body.content,
        source_url: body.source_url,
        source_timestamp: body.source_timestamp,
        valid_from: body.valid_from,
        valid_until: body.valid_until,
    }).await.map_err(domain_error)?;
    tx.commit().await?;
    if !deduplicated && saved.state == "new" {
        capture::schedule(state, owner, saved.id);
    }
    Ok((if deduplicated { StatusCode::OK } else { StatusCode::CREATED }, Json(json!({ "capture": saved, "deduplicated": deduplicated }))))
}

pub async fn get_capture(State(state): State<AppState>, user: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&state.db, user.user.id).await?;
    let saved = capture::get(&mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(json!(saved)))
}

pub async fn delete_capture(State(state): State<AppState>, user: AuthUser, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    let mut tx = db::tenant_tx(&state.db, user.user.id).await?;
    let deleted = capture::remove(&mut tx, id).await.map_err(domain_error)?;
    tx.commit().await?;
    if deleted { Ok(StatusCode::NO_CONTENT) } else { Err(ApiError::NotFound) }
}

pub async fn retry_capture(State(state): State<AppState>, user: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let owner = user.user.id;
    let mut tx = db::tenant_tx(&state.db, owner).await?;
    let saved = capture::retry(&mut tx, id).await.map_err(domain_error)?;
    tx.commit().await?;
    capture::schedule(state, owner, id);
    Ok(Json(json!(saved)))
}

#[derive(Deserialize)]
pub struct RouteBody {
    kind: String,
    item_id: Option<Uuid>,
    store: Option<String>,
    memory_text: Option<String>,
}

pub async fn route_capture(State(state): State<AppState>, user: AuthUser, Path(id): Path<Uuid>, Json(body): Json<RouteBody>) -> ApiResult<Json<Value>> {
    let owner = user.user.id;
    let mut tx = db::tenant_tx(&state.db, owner).await?;
    let (saved, card) = capture::route(&mut tx, owner, id, &body.kind, body.item_id, body.store.as_deref(), body.memory_text.as_deref()).await.map_err(domain_error)?;
    tx.commit().await?;
    if let Some(card) = &card {
        state.learning.publish(owner, "learning.learned", json!(card));
    }
    Ok(Json(json!({ "capture": saved, "card": card })))
}

#[derive(Deserialize)]
pub struct FeedbackQuery {
    message_id: Option<Uuid>,
    limit: Option<i64>,
}

pub async fn list_feedback(State(state): State<AppState>, user: AuthUser, Query(query): Query<FeedbackQuery>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&state.db, user.user.id).await?;
    let data = feedback::list(&mut tx, query.message_id, query.limit.unwrap_or(100)).await?;
    tx.commit().await?;
    Ok(Json(json!({ "data": data })))
}

#[derive(Deserialize)]
pub struct FeedbackBody {
    message_id: Uuid,
    rating: Option<i32>,
    #[serde(default)]
    correction: String,
}

pub async fn put_feedback(State(state): State<AppState>, user: AuthUser, Json(body): Json<FeedbackBody>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&state.db, user.user.id).await?;
    let saved = feedback::upsert(&mut tx, user.user.id, body.message_id, body.rating, &body.correction).await.map_err(domain_error)?;
    tx.commit().await?;
    Ok(Json(json!(saved)))
}

#[derive(Deserialize)]
pub struct ImprovementBody {
    store: Option<String>,
    memory_text: Option<String>,
}

pub async fn generate_improvement(State(state): State<AppState>, user: AuthUser, Path(id): Path<Uuid>, Json(body): Json<ImprovementBody>) -> ApiResult<(StatusCode, Json<Value>)> {
    let card = feedback::propose(&state, user.user.id, id, body.store.as_deref(), body.memory_text.as_deref()).await.map_err(domain_error)?;
    Ok((StatusCode::CREATED, Json(json!(card))))
}
