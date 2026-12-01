//! Chat/project-scoped artifacts and knowledge, custom instructions, the active
//! chat filter and project integrations. Real Postgres with owner RLS.
use std::time::Duration;

use serde_json::{Value, json};
use uuid::Uuid;

use crate::{accounts, api, autonomy::tests as at, context, db};

struct Server { url: String, task: tokio::task::JoinHandle<()> }
impl Drop for Server { fn drop(&mut self) { self.task.abort(); } }

async fn serve(app: axum::Router) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await.unwrap()
    });
    Server { url, task }
}

async fn client(db: &sqlx::PgPool, owner: Uuid) -> reqwest::Client {
    let (token, _) = accounts::create_session(db, owner, "context test", 1).await.unwrap();
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
    reqwest::Client::builder().default_headers(headers).timeout(Duration::from_secs(15)).build().unwrap()
}

#[tokio::test]
async fn scoped_artifacts_knowledge_instructions_and_isolation() {
    let _guard = db::TEST_FIXTURES.read().await;
    let Some(db) = at::pool().await else { return };
    let a = at::user(&db, "ctx-owner").await;
    let b = at::user(&db, "ctx-other").await;
    let st = at::test_state(db.clone(), "127.0.0.1:1".parse().unwrap()).await;
    let server = serve(api::router(st)).await;
    let ca = client(&db, a).await;
    let cb = client(&db, b).await;
    let u = |p: &str| format!("{}{p}", server.url);

    // A project with one chat, and a personal chat.
    let project: Value = ca.post(u("/v1/projects")).json(&json!({"name":"Ctx","kind":"sandbox"})).send().await.unwrap().json().await.unwrap();
    let pid = project["id"].as_str().unwrap().to_string();
    assert_eq!(project["instructions"], "");
    let chat: Value = ca.post(u("/v1/conversations")).json(&json!({"project_id": pid})).send().await.unwrap().json().await.unwrap();
    let cid = chat["id"].as_str().unwrap().to_string();
    let personal: Value = ca.post(u("/v1/conversations")).json(&json!({})).send().await.unwrap().json().await.unwrap();
    let personal_id = personal["id"].as_str().unwrap().to_string();

    // Artifacts: made in the project chat -> listed for the chat and the project.
    let r = ca.post(u("/v1/artifacts")).json(&json!({"kind":"sheet","title":"Chat sheet","conversation_id": cid})).send().await.unwrap();
    assert_eq!(r.status(), 201);
    let art: Value = r.json().await.unwrap();
    assert_eq!(art["artifact"]["conversation_id"], cid.as_str());
    assert_eq!(art["artifact"]["project_id"], pid.as_str(), "a project chat sets the project");
    let r = ca.post(u("/v1/artifacts")).json(&json!({"kind":"whiteboard","title":"Project board","project_id": pid})).send().await.unwrap();
    assert_eq!(r.status(), 201);
    ca.post(u("/v1/artifacts")).json(&json!({"kind":"sheet","title":"Unscoped"})).send().await.unwrap();
    let in_chat: Value = ca.get(u(&format!("/v1/artifacts?conversation_id={cid}"))).send().await.unwrap().json().await.unwrap();
    assert_eq!(in_chat["data"].as_array().unwrap().len(), 1);
    let in_project: Value = ca.get(u(&format!("/v1/artifacts?project_id={pid}"))).send().await.unwrap().json().await.unwrap();
    assert_eq!(in_project["data"].as_array().unwrap().len(), 2);
    let all: Value = ca.get(u("/v1/artifacts")).send().await.unwrap().json().await.unwrap();
    assert_eq!(all["data"].as_array().unwrap().len(), 3);
    // Someone else cannot attach artifacts to my chat or project, or list them.
    assert_eq!(cb.post(u("/v1/artifacts")).json(&json!({"kind":"sheet","title":"x","conversation_id": cid})).send().await.unwrap().status(), 400);
    assert_eq!(cb.post(u("/v1/artifacts")).json(&json!({"kind":"sheet","title":"x","project_id": pid})).send().await.unwrap().status(), 400);
    let theirs: Value = cb.get(u(&format!("/v1/artifacts?project_id={pid}"))).send().await.unwrap().json().await.unwrap();
    assert!(theirs["data"].as_array().unwrap().is_empty());

    // Instructions: user-wide and project-wide, combined for a project chat.
    assert_eq!(ca.put(u("/v1/me/instructions")).json(&json!({"instructions":"  Answer in British English.  "})).send().await.unwrap().status(), 200);
    let me: Value = ca.get(u("/v1/me/instructions")).send().await.unwrap().json().await.unwrap();
    assert_eq!(me["instructions"], "Answer in British English.");
    let too_long = "x".repeat(context::MAX_INSTRUCTIONS + 1);
    assert_eq!(ca.put(u("/v1/me/instructions")).json(&json!({"instructions": too_long})).send().await.unwrap().status(), 400);
    let rev = project["revision"].as_i64().unwrap();
    let r = ca.patch(u(&format!("/v1/projects/{pid}"))).json(&json!({"expected_revision": rev, "instructions": "Use Rust 2024 idioms."})).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let patched: Value = r.json().await.unwrap();
    assert_eq!(patched["instructions"], "Use Rust 2024 idioms.");
    let other: Value = cb.get(u("/v1/me/instructions")).send().await.unwrap().json().await.unwrap();
    assert_eq!(other["instructions"], "", "instructions are per user");
    {
        let mut tx = db::tenant_tx(&db, a).await.unwrap();
        let text = context::instructions_for(&mut tx, a, Some(pid.parse().unwrap())).await.unwrap().unwrap();
        assert!(text.contains("British English") && text.contains("Rust 2024"));
        let personal_text = context::instructions_for(&mut tx, a, None).await.unwrap().unwrap();
        assert!(!personal_text.contains("Rust 2024"));
        assert!(context::instructions_for(&mut tx, b, None).await.unwrap().is_none());
        tx.commit().await.unwrap();
    }

    // Pinned knowledge: a file pinned to the project reaches every project chat,
    // a file pinned to one chat stays in that chat. Pins are owner-private.
    let (file_p, file_c) = (Uuid::now_v7(), Uuid::now_v7());
    {
        let mut tx = db::tenant_tx(&db, a).await.unwrap();
        for (id, name) in [(file_p, "spec.md"), (file_c, "notes.md")] {
            sqlx::query("INSERT INTO files (id, owner_id, name, mime, size_bytes, sha256, kind, status) VALUES ($1,$2,$3,'text/markdown',1,'x','document','ready')")
                .bind(id).bind(a).bind(name).execute(&mut *tx).await.unwrap();
        }
        for (column, owner_id, file) in [("project_id", &pid, file_p), ("conversation_id", &cid, file_c)] {
            sqlx::query(&format!("INSERT INTO context_knowledge (id, owner_id, {column}, file_id) VALUES ($1, $2, $3, $4)"))
                .bind(Uuid::now_v7()).bind(a).bind(owner_id.parse::<Uuid>().unwrap()).bind(file).execute(&mut *tx).await.unwrap();
        }
        let (files, kbs) = context::pinned_scope(&mut tx, cid.parse().unwrap(), Some(pid.parse().unwrap())).await.unwrap();
        assert!(files.contains(&file_p) && files.contains(&file_c) && kbs.is_empty());
        let (files, _) = context::pinned_scope(&mut tx, personal_id.parse().unwrap(), None).await.unwrap();
        assert!(files.is_empty());
        tx.commit().await.unwrap();
    }
    let listed: Value = ca.get(u(&format!("/v1/projects/{pid}/knowledge"))).send().await.unwrap().json().await.unwrap();
    assert_eq!(listed["data"][0]["name"], "spec.md");
    assert_eq!(listed["data"][0]["type"], "file");
    let listed: Value = ca.get(u(&format!("/v1/conversations/{cid}/knowledge"))).send().await.unwrap().json().await.unwrap();
    assert_eq!(listed["data"].as_array().unwrap().len(), 1);
    assert_eq!(cb.get(u(&format!("/v1/conversations/{cid}/knowledge"))).send().await.unwrap().status(), 404);
    assert_eq!(cb.get(u(&format!("/v1/projects/{pid}/knowledge"))).send().await.unwrap().status(), 404);
    let pin = listed["data"][0]["id"].as_str().unwrap();
    assert_eq!(cb.delete(u(&format!("/v1/conversations/{cid}/knowledge/{pin}"))).send().await.unwrap().status(), 404);
    assert_eq!(ca.delete(u(&format!("/v1/conversations/{cid}/knowledge/{pin}"))).send().await.unwrap().status(), 204);

    // Active filter: only chats with a run in progress.
    let active: Value = ca.get(u("/v1/conversations?active=true")).send().await.unwrap().json().await.unwrap();
    assert!(active["data"].as_array().unwrap().is_empty());

    // Project integrations and code graph endpoints answer for the owner only.
    let integrations: Value = ca.get(u(&format!("/v1/projects/{pid}/integrations"))).send().await.unwrap().json().await.unwrap();
    assert!(integrations["skills"].is_array() && integrations["connectors"].is_array());
    assert_eq!(cb.get(u(&format!("/v1/projects/{pid}/integrations"))).send().await.unwrap().status(), 404);
    let graph: Value = ca.get(u(&format!("/v1/projects/{pid}/codegraph"))).send().await.unwrap().json().await.unwrap();
    assert!(graph["graph"].is_null());
    assert_eq!(cb.post(u(&format!("/v1/projects/{pid}/scan"))).send().await.unwrap().status(), 404);

    // Deleting the chat keeps its artifact but clears the link.
    let mut tx = db::tenant_tx(&db, a).await.unwrap();
    sqlx::query("DELETE FROM conversations WHERE id = $1").bind(cid.parse::<Uuid>().unwrap()).execute(&mut *tx).await.unwrap();
    let left: Option<Uuid> = sqlx::query_scalar("SELECT conversation_id FROM artifacts WHERE title = 'Chat sheet' AND owner_id = $1").bind(a).fetch_one(&mut *tx).await.unwrap();
    assert!(left.is_none());
    tx.commit().await.unwrap();
    for user in [a, b] {
        sqlx::query("DELETE FROM users WHERE id = $1").bind(user).execute(&db).await.unwrap();
    }
}
