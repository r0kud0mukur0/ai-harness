//! Opt-in real Chrome + CLI with real owner-scoped PostgreSQL and loopback MCP.
use super::*;

#[tokio::test]
async fn browser_and_cli_contracts() {
    if std::env::var("HARNESS_MCP_CLIENT_QA").as_deref() != Ok("1") { return; }
    let (f, peer, server) = setup().await.expect("client QA needs its disposable database");
    let skills_peer = MockServer::start("skills").await;
    let skills_server = f.server(&skills_peer.base, true).await;
    let unsupported_peer = MockServer::start("complete").await;
    let unsupported_server = f.server(&unsupported_peer.base, true).await;
    let task_peer = MockServer::start("task_cancel").await;
    let task_server = f.server(&task_peer.base, true).await;
    let task_context = f.call_context();
    let task_output = call(&f.st, &task_context, &tool_set(&task_server), "echo", "{}").await.unwrap();
    let task: Value = serde_json::from_str(&task_output.text).unwrap();
    let task_id = task["mcp_task"]["id"].as_str().unwrap();
    // Equal timestamps make a missing before_id cursor observable.
    let mut tx = db::tenant_tx(&f.st.db, f.owner).await.unwrap();
    for _ in 0..2 {
        sqlx::query("INSERT INTO mcp_tasks (id,owner_id,server_id,server_name,run_id,conversation_id,provider_task_id,tool_name,status,result_preview,result_truncated,expires_at,updated_at) VALUES ($1,$2,$3,$4,$5,$6,$7,'large preview','completed','TRUNCATED_PUBLIC_PREVIEW',true,now()+interval '1 hour','2030-01-01')")
            .bind(db::new_id()).bind(f.owner).bind(server.id).bind(&server.name).bind(db::new_id()).bind(db::new_id()).bind(db::new_id().to_string()).execute(&mut *tx).await.unwrap();
    }
    let schema = json!({"type":"object","properties":{
        "confirm":{"type":"boolean","default":false,"title":"Confirm"},
        "optional":{"type":"boolean","title":"Optional flag"},
        "count":{"type":"integer","minimum":0,"maximum":3,"title":"Count"},
        "choice":{"type":"string","oneOf":[{"const":"a","title":"Alpha"},{"const":"b","title":"Beta"}],"title":"Choice"},
        "tags":{"type":"array","items":{"type":"string","enum":["x","y"]},"maxItems":1,"title":"Tags"}
    },"required":["confirm","count","choice"]});
    let mut forms = serde_json::Map::new();
    for name in ["cli", "web", "decline", "cancel", "url", "expired", "unsupported", "switch"] {
        let id = db::new_id();
        let is_url = name == "url";
        let form = if name == "unsupported" { json!({"type":"object","properties":{"nested":{"type":"object"}}}) } else { schema.clone() };
        // The browser connector toggle check disables `server`, which cancels its pending
        // elicitations; keep the account-switch fixture on a connector that stays enabled.
        let host = if name == "switch" { &skills_server } else { &server };
        sqlx::query("INSERT INTO mcp_elicitations (id,owner_id,server_id,server_name,run_id,request_key,mode,message,schema,url,expires_at,conversation_id) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,now()+make_interval(secs=>$11),$12)")
            .bind(id).bind(f.owner).bind(host.id).bind(&host.name).bind(db::new_id()).bind(name)
            .bind(if is_url {"url"} else {"form"}).bind(format!("Review {name} fixture"))
            .bind((!is_url).then_some(form)).bind(is_url.then_some("https://example.test/request"))
            .bind(if name=="expired" {-1.0f64} else {600.0}).bind(db::new_id()).execute(&mut *tx).await.unwrap();
        forms.insert(name.into(),json!(id));
    }
    tx.commit().await.unwrap();
    let file = own_file(&f).await;
    let mut workers = Vec::new();
    for _ in 0..2 {
        let ctx = f.call_context(); f.st.runs.insert_test_run(ctx.run_id, f.owner, ctx.conversation_id);
        let st = f.st.clone(); let tools = tools(&server, true);
        workers.push(tokio::spawn(async move { call(&st,&ctx,&tools,"transfer",&json!({"file":{"file_id":file}}).to_string()).await }));
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.st.approvals.pending_for(f.owner).len() < 2 { tokio::time::sleep(Duration::from_millis(10)).await; }
    }).await.unwrap();
    assert!(peer.calls().is_empty(), "no bytes or metadata before client approval");
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let result = tokio::time::timeout(Duration::from_secs(150), tokio::process::Command::new("node")
        .arg(root.join("tests/web/mcp-qa.cjs"))
        .env("MCP_QA",json!({"base":f.base,"token":f.token,"otherToken":f.other_token,"adminToken":f.admin_token,"server":server.id,"serverName":server.name,"skills":skills_server.id,"skillsName":skills_server.name,"unsupported":unsupported_server.id,"unsupportedName":unsupported_server.name,"task":task_id,"forms":forms,"file":file}).to_string())
        .kill_on_drop(true).output()).await;
    for worker in workers { worker.abort(); }
    // The browser/CLI answers must remain typed in the durable DB record.
    if result.as_ref().is_ok_and(|r|r.as_ref().is_ok_and(|o|o.status.success())) {
        let mut tx = db::tenant_tx(&f.st.db,f.owner).await.unwrap();
        for name in ["cli","web"] {
            let response: Value = sqlx::query_scalar("SELECT response FROM mcp_elicitations WHERE id=$1").bind(forms[name].as_str().unwrap().parse::<Uuid>().unwrap()).fetch_one(&mut *tx).await.unwrap();
            assert_eq!(response["confirm"],json!(false)); assert_eq!(response["count"],json!(0)); assert!(response.get("optional").is_none());
        }
        tx.commit().await.unwrap();
        assert!(!peer.calls().is_empty(), "approved transfer used the actual loopback protocol");
    }
    f.cleanup().await;
    let output = result.expect("client QA timed out").expect("Node process");
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(output.status.success(), "client QA failed: {}", String::from_utf8_lossy(&output.stderr));
}
