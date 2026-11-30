//! Database tests for the sandbox workstream (egress rules, secrets, summaries).
//! They run when HARNESS_TEST_DATABASE_URL points at a disposable database
//! (a plain role without BYPASSRLS, so row-level security is really exercised).

use harness_egress::{Action, Mode};
use uuid::Uuid;

use crate::{accounts, db, egress::load_policy, secrets};

async fn pool() -> Option<sqlx::PgPool> {
    let url = std::env::var("HARNESS_TEST_DATABASE_URL").ok()?;
    Some(db::connect(&url).await.expect("test database"))
}

async fn user(db: &sqlx::PgPool, role: &str) -> Uuid {
    let email = format!("t{}@example.test", Uuid::now_v7().simple());
    accounts::create_user(db, &email, "t", role, None).await.unwrap().id
}

async fn add_rule(db: &sqlx::PgPool, owner: Option<Uuid>, pattern: &str, action: &str) {
    let mut tx = match owner {
        Some(o) => db::tenant_tx(db, o).await.unwrap(),
        None => db::system_tx(db).await.unwrap(),
    };
    sqlx::query("INSERT INTO egress_rules (id, owner_id, pattern, action) VALUES ($1, $2, $3, $4)")
        .bind(db::new_id())
        .bind(owner)
        .bind(pattern)
        .bind(action)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn egress_rules_are_per_user_and_admin_rules_are_shared() {
    let Some(db) = pool().await else {
        eprintln!("HARNESS_TEST_DATABASE_URL not set; skipping");
        return;
    };
    let (a, b) = (user(&db, "user").await, user(&db, "user").await);
    let tag = Uuid::now_v7().simple().to_string();
    let a_host = format!("a{tag}.example.com");
    let g_host = format!("g{tag}.example.com");
    add_rule(&db, Some(a), &a_host, "allow").await;
    add_rule(&db, None, &g_host, "deny").await;

    let pa = load_policy(&db, a, Mode::Allowlist, &[443], true, None).await.unwrap();
    let pb = load_policy(&db, b, Mode::Allowlist, &[443], true, None).await.unwrap();
    assert!(pa.decide_host(&a_host).is_ok(), "A's own allow rule applies");
    assert!(pb.decide_host(&a_host).is_err(), "B never sees A's rule");
    assert!(pa.decide_host(&g_host).is_err() && pb.decide_host(&g_host).is_err(), "global deny applies to both");
    assert!(pa.decide_host("pypi.org").is_ok(), "seeded global allow list");

    // With user rules off, A's allow no longer counts.
    let pa2 = load_policy(&db, a, Mode::Allowlist, &[443], false, None).await.unwrap();
    assert!(pa2.decide_host(&a_host).is_err());
    assert!(pa2.rules.iter().all(|r| r.admin || r.action == Action::Deny));

    // B cannot write a rule owned by A, nor a global one.
    let mut tx = db::tenant_tx(&db, b).await.unwrap();
    let r = sqlx::query("INSERT INTO egress_rules (id, owner_id, pattern, action) VALUES ($1, $2, 'x.example.com', 'allow')")
        .bind(db::new_id())
        .bind(a)
        .execute(&mut *tx)
        .await;
    assert!(r.is_err(), "RLS rejects writing another user's rule");
    drop(tx);
    let mut tx = db::tenant_tx(&db, b).await.unwrap();
    let n = sqlx::query("DELETE FROM egress_rules WHERE owner_id IS NULL").execute(&mut *tx).await.unwrap().rows_affected();
    assert_eq!(n, 0, "users cannot delete global rules");
    drop(tx);
}

#[tokio::test]
async fn secrets_are_sealed_and_isolated() {
    let Some(db) = pool().await else {
        eprintln!("HARNESS_TEST_DATABASE_URL not set; skipping");
        return;
    };
    let dir = std::env::temp_dir().join(format!("harness-sbx-test-{}", Uuid::now_v7()));
    let sealer = secrets::Sealer::load_or_create(&dir.join("key")).unwrap();
    let (a, b) = (user(&db, "user").await, user(&db, "user").await);
    let mut tx = db::tenant_tx(&db, a).await.unwrap();
    secrets::put(&mut tx, &sealer, a, "GH", "s3cret-value", &["api.github.com".into()]).await.unwrap();
    tx.commit().await.unwrap();

    // Stored sealed: the plaintext is nowhere in the row.
    let mut tx = db::tenant_tx(&db, a).await.unwrap();
    let ct: Vec<u8> = sqlx::query_scalar("SELECT ciphertext FROM user_secrets WHERE name = 'GH'").fetch_one(&mut *tx).await.unwrap();
    assert!(!ct.windows(12).any(|w| w == b"s3cret-value"));
    let bound = secrets::bindings(&mut tx, &sealer, a).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(bound.len(), 1);
    assert_eq!(bound[0].value, "s3cret-value");

    let mut tx = db::tenant_tx(&db, b).await.unwrap();
    assert!(secrets::list(&mut tx).await.unwrap().is_empty(), "B sees none of A's secrets");
    assert!(secrets::bindings(&mut tx, &sealer, b).await.unwrap().is_empty());
    tx.commit().await.unwrap();

    // The proxy policy for A carries the secret; filling it is host-bound.
    let p = load_policy(&db, a, Mode::Denylist, &[443], true, Some(&sealer)).await.unwrap();
    assert!(harness_egress::policy::fill_placeholders("Bearer {{secret:GH}}", &p.secrets, "api.github.com").is_ok());
    assert!(harness_egress::policy::fill_placeholders("Bearer {{secret:GH}}", &p.secrets, "evil.example.com").is_err());
    let _ = std::fs::remove_dir_all(dir);
}
