//! Admin usage statistics. Aggregates only: the `admin_stats` RLS policies let a
//! transaction that set `harness.stats = 'on'` read conversations, messages and
//! runs, and this module never returns message content.

use axum::{
    Json,
    extract::{Query, State},
};
use chrono::{DateTime, NaiveDate, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{AppState, auth::AdminUser, error::ApiResult};

#[derive(Deserialize)]
pub struct StatsQuery {
    days: Option<i32>,
}

const TOKENS: &str = "COALESCE((m.usage->>'prompt_tokens')::bigint, 0)";
const OUT_TOKENS: &str = "COALESCE((m.usage->>'completion_tokens')::bigint, 0)";

pub async fn stats(State(st): State<AppState>, _a: AdminUser, Query(q): Query<StatsQuery>) -> ApiResult<Json<Value>> {
    let days = q.days.unwrap_or(30).clamp(1, 365);
    let mut tx = st.db.begin().await?;
    sqlx::query("SELECT set_config('harness.stats', 'on', true)").execute(&mut *tx).await?;

    #[allow(clippy::type_complexity)]
    let users: Vec<(Uuid, String, String, i64, i64, i64, i64, Option<DateTime<Utc>>)> = sqlx::query_as(&format!(
        "SELECT u.id, u.email, u.name,
                (SELECT count(*) FROM conversations c WHERE c.owner_id = u.id AND c.deleted_at IS NULL),
                count(m.id),
                COALESCE(sum({TOKENS}), 0)::bigint,
                COALESCE(sum({OUT_TOKENS}), 0)::bigint,
                max(m.created_at)
         FROM users u
         LEFT JOIN messages m ON m.owner_id = u.id AND m.created_at > now() - make_interval(days => $1)
         GROUP BY u.id ORDER BY count(m.id) DESC, u.created_at"
    ))
    .bind(days)
    .fetch_all(&mut *tx)
    .await?;

    let daily: Vec<(NaiveDate, i64, i64, i64)> = sqlx::query_as(&format!(
        "SELECT (m.created_at AT TIME ZONE 'UTC')::date AS day, count(*), COALESCE(sum({TOKENS}), 0)::bigint,
                COALESCE(sum({OUT_TOKENS}), 0)::bigint
         FROM messages m WHERE m.created_at > now() - make_interval(days => $1)
         GROUP BY 1 ORDER BY 1"
    ))
    .bind(days)
    .fetch_all(&mut *tx)
    .await?;

    let (conversations, runs_failed): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM conversations WHERE deleted_at IS NULL),
                (SELECT count(*) FROM runs WHERE status = 'failed' AND started_at > now() - make_interval(days => $1))",
    )
    .bind(days)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;

    let active = users.iter().filter(|u| u.4 > 0).count();
    let messages: i64 = users.iter().map(|u| u.4).sum();
    let prompt_tokens: i64 = users.iter().map(|u| u.5).sum();
    let completion_tokens: i64 = users.iter().map(|u| u.6).sum();
    Ok(Json(json!({
        "days": days,
        "totals": {
            "users": users.len(), "active_users": active, "conversations": conversations, "messages": messages,
            "prompt_tokens": prompt_tokens, "completion_tokens": completion_tokens, "failed_runs": runs_failed,
        },
        "users": users.iter().map(|(id, email, name, convs, msgs, pt, ct, last)| json!({
            "user_id": id, "email": email, "name": name, "conversations": convs, "messages": msgs,
            "prompt_tokens": pt, "completion_tokens": ct, "last_message_at": last,
        })).collect::<Vec<_>>(),
        "daily": daily.iter().map(|(d, n, pt, ct)| json!({
            "day": d, "messages": n, "prompt_tokens": pt, "completion_tokens": ct,
        })).collect::<Vec<_>>(),
    })))
}
