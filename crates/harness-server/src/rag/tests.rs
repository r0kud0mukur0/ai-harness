//! Database tests. They need `DATABASE_URL` (a non-superuser role, e.g. the
//! dev `harness_rag` database) and are skipped when it is unset.

use std::sync::Arc;

use serde_json::json;
use uuid::Uuid;

use super::*;
use crate::{accounts, db, engine::ChatMessage};

#[path = "run_tests.rs"]
mod run_tests;

static TEST_QUEUE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

type FixtureGuards = (tokio::sync::MutexGuard<'static, ()>, tokio::sync::RwLockReadGuard<'static, ()>);

async fn setup() -> Option<(FixtureGuards, PgPool, Arc<Rag>)> {
    let url = std::env::var("DATABASE_URL").ok()?;
    let guard = TEST_QUEUE.lock().await;
    let fixtures = db::TEST_FIXTURES.read().await;
    let pool = db::connect(&url).await.expect("connect + migrate");
    let dir = std::env::temp_dir().join(format!("harness-rag-test-{}", Uuid::now_v7()));
    let cfg = RagConfig {
        data_dir: dir,
        max_upload_bytes: 1 << 20,
        top_k: 4,
        full_context_chars: 2_000,
        chunk_chars: 300,
        chunk_overlap: 40,
    };
    Some(((guard, fixtures), pool.clone(), Rag::new(cfg, Embedder::hashing(), pool)))
}

async fn user(pool: &PgPool, tag: &str) -> Uuid {
    let email = format!("{tag}-{}@test.invalid", Uuid::now_v7());
    accounts::create_user(pool, &email, tag, "user", None).await.unwrap().id
}

async fn upload_ready(rag: &Arc<Rag>, owner: Uuid, name: &str, body: &str, kb: Option<Uuid>) -> Uuid {
    let f = rag.save_upload(owner, name, "text/plain", body.as_bytes().to_vec(), kb).await.unwrap().unwrap();
    for _ in 0..100 {
        let mut tx = db::tenant_tx(&rag.db, owner).await.unwrap();
        let st: String = sqlx::query_scalar("SELECT status FROM files WHERE id = $1").bind(f.id).fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        match st.as_str() {
            "ready" => return f.id,
            "failed" => panic!("ingestion failed"),
            _ => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
    panic!("ingestion timed out")
}

async fn count(pool: &PgPool, as_user: Uuid, sql: &str, id: Uuid) -> i64 {
    let mut tx = db::tenant_tx(pool, as_user).await.unwrap();
    let n: i64 = sqlx::query_scalar(sql).bind(id).fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    n
}

async fn create_kb(pool: &PgPool, owner: Uuid, name: &str) -> Uuid {
    let id = Uuid::now_v7();
    let mut tx = db::tenant_tx(pool, owner).await.unwrap();
    sqlx::query("INSERT INTO knowledge_bases (id, owner_id, name) VALUES ($1, $2, $3)").bind(id).bind(owner).bind(name).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    id
}

const DOC: &str = "Harness keeps every user's chats apart with row-level security.\n\n\
    The heat exchanger on the north roof was replaced in March 2026 by Al-Rashid Engineering.\n\n\
    Invoices are archived for seven years in the finance office.\n\n\
    تم استبدال المضخة في الطابق الثاني في شهر مايو.";

#[tokio::test]
async fn every_rag_table_has_forced_rls() {
    let Some((_guard, pool, _)) = setup().await else { return };
    let rows: Vec<(String, bool, bool)> = sqlx::query_as(
        "SELECT relname::text, relrowsecurity, relforcerowsecurity FROM pg_class
         WHERE relname IN ('files', 'knowledge_bases', 'kb_shares', 'knowledge_files', 'chunks') AND relkind = 'r'
           AND relnamespace = current_schema()::regnamespace",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 5);
    for (t, on, forced) in rows {
        assert!(on && forced, "{t}: RLS enabled={on} forced={forced}");
    }
}

#[tokio::test]
async fn files_and_chunks_are_private() {
    let Some((_guard, pool, rag)) = setup().await else { return };
    let (a, b) = (user(&pool, "alice").await, user(&pool, "bob").await);
    let f = upload_ready(&rag, a, "notes.txt", DOC, None).await;

    assert_eq!(count(&pool, a, "SELECT count(*) FROM files WHERE id = $1", f).await, 1);
    assert!(count(&pool, a, "SELECT count(*) FROM chunks WHERE file_id = $1", f).await > 0);
    assert_eq!(count(&pool, b, "SELECT count(*) FROM files WHERE id = $1", f).await, 0);
    assert_eq!(count(&pool, b, "SELECT count(*) FROM chunks WHERE file_id = $1", f).await, 0);
    // Outside any tenant transaction nothing is visible either.
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM files WHERE id = $1").bind(f).fetch_one(&pool).await.unwrap();
    assert_eq!(n, 0);

    // Bob can neither read the blob, search it, delete it, nor plant rows in Alice's name.
    assert!(rag.read_blob(b, f).await.unwrap().is_none());
    assert!(rag.search(b, &[f], "heat exchanger", 5).await.unwrap().is_empty());
    assert!(!rag.delete_file(b, f).await.unwrap());
    let mut tx = db::tenant_tx(&pool, b).await.unwrap();
    let r = sqlx::query("INSERT INTO files (id, owner_id, name, mime, size_bytes, sha256, kind, status) VALUES ($1,$2,'x','text/plain',1,'','document','ready')")
        .bind(Uuid::now_v7())
        .bind(a)
        .execute(&mut *tx)
        .await;
    assert!(r.is_err(), "WITH CHECK must reject rows owned by someone else");
    drop(tx);

    // Attachment validation sees only what the sender can see.
    let mut tx = db::tenant_tx(&pool, b).await.unwrap();
    let att = Attachment { kind: "file".into(), id: f, name: None };
    assert!(resolve_attachments(&mut tx, &[att.clone()]).await.is_err());
    drop(tx);
    let mut tx = db::tenant_tx(&pool, a).await.unwrap();
    assert_eq!(resolve_attachments(&mut tx, &[att]).await.unwrap()[0].name.as_deref(), Some("notes.txt"));
    drop(tx);

    assert!(rag.delete_file(a, f).await.unwrap());
    assert_eq!(count(&pool, a, "SELECT count(*) FROM chunks WHERE file_id = $1", f).await, 0);
}

#[tokio::test]
async fn shared_knowledge_is_read_only() {
    let Some((_guard, pool, rag)) = setup().await else { return };
    let (a, b, c) = (user(&pool, "owner").await, user(&pool, "grantee").await, user(&pool, "stranger").await);
    let kb = create_kb(&pool, a, "Building").await;
    let f = upload_ready(&rag, a, "building.txt", DOC, Some(kb)).await;

    assert_eq!(count(&pool, b, "SELECT count(*) FROM knowledge_bases WHERE id = $1", kb).await, 0);

    let mut tx = db::tenant_tx(&pool, a).await.unwrap();
    sqlx::query("INSERT INTO kb_shares (kb_id, owner_id, grantee_id) VALUES ($1, $2, $3)").bind(kb).bind(a).bind(b).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();

    // Grantee reads the base, its file list, the file and its chunks; the stranger still sees nothing.
    for (sql, id) in [
        ("SELECT count(*) FROM knowledge_bases WHERE id = $1", kb),
        ("SELECT count(*) FROM knowledge_files WHERE kb_id = $1", kb),
        ("SELECT count(*) FROM files WHERE id = $1", f),
    ] {
        assert_eq!(count(&pool, b, sql, id).await, 1, "{sql}");
        assert_eq!(count(&pool, c, sql, id).await, 0, "{sql}");
    }
    assert!(count(&pool, b, "SELECT count(*) FROM chunks WHERE file_id = $1", f).await > 0);
    assert!(!rag.search(b, &[f], "heat exchanger roof", 5).await.unwrap().is_empty());
    assert!(rag.read_blob(b, f).await.unwrap().is_some());

    // …but cannot change anything.
    let mut tx = db::tenant_tx(&pool, b).await.unwrap();
    for sql in [
        "UPDATE knowledge_bases SET name = 'pwned' WHERE id = $1",
        "DELETE FROM knowledge_bases WHERE id = $1",
        "UPDATE files SET name = 'pwned' WHERE id = $1",
        "DELETE FROM files WHERE id = $1",
        "DELETE FROM chunks WHERE file_id = $1",
        "DELETE FROM knowledge_files WHERE kb_id = $1",
    ] {
        let id = if sql.contains("knowledge_bases") || sql.contains("knowledge_files") { kb } else { f };
        let r = sqlx::query(sql).bind(id).execute(&mut *tx).await.unwrap();
        assert_eq!(r.rows_affected(), 0, "{sql}");
    }
    let r = sqlx::query("INSERT INTO kb_shares (kb_id, owner_id, grantee_id) VALUES ($1, $2, $3)").bind(kb).bind(a).bind(c).execute(&mut *tx).await;
    assert!(r.is_err(), "a grantee must not re-share");
    drop(tx);
    // Nor forge rows under their own owner_id that point at the owner's base or file.
    let bkb = create_kb(&pool, b, "Bob's").await;
    for (sql, x, y) in [
        ("INSERT INTO kb_shares (kb_id, owner_id, grantee_id) VALUES ($1, $3, $2)", kb, c),
        ("INSERT INTO knowledge_files (kb_id, file_id, owner_id) VALUES ($1, $2, $3)", bkb, f),
        ("INSERT INTO knowledge_files (kb_id, file_id, owner_id) VALUES ($1, $2, $3)", kb, f),
    ] {
        let mut tx = db::tenant_tx(&pool, b).await.unwrap();
        let r = sqlx::query(sql).bind(x).bind(y).bind(b).execute(&mut *tx).await;
        assert!(r.is_err(), "forged row accepted: {sql}");
    }
    let mut tx = db::tenant_tx(&pool, b).await.unwrap();
    let r = sqlx::query("INSERT INTO chunks (id, owner_id, file_id, idx, content, embedding) VALUES ($1, $2, $3, 999, 'x', $4::vector)")
        .bind(Uuid::now_v7())
        .bind(b)
        .bind(f)
        .bind(embed::to_pgvector(&vec![0.1; embed::DIM]))
        .execute(&mut *tx)
        .await;
    assert!(r.is_err(), "grantee planted a chunk in a shared file");
    drop(tx);
    assert_eq!(count(&pool, c, "SELECT count(*) FROM files WHERE id = $1", f).await, 0);
    assert!(!rag.delete_file(b, f).await.unwrap());

    // The grantee may leave; then access is gone.
    let mut tx = db::tenant_tx(&pool, b).await.unwrap();
    let r = sqlx::query("DELETE FROM kb_shares WHERE kb_id = $1 AND grantee_id = $2").bind(kb).bind(b).execute(&mut *tx).await.unwrap();
    assert_eq!(r.rows_affected(), 1);
    tx.commit().await.unwrap();
    assert_eq!(count(&pool, b, "SELECT count(*) FROM files WHERE id = $1", f).await, 0);
}

#[tokio::test]
async fn hybrid_search_and_augment_with_citations() {
    let Some((_guard, pool, rag)) = setup().await else { return };
    let a = user(&pool, "reader").await;
    // Long enough to exceed full_context_chars, so retrieval picks chunks.
    let filler = "Unrelated paragraph about gardening and tomatoes. ".repeat(60);
    let body = format!("{filler}\n\n{DOC}\n\n{filler}");
    let f = upload_ready(&rag, a, "manual.txt", &body, None).await;

    let hits = rag.search(a, &[f], "who replaced the heat exchanger", 3).await.unwrap();
    assert!(hits[0].content.contains("heat exchanger"), "{:?}", hits[0].content);
    // Arabic full-text match.
    let hits = rag.search(a, &[f], "المضخة", 3).await.unwrap();
    assert!(hits.iter().any(|h| h.content.contains("المضخة")));

    let scope = Scope::new(vec![f], vec![]);
    let mut history = vec![ChatMessage::new("user", "Who replaced the heat exchanger?")];
    let events = std::sync::Mutex::new(Vec::new());
    let augmented = rag.augment(a, &scope, &mut history, |k, v| events.lock().unwrap().push((k, v))).await;
    assert!(augmented.injected);
    let sources = augmented.sources;
    assert!(!sources.is_empty());
    assert_eq!(sources[0]["n"], json!(1));
    let retrieved = sources.clone();
    assert_eq!(sources[0]["kind"], json!("file"));
    assert!(history[0].content.contains("<documents>") && history[0].content.contains("[1] manual.txt"));
    assert!(history[0].content.ends_with("Who replaced the heat exchanger?"));
    let kinds: Vec<&str> = events.lock().unwrap().iter().map(|(k, _)| *k).collect();
    assert_eq!(kinds, ["retrieval.started", "retrieval.completed"]);

    // Small files are inlined whole.
    let g = upload_ready(&rag, a, "short.md", "# Gate code\n\nThe side gate code is 4417.", None).await;
    let mut history = vec![ChatMessage::new("user", "What is the gate code?")];
    let sources = rag.augment(a, &Scope::new(vec![g], vec![]), &mut history, |_, _| {}).await.sources;
    assert_eq!(sources.len(), 1);
    assert!(history[0].content.contains("4417"));

    // Tools: kb_search over the scope, read_document by id.
    let (text, src) = rag.run_tool(a, &scope, "kb_search", &json!({ "query": "invoices archived" })).await.unwrap();
    assert!(text.contains("seven years"), "{text}");
    // Numbers are shared with retrieval: excerpts already cited keep their number
    // and are not listed as sources twice; new ones continue the sequence.
    let cited: Vec<u64> = retrieved.iter().chain(src.iter()).filter_map(|s| s["n"].as_u64()).collect();
    let mut unique = cited.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), cited.len(), "duplicate citation numbers {cited:?}");
    let (_, again) = rag.run_tool(a, &scope, "kb_search", &json!({ "query": "invoices archived" })).await.unwrap();
    assert!(again.is_empty(), "repeat search listed sources again");
    let (text, _) = rag.run_tool(a, &scope, "read_document", &json!({ "file_id": f.to_string(), "offset": 0 })).await.unwrap();
    assert!(text.contains("] manual.txt") && text.starts_with('['), "{text}");
    let other = user(&pool, "nosy").await;
    assert!(rag.run_tool(other, &scope, "read_document", &json!({ "file_id": f.to_string() })).await.is_err());
}

#[tokio::test]
async fn shared_upload_boundary_rejects_size_and_canonicalizes_rasters() {
    let Some((_guard, pool, rag)) = setup().await else { return };
    let owner = user(&pool, "upload-boundary").await;
    let result = rag.save_upload(owner, "huge.txt", "text/plain", vec![b'a'; rag.cfg.max_upload_bytes + 1], None).await.unwrap();
    assert!(result.unwrap_err().contains("upload limit"));
    assert!(!rag.user_dir(owner).exists());
    assert_eq!(count(&pool, owner, "SELECT count(*) FROM files WHERE owner_id = $1", owner).await, 0);
    let image = rag.save_upload(owner, "wrong.html", "text/html", b"\x89PNG\r\n\x1a\n".to_vec(), None).await.unwrap().unwrap();
    assert_eq!(image.mime, "image/png");
    assert_eq!(image.kind, "image");
    tokio::fs::write(rag.blob_path(owner, image.id), vec![b'x'; rag.cfg.max_upload_bytes + 1]).await.unwrap();
    assert!(rag.read_blob(owner, image.id).await.unwrap_err().to_string().contains("upload limit"));
    assert!(rag.delete_file(owner, image.id).await.unwrap());
}

#[tokio::test]
async fn durable_queue_uses_one_worker_and_recovers_failed_blobs() {
    let Some((_guard, pool, rag)) = setup().await else { return };
    let owner = user(&pool, "queue").await;
    let mut ids = Vec::new();
    tokio::fs::create_dir_all(rag.user_dir(owner)).await.unwrap();
    for i in 0..10 {
        let id = new_id();
        if i < 8 {
            tokio::fs::write(rag.blob_path(owner, id), format!("Durable document {i} contains a unique sentence.")).await.unwrap();
        } else if i == 8 {
            tokio::fs::write(rag.blob_path(owner, id), vec![b'x'; rag.cfg.max_upload_bytes + 1]).await.unwrap();
        }
        let mut tx = db::tenant_tx(&pool, owner).await.unwrap();
        sqlx::query("INSERT INTO files (id, owner_id, name, mime, size_bytes, sha256, kind, status) VALUES ($1,$2,'queued.txt','text/plain',1,'','document','processing')")
            .bind(id).bind(owner).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        ids.push(id);
    }
    // Hold the first writer at the DB boundary while repeated startup calls and uploads arrive.
    let mut blocker = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE chunks IN EXCLUSIVE MODE").execute(&mut *blocker).await.unwrap();
    for _ in 0..8 { rag.resume_pending().await.unwrap(); }
    let waiting = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock' AND query LIKE 'DELETE FROM chunks WHERE file_id%'")
            .fetch_one(&pool).await.unwrap()
    };
    let mut blocked = false;
    for _ in 0..100 {
        if waiting().await == 1 { blocked = true; break; }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(blocked, "one worker should reach the blocked write boundary");
    for _ in 0..8 {
        let file = rag.save_upload(owner, "new.txt", "text/plain", b"New queued upload".to_vec(), None).await.unwrap().unwrap();
        ids.push(file.id);
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(waiting().await, 1, "uploads/recovery must not spawn waiting ingestion tasks");
    assert_eq!(count(&pool, owner, "SELECT count(*) FROM files WHERE owner_id = $1 AND status = 'processing'", owner).await, ids.len() as i64);
    blocker.rollback().await.unwrap();
    for _ in 0..200 {
        if count(&pool, owner, "SELECT count(*) FROM files WHERE owner_id = $1 AND status = 'processing'", owner).await == 0 { break; }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(count(&pool, owner, "SELECT count(*) FROM files WHERE owner_id = $1 AND status = 'ready'", owner).await, ids.len() as i64 - 2);
    assert_eq!(count(&pool, owner, "SELECT count(*) FROM files WHERE owner_id = $1 AND status = 'failed' AND error IS NOT NULL", owner).await, 2);
    let cfg = rag.cfg.clone();
    drop(rag);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let restarted = Rag::new(cfg, Embedder::hashing(), pool.clone());
    let retry = ids[9];
    tokio::fs::write(restarted.blob_path(owner, retry), "Recovered after restart").await.unwrap();
    let mut tx = db::tenant_tx(&pool, owner).await.unwrap();
    sqlx::query("UPDATE files SET status='processing', error=NULL WHERE id=$1").bind(retry).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    restarted.resume_pending().await.unwrap();
    for _ in 0..100 {
        if count(&pool, owner, "SELECT count(*) FROM files WHERE id = $1 AND status='ready'", retry).await == 1 { break; }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(count(&pool, owner, "SELECT count(*) FROM files WHERE id = $1 AND status='ready'", retry).await, 1);
    for id in ids { assert!(restarted.delete_file(owner, id).await.unwrap()); }
}

#[tokio::test]
async fn extraction_limits_fail_before_storing_text_or_chunks() {
    let Some((_guard, pool, original)) = setup().await else { return };
    let owner = user(&pool, "extraction-bound").await;
    let mut cfg = original.cfg.clone();
    cfg.max_upload_bytes = extract::MAX_EXTRACTED_BYTES + 1024;
    let rag = Rag::new(cfg, Embedder::hashing(), pool.clone());
    let file = rag.save_upload(owner, "expanded.txt", "text/plain", vec![b'a'; extract::MAX_EXTRACTED_BYTES + 1], None).await.unwrap().unwrap();
    for _ in 0..100 {
        if count(&pool, owner, "SELECT count(*) FROM files WHERE id=$1 AND status='failed'", file.id).await == 1 { break; }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(count(&pool, owner, "SELECT count(*) FROM files WHERE id=$1 AND status='failed' AND text IS NULL AND error LIKE '%byte limit%'", file.id).await, 1);
    assert_eq!(count(&pool, owner, "SELECT count(*) FROM chunks WHERE file_id=$1", file.id).await, 0);
    assert!(rag.delete_file(owner, file.id).await.unwrap());
}
