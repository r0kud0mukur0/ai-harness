use serde_json::json;

use crate::{
    accounts,
    artifacts::{self},
    db,
    error::ApiError,
};

async fn user(pool: &sqlx::PgPool, label: &str) -> accounts::User {
    let id = db::new_id();
    accounts::create_user(
        pool,
        &format!("artifact-{label}-{id}@example.test"),
        label,
        "user",
        None,
    )
    .await
    .expect("create test user")
}

#[tokio::test]
async fn artifact_permissions_conflicts_restore_and_revocation() {
    let _fixtures = db::TEST_FIXTURES.read().await;
    let Ok(url) = std::env::var("HARNESS_TEST_DATABASE_URL") else {
        eprintln!("skipping artifact database test: HARNESS_TEST_DATABASE_URL is not set");
        return;
    };
    let pool = db::connect(&url)
        .await
        .expect("connect to isolated artifact database");
    let owner = user(&pool, "owner").await;
    let editor = user(&pool, "editor").await;
    let viewer = user(&pool, "viewer").await;
    let outsider = user(&pool, "outsider").await;
    let ids = vec![owner.id, editor.id, viewer.id, outsider.id];

    let result: Result<(), Box<dyn std::error::Error>> = async {
        let mut owner_tx = db::tenant_tx(&pool, owner.id).await?;
        let mut document = artifacts::default_document("sheet");
        document["tabs"][0]["cells"]["A1"] = json!({ "value": "2" });
        let mut invalid = document.clone();
        invalid["tabs"][0]["cells"]["A01"] = json!({ "value": "hidden" });
        assert!(matches!(
            artifacts::create_artifact(&mut owner_tx, &owner, "sheet", "Invalid coordinate", invalid).await,
            Err(ApiError::BadRequest(_))
        ));
        document["tabs"][0]["cells"]["A10"] = json!({ "value": "=A1*2" });
        let artifact = artifacts::create_artifact(&mut owner_tx, &owner, "sheet", "Private sheet", document.clone()).await?;
        assert_eq!(artifact.revision, 1);
        artifacts::grant_member(&mut owner_tx, &owner, artifact.id, &editor.email, "edit").await?;
        artifacts::grant_member(&mut owner_tx, &owner, artifact.id, &viewer.email, "view").await?;
        assert_eq!(artifacts::list_members(&mut owner_tx, &owner, artifact.id).await?.len(), 2);
        owner_tx.commit().await?;

        let mut outsider_tx = db::tenant_tx(&pool, outsider.id).await?;
        assert!(artifacts::list_artifacts(&mut outsider_tx).await?.is_empty());
        assert!(matches!(artifacts::get_artifact(&mut outsider_tx, artifact.id).await, Err(ApiError::NotFound)));
        outsider_tx.commit().await?;

        let mut editor_tx = db::tenant_tx(&pool, editor.id).await?;
        let editable = artifacts::get_artifact(&mut editor_tx, artifact.id).await?;
        assert!(editable.can_edit);
        document["tabs"][0]["cells"]["A2"] = json!({ "value": "=A1*2" });
        let changed = artifacts::update_document(&mut editor_tx, &editor, artifact.id, document.clone(), 1).await?;
        assert_eq!(changed.revision, 2);
        assert!(matches!(artifacts::update_document(&mut editor_tx, &editor, artifact.id, document.clone(), 1).await, Err(ApiError::Conflict(_))));
        editor_tx.commit().await?;

        let mut viewer_tx = db::tenant_tx(&pool, viewer.id).await?;
        let readable = artifacts::get_artifact(&mut viewer_tx, artifact.id).await?;
        assert!(!readable.can_edit);
        assert_eq!(readable.document.unwrap()["tabs"][0]["cells"]["A2"]["value"], "=A1*2");
        assert!(matches!(artifacts::update_document(&mut viewer_tx, &viewer, artifact.id, document.clone(), 2).await, Err(ApiError::Forbidden(_))));
        viewer_tx.commit().await?;

        let mut escalation_tx = db::tenant_tx(&pool, editor.id).await?;
        let changed_owner = sqlx::query("UPDATE artifacts SET owner_id = $2 WHERE id = $1")
            .bind(artifact.id).bind(editor.id).execute(&mut *escalation_tx).await?;
        assert_eq!(changed_owner.rows_affected(), 0);
        let grant = sqlx::query("INSERT INTO artifact_members (artifact_id, user_id, owner_id, role) VALUES ($1, $2, $3, 'edit')")
            .bind(artifact.id).bind(outsider.id).bind(owner.id).execute(&mut *escalation_tx).await;
        assert!(grant.is_err());
        escalation_tx.rollback().await?;

        let mut ownership_tx = db::tenant_tx(&pool, owner.id).await?;
        let transfer = sqlx::query("UPDATE artifacts SET owner_id = $2 WHERE id = $1")
            .bind(artifact.id).bind(outsider.id).execute(&mut *ownership_tx).await;
        assert!(transfer.is_err());
        ownership_tx.rollback().await?;

        let mut restore_tx = db::tenant_tx(&pool, editor.id).await?;
        let restored = artifacts::restore_artifact(&mut restore_tx, &editor, artifact.id, 1, 2).await?;
        assert_eq!(restored.revision, 3);
        let revisions = artifacts::history(&mut restore_tx, artifact.id).await?;
        assert_eq!(revisions.len(), 3);
        assert_eq!(revisions.iter().find(|item| item.revision == 1).unwrap().document["tabs"][0]["cells"]["A1"]["value"], "2");
        assert_eq!(revisions.iter().find(|item| item.revision == 3).unwrap().actor_email, editor.email);
        restore_tx.commit().await?;

        let mut revoke_tx = db::tenant_tx(&pool, owner.id).await?;
        artifacts::remove_member(&mut revoke_tx, &owner, artifact.id, editor.id).await?;
        revoke_tx.commit().await?;
        let mut revoked_tx = db::tenant_tx(&pool, editor.id).await?;
        assert!(matches!(artifacts::get_artifact(&mut revoked_tx, artifact.id).await, Err(ApiError::NotFound)));
        revoked_tx.commit().await?;

        let mut viewer_tx = db::tenant_tx(&pool, viewer.id).await?;
        assert_eq!(artifacts::get_artifact(&mut viewer_tx, artifact.id).await?.revision, 3);
        viewer_tx.commit().await?;

        let mut dashboard_tx = db::tenant_tx(&pool, owner.id).await?;
        let private_sheet = artifacts::create_artifact(
            &mut dashboard_tx,
            &owner,
            "sheet",
            "Owner-only source",
            artifacts::default_document("sheet"),
        ).await?;
        let dashboard_document = json!({ "charts": [{
            "id": "chart", "type": "bar", "title": "Private source",
            "source_id": private_sheet.id, "tab_id": "tab-1", "range": "A1:B8"
        }] });
        let dashboard = artifacts::create_artifact(
            &mut dashboard_tx,
            &owner,
            "dashboard",
            "Shared dashboard",
            dashboard_document,
        ).await?;
        artifacts::grant_member(&mut dashboard_tx, &owner, dashboard.id, &viewer.email, "view").await?;
        dashboard_tx.commit().await?;
        let mut viewer_tx = db::tenant_tx(&pool, viewer.id).await?;
        assert_eq!(artifacts::get_artifact(&mut viewer_tx, dashboard.id).await?.id, dashboard.id);
        assert!(matches!(artifacts::get_artifact(&mut viewer_tx, private_sheet.id).await, Err(ApiError::NotFound)));
        viewer_tx.commit().await?;

        let mut delete_tx = db::tenant_tx(&pool, owner.id).await?;
        assert!(matches!(artifacts::delete_artifact(&mut delete_tx, &editor, artifact.id).await, Err(ApiError::Forbidden(_))));
        artifacts::delete_artifact(&mut delete_tx, &owner, artifact.id).await?;
        delete_tx.commit().await?;
        let mut viewer_tx = db::tenant_tx(&pool, viewer.id).await?;
        assert!(matches!(artifacts::get_artifact(&mut viewer_tx, artifact.id).await, Err(ApiError::NotFound)));
        viewer_tx.commit().await?;
        Ok(())
    }.await;

    for id in ids {
        sqlx::query("DELETE FROM users WHERE id = $1")
            .bind(id)
            .execute(&pool)
            .await
            .expect("clean up artifact test user");
    }
    result.unwrap();
}
