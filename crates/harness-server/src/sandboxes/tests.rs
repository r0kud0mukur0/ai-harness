use super::*;
use crate::db;
use harness_provisioner::proto::ExitStatus;

#[test]
fn idle_provider_probe_requires_confirmed_absence() {
    let output=|code,stderr:&str|control::ExecOutput{status:ExitStatus{code:Some(code),..Default::default()},stdout:vec![],stderr:stderr.as_bytes().to_vec()};
    assert!(provider_sessions_present(&output(0,"")).unwrap());
    assert!(!provider_sessions_present(&output(44,"")).unwrap());
    assert!(!provider_sessions_present(&output(1,"no server running on /tmp/tmux-1000/harness-providers\n")).unwrap());
    assert!(!provider_sessions_present(&output(1,"error connecting to /tmp/tmux-1000/harness-providers (No such file or directory)\n")).unwrap());
    assert!(provider_sessions_present(&output(1,"error connecting to socket (Permission denied)")).is_err());
    assert!(provider_sessions_present(&output(127,"command failed")).is_err());
    let mut timed=output(0,"");timed.status.timed_out=true;assert!(provider_sessions_present(&timed).is_err());
    let mut cancelled=output(44,"");cancelled.status.cancelled=true;assert!(provider_sessions_present(&cancelled).is_err());
    let request=provider_probe();assert_eq!(request.argv[0],"/bin/sh");assert!(request.argv[2].contains("tmux -L harness-providers has-session"));
    assert_eq!(request.timeout_ms,Some(3000));assert_eq!(request.max_output_bytes,Some(1024));
}
#[tokio::test]
async fn idle_candidates_are_rechecked_after_refresh_or_reassignment() {
    let _guard=db::TEST_FIXTURES.write().await;let Some(pool)=crate::autonomy::tests::pool().await else{return};
    let owner=crate::autonomy::tests::user(&pool,"idle-provider").await;
    // Allocate a test-only VMID without invoking a hypervisor.
    let vmid:i32=sqlx::query_scalar("INSERT INTO user_sandboxes(user_id,vmid,last_used_at) SELECT $1,coalesce(max(vmid),100000)+1,now()-interval '31 minutes' FROM user_sandboxes RETURNING vmid")
        .bind(owner).fetch_one(&pool).await.unwrap();
    assert!(still_idle(&pool,owner,vmid).await.unwrap());
    sqlx::query("UPDATE user_sandboxes SET last_used_at=now() WHERE user_id=$1").bind(owner).execute(&pool).await.unwrap();
    assert!(!still_idle(&pool,owner,vmid).await.unwrap());
    assert!(!still_idle(&pool,owner,vmid+1).await.unwrap());
    sqlx::query("DELETE FROM user_sandboxes WHERE user_id=$1").bind(owner).execute(&pool).await.unwrap();
    assert!(!still_idle(&pool,owner,vmid).await.unwrap());
}
