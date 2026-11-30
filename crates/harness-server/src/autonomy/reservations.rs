//! Admission and completion share the per-owner settings row lock. All locks
//! cover database work only; engine discovery and execution happen outside them.
use super::{Hub, Outcome, UserAutonomy};
use crate::db;
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

pub fn sql_u64(value: u64) -> i64 {
    value.min(i64::MAX as u64) as i64
}
pub fn sql_steps(value: usize) -> i32 {
    value.min(i32::MAX as usize) as i32
}

async fn lock_owner(tx: &mut db::Tx, owner: Uuid) -> sqlx::Result<()> {
    sqlx::query("INSERT INTO autonomy_settings(owner_id) VALUES ($1) ON CONFLICT DO NOTHING")
        .bind(owner)
        .execute(&mut **tx)
        .await?;
    sqlx::query("SELECT owner_id FROM autonomy_settings WHERE owner_id = $1 FOR UPDATE")
        .bind(owner)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn admission(tx: &mut db::Tx, hub: &Hub, owner: Uuid) -> sqlx::Result<UserAutonomy> {
    sqlx::query("SET LOCAL lock_timeout = '10s'").execute(&mut **tx).await?;
    // Serialize against global pause changes, then this owner's pause/limits/completions.
    sqlx::query("SELECT value FROM system_state WHERE key = 'estop' FOR SHARE")
        .execute(&mut **tx)
        .await?;
    lock_owner(tx, owner).await?;
    super::user_autonomy(hub, tx).await
}

pub async fn reserve(tx: &mut db::Tx, owner: Uuid, run_id: Uuid, kind: &str, cap: u64) -> sqlx::Result<()> {
    sqlx::query("INSERT INTO autonomy_reservations(run_id,owner_id,kind,reserved_tokens) VALUES ($1,$2,$3,$4)")
        .bind(run_id)
        .bind(owner)
        .bind(kind)
        .bind(sql_u64(cap))
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn complete_tx(tx: &mut db::Tx, owner: Uuid, run_id: Uuid, o: &Outcome, recovered: bool) -> sqlx::Result<bool> {
    lock_owner(tx, owner).await?;
    let row: Option<(chrono::NaiveDate, String, String)> =
        sqlx::query_as("SELECT admission_day,kind,state FROM autonomy_reservations WHERE run_id=$1 AND owner_id=$2 FOR UPDATE")
            .bind(run_id)
            .bind(owner)
            .fetch_optional(&mut **tx)
            .await?;
    let Some((day, kind, state)) = row else {
        return Err(sqlx::Error::RowNotFound);
    };
    if state != "active" {
        return Ok(false);
    }
    let tokens = sql_u64(o.tokens);
    let measured = sql_u64(o.measured_tokens).min(tokens);
    let estimated = sql_u64(o.estimated_tokens).min(tokens.saturating_sub(measured));
    sqlx::query("UPDATE autonomy_reservations SET state=$2,tokens=$3,measured_tokens=$4,estimated_tokens=$5,estimated=$6,steps=$7,seconds=$8,completed_at=now() WHERE run_id=$1")
        .bind(run_id).bind(if recovered {"recovered"} else {"completed"}).bind(tokens).bind(measured).bind(estimated)
        .bind(o.estimated).bind(sql_steps(o.steps)).bind(o.seconds).execute(&mut **tx).await?;
    sqlx::query(
        "INSERT INTO token_ledger(owner_id,day,slot,tokens,measured_tokens,estimated_tokens,steps,seconds,runs)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,1)
         ON CONFLICT(owner_id,day,slot) DO UPDATE SET
           tokens=LEAST(token_ledger.tokens::numeric+EXCLUDED.tokens,9223372036854775807)::bigint,
           measured_tokens=LEAST(token_ledger.measured_tokens::numeric+EXCLUDED.measured_tokens,9223372036854775807)::bigint,
           estimated_tokens=LEAST(token_ledger.estimated_tokens::numeric+EXCLUDED.estimated_tokens,9223372036854775807)::bigint,
           steps=LEAST(token_ledger.steps::bigint+EXCLUDED.steps,2147483647)::integer,
           seconds=token_ledger.seconds+EXCLUDED.seconds,
           runs=LEAST(token_ledger.runs::bigint+1,2147483647)::integer",
    )
    .bind(owner)
    .bind(day)
    .bind(kind)
    .bind(tokens)
    .bind(measured)
    .bind(estimated)
    .bind(sql_steps(o.steps))
    .bind(o.seconds)
    .execute(&mut **tx)
    .await?;
    Ok(true)
}

pub async fn complete(db: &PgPool, owner: Uuid, run_id: Uuid, o: &Outcome) -> sqlx::Result<bool> {
    let mut tx = db::tenant_tx(db, owner).await?;
    let changed = complete_tx(&mut tx, owner, run_id, o, false).await?;
    tx.commit().await?;
    Ok(changed)
}

/// Bounded retries run in an independent completion task. A persistent DB failure
/// keeps the reservation active (capacity remains charged) until startup recovery.
pub async fn complete_retry(db: &PgPool, owner: Uuid, run_id: Uuid, o: &Outcome) {
    for attempt in 0..3 {
        match complete(db, owner, run_id, o).await {
            Ok(_) => return,
            Err(e) => tracing::warn!(%run_id, attempt, error=%e,"autonomy completion pending"),
        }
        tokio::time::sleep(std::time::Duration::from_millis(100 * (attempt + 1))).await;
    }
}

pub fn abandoned(cap: u64) -> Outcome {
    Outcome {
        status: "failed",
        content: String::new(),
        error: Some("run interrupted before completion accounting".into()),
        tokens: cap,
        measured_tokens: 0,
        estimated_tokens: cap,
        estimated: true,
        steps: 0,
        seconds: 0.0,
    }
}

/// Single-server startup only: no other server instance may still own these runs.
/// Runs cannot survive this process's startup recovery. Use already-persisted
/// cumulative usage if available; otherwise conservatively charge the full cap.
pub async fn recover(db: &PgPool) -> sqlx::Result<()> {
    let mut tx = db::system_tx(db).await?;
    let rows: Vec<(Uuid, Uuid, i64, Option<Value>)> = sqlx::query_as(
        "SELECT a.run_id,a.owner_id,a.reserved_tokens,m.usage FROM autonomy_reservations a
         LEFT JOIN runs r ON r.id=a.run_id LEFT JOIN messages m ON m.id=r.assistant_message_id WHERE a.state='active'",
    )
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    for (run, owner, cap, usage) in rows {
        let mut o = abandoned(cap as u64);
        if let Some(u) = usage.filter(|u| u["total_tokens"].as_u64().is_some()) {
            o.tokens = u["total_tokens"].as_u64().unwrap();
            o.estimated = u["estimated"].as_bool().unwrap_or(true);
            o.measured_tokens = u["measured_tokens"].as_u64().unwrap_or(if o.estimated { 0 } else { o.tokens });
            o.estimated_tokens = u["estimated_tokens"].as_u64().unwrap_or(if o.estimated { o.tokens } else { 0 });
        }
        let mut tx = db::tenant_tx(db, owner).await?;
        complete_tx(&mut tx, owner, run, &o, true).await?;
        tx.commit().await?;
    }
    Ok(())
}
