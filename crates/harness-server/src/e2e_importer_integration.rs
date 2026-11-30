//! Integration regressions use real PostgreSQL in a fresh schema and loopback mocks.
use super::*;
use reqwest::Method as M;
use std::{sync::atomic::Ordering, time::Duration};
use futures::StreamExt;

async fn account(h: &H, role: &str) -> (accounts::User, String) {
    let user = accounts::create_user(&h.db, &uniq("integration"), "Integration QA", role, None).await.unwrap();
    let (token, _) = accounts::create_session(&h.db, user.id, "QA", 1).await.unwrap();
    (user, token)
}

#[tokio::test]
async fn concurrent_admin_changes_keep_one_active_admin() {
    let Some(h) = start().await else { return };
    for action in ["demote", "disable", "delete"] {
        let (a, at) = account(&h, "admin").await;
        let (b, bt) = account(&h, "admin").await;
        let method = if action == "delete" { M::DELETE } else { M::PATCH };
        let body = match action { "demote" => Some(json!({"role":"user"})), "disable" => Some(json!({"disabled":true})), _ => None };
        let apath = format!("/v1/admin/users/{}", a.id);
        let bpath = format!("/v1/admin/users/{}", b.id);
        let (left, right) = tokio::join!(
            h.call(method.clone(), &bpath, Some(&at), body.clone()),
            h.call(method, &apath, Some(&bt), body),
        );
        assert_eq!(usize::from(left.0.is_success()) + usize::from(right.0.is_success()), 1, "{action}: {left:?} {right:?}");
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM users WHERE role = 'admin' AND NOT disabled").fetch_one(&h.db).await.unwrap();
        assert_eq!(count, 1, "{action} removed the last active admin");
        sqlx::query("DELETE FROM users WHERE id = ANY($1)").bind(vec![a.id, b.id]).execute(&h.db).await.unwrap();
    }
    // Self-delete retains its exception for an otherwise empty server.
    let (admin, token) = account(&h, "admin").await;
    let (other, _) = account(&h, "user").await;
    assert_eq!(h.call(M::DELETE, "/v1/me", Some(&token), Some(json!({"confirm_email":admin.email}))).await.0, StatusCode::CONFLICT);
    sqlx::query("DELETE FROM users WHERE id = $1").bind(other.id).execute(&h.db).await.unwrap();
    assert_eq!(h.call(M::DELETE, "/v1/me", Some(&token), Some(json!({"confirm_email":admin.email}))).await.0, StatusCode::NO_CONTENT);
    h.cleanup().await;
}

#[tokio::test]
async fn disabled_pending_and_deleted_accounts_cancel_runs_approvals_and_remote_streams() {
    let Some(h) = start().await else { return };
    let (_, admin) = account(&h, "admin").await;
    for action in ["disable", "pending", "delete", "self-delete"] {
        let (user, token) = account(&h, "user").await;
        let (status, created) = h.call(M::POST, "/v1/agent/sessions", Some(&token), Some(json!({
            "host":"QA", "cwd":"/qa", "os":"QA", "shell":"none", "model":"fixture-model", "title":"Lifecycle QA"
        }))).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let conv: Uuid = created["conversation"]["id"].as_str().unwrap().parse().unwrap();
        let sid: Uuid = created["session"]["id"].as_str().unwrap().parse().unwrap();
        let mut tx = db::tenant_tx(&h.db, user.id).await.unwrap();
        let session = crate::agent::get(&mut tx, sid).await.unwrap();
        tx.commit().await.unwrap();
        let mut remote = Box::pin(crate::agent::connect(h.state.clone(), user.id, session));
        assert_eq!(remote.next().await.unwrap().0, "hello");
        assert!(h.state.agents.online(sid));
        let (status, reply) = h.call(M::POST, &format!("/v1/conversations/{conv}/messages"), Some(&token), Some(json!({"content":"Wait for cancellation", "stream":false}))).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        tokio::time::timeout(Duration::from_secs(3), h.mock.chat_entered.notified()).await.unwrap();
        let rid: Uuid = reply["run_id"].as_str().unwrap().parse().unwrap();
        let run = h.state.runs.get(rid, user.id).unwrap();
        let opened = Arc::new(tokio::sync::Notify::new());
        let signal = opened.clone();
        h.state.approvals.set_hook(Arc::new(move |_, _| signal.notify_one()));
        let st = h.state.clone(); let r = run.clone(); let uid = user.id;
        let approval = tokio::spawn(async move { crate::approvals::request(&st, &r, uid, rid, crate::approvals::Request {
            conversation_id: conv, tool:"QA".into(), summary:"QA approval".into(), arguments:json!({}), source:"QA".into(), always:vec![],
        }).await });
        tokio::time::timeout(Duration::from_secs(3), opened.notified()).await.unwrap();
        let rag = h.state.rag.as_ref().unwrap();
        rag.save_upload(user.id, "fixture.gif", "image/gif", b"GIF89a fixture".to_vec(), None).await.unwrap().unwrap();
        assert!(rag.user_dir(user.id).exists());
        let (method, path, auth, body) = match action {
            "disable" => (M::PATCH, format!("/v1/admin/users/{}", user.id), &admin, Some(json!({"disabled":true}))),
            "pending" => (M::PATCH, format!("/v1/admin/users/{}", user.id), &admin, Some(json!({"role":"pending"}))),
            "delete" => (M::DELETE, format!("/v1/admin/users/{}", user.id), &admin, None),
            _ => (M::DELETE, "/v1/me".into(), &token, Some(json!({"confirm_email":user.email}))),
        };
        let (status, body) = h.call(method, &path, Some(auth), body).await;
        assert!(status.is_success(), "{action}: {body}");
        assert!(run.cancel_token().is_cancelled());
        assert!(!h.state.agents.online(sid));
        assert!(tokio::time::timeout(Duration::from_secs(2), remote.next()).await.unwrap().is_none());
        assert_eq!(tokio::time::timeout(Duration::from_secs(2), approval).await.unwrap().unwrap().outcome, "cancelled");
        assert!(h.state.approvals.pending_for(user.id).is_empty());
        let mut events = Box::pin(run.subscribe(0));
        tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(event) = events.next().await { if event.is_end() { return; } }
        }).await.unwrap();
        assert_eq!(h.state.runs.active_count(user.id), 0);
        assert!(!h.call(M::GET, "/v1/me", Some(&token), None).await.0.is_success());
        let sessions: i64 = sqlx::query_scalar("SELECT count(*) FROM sessions WHERE user_id = $1 AND revoked_at IS NULL").bind(user.id).fetch_one(&h.db).await.unwrap();
        assert_eq!(sessions, 0);
        if action.ends_with("delete") { assert!(!rag.user_dir(user.id).exists()); }
    }
    h.cleanup().await;
}

#[tokio::test]
async fn model_discovery_releases_conversation_transaction_and_presets_reach_engine() {
    let Some(h) = start().await else { return };
    let (user, token) = account(&h, "user").await;
    h.mock.block_models.store(true, Ordering::SeqCst);
    let request = h.call(M::POST, "/v1/conversations", Some(&token), Some(json!({"title":"Discovery QA"})));
    tokio::pin!(request);
    tokio::select! { _ = h.mock.models_entered.notified() => {}, result = &mut request => panic!("discovery did not wait: {result:?}") }
    let idle: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE datname=current_database() AND application_name=$1 AND state='idle in transaction'")
        .bind(&h.schema).fetch_one(&h.db).await.unwrap();
    assert_eq!(idle, 0, "default model discovery held a tenant transaction");
    h.mock.models_release.notify_one();
    let (status, conv) = request.await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(conv["model"], "fixture-model");
    let (status, preset) = h.call(M::POST, "/v1/presets", Some(&token), Some(json!({"name":"QA", "base_model":"preset-model", "params":{"temperature":0.2,"max_tokens":70}}))).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, conv) = h.call(M::POST, "/v1/conversations", Some(&token), Some(json!({"title":"Preset QA", "preset_id":preset["id"]}))).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, reply) = h.call(M::POST, &format!("/v1/conversations/{}/messages", conv["id"].as_str().unwrap()), Some(&token), Some(json!({"content":"Sample", "stream":false}))).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    tokio::time::timeout(Duration::from_secs(3), h.mock.chat_entered.notified()).await.unwrap();
    let sent = h.mock.chat_calls.lock().unwrap()[0].clone();
    assert_eq!(sent["model"], "preset-model"); assert_eq!(sent["temperature"], json!(0.2)); assert_eq!(sent["max_tokens"], 70);
    let rid: Uuid = reply["run_id"].as_str().unwrap().parse().unwrap();
    let run = h.state.runs.get(rid, user.id).unwrap();
    h.state.runs.cancel(rid, user.id);
    let mut events = Box::pin(run.subscribe(0));
    tokio::time::timeout(Duration::from_secs(3), async { while let Some(e) = events.next().await { if e.is_end() { break; } } }).await.unwrap();
    h.cleanup().await;
}

#[tokio::test]
async fn preset_parameter_setup_obeys_stop_and_deadline() {
    let Some(h) = start().await else { return };
    let (user, _) = account(&h, "user").await;
    for stop in [false, true] {
        let mut tx = db::tenant_tx(&h.db, user.id).await.unwrap();
        let conv = store::create_conversation(&mut tx, user.id, Some("Blocked params"), "fixture-model", None).await.unwrap();
        let prompt = store::insert_user_message(&mut tx, user.id, conv.id, None, "QA").await.unwrap();
        let rid = db::new_id();
        let assistant = store::begin_assistant(&mut tx, user.id, conv.id, prompt.id, "fixture-model", rid, None).await.unwrap();
        tx.commit().await.unwrap();
        let mut lock = h.db.begin().await.unwrap();
        sqlx::query("LOCK TABLE conversations IN ACCESS EXCLUSIVE MODE").execute(&mut *lock).await.unwrap();
        let (done, rx) = tokio::sync::oneshot::channel();
        crate::runs::spawn(h.state.clone(), crate::runs::RunSpec {
            owner:user.id, run_id:rid, conversation_id:conv.id, assistant_message_id:assistant, model:"fixture-model".into(),
            history:vec![crate::engine::ChatMessage::new("user", "QA")], branch_ids:vec![prompt.id], needs_title:false,
            tools:false, sandbox:false, created:json!({}), remote:None,project:None, rag_scope:None,
            autonomy:crate::autonomy::RunCtx { budget:crate::autonomy::Budget { max_seconds:Some(1), ..Default::default() }, done:Some(done), ..Default::default() },
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let waiting: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE application_name=$1 AND wait_event_type='Lock' AND query LIKE 'SELECT params FROM conversations%'")
                    .bind(&h.schema).fetch_one(&h.db).await.unwrap();
                if waiting > 0 { break; }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }).await.expect("run did not reach preset setup");
        if stop { assert!(h.state.runs.cancel(rid, user.id)); }
        let out = tokio::time::timeout(Duration::from_secs(2), rx).await.expect("preset setup ignored Stop/deadline").unwrap();
        assert_eq!(out.status, if stop { "cancelled" } else { "failed" });
        assert_eq!(out.tokens, 0);
        assert_eq!(h.state.engine_slots.available_permits(), 1);
        assert!(h.mock.chat_calls.lock().unwrap().is_empty());
        lock.rollback().await.unwrap();
    }
    h.cleanup().await;
}

#[tokio::test]
async fn group_knowledge_grants_are_read_only_and_revocable() {
    let Some(h) = start().await else { return };
    let (_, admin) = account(&h, "admin").await;
    let (owner, ot) = account(&h, "user").await;
    let (member, mt) = account(&h, "user").await;
    let (outsider, xt) = account(&h, "user").await;
    let (s, kb) = h.call(M::POST, "/v1/knowledge", Some(&ot), Some(json!({"name":"Group QA"}))).await;
    assert_eq!(s, StatusCode::CREATED, "{kb}");
    let kid: Uuid = kb["id"].as_str().unwrap().parse().unwrap();
    let rag = h.state.rag.as_ref().unwrap();
    let file = rag.save_upload(owner.id, "building.txt", "text/plain", b"The building has a heat exchanger on the roof.".to_vec(), Some(kid)).await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let mut tx=db::tenant_tx(&h.db,owner.id).await.unwrap();
            let status: String=sqlx::query_scalar("SELECT status FROM files WHERE id=$1").bind(file.id).fetch_one(&mut *tx).await.unwrap();
            tx.commit().await.unwrap();
            if status == "ready" { break; }
            assert_eq!(status,"processing"); tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    let (s, group) = h.call(M::POST,"/v1/admin/groups",Some(&admin),Some(json!({"name":format!("QA-{}",db::new_id())}))).await;
    assert_eq!(s,StatusCode::CREATED);
    let gid = group["id"].as_str().unwrap();
    let members_path = format!("/v1/admin/groups/{gid}/members");
    assert_eq!(h.call(M::PUT,&members_path,Some(&admin),Some(json!({"user_ids":[member.id]}))).await.0,StatusCode::OK);
    let grant_body=json!({"resource_type":"kb","resource_id":kid,"principal_type":"group","principal_id":gid});
    let (s, grant)=h.call(M::POST,"/v1/grants",Some(&ot),Some(grant_body.clone())).await;
    assert_eq!(s,StatusCode::CREATED,"{grant}");
    assert_eq!(h.call(M::POST,"/v1/grants",Some(&mt),Some(grant_body.clone())).await.0,StatusCode::FORBIDDEN);
    let mut bad=grant_body.clone(); bad["resource_id"]=json!(db::new_id());
    assert_eq!(h.call(M::POST,"/v1/grants",Some(&admin),Some(bad)).await.0,StatusCode::NOT_FOUND);
    let mut write=grant_body.clone(); write["permission"]=json!("write");
    assert_eq!(h.call(M::POST,"/v1/grants",Some(&ot),Some(write)).await.0,StatusCode::BAD_REQUEST);
    for (sql,id) in [
        ("SELECT count(*) FROM knowledge_bases WHERE id=$1",kid),
        ("SELECT count(*) FROM knowledge_files WHERE kb_id=$1",kid),
        ("SELECT count(*) FROM files WHERE id=$1",file.id),
        ("SELECT count(*) FROM chunks WHERE file_id=$1",file.id),
    ] {
        for (who,allowed) in [(member.id,true),(outsider.id,false)] {
            let mut tx=db::tenant_tx(&h.db,who).await.unwrap();
            let n:i64=sqlx::query_scalar(sql).bind(id).fetch_one(&mut *tx).await.unwrap();
            assert_eq!(n>0,allowed,"{sql}");
            tx.commit().await.unwrap();
        }
    }
    assert_eq!(h.call(M::GET,&format!("/v1/knowledge/{kid}"),Some(&mt),None).await.0,StatusCode::OK);
    assert_eq!(h.call(M::GET,&format!("/v1/files/{}",file.id),Some(&xt),None).await.0,StatusCode::NOT_FOUND);
    let mut history=vec![crate::engine::ChatMessage::new("user","Where is the heat exchanger?")];
    let augmented=rag.augment(member.id,&crate::rag::Scope::new(vec![],vec![kid]),&mut history,|_,_|{}).await;
    assert!(!augmented.sources.is_empty()); assert!(history.iter().any(|m|m.content.contains("on the roof")));
    let mut tx=db::tenant_tx(&h.db,member.id).await.unwrap();
    for (sql,id) in [
        ("UPDATE knowledge_bases SET name='bad' WHERE id=$1",kid), ("DELETE FROM knowledge_bases WHERE id=$1",kid),
        ("DELETE FROM knowledge_files WHERE kb_id=$1",kid), ("UPDATE files SET name='bad' WHERE id=$1",file.id),
        ("DELETE FROM files WHERE id=$1",file.id), ("DELETE FROM chunks WHERE file_id=$1",file.id),
    ] { assert_eq!(sqlx::query(sql).bind(id).execute(&mut *tx).await.unwrap().rows_affected(),0); }
    tx.commit().await.unwrap();
    for sql in ["INSERT INTO knowledge_files(kb_id,file_id,owner_id) VALUES($1,$2,$3)","INSERT INTO kb_shares(kb_id,grantee_id,owner_id) VALUES($1,$2,$3)"] {
        let mut tx=db::tenant_tx(&h.db,member.id).await.unwrap();
        assert!(sqlx::query(sql).bind(kid).bind(if sql.contains("grantee_id") {outsider.id} else {file.id}).bind(member.id).execute(&mut *tx).await.is_err());
    }
    assert_eq!(h.call(M::PUT,&members_path,Some(&admin),Some(json!({"user_ids":[]}))).await.0,StatusCode::OK);
    assert!(rag.read_blob(member.id,file.id).await.unwrap().is_none());
    assert_eq!(h.call(M::PUT,&members_path,Some(&admin),Some(json!({"user_ids":[member.id]}))).await.0,StatusCode::OK);
    assert!(rag.read_blob(member.id,file.id).await.unwrap().is_some());
    assert_eq!(h.call(M::DELETE,&format!("/v1/grants/{}",grant["id"].as_str().unwrap()),Some(&admin),None).await.0,StatusCode::NO_CONTENT);
    assert!(rag.read_blob(member.id,file.id).await.unwrap().is_none());
    // Legacy direct-user shares survive the helper replacement and can be left.
    assert_eq!(h.call(M::POST,&format!("/v1/knowledge/{kid}/shares"),Some(&ot),Some(json!({"email":member.email}))).await.0,StatusCode::CREATED);
    assert!(rag.read_blob(member.id,file.id).await.unwrap().is_some());
    assert_eq!(h.call(M::DELETE,&format!("/v1/knowledge/{kid}/shares/{}",member.id),Some(&mt),None).await.0,StatusCode::NO_CONTENT);
    assert!(rag.read_blob(member.id,file.id).await.unwrap().is_none());
    let (s,direct)=h.call(M::POST,"/v1/grants",Some(&ot),Some(json!({"resource_type":"kb","resource_id":kid,"principal_type":"user","principal_id":member.id}))).await;
    assert_eq!(s,StatusCode::CREATED); assert!(rag.read_blob(member.id,file.id).await.unwrap().is_some());
    assert_eq!(h.call(M::DELETE,&format!("/v1/grants/{}",direct["id"].as_str().unwrap()),Some(&mt),None).await.0,StatusCode::NO_CONTENT);
    assert!(rag.read_blob(member.id,file.id).await.unwrap().is_none());
    h.cleanup().await;
}

/// Access metadata names only the caller's own paths; Leave removes only direct
/// access and never a group grant. Mixed direct + group keeps group access.
#[tokio::test]
async fn kb_access_paths_and_leave_remove_only_own_direct_access() {
    let Some(h) = start().await else { return };
    let (_, admin) = account(&h, "admin").await;
    let (owner, ot) = account(&h, "user").await;
    let (a, at) = account(&h, "user").await;
    let (b, bt) = account(&h, "user").await;
    let (_, xt) = account(&h, "user").await;
    let (s, kb) = h.call(M::POST, "/v1/knowledge", Some(&ot), Some(json!({"name":"Access QA"}))).await;
    assert_eq!(s, StatusCode::CREATED, "{kb}");
    let kid: Uuid = kb["id"].as_str().unwrap().parse().unwrap();
    let rag = h.state.rag.as_ref().unwrap();
    let file = rag.save_upload(owner.id, "access.txt", "text/plain", b"Access paths are read only.".to_vec(), Some(kid)).await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let mut tx = db::tenant_tx(&h.db, owner.id).await.unwrap();
            let status: String = sqlx::query_scalar("SELECT status FROM files WHERE id=$1").bind(file.id).fetch_one(&mut *tx).await.unwrap();
            tx.commit().await.unwrap();
            if status == "ready" { break; }
            assert_eq!(status, "processing");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    let (s, group) = h.call(M::POST, "/v1/admin/groups", Some(&admin), Some(json!({"name":format!("Access-{}", db::new_id())}))).await;
    assert_eq!(s, StatusCode::CREATED, "{group}");
    let gid = group["id"].as_str().unwrap();
    let members = format!("/v1/admin/groups/{gid}/members");
    assert_eq!(h.call(M::PUT, &members, Some(&admin), Some(json!({"user_ids":[a.id]}))).await.0, StatusCode::OK);
    let (s, group_grant) = h.call(M::POST, "/v1/grants", Some(&ot), Some(json!({
        "resource_type":"kb", "resource_id":kid, "principal_type":"group", "principal_id":gid
    }))).await;
    assert_eq!(s, StatusCode::CREATED, "{group_grant}");
    let group_grant_id = group_grant["id"].as_str().unwrap();

    async fn access_of(h: &H, token: &str, kid: Uuid) -> Value {
        let (s, v) = h.call(M::GET, &format!("/v1/knowledge/{kid}"), Some(token), None).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        v["knowledge"]["access"].clone()
    }
    async fn listed(h: &H, token: &str, kid: Uuid) -> Option<Value> {
        let (s, v) = h.call(M::GET, "/v1/knowledge", Some(token), None).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        v["data"].as_array().unwrap().iter().find(|row| row["id"] == json!(kid)).cloned()
    }

    // Group-only: readable, no direct path, no Leave, and no other grantee leaked.
    let group_access = access_of(&h, &at, kid).await;
    assert_eq!(group_access["owner"], json!(false));
    assert_eq!(group_access["direct_share"], json!(false));
    assert_eq!(group_access["direct_grant_ids"], json!([]));
    assert_eq!(group_access["group_managed"], json!(true));
    assert_eq!(group_access["can_leave"], json!(false));
    let (s, detail) = h.call(M::GET, &format!("/v1/knowledge/{kid}"), Some(&at), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(detail["shares"], json!([]), "grantees must not see other grantees");
    assert_eq!(listed(&h, &at, kid).await.unwrap()["access"], group_access);
    assert!(rag.read_blob(a.id, file.id).await.unwrap().is_some());
    // A group-only Leave removes nothing and keeps the group grant.
    let (s, left) = h.call(M::DELETE, &format!("/v1/knowledge/{kid}/access"), Some(&at), None).await;
    assert_eq!(s, StatusCode::OK, "{left}");
    assert_eq!(left["removed"], json!(0));
    assert_eq!(left["group_managed"], json!(true));
    assert!(rag.read_blob(a.id, file.id).await.unwrap().is_some());
    let group_left: i64 = sqlx::query_scalar("SELECT count(*) FROM grants WHERE id=$1").bind(group_grant_id.parse::<Uuid>().unwrap()).fetch_one(&h.db).await.unwrap();
    assert_eq!(group_left, 1, "group grant must survive a group-only Leave");

    // Mixed legacy share + group: Leave removes the share, group access remains.
    assert_eq!(h.call(M::POST, &format!("/v1/knowledge/{kid}/shares"), Some(&ot), Some(json!({"email":a.email}))).await.0, StatusCode::CREATED);
    let mixed = access_of(&h, &at, kid).await;
    assert_eq!(mixed["direct_share"], json!(true));
    assert_eq!(mixed["group_managed"], json!(true));
    assert_eq!(mixed["can_leave"], json!(true));
    let (s, left) = h.call(M::DELETE, &format!("/v1/knowledge/{kid}/access"), Some(&at), None).await;
    assert_eq!(s, StatusCode::OK, "{left}");
    assert_eq!(left["removed"], json!(1));
    assert_eq!(left["group_managed"], json!(true));
    assert!(rag.read_blob(a.id, file.id).await.unwrap().is_some());
    let after = access_of(&h, &at, kid).await;
    assert_eq!(after["direct_share"], json!(false));
    assert_eq!(after["group_managed"], json!(true));
    assert_eq!(after["can_leave"], json!(false));

    // Mixed direct user grant + group: Leave removes only the direct grant.
    let (s, direct) = h.call(M::POST, "/v1/grants", Some(&ot), Some(json!({
        "resource_type":"kb", "resource_id":kid, "principal_type":"user", "principal_id":a.id
    }))).await;
    assert_eq!(s, StatusCode::CREATED, "{direct}");
    let direct_id = direct["id"].as_str().unwrap();
    let mixed = access_of(&h, &at, kid).await;
    assert_eq!(mixed["direct_grant_ids"], json!([direct_id]));
    assert_eq!(mixed["group_managed"], json!(true));
    assert_eq!(mixed["can_leave"], json!(true));
    let (s, left) = h.call(M::DELETE, &format!("/v1/knowledge/{kid}/access"), Some(&at), None).await;
    assert_eq!(s, StatusCode::OK, "{left}");
    assert_eq!(left["removed"], json!(1));
    assert_eq!(left["group_managed"], json!(true));
    assert!(rag.read_blob(a.id, file.id).await.unwrap().is_some());
    let direct_gone: i64 = sqlx::query_scalar("SELECT count(*) FROM grants WHERE id=$1").bind(direct_id.parse::<Uuid>().unwrap()).fetch_one(&h.db).await.unwrap();
    assert_eq!(direct_gone, 0);
    let group_still: i64 = sqlx::query_scalar("SELECT count(*) FROM grants WHERE id=$1").bind(group_grant_id.parse::<Uuid>().unwrap()).fetch_one(&h.db).await.unwrap();
    assert_eq!(group_still, 1);

    // Group membership revocation and grant revocation both remove access; re-adding restores it.
    assert_eq!(h.call(M::PUT, &members, Some(&admin), Some(json!({"user_ids":[]}))).await.0, StatusCode::OK);
    assert!(rag.read_blob(a.id, file.id).await.unwrap().is_none());
    assert_eq!(h.call(M::GET, &format!("/v1/knowledge/{kid}"), Some(&at), None).await.0, StatusCode::NOT_FOUND);
    assert!(listed(&h, &at, kid).await.is_none());
    assert_eq!(h.call(M::PUT, &members, Some(&admin), Some(json!({"user_ids":[a.id]}))).await.0, StatusCode::OK);
    assert!(rag.read_blob(a.id, file.id).await.unwrap().is_some());
    assert_eq!(h.call(M::DELETE, &format!("/v1/grants/{group_grant_id}"), Some(&admin), None).await.0, StatusCode::NO_CONTENT);
    assert!(rag.read_blob(a.id, file.id).await.unwrap().is_none());
    assert_eq!(h.call(M::POST, "/v1/grants", Some(&ot), Some(json!({
        "resource_type":"kb", "resource_id":kid, "principal_type":"group", "principal_id":gid
    }))).await.0, StatusCode::CREATED);
    assert!(rag.read_blob(a.id, file.id).await.unwrap().is_some());

    // Direct-only paths: legacy share and direct grant both leave cleanly.
    assert_eq!(h.call(M::PUT, &members, Some(&admin), Some(json!({"user_ids":[]}))).await.0, StatusCode::OK);
    assert_eq!(h.call(M::POST, &format!("/v1/knowledge/{kid}/shares"), Some(&ot), Some(json!({"email":a.email}))).await.0, StatusCode::CREATED);
    let direct_only = access_of(&h, &at, kid).await;
    assert_eq!(direct_only["direct_share"], json!(true));
    assert_eq!(direct_only["group_managed"], json!(false));
    assert_eq!(direct_only["can_leave"], json!(true));
    let (s, left) = h.call(M::DELETE, &format!("/v1/knowledge/{kid}/access"), Some(&at), None).await;
    assert_eq!(s, StatusCode::OK, "{left}");
    assert_eq!(left["removed"], json!(1));
    assert_eq!(left["group_managed"], json!(false));
    assert!(rag.read_blob(a.id, file.id).await.unwrap().is_none());
    assert_eq!(h.call(M::GET, &format!("/v1/knowledge/{kid}"), Some(&at), None).await.0, StatusCode::NOT_FOUND);
    let (s, direct) = h.call(M::POST, "/v1/grants", Some(&ot), Some(json!({
        "resource_type":"kb", "resource_id":kid, "principal_type":"user", "principal_id":a.id
    }))).await;
    assert_eq!(s, StatusCode::CREATED, "{direct}");
    let direct_id = direct["id"].as_str().unwrap();
    let direct_only = access_of(&h, &at, kid).await;
    assert_eq!(direct_only["direct_grant_ids"], json!([direct_id]));
    assert_eq!(direct_only["group_managed"], json!(false));
    assert_eq!(direct_only["can_leave"], json!(true));
    let (s, left) = h.call(M::DELETE, &format!("/v1/knowledge/{kid}/access"), Some(&at), None).await;
    assert_eq!(s, StatusCode::OK, "{left}");
    assert_eq!(left["removed"], json!(1));
    assert_eq!(left["group_managed"], json!(false));
    assert!(rag.read_blob(a.id, file.id).await.unwrap().is_none());

    // Two accounts: A and B see only their own paths; A's Leave does not touch B.
    let (s, a_grant) = h.call(M::POST, "/v1/grants", Some(&ot), Some(json!({
        "resource_type":"kb", "resource_id":kid, "principal_type":"user", "principal_id":a.id
    }))).await;
    assert_eq!(s, StatusCode::CREATED, "{a_grant}");
    assert_eq!(h.call(M::POST, &format!("/v1/knowledge/{kid}/shares"), Some(&ot), Some(json!({"email":b.email}))).await.0, StatusCode::CREATED);
    let (s, owner_detail) = h.call(M::GET, &format!("/v1/knowledge/{kid}"), Some(&ot), None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(owner_detail["shares"].as_array().unwrap().iter().any(|s| s["email"] == json!(b.email)));
    let a_access = access_of(&h, &at, kid).await;
    let b_access = access_of(&h, &bt, kid).await;
    assert_eq!(a_access["direct_grant_ids"], json!([a_grant["id"]]));
    assert_eq!(a_access["direct_share"], json!(false));
    assert_eq!(b_access["direct_grant_ids"], json!([]));
    assert_eq!(b_access["direct_share"], json!(true));
    assert_ne!(a_access["direct_grant_ids"], b_access["direct_grant_ids"]);
    // B cannot delete A's direct grant through the generic grants route.
    assert_eq!(h.call(M::DELETE, &format!("/v1/grants/{}", a_grant["id"].as_str().unwrap()), Some(&bt), None).await.0, StatusCode::FORBIDDEN);
    assert!(rag.read_blob(a.id, file.id).await.unwrap().is_some());
    assert_eq!(h.call(M::DELETE, &format!("/v1/knowledge/{kid}/access"), Some(&at), None).await.0, StatusCode::OK);
    assert!(rag.read_blob(a.id, file.id).await.unwrap().is_none());
    assert!(rag.read_blob(b.id, file.id).await.unwrap().is_some(), "A's Leave must not remove B");
    assert_eq!(h.call(M::DELETE, &format!("/v1/knowledge/{kid}/access"), Some(&bt), None).await.0, StatusCode::OK);
    assert!(rag.read_blob(b.id, file.id).await.unwrap().is_none());
    let (s, owner_detail) = h.call(M::GET, &format!("/v1/knowledge/{kid}"), Some(&ot), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(owner_detail["shares"], json!([]));

    // The owner's own access is unchanged and never becomes a recipient.
    let owner_access = access_of(&h, &ot, kid).await;
    assert_eq!(owner_access["owner"], json!(true));
    assert_eq!(owner_access["direct_share"], json!(false));
    assert_eq!(owner_access["direct_grant_ids"], json!([]));
    assert_eq!(owner_access["group_managed"], json!(false));
    assert_eq!(owner_access["can_leave"], json!(false));
    assert_eq!(listed(&h, &ot, kid).await.unwrap()["access"], owner_access);
    assert_eq!(h.call(M::PATCH, &format!("/v1/knowledge/{kid}"), Some(&ot), Some(json!({"name":"Access QA renamed"}))).await.0, StatusCode::OK);
    assert_eq!(h.call(M::PATCH, &format!("/v1/knowledge/{kid}"), Some(&at), Some(json!({"name":"nope"}))).await.0, StatusCode::NOT_FOUND);
    assert_eq!(h.call(M::GET, &format!("/v1/knowledge/{kid}"), Some(&xt), None).await.0, StatusCode::NOT_FOUND);
    h.cleanup().await;
}
