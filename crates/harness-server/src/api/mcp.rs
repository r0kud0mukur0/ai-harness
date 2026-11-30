use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    AppState,
    auth::AuthUser,
    error::{ApiError, ApiResult},
    mcp::{self, elicitation, skills, tasks},
};

/// Local owner storage only. Sending this file to a connector requires a separate approval.
pub async fn upload_file(
    State(st): State<AppState>,
    user: AuthUser,
    multipart: axum::extract::Multipart,
) -> ApiResult<(StatusCode, Json<Value>)> {
    if !st.sbx.mcp.files.enabled || st.rag.is_none() {
        return Err(ApiError::NotFound);
    }
    let file = mcp::files::receive(&st, user.user.id, multipart)
        .await
        .map_err(|_| {
            ApiError::BadRequest(
                "File upload failed: expected one file within the configured size and MIME limits"
                    .into(),
            )
        })?;
    Ok((StatusCode::CREATED, Json(json!(file))))
}

#[derive(Default, Deserialize)]
pub struct TaskQuery {
    limit: Option<i64>,
    before: Option<DateTime<Utc>>,
    before_id: Option<Uuid>,
}

pub async fn list_tasks(
    State(st): State<AppState>,
    user: AuthUser,
    Query(query): Query<TaskQuery>,
) -> ApiResult<Json<Value>> {
    let rows = tasks::list(
        &st,
        user.user.id,
        query.limit.unwrap_or(50),
        query.before,
        query.before_id,
    )
    .await?;
    Ok(Json(
        json!({"data": rows.iter().map(tasks::TaskRow::view).collect::<Vec<_>>(), "next_cursor": tasks::next_cursor(&rows)}),
    ))
}

pub async fn get_task(
    State(st): State<AppState>,
    user: AuthUser,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    Ok(Json(tasks::get(&st, user.user.id, id).await?.view()))
}

pub async fn result(
    State(st): State<AppState>,
    user: AuthUser,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    Ok(Json(tasks::get(&st, user.user.id, id).await?.result_view()))
}

pub async fn cancel_task(
    State(st): State<AppState>,
    user: AuthUser,
    Path(id): Path<Uuid>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let row = tasks::get(&st, user.user.id, id).await?;
    if !matches!(
        row.status.as_str(),
        "working" | "input_required" | "cancel_requested"
    ) {
        return Err(ApiError::Conflict("task is already terminal".into()));
    }
    let row = tasks::request_cancel(&st, user.user.id, id)
        .await
        .map_err(|error| {
            if matches!(
                error.downcast_ref::<sqlx::Error>(),
                Some(sqlx::Error::RowNotFound)
            ) {
                ApiError::Conflict("task became terminal".into())
            } else {
                ApiError::Internal(error)
            }
        })?;
    Ok((StatusCode::ACCEPTED, Json(row.view())))
}

async fn visible_server(st: &AppState, user: &AuthUser, id: Uuid) -> ApiResult<mcp::ServerRow> {
    let server = skills::server(st, user.user.id, id).await?;
    if !st.sbx.settings.mcp_enabled || !server.enabled {
        return Err(ApiError::Conflict("MCP connector is disabled".into()));
    }
    if server.transport == "stdio" && !crate::sandbox_cfg::sandbox_allowed(st, &user.user).await {
        return Err(ApiError::Forbidden("sandbox access is disabled".into()));
    }
    Ok(server)
}

#[derive(Deserialize)]
pub struct SkillQuery {
    cursor: Option<String>,
    limit: Option<i64>,
}

pub async fn list_skills(
    State(st): State<AppState>,
    user: AuthUser,
    Path(id): Path<Uuid>,
    Query(query): Query<SkillQuery>,
) -> ApiResult<Json<Value>> {
    let server = visible_server(&st, &user, id).await?;
    if query
        .cursor
        .as_ref()
        .is_some_and(|cursor| cursor.len() > 4096)
    {
        return Err(ApiError::BadRequest("cursor is too long".into()));
    }
    skills::list(&st, user.user.id, &server, query.cursor, query.limit)
        .await
        .map(Json)
        .map_err(|_| {
            ApiError::Upstream("MCP skill listing failed or exceeded a supported bound".into())
        })
}

#[derive(Deserialize)]
pub struct SkillRead {
    uri: String,
    resource: Option<String>,
}

pub async fn read_skill(
    State(st): State<AppState>,
    user: AuthUser,
    Path(id): Path<Uuid>,
    Query(query): Query<SkillRead>,
) -> ApiResult<Json<Value>> {
    let server = visible_server(&st, &user, id).await?;
    skills::load(
        &st,
        user.user.id,
        &server,
        &query.uri,
        query.resource.as_deref(),
    )
    .await
    .map(Json)
    .map_err(|_| ApiError::Upstream("MCP skill read failed verification or is unsupported".into()))
}

pub async fn list_elicitations(
    State(st): State<AppState>,
    user: AuthUser,
) -> ApiResult<Json<Value>> {
    Ok(Json(
        json!({"data": elicitation::pending(&st, user.user.id).await?}),
    ))
}

pub async fn get_elicitation(
    State(st): State<AppState>,
    user: AuthUser,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    Ok(Json(elicitation::detail(&st, user.user.id, id).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Answer {
    action: String,
    content: Option<Value>,
}

pub async fn answer_elicitation(
    State(st): State<AppState>,
    user: AuthUser,
    Path(id): Path<Uuid>,
    Json(answer): Json<Answer>,
) -> ApiResult<StatusCode> {
    let status = match answer.action.as_str() {
        "accept" => "accepted",
        "decline" => "declined",
        "cancel" => "cancelled",
        _ => {
            return Err(ApiError::BadRequest(
                "action must be accept, decline or cancel".into(),
            ));
        }
    };
    elicitation::resolve(&st, user.user.id, id, status, answer.content)
        .await
        .map_err(|error| match error {
            elicitation::ResolveError::NotFound => ApiError::NotFound,
            elicitation::ResolveError::Conflict => {
                ApiError::Conflict("elicitation is expired or already resolved".into())
            }
            elicitation::ResolveError::Invalid(message) => ApiError::BadRequest(message),
            elicitation::ResolveError::Db(error) => error.into(),
        })?;
    Ok(StatusCode::NO_CONTENT)
}
