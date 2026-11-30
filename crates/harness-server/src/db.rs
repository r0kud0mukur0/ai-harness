//! Postgres pool and tenant-scoped transactions.
//!
//! Every query on user-owned data runs inside [`tenant_tx`], which sets
//! `harness.user_id` for that transaction only. Row-level security policies in
//! the schema make rows of other users invisible and unwritable, so a missing
//! `WHERE owner_id = …` cannot leak data across accounts.

use anyhow::bail;
use sqlx::{PgPool, Postgres, Transaction, postgres::PgPoolOptions};
use uuid::Uuid;

pub type Tx = Transaction<'static, Postgres>;

// Run fixtures share a read guard; database-wide recovery, pause and table-lock
// fixtures take a write guard so they cannot mutate other fixtures' live runs.
#[cfg(test)]
pub static TEST_FIXTURES: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

pub async fn connect(url: &str) -> anyhow::Result<PgPool> {
    let pool = PgPoolOptions::new().max_connections(16).connect(url).await?;
    let (superuser, bypass): (bool, bool) =
        sqlx::query_as("SELECT rolsuper, rolbypassrls FROM pg_roles WHERE rolname = current_user")
            .fetch_one(&pool)
            .await?;
    if (superuser || bypass) && std::env::var("HARNESS_ALLOW_RLS_BYPASS").as_deref() != Ok("1") {
        bail!(
            "the database role can bypass row-level security (superuser={superuser}, bypassrls={bypass}); \
             connect as a plain role (see deploy/postgres-init.sql)"
        );
    }
    sqlx::migrate!("./migrations").run(&pool).await?;
    Ok(pool)
}

/// Begin a transaction in which only `user_id`'s rows are visible.
pub async fn tenant_tx(pool: &PgPool, user_id: Uuid) -> sqlx::Result<Tx> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT set_config('harness.user_id', $1, true)")
        .bind(user_id.to_string())
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

/// Begin a transaction for system maintenance (startup recovery only).
pub async fn system_tx(pool: &PgPool) -> sqlx::Result<Tx> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT set_config('harness.system', 'on', true)").execute(&mut *tx).await?;
    Ok(tx)
}

pub fn new_id() -> Uuid {
    Uuid::now_v7()
}
