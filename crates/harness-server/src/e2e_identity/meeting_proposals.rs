use super::*;
use reqwest::Method as M;
use crate::{artifacts, engine_sched::Priority};

#[tokio::test]
async fn meeting_proposal_actual_cli_and_chrome_contracts() {
    if std::env::var("HARNESS_MEETING_CLIENT_QA").as_deref()!=Ok("1") { return; }
    let h=start().await.expect("real PostgreSQL is required");
    let (_,token)=owner(&h).await;let (_,other)=owner(&h).await;
    reply(&h,json!({"operations":operations()}).to_string());
    let root=std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for file in std::fs::read_dir(root.join("web")).unwrap() {
        let file=file.unwrap();if file.file_type().unwrap().is_file(){std::fs::copy(file.path(),h.dir.join(file.file_name())).unwrap();}
    }
    let output=tokio::time::timeout(std::time::Duration::from_secs(150),tokio::process::Command::new("node")
        .arg(root.join("tests/web/meeting-proposals-qa.cjs"))
        .env("MEETING_QA",json!({"base":h.base,"token":token,"otherToken":other}).to_string())
        .kill_on_drop(true).output()).await;
    h.cleanup().await;
    let output=output.expect("bounded meeting QA").expect("Node meeting QA");
    println!("{}",String::from_utf8_lossy(&output.stdout));
    assert!(output.status.success(),"{}",String::from_utf8_lossy(&output.stderr));
}

fn operations() -> Value {
    json!([{"op":"board_put","collection":"elements","value":{"id":"decision","type":"note","x":0,"y":0,"width":240,"height":120,"text":"Approved release","color":"#FFFFFF"}}])
}
fn reply(h: &H, content: String) {
    *h.mock.completion_reply.lock().unwrap() = Some(json!({"choices":[{"message":{"content":content}}]}));
}
async fn owner(h: &H) -> (accounts::User,String) {
    let user = accounts::create_user(&h.db,&uniq("proposal"),"Proposal QA","user",None).await.unwrap();
    let token = accounts::create_session(&h.db,user.id,"Proposal QA",1).await.unwrap().0;
    (user,token)
}
async fn meeting(h: &H, token: &str) -> String {
    let (s,v) = h.call(M::POST,"/v1/meetings",Some(token),Some(json!({"title":"Decision <private>TITLE_SECRET</private>"}))).await;
    assert_eq!(s,StatusCode::CREATED,"{v}");
    let path = format!("/v1/meetings/{}",v["meeting"]["id"].as_str().unwrap());
    let (s,v) = h.call(M::PATCH,&path,Some(token),Some(json!({"notes":"Approve release <private>NOTES_SECRET</private>","action_items":"Ada checks output","expected_notes_revision":0}))).await;
    assert_eq!(s,StatusCode::OK,"{v}");
    path
}
fn body() -> Value {
    json!({"id":db::new_id(),"expected_transcript_revision":0,"expected_notes_revision":1,"kind":"whiteboard","title":"Private decisions"})
}
async fn proposal(h: &H, token: &str, path: &str, b: Value) -> Value {
    reply(h,json!({"operations":operations()}).to_string());
    let (s,v) = h.call(M::POST,&format!("{path}/proposals"),Some(token),Some(b)).await;
    assert_eq!(s,StatusCode::CREATED,"{v}"); v["proposal"].clone()
}
async fn apply(h: &H, token: &str, path: &str, p: &Value) -> (StatusCode,Value) {
    h.call(M::POST,&format!("{path}/proposals/{}/apply",p["id"].as_str().unwrap()),Some(token),Some(json!({"content_hash":p["content_hash"]}))).await
}

#[tokio::test]
async fn meeting_proposal_private_preview_isolation_hash_and_concurrent_idempotency() {
    let h = start().await.expect("real PostgreSQL is required");
    let (user,token) = owner(&h).await;
    let (_,other) = owner(&h).await;
    let path = meeting(&h,&token).await;
    let p = proposal(&h,&token,&path,body()).await;
    assert_eq!(p["can_apply"],true);
    let prompt = h.mock.chat_calls.lock().unwrap().last().unwrap().to_string();
    assert!(!prompt.contains("TITLE_SECRET") && !prompt.contains("NOTES_SECRET"));
    assert!(prompt.contains("untrusted"));
    let proposal_path = format!("{path}/proposals/{}",p["id"].as_str().unwrap());
    assert_eq!(h.call(M::GET,&proposal_path,Some(&other),None).await.0,StatusCode::NOT_FOUND);
    assert_eq!(h.call(M::DELETE,&proposal_path,Some(&other),None).await.0,StatusCode::NOT_FOUND);
    assert_eq!(apply(&h,&other,&path,&p).await.0,StatusCode::NOT_FOUND);
    let mut tx = db::tenant_tx(&h.db,user.id).await.unwrap();
    assert!(artifacts::list_artifacts(&mut tx).await.unwrap().is_empty());tx.commit().await.unwrap();
    assert_eq!(h.call(M::POST,&format!("{proposal_path}/apply"),Some(&token),Some(json!({"content_hash":"wrong"}))).await.0,StatusCode::CONFLICT);
    let (a,b) = tokio::join!(apply(&h,&token,&path,&p),apply(&h,&token,&path,&p));
    assert_eq!(a.0,StatusCode::OK,"{}",a.1); assert_eq!(b.0,StatusCode::OK,"{}",b.1);
    assert_eq!(a.1["artifact_id"],b.1["artifact_id"]);
    assert_ne!(a.1["already_applied"],b.1["already_applied"]);
    let mut tx = db::tenant_tx(&h.db,user.id).await.unwrap();
    let list = artifacts::list_artifacts(&mut tx).await.unwrap();assert_eq!(list.len(),1);assert_eq!(list[0].revision,1);
    let members: i64 = sqlx::query_scalar("SELECT count(*) FROM artifact_members").fetch_one(&mut *tx).await.unwrap();assert_eq!(members,0);
    tx.commit().await.unwrap();
    assert_eq!(h.call(M::DELETE,&proposal_path,Some(&token),None).await.0,StatusCode::CONFLICT);
    assert_eq!(h.call(M::DELETE,&path,Some(&token),None).await.0,StatusCode::NO_CONTENT);
    assert_eq!(apply(&h,&token,&path,&p).await.0,StatusCode::NOT_FOUND);
    h.cleanup().await;
}

#[tokio::test]
async fn meeting_proposal_shared_editor_can_apply_without_owner_rights() {
    let h=start().await.expect("real PostgreSQL is required");
    let (editor,token)=owner(&h).await; let (owner,other_token)=owner(&h).await; let path=meeting(&h,&token).await;
    let mut tx=db::tenant_tx(&h.db,owner.id).await.unwrap();
    let target=artifacts::create_artifact(&mut tx,&owner,"whiteboard","Shared editable board",artifacts::default_document("whiteboard")).await.unwrap();
    artifacts::grant_member(&mut tx,&owner,target.id,&editor.email,"edit").await.unwrap(); tx.commit().await.unwrap();
    let mut b=body(); b.as_object_mut().unwrap().remove("kind"); b.as_object_mut().unwrap().remove("title");
    b["target_id"]=json!(target.id); b["expected_target_revision"]=json!(1);
    let p=proposal(&h,&token,&path,b).await;
    let (status,result)=apply(&h,&token,&path,&p).await;
    assert_eq!(status,StatusCode::OK,"{result}"); assert_eq!(result["revision"],2); assert_eq!(result["artifact_id"],json!(target.id));
    let (status,replayed)=apply(&h,&token,&path,&p).await;
    assert_eq!(status,StatusCode::OK); assert_eq!(replayed["already_applied"],true); assert_eq!(replayed["revision"],2);
    assert_eq!(apply(&h,&other_token,&path,&p).await.0,StatusCode::NOT_FOUND,"artifact ownership does not grant meeting proposal access");
    h.cleanup().await;
}

#[tokio::test]
async fn meeting_proposal_rechecks_after_concurrent_revoke_downgrade_rename_and_delete() {
    let h=start().await.expect("real PostgreSQL is required");
    let (editor,token)=owner(&h).await; let (owner,_)=owner(&h).await; let path=meeting(&h,&token).await;
    for action in ["revoke","downgrade","rename","delete"] {
        let mut tx=db::tenant_tx(&h.db,owner.id).await.unwrap();
        let target=artifacts::create_artifact(&mut tx,&owner,"whiteboard",action,artifacts::default_document("whiteboard")).await.unwrap();
        artifacts::grant_member(&mut tx,&owner,target.id,&editor.email,"edit").await.unwrap(); tx.commit().await.unwrap();
        let mut b=body(); b.as_object_mut().unwrap().remove("kind"); b.as_object_mut().unwrap().remove("title");
        b["target_id"]=json!(target.id); b["expected_target_revision"]=json!(1);
        let p=proposal(&h,&token,&path,b).await;
        let mut mutation=db::tenant_tx(&h.db,owner.id).await.unwrap();
        match action {
            "revoke"=>artifacts::remove_member(&mut mutation,&owner,target.id,editor.id).await.unwrap(),
            "downgrade"=>{artifacts::grant_member(&mut mutation,&owner,target.id,&editor.email,"view").await.unwrap();},
            "rename"=>{artifacts::rename_artifact(&mut mutation,&owner,target.id,"Renamed concurrently").await.unwrap();},
            _=>artifacts::delete_artifact(&mut mutation,&owner,target.id).await.unwrap(),
        }
        let http=h.http.clone(); let url=format!("{}{path}/proposals/{}/apply",h.base,p["id"].as_str().unwrap()); let auth=token.clone(); let hash=p["content_hash"].clone();
        let applying=tokio::spawn(async move { http.post(url).bearer_auth(auth).json(&json!({"content_hash":hash})).send().await.unwrap() });
        // Observe the exact target lock wait, rather than assuming HTTP scheduling latency.
        tokio::time::timeout(std::time::Duration::from_secs(5),async {
            loop {
                let waiting:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_locks WHERE locktype='advisory' AND NOT granted AND objsubid=1 AND classid::bigint=((hashtextextended($1,0)>>32)&4294967295) AND objid::bigint=(hashtextextended($1,0)&4294967295))")
                    .bind(format!("artifact-access:{}",target.id)).fetch_one(&h.db).await.unwrap();
                if waiting { break; } tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }).await.expect("Apply must wait on the exact in-flight access mutation");
        mutation.commit().await.unwrap();
        let response=tokio::time::timeout(std::time::Duration::from_secs(5),applying).await.unwrap().unwrap();
        let expected=match action { "downgrade"=>StatusCode::FORBIDDEN,"rename"=>StatusCode::CONFLICT,_=>StatusCode::NOT_FOUND };
        assert_eq!(response.status(),expected,"{action}: {}",response.text().await.unwrap());
        if action!="delete" {
            let mut tx=db::tenant_tx(&h.db,owner.id).await.unwrap();
            assert_eq!(artifacts::get_artifact(&mut tx,target.id).await.unwrap().revision,1,"rejected Apply did not mutate target"); tx.commit().await.unwrap();
        }
    }
    h.cleanup().await;
}

#[tokio::test]
async fn meeting_proposal_rejects_stale_notes_captions_target_and_revoked_grants() {
    let h = start().await.expect("real PostgreSQL is required");
    let (user,token) = owner(&h).await;
    let (target_owner,_) = owner(&h).await;
    let path = meeting(&h,&token).await;
    let notes = proposal(&h,&token,&path,body()).await;
    assert_eq!(h.call(M::PATCH,&path,Some(&token),Some(json!({"action_items":"Updated evidence","expected_notes_revision":1}))).await.0,StatusCode::OK);
    assert_eq!(apply(&h,&token,&path,&notes).await.0,StatusCode::CONFLICT);
    let mut b=body();b["expected_notes_revision"]=json!(2);
    let captions = proposal(&h,&token,&path,b.clone()).await;
    let (_,grant) = h.call(M::POST,&format!("{path}/start"),Some(&token),None).await;
    assert_eq!(h.call(M::POST,&format!("{path}/ingest"),grant["capture_token"].as_str(),Some(json!({"segments":[{"client_id":"qa:1","revision":1,"captured_at":chrono::Utc::now(),"text":"New source fact"}]}))).await.0,StatusCode::OK);
    assert_eq!(apply(&h,&token,&path,&captions).await.0,StatusCode::CONFLICT);
    let mut tx=db::tenant_tx(&h.db,target_owner.id).await.unwrap();
    let target=artifacts::create_artifact(&mut tx,&target_owner,"whiteboard","Shared <private>TARGET_SECRET</private>",artifacts::default_document("whiteboard")).await.unwrap();
    artifacts::grant_member(&mut tx,&target_owner,target.id,&user.email,"edit").await.unwrap();tx.commit().await.unwrap();
    b.as_object_mut().unwrap().remove("kind");b.as_object_mut().unwrap().remove("title");
    b["id"]=json!(db::new_id());b["expected_transcript_revision"]=json!(1);b["target_id"]=json!(target.id);b["expected_target_revision"]=json!(1);
    let edit=proposal(&h,&token,&path,b.clone()).await;
    assert!(!h.mock.chat_calls.lock().unwrap().last().unwrap().to_string().contains("TARGET_SECRET"));
    let mut tx=db::tenant_tx(&h.db,target_owner.id).await.unwrap();
    artifacts::rename_artifact(&mut tx,&target_owner,target.id,"Renamed target").await.unwrap();tx.commit().await.unwrap();
    assert_eq!(apply(&h,&token,&path,&edit).await.0,StatusCode::CONFLICT);
    let mut tx=db::tenant_tx(&h.db,target_owner.id).await.unwrap();
    artifacts::rename_artifact(&mut tx,&target_owner,target.id,&target.title).await.unwrap();
    artifacts::update_document(&mut tx,&target_owner,target.id,artifacts::default_document("whiteboard"),1).await.unwrap();tx.commit().await.unwrap();
    assert_eq!(apply(&h,&token,&path,&edit).await.0,StatusCode::CONFLICT);
    b["id"]=json!(db::new_id());b["expected_target_revision"]=json!(2);
    let revoked=proposal(&h,&token,&path,b).await;
    let mut tx=db::tenant_tx(&h.db,target_owner.id).await.unwrap();artifacts::remove_member(&mut tx,&target_owner,target.id,user.id).await.unwrap();tx.commit().await.unwrap();
    assert_eq!(apply(&h,&token,&path,&revoked).await.0,StatusCode::NOT_FOUND);
    assert_eq!(h.call(M::GET,&format!("{path}/proposals/{}",revoked["id"].as_str().unwrap()),Some(&token),None).await.0,StatusCode::NOT_FOUND);
    let (_,listed)=h.call(M::GET,&format!("{path}/proposals"),Some(&token),None).await;
    assert!(!listed["data"].as_array().unwrap().iter().any(|p| p["id"]==revoked["id"]));
    let mut tx=db::tenant_tx(&h.db,user.id).await.unwrap();
    let state:String=sqlx::query_scalar("SELECT state FROM meeting_artifact_proposals WHERE id=$1").bind(Uuid::parse_str(revoked["id"].as_str().unwrap()).unwrap()).fetch_one(&mut *tx).await.unwrap();
    assert_eq!(state,"failed");tx.commit().await.unwrap();
    sqlx::query("UPDATE users SET disabled=true WHERE id=$1").bind(user.id).execute(&h.db).await.unwrap();
    assert_eq!(apply(&h,&token,&path,&notes).await.0,StatusCode::UNAUTHORIZED);
    h.cleanup().await;
}

#[tokio::test]
async fn meeting_proposal_malformed_bounded_model_and_pending_limit_never_write_artifacts() {
    let h=start().await.expect("real PostgreSQL is required");let (user,token)=owner(&h).await;let path=meeting(&h,&token).await;
    for content in ["not JSON".to_string(),json!({"operations":operations(),"publish":true}).to_string(),json!({"operations":[]}).to_string(),
        json!({"operations":vec![operations()[0].clone();101]}).to_string(),"x".repeat(300*1024)] {
        reply(&h,content);let (s,v)=h.call(M::POST,&format!("{path}/proposals"),Some(&token),Some(body())).await;
        assert_eq!(s,StatusCode::BAD_GATEWAY,"{v}");
    }
    let p=proposal(&h,&token,&path,body()).await;
    let mut tx=db::tenant_tx(&h.db,user.id).await.unwrap();
    assert!(artifacts::list_artifacts(&mut tx).await.unwrap().is_empty());
    for _ in 0..19 {
        sqlx::query("INSERT INTO meeting_artifact_proposals(id,owner_id,meeting_id,source_title,transcript_revision,notes_revision,kind,title,state,operations,preview_document,content_hash) SELECT $1,owner_id,meeting_id,source_title,transcript_revision,notes_revision,kind,title,'pending',operations,preview_document,content_hash FROM meeting_artifact_proposals WHERE id=$2")
            .bind(db::new_id()).bind(Uuid::parse_str(p["id"].as_str().unwrap()).unwrap()).execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();let before=h.mock.chat_calls.lock().unwrap().len();
    assert_eq!(h.call(M::POST,&format!("{path}/proposals"),Some(&token),Some(body())).await.0,StatusCode::CONFLICT);
    assert_eq!(h.mock.chat_calls.lock().unwrap().len(),before);
    h.cleanup().await;
}

#[tokio::test]
async fn meeting_proposal_cancel_while_queued_releases_waiter_and_prevents_inference() {
    let h=start().await.expect("real PostgreSQL is required");let (_,token)=owner(&h).await;let path=meeting(&h,&token).await;
    let early=body();let early_id=early["id"].as_str().unwrap();
    assert_eq!(h.call(M::DELETE,&format!("{path}/proposals/{early_id}"),Some(&token),None).await.0,StatusCode::NO_CONTENT);
    assert_eq!(h.call(M::POST,&format!("{path}/proposals"),Some(&token),Some(early)).await.0,StatusCode::CONFLICT);
    assert!(h.mock.chat_calls.lock().unwrap().is_empty());
    let permit=h.state.engine_slots.acquire(Priority::Interactive).await;
    let b=body();let id=Uuid::parse_str(b["id"].as_str().unwrap()).unwrap();let owner_id=accounts::resolve_session(&h.db,&token,1).await.unwrap().unwrap().0.id;
    let http=h.http.clone();let url=format!("{}{path}/proposals",h.base);let t=token.clone();
    let generation=tokio::spawn(async move{http.post(url).bearer_auth(t).json(&b).send().await.unwrap()});
    tokio::time::timeout(std::time::Duration::from_secs(5),async{
        loop {let mut tx=db::tenant_tx(&h.db,owner_id).await.unwrap();let exists:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM meeting_artifact_proposals WHERE id=$1 AND state='generating')").bind(id).fetch_one(&mut *tx).await.unwrap();tx.commit().await.unwrap();if exists{break;}tokio::time::sleep(std::time::Duration::from_millis(10)).await;}
    }).await.unwrap();
    let stopped=tokio::time::timeout(std::time::Duration::from_secs(2),h.call(M::POST,&format!("{path}/stop"),Some(&token),None)).await.unwrap();
    assert_eq!(stopped.0,StatusCode::OK,"queued inference must not hold the meeting transaction");
    assert_eq!(h.call(M::DELETE,&format!("{path}/proposals/{id}"),Some(&token),None).await.0,StatusCode::NO_CONTENT);
    let result=tokio::time::timeout(std::time::Duration::from_secs(3),generation).await.unwrap().unwrap();assert_eq!(result.status(),StatusCode::CONFLICT);
    assert!(h.mock.chat_calls.lock().unwrap().is_empty());drop(permit);
    let permit=tokio::time::timeout(std::time::Duration::from_secs(1),h.state.engine_slots.acquire(Priority::Interactive)).await.unwrap();drop(permit);
    let (_,p)=h.call(M::GET,&format!("{path}/proposals/{id}"),Some(&token),None).await;assert_eq!(p["proposal"]["state"],"discarded");
    h.cleanup().await;
}

#[tokio::test]
async fn meeting_proposal_sheet_dashboard_validators_and_live_source_revocation() {
    let h=start().await.expect("real PostgreSQL is required");let (user,token)=owner(&h).await;let (other,_)=owner(&h).await;let path=meeting(&h,&token).await;
    let mut b=body();b["kind"]=json!("sheet");
    reply(&h,json!({"operations":[{"op":"sheet_cells","tab_id":"tab-1","cells":{"A1":{"value":"Approved"},"B1":{"value":"2"}}}]}).to_string());
    let (s,v)=h.call(M::POST,&format!("{path}/proposals"),Some(&token),Some(b)).await;assert_eq!(s,StatusCode::CREATED,"{v}");
    assert_eq!(apply(&h,&token,&path,&v["proposal"]).await.0,StatusCode::OK);
    let mut tx=db::tenant_tx(&h.db,other.id).await.unwrap();
    let sheet=artifacts::create_artifact(&mut tx,&other,"sheet","Shared data <private>SHEET_TITLE_SECRET</private>",artifacts::default_document("sheet")).await.unwrap();
    artifacts::grant_member(&mut tx,&other,sheet.id,&user.email,"view").await.unwrap();tx.commit().await.unwrap();
    let ops=json!({"operations":[{"op":"dashboard_put","chart":{"id":"decisions","type":"table","title":"Decision evidence","source_id":sheet.id,"tab_id":"tab-1","range":"A1:B2"}}]});
    reply(&h,ops.to_string());let mut b=body();b["kind"]=json!("dashboard");
    let (s,v)=h.call(M::POST,&format!("{path}/proposals"),Some(&token),Some(b)).await;assert_eq!(s,StatusCode::CREATED,"{v}");
    let prompt=h.mock.chat_calls.lock().unwrap().last().unwrap().to_string();assert!(prompt.contains(&sheet.id.to_string()));assert!(!prompt.contains("SHEET_TITLE_SECRET"));
    let mut tx=db::tenant_tx(&h.db,other.id).await.unwrap();artifacts::remove_member(&mut tx,&other,sheet.id,user.id).await.unwrap();tx.commit().await.unwrap();
    assert_eq!(apply(&h,&token,&path,&v["proposal"]).await.0,StatusCode::BAD_REQUEST);
    h.cleanup().await;
}
