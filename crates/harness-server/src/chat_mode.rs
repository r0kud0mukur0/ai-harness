use crate::{
    AppState,
    auth::AuthUser,
    db,
    error::{ApiError, ApiResult},
};
use axum::{
    Json,
    extract::{Path, State},
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

pub async fn planning(tx: &mut db::Tx, conversation: Uuid) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query_scalar::<_, String>(
        "SELECT mode FROM conversation_modes WHERE conversation_id=$1",
    )
    .bind(conversation)
    .fetch_optional(&mut **tx)
    .await?
    .as_deref()
        == Some("plan"))
}
async fn owned(tx: &mut db::Tx, user: Uuid, id: Uuid) -> ApiResult<()> {
    sqlx::query_scalar::<_,Uuid>("SELECT id FROM conversations WHERE id=$1 AND owner_id=$2 AND deleted_at IS NULL FOR UPDATE")
        .bind(id).bind(user).fetch_one(&mut **tx).await?;
    Ok(())
}
pub async fn get(
    State(st): State<AppState>,
    u: AuthUser,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let visible: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM conversations WHERE id=$1 AND deleted_at IS NULL)",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if !visible {
        return Err(ApiError::NotFound);
    }
    let mode = if planning(&mut tx, id).await? {
        "plan"
    } else {
        "build"
    };
    tx.commit().await?;
    Ok(Json(json!({"mode":mode})))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    mode: String,
}
pub async fn put(
    State(st): State<AppState>,
    u: AuthUser,
    Path(id): Path<Uuid>,
    Json(body): Json<Input>,
) -> ApiResult<Json<Value>> {
    if !matches!(body.mode.as_str(), "plan" | "build") {
        return Err(ApiError::BadRequest("mode must be plan or build".into()));
    }
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    owned(&mut tx, u.user.id, id).await?;
    // Share the admission lock with send_message; queued work is authoritative even before a worker starts.
    let active:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM runs WHERE conversation_id=$1 AND status IN ('queued','running'))")
        .bind(id).fetch_one(&mut *tx).await?;
    if active || st.runs.active_in(u.user.id, id).is_some() {
        return Err(ApiError::Conflict(
            "Wait for this reply to finish before changing mode.".into(),
        ));
    }
    sqlx::query("INSERT INTO conversation_modes(conversation_id,owner_id,mode) VALUES($1,$2,$3) ON CONFLICT(conversation_id) DO UPDATE SET mode=excluded.mode")
      .bind(id).bind(u.user.id).bind(&body.mode).execute(&mut *tx).await?;
    tx.commit().await?;
    st.events.publish(
        u.user.id,
        "conversation.updated",
        json!({"id":id,"mode":body.mode}),
    );
    Ok(Json(json!({"mode":body.mode})))
}
pub const INSTRUCTION: &str = "PLAN MODE. Propose an implementation plan with steps, affected files, dependencies and validation. Ask necessary clarifying questions. Do not implement, execute commands, change files, or claim to have made changes. Execution tools are disabled for this turn. The user must switch to Build before implementation.";

#[cfg(test)]
mod tests;
