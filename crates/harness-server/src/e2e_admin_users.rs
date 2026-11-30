//! Admin user management over HTTP: create (generated password), forced
//! password change, edit, duplicate email, disable/enable, reset, delete,
//! placeholder claim and the audit log. Skipped without `DATABASE_URL`.

use reqwest::{Method as M, StatusCode};
use serde_json::{Value, json};

use crate::{accounts, db, e2e_identity::{start, uniq}};

async fn admin_token(h: &crate::e2e_identity::H) -> (String, String) {
    let email = uniq("admin");
    let hash = accounts::hash_password("admin-password-123".into()).await.unwrap();
    let u = accounts::create_user(&h.db, &email, "Admin", "admin", Some(&hash)).await.unwrap();
    let (token, _) = accounts::create_session(&h.db, u.id, "test", 1).await.unwrap();
    (token, u.id.to_string())
}

#[tokio::test]
async fn admin_user_management() {
    let Some(h) = start().await else {
        eprintln!("DATABASE_URL not set: skipping e2e test");
        return;
    };
    let (admin, admin_id) = admin_token(&h).await;
    let a = Some(admin.as_str());

    // Create with a generated password.
    let email = uniq("person");
    let (s, created) = h.call(M::POST, "/v1/admin/users", a, Some(json!({ "email": email, "name": "Person" }))).await;
    assert_eq!(s, StatusCode::CREATED, "{created}");
    let id = created["user"]["id"].as_str().unwrap().to_string();
    let pw = created["password"].as_str().expect("generated password").to_string();
    assert_eq!(created["user"]["must_change_password"], json!(true));
    assert_eq!(created["user"]["role"], json!("user"));

    // Duplicate email.
    let (s, _) = h.call(M::POST, "/v1/admin/users", a, Some(json!({ "email": email.to_uppercase(), "name": "Dup" }))).await;
    assert_eq!(s, StatusCode::CONFLICT);

    // Typed password that is too short.
    let (s, _) = h.call(M::POST, "/v1/admin/users", a, Some(json!({ "email": uniq("short"), "name": "S", "password": "short" }))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // The new user signs in, but must change the password first.
    let (s, grant) = h.call(M::POST, "/v1/auth/login", None, Some(json!({ "email": email, "password": pw }))).await;
    assert_eq!(s, StatusCode::OK, "{grant}");
    assert_eq!(grant["user"]["must_change_password"], json!(true));
    let tok = grant["token"].as_str().unwrap().to_string();
    let t = Some(tok.as_str());
    let (s, body) = h.call(M::GET, "/v1/conversations", t, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], json!("password_change_required"));
    let (s, _) = h.call(M::GET, "/v1/me", t, None).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = h.call(M::POST, "/v1/me/password", t, Some(json!({ "current": pw, "new": "my-own-password-1" }))).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = h.call(M::GET, "/v1/conversations", t, None).await;
    assert_eq!(s, StatusCode::OK);

    // List with search shows usage columns.
    let (s, list) = h.call(M::GET, &format!("/v1/admin/users?q={email}"), a, None).await;
    assert_eq!(s, StatusCode::OK);
    let rows = list["data"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["messages_30d"], json!(0));
    assert!(rows[0]["last_login_at"].is_string());

    // Edit name, email and role; a taken email is a conflict.
    let new_email = uniq("renamed");
    let (s, u) = h
        .call(M::PATCH, &format!("/v1/admin/users/{id}"), a, Some(json!({ "name": "Renamed", "email": new_email, "role": "admin" })))
        .await;
    assert_eq!(s, StatusCode::OK, "{u}");
    assert_eq!((u["name"].as_str(), u["email"].as_str(), u["role"].as_str()), (Some("Renamed"), Some(new_email.as_str()), Some("admin")));
    let (s, _) = h.call(M::PATCH, &format!("/v1/admin/users/{admin_id}"), a, Some(json!({ "role": "user" }))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "cannot demote yourself");
    let (s, _) = h.call(M::PATCH, &format!("/v1/admin/users/{id}"), a, Some(json!({ "email": email_of(&h, &admin_id).await }))).await;
    assert_eq!(s, StatusCode::CONFLICT);

    // Disable signs them out everywhere; enable lets them back in.
    let (s, _) = h.call(M::PATCH, &format!("/v1/admin/users/{id}"), a, Some(json!({ "disabled": true }))).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = h.call(M::GET, "/v1/me", t, None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, _) = h.call(M::PATCH, &format!("/v1/admin/users/{id}"), a, Some(json!({ "disabled": false }))).await;
    assert_eq!(s, StatusCode::OK);

    // Reset with a typed password: 204, forced change again, sessions revoked.
    let (s, _) = h.call(M::POST, "/v1/auth/login", None, Some(json!({ "email": new_email, "password": "my-own-password-1" }))).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = h
        .call(M::POST, &format!("/v1/admin/users/{id}/password"), a, Some(json!({ "password": "temporary-pass-22" })))
        .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, grant) = h.call(M::POST, "/v1/auth/login", None, Some(json!({ "email": new_email, "password": "temporary-pass-22" }))).await;
    assert_eq!((s, grant["user"]["must_change_password"].as_bool()), (StatusCode::OK, Some(true)));
    // Generated reset returns the password.
    let (s, r) = h.call(M::POST, &format!("/v1/admin/users/{id}/password"), a, Some(json!({ "must_change_password": false }))).await;
    assert_eq!(s, StatusCode::OK);
    let pw2 = r["password"].as_str().unwrap();
    let (s, grant) = h.call(M::POST, "/v1/auth/login", None, Some(json!({ "email": new_email, "password": pw2 }))).await;
    assert_eq!((s, grant["user"]["must_change_password"].as_bool()), (StatusCode::OK, Some(false)));

    // Non-admins are refused.
    let (s, _) = h.call(M::GET, "/v1/admin/users", None, None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // Placeholder from the importer is claimed, not duplicated.
    let pemail = uniq("ph");
    let pid = db::new_id();
    sqlx::query("INSERT INTO users (id, email, name, role, placeholder) VALUES ($1, $2, 'Old', 'user', TRUE)")
        .bind(pid)
        .bind(&pemail)
        .execute(&h.db)
        .await
        .unwrap();
    let (s, c) = h.call(M::POST, "/v1/admin/users", a, Some(json!({ "email": pemail, "name": "Claimed", "password": "claimed-password-1" }))).await;
    assert_eq!(s, StatusCode::CREATED, "{c}");
    assert_eq!(c["user"]["id"], json!(pid.to_string()));
    assert_eq!(c["user"]["placeholder"], json!(false));
    assert!(c.get("password").is_none(), "typed password is not echoed");

    // Delete: yourself is refused, others go.
    let (s, _) = h.call(M::DELETE, &format!("/v1/admin/users/{admin_id}"), a, None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = h.call(M::DELETE, &format!("/v1/admin/users/{id}"), a, None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = h.call(M::DELETE, &format!("/v1/admin/users/{id}"), a, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // Audit trail, newest first, never containing passwords.
    let (s, audit) = h.call(M::GET, "/v1/admin/audit?limit=500", a, None).await;
    assert_eq!(s, StatusCode::OK);
    let mine: Vec<&Value> = audit["data"].as_array().unwrap().iter().filter(|e| e["actor_id"] == json!(admin_id)).collect();
    let actions: Vec<&str> = mine.iter().map(|e| e["action"].as_str().unwrap()).collect();
    for want in ["user.create", "user.role", "user.disable", "user.enable", "user.password_reset", "user.delete"] {
        assert!(actions.contains(&want), "missing {want} in {actions:?}");
    }
    assert_eq!(actions.first(), Some(&"user.delete"));
    let text = audit.to_string();
    assert!(!text.contains(&pw) && !text.contains("temporary-pass-22") && !text.contains(pw2));
    h.cleanup().await;
}

async fn email_of(h: &crate::e2e_identity::H, id: &str) -> String {
    sqlx::query_scalar("SELECT email FROM users WHERE id = $1::uuid").bind(id).fetch_one(&h.db).await.unwrap()
}
