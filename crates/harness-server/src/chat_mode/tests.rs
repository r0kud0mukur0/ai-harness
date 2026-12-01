use super::*;
use crate::{accounts, api, autonomy::tests as at, projects, store};
use sqlx::PgPool;
use std::time::Duration;

struct Server {
    base: String,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}
async fn server(st: AppState) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, api::router(st)).await.unwrap();
    });
    Server { base, task }
}
async fn client(db: &PgPool, owner: Uuid) -> reqwest::Client {
    let (token, _) = accounts::create_session(db, owner, "mode-goals fixture", 1)
        .await
        .unwrap();
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
    reqwest::Client::builder()
        .default_headers(headers)
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
}
async fn project(tx: &mut db::Tx, owner: Uuid, name: &str) -> Uuid {
    projects::create(
        tx,
        owner,
        projects::Create {
            name: name.into(),
            kind: "sandbox".into(),
            agent_session_id: None,
        },
    )
    .await
    .unwrap()
    .id
}
#[tokio::test]
async fn chat_mode_http_defaults_permissions_active_work_and_deleted_chats() {
    let _guard = db::TEST_FIXTURES.read().await;
    let Some(db) = at::pool().await else { return };
    let owner = at::user(&db, "mode-owner").await;
    let other = at::user(&db, "mode-other").await;
    let mut tx = db::tenant_tx(&db, owner).await.unwrap();
    let conv = store::create_conversation(&mut tx, owner, None, "mock", None)
        .await
        .unwrap()
        .id;
    tx.commit().await.unwrap();
    let st = at::test_state(db.clone(), "127.0.0.1:1".parse().unwrap()).await;
    let app = server(st.clone()).await;
    let a = client(&db, owner).await;
    let b = client(&db, other).await;
    let url = format!("{}/v1/conversations/{conv}/mode", app.base);
    let mode: Value = a.get(&url).send().await.unwrap().json().await.unwrap();
    assert_eq!(mode["mode"], "build");
    assert_eq!(b.get(&url).send().await.unwrap().status(), 404);
    assert_eq!(
        b.put(&url)
            .json(&json!({"mode":"plan"}))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(
        a.put(&url)
            .json(&json!({"mode":"invalid"}))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    assert!(
        !a.put(&url)
            .json(&json!({"mode":"plan","execute":true}))
            .send()
            .await
            .unwrap()
            .status()
            .is_success()
    );
    for desired in ["plan", "build", "plan"] {
        let mode: Value = a
            .put(&url)
            .json(&json!({"mode":desired}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(mode["mode"], desired);
        let mode: Value = a.get(&url).send().await.unwrap().json().await.unwrap();
        assert_eq!(mode["mode"], desired);
    }
    // Persisted admission must block changes even when no in-memory worker exists.
    let mut tx = db::tenant_tx(&db, owner).await.unwrap();
    let user_msg = store::insert_user_message(&mut tx, owner, conv, None, "pending")
        .await
        .unwrap();
    let run = db::new_id();
    let assistant = store::begin_assistant(&mut tx, owner, conv, user_msg.id, "mock", run, None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert!(st.runs.active_in(owner, conv).is_none());
    assert_eq!(
        a.put(&url)
            .json(&json!({"mode":"build"}))
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    let mode: Value = a.get(&url).send().await.unwrap().json().await.unwrap();
    assert_eq!(mode["mode"], "plan");
    let mut tx = db::tenant_tx(&db, owner).await.unwrap();
    store::finish_run(&mut tx, run, assistant, "", "", None, "done", None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        a.put(&url)
            .json(&json!({"mode":"build"}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let mut tx = db::tenant_tx(&db, owner).await.unwrap();
    sqlx::query("UPDATE conversations SET deleted_at=now() WHERE id=$1")
        .bind(conv)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(a.get(&url).send().await.unwrap().status(), 404);
    assert_eq!(
        a.put(&url)
            .json(&json!({"mode":"plan"}))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
}
#[tokio::test]
async fn chat_mode_shared_member_reads_owner_mode_and_revocation_is_immediate() {
    let _guard = db::TEST_FIXTURES.read().await;
    let Some(db) = at::pool().await else { return };
    let owner = at::user(&db, "mode-sharing-owner").await;
    let member = at::user(&db, "mode-sharing-member").await;
    let mut tx = db::tenant_tx(&db, owner).await.unwrap();
    let p = project(&mut tx, owner, "Shared mode").await;
    let conv = store::create_conversation(&mut tx, owner, None, "mock", None)
        .await
        .unwrap()
        .id;
    sqlx::query("UPDATE conversations SET project_id=$1 WHERE id=$2")
        .bind(p)
        .bind(conv)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO project_members(project_id,owner_id,user_id,visibility) VALUES($1,$2,$3,'all')").bind(p).bind(owner).bind(member).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let st = at::test_state(db.clone(), "127.0.0.1:1".parse().unwrap()).await;
    let app = server(st).await;
    let a = client(&db, owner).await;
    let b = client(&db, member).await;
    let url = format!("{}/v1/conversations/{conv}/mode", app.base);
    assert_eq!(
        a.put(&url)
            .json(&json!({"mode":"plan"}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let mode: Value = b.get(&url).send().await.unwrap().json().await.unwrap();
    assert_eq!(mode["mode"], "plan");
    let mut tx = db::tenant_tx(&db, member).await.unwrap();
    assert!(planning(&mut tx, conv).await.unwrap());
    // This is the same lookup used to prepare a member's run.
    let msg = store::insert_user_message(&mut tx, member, conv, None, "member reply")
        .await
        .unwrap();
    let run = db::new_id();
    let assistant = store::begin_assistant(&mut tx, member, conv, msg.id, "mock", run, None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        a.put(&url)
            .json(&json!({"mode":"build"}))
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    assert_eq!(
        b.put(&url)
            .json(&json!({"mode":"build"}))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    let mut tx = db::tenant_tx(&db, member).await.unwrap();
    store::finish_run(&mut tx, run, assistant, "", "", None, "done", None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let mut tx = db::tenant_tx(&db, owner).await.unwrap();
    sqlx::query("DELETE FROM project_members WHERE project_id=$1 AND user_id=$2")
        .bind(p)
        .bind(member)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(b.get(&url).send().await.unwrap().status(), 404);
    let mut tx = db::tenant_tx(&db, member).await.unwrap();
    assert!(!planning(&mut tx, conv).await.unwrap());
    tx.commit().await.unwrap();
}

async fn goal(
    client: &reqwest::Client,
    base: &str,
    title: &str,
    project: Option<Uuid>,
    parent: Option<Uuid>,
) -> Value {
    let response = client
        .post(format!("{base}/v1/plan/items"))
        .json(
            &json!({"title":title,"project_id":project,"parent_id":parent,"include_in_chat":true}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    response.json().await.unwrap()
}
#[tokio::test]
async fn project_goals_http_filters_parent_boundaries_and_private_context() {
    let _guard = db::TEST_FIXTURES.read().await;
    let Some(db) = at::pool().await else { return };
    let owner = at::user(&db, "goals-owner").await;
    let other = at::user(&db, "goals-other").await;
    let mut tx = db::tenant_tx(&db, owner).await.unwrap();
    let p1 = project(&mut tx, owner, "First").await;
    let p2 = project(&mut tx, owner, "Second").await;
    tx.commit().await.unwrap();
    let mut tx = db::tenant_tx(&db, other).await.unwrap();
    let foreign = project(&mut tx, other, "Foreign").await;
    tx.commit().await.unwrap();
    let st = at::test_state(db.clone(), "127.0.0.1:1".parse().unwrap()).await;
    let app = server(st).await;
    let a = client(&db, owner).await;
    let b = client(&db, other).await;
    let personal = goal(&a, &app.base, "PersonalOnlyGoal", None, None).await;
    let first = goal(&a, &app.base, "FirstProjectOnlyGoal", Some(p1), None).await;
    let second = goal(&a, &app.base, "SecondProjectOnlyGoal", Some(p2), None).await;
    let first_id = Uuid::parse_str(first["id"].as_str().unwrap()).unwrap();
    let child = goal(&a, &app.base, "FirstProjectChild", Some(p1), Some(first_id)).await;
    for (project, expected) in [
        (p1, vec![first["id"].clone(), child["id"].clone()]),
        (p2, vec![second["id"].clone()]),
    ] {
        let data: Value = a
            .get(format!("{}/v1/plan?project_id={project}", app.base))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let ids = data["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].clone())
            .collect::<Vec<_>>();
        assert_eq!(ids.len(), expected.len());
        for id in expected {
            assert!(ids.contains(&id));
        }
        assert!(!ids.contains(&personal["id"]));
    }
    let personal_list:Value=a.get(format!("{}/v1/plan",app.base)).send().await.unwrap().json().await.unwrap();
    assert_eq!(personal_list["items"].as_array().unwrap().len(),1);
    assert_eq!(personal_list["items"][0]["id"],personal["id"]);
    let exported:Value=a.get(format!("{}/v1/plan/export",app.base)).send().await.unwrap().json().await.unwrap();
    assert_eq!(exported["items"].as_array().unwrap().len(),4);
    let items = format!("{}/v1/plan/items", app.base);
    for (project, parent) in [
        (Some(p2), first["id"].clone()),
        (None, first["id"].clone()),
        (Some(p1), personal["id"].clone()),
    ] {
        assert_eq!(a.post(&items).json(&json!({"title":"InvalidCrossProjectChild","project_id":project,"parent_id":parent})).send().await.unwrap().status(),400);
    }
    assert_eq!(
        a.post(&items)
            .json(&json!({"title":"ForeignGoal","project_id":foreign}))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        a.get(format!("{}/v1/plan?project_id={foreign}", app.base))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(
        b.get(format!("{}/v1/plan?project_id={p1}", app.base))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    let first_url = format!("{items}/{first_id}");
    let child_url = format!("{items}/{}", child["id"].as_str().unwrap());
    assert_eq!(
        b.patch(&first_url)
            .json(&json!({"title":"Intrusion"}))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(
        a.patch(&first_url)
            .json(&json!({"project_id":foreign}))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        a.patch(&first_url)
            .json(&json!({"project_id":p2}))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        a.patch(&child_url)
            .json(&json!({"project_id":p2}))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    // Neither rejected parent move nor failed child creation can contaminate chat context.
    let mut history = vec![];
    assert!(!crate::lifeos::prepare(&db, owner, Some(p1), &mut history).await);
    let context = history
        .iter()
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(context.contains("FirstProjectOnlyGoal"));
    assert!(context.contains("FirstProjectChild"));
    for excluded in [
        "PersonalOnlyGoal",
        "SecondProjectOnlyGoal",
        "InvalidCrossProjectChild",
        "ForeignGoal",
    ] {
        assert!(!context.contains(excluded));
    }
    let mut personal_history = vec![];
    assert!(!crate::lifeos::prepare(&db, owner, None, &mut personal_history).await);
    let context = personal_history
        .iter()
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(context.contains("PersonalOnlyGoal"));
    assert!(!context.contains("FirstProjectOnlyGoal"));
    assert!(!context.contains("SecondProjectOnlyGoal"));
    let changed: Value = a
        .patch(&child_url)
        .json(&json!({"title":"ChildRenamed"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(changed["project_id"], json!(p1));
    let moved: Value = a
        .patch(&child_url)
        .json(&json!({"parent_id":null,"project_id":p2}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(moved["project_id"], json!(p2));
    assert!(moved["parent_id"].is_null());
    let moved: Value = a
        .patch(&first_url)
        .json(&json!({"project_id":p2}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(moved["project_id"], json!(p2));
    assert!(moved["revision"].as_i64().unwrap() > first["revision"].as_i64().unwrap());
    let cleared: Value = a
        .patch(&first_url)
        .json(&json!({"project_id":null}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(cleared["project_id"].is_null());
}
