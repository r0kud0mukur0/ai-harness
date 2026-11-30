//! HTTP API for the advisor: opt-in settings, discovered model choice, and
//! bounded read-only reviews tied to an exact message/run revision.

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    AppState, advisor,
    auth::AuthUser,
    db,
    error::{ApiError, ApiResult},
};

fn map_err(e: advisor::AdvisorError) -> ApiError {
    use advisor::AdvisorError as E;
    match e {
        E::Off | E::NoModel => ApiError::BadRequest(e.to_string()),
        E::Unavailable(_) | E::Busy => ApiError::Conflict(e.to_string()),
        E::DailyCap(_) => ApiError::TooManyRequests,
        E::NotFound => ApiError::NotFound,
        E::Engine(e) => ApiError::Upstream(format!("{e:#}")),
    }
}

// ---------- settings ----------

pub async fn get_settings(State(st): State<AppState>, u: AuthUser) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let s = advisor::settings(&mut tx).await?;
    tx.commit().await?;
    Ok(Json(json!(s)))
}

#[derive(Deserialize)]
pub struct SettingsPatch {
    enabled: Option<bool>,
    /// `null` clears the choice (the advisor is then off in practice).
    #[serde(default, deserialize_with = "super::nullable")]
    model: Option<Option<String>>,
    max_tokens: Option<i32>,
    max_reviews_per_day: Option<i32>,
}

pub async fn patch_settings(State(st): State<AppState>, u: AuthUser, Json(b): Json<SettingsPatch>) -> ApiResult<Json<Value>> {
    if let Some(t) = b.max_tokens {
        if !(256..=8192).contains(&t) {
            return Err(ApiError::BadRequest("max_tokens must be between 256 and 8192".into()));
        }
    }
    if let Some(n) = b.max_reviews_per_day {
        if !(1..=200).contains(&n) {
            return Err(ApiError::BadRequest("max_reviews_per_day must be between 1 and 200".into()));
        }
    }
    let model = match &b.model {
        Some(Some(m)) => {
            let m = m.trim();
            if m.is_empty() || m.len() > 200 {
                return Err(ApiError::BadRequest("model must be 1-200 characters".into()));
            }
            // Opt-in means choosing one of the discovered models, sighted.
            let available = advisor::discover_models(&st.engine).await.map_err(|e| ApiError::Upstream(format!("{e:#}")))?;
            advisor::validate_choice(&available, m).map_err(map_err)?;
            Some(Some(m.to_string()))
        }
        Some(None) => Some(None),
        None => None,
    };
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let model = model.as_ref().map(|m| m.as_deref());
    let s = advisor::update_settings(&mut tx, u.user.id, b.enabled, model, b.max_tokens, b.max_reviews_per_day).await?;
    tx.commit().await?;
    Ok(Json(json!(s)))
}

/// Discovered models the advisor can be, plus the current choice.
pub async fn models(State(st): State<AppState>, u: AuthUser) -> ApiResult<Json<Value>> {
    let available = advisor::discover_models(&st.engine).await.map_err(|e| ApiError::Upstream(format!("{e:#}")))?;
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let s = advisor::settings(&mut tx).await?;
    tx.commit().await?;
    Ok(Json(json!({ "data": available, "current": s.model, "enabled": s.enabled })))
}

// ---------- reviews ----------

#[derive(Deserialize)]
pub struct NewReview {
    message_id: Uuid,
}

/// Ask the advisor for a bounded second opinion on one message. 201 with the
/// stored review; the error says exactly what to fix when it cannot run.
pub async fn create_review(State(st): State<AppState>, u: AuthUser, Json(b): Json<NewReview>) -> ApiResult<(StatusCode, Json<Value>)> {
    let review = advisor::review(&st, u.user.id, b.message_id).await.map_err(map_err)?;
    Ok((StatusCode::CREATED, Json(json!(review))))
}

#[derive(Deserialize)]
pub struct ReviewsQuery {
    message_id: Option<Uuid>,
    conversation_id: Option<Uuid>,
    limit: Option<i64>,
}

pub async fn list_reviews(State(st): State<AppState>, u: AuthUser, Query(q): Query<ReviewsQuery>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let data = advisor::list_reviews(&mut tx, q.message_id, q.conversation_id, q.limit.unwrap_or(50).clamp(1, 200)).await?;
    tx.commit().await?;
    Ok(Json(json!({ "data": data })))
}

pub async fn get_review(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let review = advisor::get_review(&mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(json!(review)))
}
