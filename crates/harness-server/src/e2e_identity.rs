//! End-to-end test of the importer workstream's HTTP surface: Google sign-in
//! against a mock OIDC issuer (real ES256 ID tokens, JWKS, PKCE), folders,
//! tags, prompts, presets, share links, groups/grants and admin stats.
//!
//! Needs a Postgres database: set `DATABASE_URL` (a plain role, e.g. the
//! `harness_importer` dev DB). Skipped when it is unset.

mod meeting_proposals;

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    extract::{Query, State},
    response::Redirect,
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use jsonwebtoken::{EncodingKey, Header};
use reqwest::{StatusCode, redirect::Policy};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{AppState, Inner, accounts, config::Config, db, oidc, store};

#[path = "e2e_importer_integration.rs"]
mod integration;

#[derive(Clone)]
struct Mock {
    base: String,
    key: Arc<EncodingKey>,
    jwks: Value,
    who: Arc<Mutex<Value>>,
    models_entered: Arc<tokio::sync::Notify>,
    models_release: Arc<tokio::sync::Notify>,
    block_models: Arc<std::sync::atomic::AtomicBool>,
    chat_entered: Arc<tokio::sync::Notify>,
    chat_calls: Arc<Mutex<Vec<Value>>>,
    completion_reply: Arc<Mutex<Option<Value>>>,
}

async fn start_mock() -> (Mock, tokio::task::JoinHandle<()>) {
    let kp = rcgen::KeyPair::generate().unwrap();
    let raw = kp.public_key_raw();
    let (x, y) = (&raw[1..33], &raw[33..65]);
    let jwks = json!({ "keys": [{ "kty": "EC", "crv": "P-256", "kid": "k1", "alg": "ES256", "use": "sig",
        "x": URL_SAFE_NO_PAD.encode(x), "y": URL_SAFE_NO_PAD.encode(y) }] });
    let key = Arc::new(EncodingKey::from_ec_pem(kp.serialize_pem().as_bytes()).unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mock = Mock { base: base.clone(), key, jwks, who: Arc::new(Mutex::new(json!({}))),
        models_entered: Default::default(), models_release: Default::default(), block_models: Default::default(),
        chat_entered: Default::default(), chat_calls: Default::default(),
        completion_reply: Default::default(),
    };
    let app = Router::new()
        .route("/v1/models", get(|State(m): State<Mock>| async move {
            m.models_entered.notify_one();
            if m.block_models.load(std::sync::atomic::Ordering::SeqCst) { m.models_release.notified().await; }
            Json(json!({"data":[{"id":"fixture-model"}]}))
        }))
        .route("/v1/chat/completions", post(|State(m): State<Mock>, Json(body): Json<Value>| async move {
            m.chat_calls.lock().unwrap().push(body);
            m.chat_entered.notify_one();
            let reply = m.completion_reply.lock().unwrap().clone();
            if let Some(reply) = reply { return Json(reply); }
            std::future::pending::<Json<Value>>().await
        }))
        .route(
            "/.well-known/openid-configuration",
            get(|State(m): State<Mock>| async move {
                Json(json!({ "issuer": m.base, "authorization_endpoint": format!("{}/authorize", m.base),
                    "token_endpoint": format!("{}/token", m.base), "jwks_uri": format!("{}/jwks", m.base) }))
            }),
        )
        .route("/jwks", get(|State(m): State<Mock>| async move { Json(m.jwks.clone()) }))
        // The "user" signs in at once; the code carries the nonce.
        .route(
            "/authorize",
            get(|Query(q): Query<std::collections::HashMap<String, String>>| async move {
                assert_eq!(q.get("code_challenge_method").map(String::as_str), Some("S256"));
                Redirect::to(&oidc::with_query(&q["redirect_uri"], &[("code", &q["nonce"]), ("state", &q["state"])]))
            }),
        )
        .route(
            "/token",
            post(|State(m): State<Mock>, axum::Form(f): axum::Form<std::collections::HashMap<String, String>>| async move {
                assert!(f.contains_key("code_verifier"));
                let mut claims = m.who.lock().unwrap().clone();
                claims["iss"] = json!(m.base);
                claims["aud"] = json!("test-client");
                claims["exp"] = json!(chrono::Utc::now().timestamp() + 600);
                claims["iat"] = json!(chrono::Utc::now().timestamp());
                claims["nonce"] = json!(f["code"]);
                let mut h = Header::new(jsonwebtoken::Algorithm::ES256);
                h.kid = Some("k1".into());
                Json(json!({ "id_token": jsonwebtoken::encode(&h, &claims, &m.key).unwrap(), "access_token": "x" }))
            }),
        )
        .with_state(mock.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (mock, task)
}

pub(crate) struct H {
    base: String,
    http: reqwest::Client,
    mock: Mock,
    pub(crate) db: sqlx::PgPool,
    pub(crate) state: AppState,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    admin_db: sqlx::PgPool,
    schema: String,
    dir: std::path::PathBuf,
    _fixtures: tokio::sync::RwLockReadGuard<'static, ()>,
}

impl Drop for H {
    fn drop(&mut self) { for task in &self.tasks { task.abort(); } }
}

impl H {
    pub(crate) async fn cleanup(&self) {
        for task in &self.tasks { task.abort(); }
        self.db.close().await;
        sqlx::query(&format!("DROP SCHEMA {} CASCADE", self.schema)).execute(&self.admin_db).await.unwrap();
        tokio::fs::remove_dir_all(&self.dir).await.unwrap();
    }
    pub(crate) async fn call(&self, method: reqwest::Method, path: &str, token: Option<&str>, body: Option<Value>) -> (StatusCode, Value) {
        let mut r = self.http.request(method, format!("{}{path}", self.base));
        if let Some(t) = token {
            r = r.bearer_auth(t);
        }
        if let Some(b) = body {
            r = r.json(&b);
        }
        let resp = r.send().await.unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    /// Raw GET with a bearer token, for header-level assertions (e.g. downloads).
    pub(crate) async fn get_raw(&self, path: &str, token: &str) -> reqwest::Response {
        self.http.get(format!("{}{path}", self.base)).bearer_auth(token).send().await.unwrap()
    }

    /// Full browser round trip; returns the app's final redirect query.
    async fn google(&self, email: &str, sub: &str, invite: Option<&str>, verifier: &str) -> std::collections::HashMap<String, String> {
        *self.mock.who.lock().unwrap() = json!({ "sub": sub, "email": email, "email_verified": true, "name": "Test Person" });
        let mut url = reqwest::Url::parse(&format!("{}/oauth/authorize", self.base)).unwrap();
        url.query_pairs_mut()
            .append_pair("provider", "google")
            .append_pair("client_id", "ios")
            .append_pair("redirect_uri", oidc::IOS_REDIRECT)
            .append_pair("state", "app-state-1")
            .append_pair("code_challenge", &oidc::s256(verifier))
            .append_pair("code_challenge_method", "S256")
            .append_pair("device_name", "Test iPhone");
        if let Some(i) = invite {
            url.query_pairs_mut().append_pair("invite", i);
        }
        let mut next = url.to_string();
        for _ in 0..4 {
            let resp = self.http.get(&next).send().await.unwrap();
            assert!(resp.status().is_redirection(), "{} at {next}: {}", resp.status(), resp.text().await.unwrap_or_default());
            next = resp.headers()["location"].to_str().unwrap().to_string();
            if next.starts_with(oidc::IOS_REDIRECT) {
                return reqwest::Url::parse(&next).unwrap().query_pairs().into_owned().collect();
            }
        }
        panic!("no app redirect, ended at {next}");
    }

    async fn token(&self, code: &str, verifier: &str) -> (StatusCode, Value) {
        self.call(
            reqwest::Method::POST,
            "/v1/auth/token",
            None,
            Some(json!({ "grant_type": "authorization_code", "code": code, "code_verifier": verifier, "redirect_uri": oidc::IOS_REDIRECT })),
        )
        .await
    }
}

pub(crate) async fn start() -> Option<H> {
    let url = std::env::var("DATABASE_URL").ok()?;
    let fixtures = db::TEST_FIXTURES.read().await;
    let admin_db = db::connect(&url).await.expect("connect DATABASE_URL");
    // Admin counts and OAuth settings are database-wide. A private schema gives
    // each HTTP fixture real RLS/migrations without touching other test accounts.
    let schema = format!("qa_importer_{}", Uuid::now_v7().simple());
    sqlx::query(&format!("CREATE SCHEMA {schema}")).execute(&admin_db).await.unwrap();
    sqlx::query(&format!("CREATE TABLE {schema}._sqlx_migrations (LIKE public._sqlx_migrations INCLUDING ALL)"))
        .execute(&admin_db).await.unwrap();
    let search_path = format!("{schema},public");
    let db = sqlx::postgres::PgPoolOptions::new().max_connections(16).after_connect(move |conn, _| {
        let search_path = search_path.clone();
        Box::pin(async move {
            sqlx::query("SELECT set_config('search_path', $1, false), set_config('application_name', split_part($1, ',', 1), false)")
                .bind(search_path).execute(conn).await?;
            Ok(())
        })
    }).connect(&url).await.unwrap();
    sqlx::migrate!("./migrations").run(&db).await.unwrap();
    let (mock, mock_task) = start_mock().await;
    let dir = std::env::temp_dir().join(format!("harness-e2e-{}", Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("engine.key"), "unused").unwrap();
    std::fs::write(dir.join("google.json"), r#"{"web":{"client_id":"test-client","client_secret":"test-secret"}}"#).unwrap();
    std::fs::write(dir.join("share.html"), "<!doctype html><title>share</title>").unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let cfg = Config {
        bind: addr,
        database_url: url,
        engine_base_url: format!("{}/v1", mock.base),
        engine_key_file: None,
        engine_api_key: Some("test".into()),
        default_model: None,
        access: None,
        tailscale: None,
        max_concurrent_runs: 1,
        title_model: Some("deepseek-instant".into()),
        session_days: 1,
        searxng_url: None,
        tools_enabled: false,
        provisioner_config: None,
        control_listen: None,
        sandbox_users: "none".into(),
        web_dir: Some(dir.clone()),
    };
    let http = reqwest::Client::new();
    let google = oidc::Google::new(&dir.join("google.json"), &base, &mock.base, http.clone()).unwrap();
    let sbx = crate::sandbox_cfg::SandboxExt {
        settings: crate::sandbox_cfg::SandboxSettings {
            egress_listen: None, egress_mode: harness_egress::Mode::Allowlist, egress_ports: vec![],
            egress_user_rules: false, egress_proxy_url: String::new(), egress_log_days: 1, secrets_key_file: None,
            mcp_enabled: false, context_tokens: 200_000, compact_at: 0.5, compact_model: "mock".into(),
        }, sealer: None, egress: None, mcp: Default::default(),
    };
    let rag = crate::rag::Rag::new(crate::rag::RagConfig {
        data_dir: dir.join("rag"), max_upload_bytes: 1 << 20, top_k: 4, full_context_chars: 2_000, chunk_chars: 300, chunk_overlap: 40,
    }, crate::rag::embed::Embedder::hashing(), db.clone());
    let state = AppState(Arc::new(Inner {
        engine: crate::engine::Engine::new(&cfg).unwrap(),
        engine_slots: crate::engine_sched::Scheduler::new(1),
        learning: Default::default(), advisor: Default::default(), captures: Default::default(),
        autonomy: crate::autonomy::Hub::new(&db).await.unwrap(),
        sbx, rag: Some(rag), tailscale: None, events: Default::default(), approvals: Default::default(), agents: Default::default(),
        login_throttle: Default::default(),
        sandboxes: None,
        runs: Default::default(),
        access: None,
        http,
        google: Some(Arc::new(google)),
        apple: None,
        db: db.clone(),
        cfg,
    }));
    let app = crate::api::router(state.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = reqwest::Client::builder().redirect(Policy::none()).build().unwrap();
    Some(H { base, http: client, mock, db, state, tasks: vec![task, mock_task], admin_db, schema, dir, _fixtures: fixtures })
}

pub(crate) fn uniq(prefix: &str) -> String {
    format!("{prefix}-{}@e2e.test", &Uuid::now_v7().simple().to_string()[20..])
}

#[tokio::test]
async fn meetings_http_password_gate_and_private_notes_context() {
    let Some(h) = start().await else { return };
    use reqwest::Method as M;
    let owner = accounts::create_user(&h.db, &uniq("meeting"), "Meeting QA", "user", None).await.unwrap();
    let (token, _) = accounts::create_session(&h.db, owner.id, "Meeting QA", 1).await.unwrap();
    let (status, created) = h.call(M::POST, "/v1/meetings", Some(&token), Some(json!({
        "title":"Visible title <private>TITLE_SECRET</private>"
    }))).await;
    assert_eq!(status, StatusCode::CREATED);
    let path = format!("/v1/meetings/{}", created["meeting"]["id"].as_str().unwrap());
    let (status, started) = h.call(M::POST, &format!("{path}/start"), Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);
    let capture = started["capture_token"].as_str().unwrap();
    assert_eq!(h.call(M::POST, &format!("{path}/ingest"), Some(capture), Some(json!({"segments":[{
        "client_id":"qa:1", "revision":1, "captured_at":chrono::Utc::now(),
        "speaker":"Ada <private>SPEAKER_SECRET</private>",
        "text":"Visible caption <PRIVATE class='x'>CAPTION_SECRET</PRIVATE> final words"
    }]}))).await.0, StatusCode::OK);
    *h.mock.completion_reply.lock().unwrap() = Some(json!({"choices":[{"message":{"content":
        "{\"notes\":\"Mock notes\",\"action_items\":\"\"}"}}]}));
    for revision in 0..2 {
        let (status, generated) = h.call(M::POST, &format!("{path}/generate-notes"), Some(&token),
            Some(json!({"expected_notes_revision":revision}))).await;
        assert_eq!(status, StatusCode::OK, "{generated}");
        assert_eq!(generated["status"], "applied");
        assert_eq!(generated["meeting"]["notes_revision"], revision + 1);
        assert_eq!(generated["source_revision"], 1);
    }
    let calls = h.mock.chat_calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    for call in calls {
        let prompt = call["messages"].to_string();
        for secret in ["TITLE_SECRET", "SPEAKER_SECRET", "CAPTION_SECRET"] {
            assert!(!prompt.contains(secret), "private field reached the notes model");
        }
        assert!(prompt.contains("Visible title") && prompt.contains("Visible caption") && prompt.contains("final words"));
        assert!(call.get("tools").is_none());
    }
    let (_, exported) = h.call(M::GET, &format!("{path}/export?format=json"), Some(&token), None).await;
    assert!(exported["segments"][0]["text"].as_str().unwrap().contains("CAPTION_SECRET"), "owner export keeps original evidence");
    sqlx::query("UPDATE users SET must_change_password=true WHERE id=$1").bind(owner.id).execute(&h.db).await.unwrap();
    for route in ["stop", "revoke", "generate-notes"] {
        let (status, body) = h.call(M::POST, &format!("{path}/{route}"), Some(&token),
            (route == "generate-notes").then(|| json!({"expected_notes_revision":2}))).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"]["code"], "password_change_required");
    }
    assert_eq!(h.call(M::POST, &format!("{path}/stop"), Some(capture), None).await.0, StatusCode::OK,
        "a scoped capture token can still revoke capture");
    assert_eq!(h.call(M::POST, &format!("{path}/ingest"), Some(capture), Some(json!({"segments":[{
        "client_id":"qa:2", "revision":1, "captured_at":chrono::Utc::now(), "text":"revoked"
    }]}))).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(h.state.engine_slots.available_permits(), 1);
    h.cleanup().await;
}

#[tokio::test]
async fn google_sign_in_workspace_sharing_admin() {
    let Some(h) = start().await else {
        eprintln!("DATABASE_URL not set: skipping e2e test");
        return;
    };
    use reqwest::Method as M;
    let v = "verifier-0123456789-0123456789-0123456789-abcdef";

    // Providers.
    let (s, p) = h.call(M::GET, "/v1/auth/providers", None, None).await;
    assert_eq!((s, p["google"].as_bool()), (StatusCode::OK, Some(true)));

    // Bad redirect is refused before anything is stored.
    let resp = h.http.get(format!("{}/oauth/authorize?client_id=web&redirect_uri=https://evil.example/&state=x&code_challenge={}", h.base, oidc::s256(v))).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // New Google account without an invite: refused.
    let email = uniq("new");
    let sub = format!("sub-{}", Uuid::now_v7());
    let q = h.google(&email, &sub, None, v).await;
    assert_eq!(q.get("error").map(String::as_str), Some("invite_required"));
    assert_eq!(q.get("state").map(String::as_str), Some("app-state-1"));

    // With an invite: account created and linked.
    let (invite, _) = accounts::create_invite(&h.db, None, "user", Some(&email), 1).await.unwrap();
    let q = h.google(&email, &sub, Some(&invite), v).await;
    let code = q.get("code").expect("code").clone();
    // Wrong verifier burns the code.
    let (s, _) = h.token(&code, "wrong-verifier-0123456789-0123456789-0123456789").await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, _) = h.token(&code, v).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "a code works once");
    // Sign in again (now by sub, no invite needed).
    let q = h.google(&email, &sub, None, v).await;
    let (s, grant) = h.token(&q["code"], v).await;
    assert_eq!(s, StatusCode::OK, "{grant}");
    let tok_a = grant["token"].as_str().unwrap().to_string();
    let user_a = grant["user"]["id"].as_str().unwrap().to_string();
    assert_eq!(grant["user"]["google_linked"], json!(true));

    // Placeholder claim by verified email keeps the same account (and its chats).
    let pemail = uniq("placeholder");
    let pid = db::new_id();
    sqlx::query("INSERT INTO users (id, email, name, role, placeholder, legacy_id) VALUES ($1, $2, 'P', 'user', TRUE, $3)")
        .bind(pid)
        .bind(&pemail)
        .bind(format!("legacy-{pid}"))
        .execute(&h.db)
        .await
        .unwrap();
    let mut tx = db::tenant_tx(&h.db, pid).await.unwrap();
    let conv = store::create_conversation(&mut tx, pid, Some("imported chat"), "deepseek-low", None).await.unwrap();
    tx.commit().await.unwrap();
    let q = h.google(&pemail, &format!("sub-{pid}"), None, v).await;
    let (s, grant) = h.token(&q["code"], v).await;
    assert_eq!(s, StatusCode::OK, "{grant}");
    assert_eq!(grant["user"]["id"].as_str(), Some(pid.to_string().as_str()));
    assert_eq!(grant["user"]["placeholder"], json!(false));
    let tok_p = grant["token"].as_str().unwrap().to_string();
    let (_, list) = h.call(M::GET, "/v1/conversations", Some(&tok_p), None).await;
    assert!(list["data"].as_array().unwrap().iter().any(|c| c["id"] == json!(conv.id)));

    // ---------- workspace ----------
    let (s, f) = h.call(M::POST, "/v1/folders", Some(&tok_a), Some(json!({ "name": "Work" }))).await;
    assert_eq!(s, StatusCode::CREATED);
    let folder = f["id"].as_str().unwrap().to_string();
    let (s, sub_f) = h.call(M::POST, "/v1/folders", Some(&tok_a), Some(json!({ "name": "Sub", "parent_id": folder }))).await;
    assert_eq!(s, StatusCode::CREATED);
    let (s, _) = h.call(M::PATCH, &format!("/v1/folders/{folder}"), Some(&tok_a), Some(json!({ "parent_id": sub_f["id"] }))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "no cycles");

    let (s, preset) = h
        .call(M::POST, "/v1/presets", Some(&tok_a), Some(json!({ "name": "Terse", "base_model": "deepseek-deep", "system_prompt": "Be terse.", "params": { "temperature": 0.2 } })))
        .await;
    assert_eq!(s, StatusCode::CREATED, "{preset}");
    let (s, _) = h.call(M::POST, "/v1/presets", Some(&tok_a), Some(json!({ "name": "Bad", "base_model": "x", "params": { "model": "y" } }))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, c) = h.call(M::POST, "/v1/conversations", Some(&tok_a), Some(json!({ "folder_id": folder, "preset_id": preset["id"] }))).await;
    assert_eq!(s, StatusCode::CREATED, "{c}");
    assert_eq!((c["model"].as_str(), c["system_prompt"].as_str()), (Some("deepseek-deep"), Some("Be terse.")));
    assert_eq!(c["params"], json!({ "temperature": 0.2 }));
    let cid = c["id"].as_str().unwrap().to_string();
    let (s, t) = h.call(M::PUT, &format!("/v1/conversations/{cid}/tags"), Some(&tok_a), Some(json!({ "tags": ["Work", "#ideas"] }))).await;
    assert_eq!((s, t["tags"].clone()), (StatusCode::OK, json!(["ideas", "work"])));
    let (_, l) = h.call(M::GET, &format!("/v1/conversations?folder_id={folder}&tag=ideas"), Some(&tok_a), None).await;
    assert_eq!(l["data"].as_array().unwrap().len(), 1);
    assert_eq!(l["data"][0]["tags"], json!(["ideas", "work"]));
    let (_, l) = h.call(M::GET, "/v1/conversations?folder_id=none", Some(&tok_a), None).await;
    assert!(l["data"].as_array().unwrap().is_empty());
    let (s, c2) = h.call(M::PATCH, &format!("/v1/conversations/{cid}"), Some(&tok_a), Some(json!({ "folder_id": null }))).await;
    assert_eq!((s, c2["conversation"]["folder_id"].clone()), (StatusCode::OK, Value::Null));
    let (_, tags) = h.call(M::GET, "/v1/tags", Some(&tok_a), None).await;
    assert_eq!(tags["data"].as_array().unwrap().len(), 2);

    // Prompts with versions.
    let (s, pr) = h.call(M::POST, "/v1/prompts", Some(&tok_a), Some(json!({ "command": "/Summarize", "content": "Summarise:" }))).await;
    assert_eq!((s, pr["command"].as_str()), (StatusCode::CREATED, Some("summarize")));
    let prid = pr["id"].as_str().unwrap().to_string();
    let (s, _) = h.call(M::POST, "/v1/prompts", Some(&tok_a), Some(json!({ "command": "summarize", "content": "dup" }))).await;
    assert_eq!(s, StatusCode::CONFLICT);
    let (s, _) = h.call(M::PATCH, &format!("/v1/prompts/{prid}"), Some(&tok_a), Some(json!({ "content": "Summarise in 3 bullets:", "note": "shorter" }))).await;
    assert_eq!(s, StatusCode::OK);
    let (_, vers) = h.call(M::GET, &format!("/v1/prompts/{prid}/versions"), Some(&tok_a), None).await;
    assert_eq!(vers["data"].as_array().unwrap().len(), 2);
    assert_eq!(vers["data"][0]["note"], json!("shorter"));

    // ---------- share link ----------
    let mut tx = db::tenant_tx(&h.db, user_a.parse().unwrap()).await.unwrap();
    let m = store::insert_user_message(&mut tx, user_a.parse().unwrap(), cid.parse().unwrap(), None, "hello share").await.unwrap();
    store::update_conversation(&mut tx, cid.parse().unwrap(), store::ConversationPatch { active_leaf: Some(m.id), ..Default::default() }).await.unwrap();
    tx.commit().await.unwrap();
    let (s, sh) = h.call(M::POST, &format!("/v1/conversations/{cid}/share"), Some(&tok_a), None).await;
    assert_eq!(s, StatusCode::CREATED, "{sh}");
    let token = sh["share"]["token"].as_str().unwrap().to_string();
    assert!(sh["share"]["url"].as_str().unwrap().ends_with(&format!("/s/{token}")));
    let (s, again) = h.call(M::POST, &format!("/v1/conversations/{cid}/share"), Some(&tok_a), None).await;
    assert_eq!((s, again["share"]["token"].as_str()), (StatusCode::OK, Some(token.as_str())));
    let (s, pub_) = h.call(M::GET, &format!("/v1/shared/{token}"), None, None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(pub_["messages"][0]["content"], json!("hello share"));
    let page = h.http.get(format!("{}/s/{token}", h.base)).send().await.unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    // Other users cannot share someone else's chat.
    let (s, _) = h.call(M::POST, &format!("/v1/conversations/{cid}/share"), Some(&tok_p), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = h.call(M::DELETE, &format!("/v1/conversations/{cid}/share"), Some(&tok_a), None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = h.call(M::GET, &format!("/v1/shared/{token}"), None, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // ---------- groups and grants ----------
    let admin = accounts::create_user(&h.db, &uniq("admin"), "Admin", "admin", None).await.unwrap();
    let (tok_admin, _) = accounts::create_session(&h.db, admin.id, "test", 1).await.unwrap();
    let (s, _) = h.call(M::GET, "/v1/admin/stats", Some(&tok_a), None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, g) = h.call(M::POST, "/v1/admin/groups", Some(&tok_admin), Some(json!({ "name": format!("g-{}", Uuid::now_v7()) }))).await;
    assert_eq!(s, StatusCode::CREATED);
    let gid = g["id"].as_str().unwrap().to_string();
    let (s, g) = h.call(M::PUT, &format!("/v1/admin/groups/{gid}/members"), Some(&tok_admin), Some(json!({ "user_ids": [pid] }))).await;
    assert_eq!((s, g["members"].clone()), (StatusCode::OK, json!([pid])));
    // Before the grant, P cannot see A's preset.
    let (s, _) = h.call(M::GET, &format!("/v1/presets/{}", preset["id"].as_str().unwrap()), Some(&tok_p), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, gr) = h
        .call(M::POST, "/v1/grants", Some(&tok_a), Some(json!({ "resource_type": "preset", "resource_id": preset["id"], "principal_type": "group", "principal_id": gid })))
        .await;
    assert_eq!(s, StatusCode::CREATED, "{gr}");
    let (_, plist) = h.call(M::GET, "/v1/presets", Some(&tok_p), None).await;
    let shared = plist["data"].as_array().unwrap().iter().find(|p| p["id"] == preset["id"]).expect("shared preset visible");
    assert_eq!(shared["owned"], json!(false));
    // Read-only for P: no edit, no delete, no re-sharing.
    let (s, _) = h.call(M::PATCH, &format!("/v1/presets/{}", preset["id"].as_str().unwrap()), Some(&tok_p), Some(json!({ "name": "mine" }))).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = h
        .call(M::POST, "/v1/grants", Some(&tok_p), Some(json!({ "resource_type": "preset", "resource_id": preset["id"], "principal_type": "user", "principal_id": pid })))
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    // P can start a chat from the shared preset.
    let (s, pc) = h.call(M::POST, "/v1/conversations", Some(&tok_p), Some(json!({ "preset_id": preset["id"] }))).await;
    assert_eq!((s, pc["system_prompt"].as_str()), (StatusCode::CREATED, Some("Be terse.")));
    let (s, _) = h.call(M::DELETE, &format!("/v1/grants/{}", gr["id"].as_str().unwrap()), Some(&tok_a), None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (_, plist) = h.call(M::GET, "/v1/presets", Some(&tok_p), None).await;
    assert!(!plist["data"].as_array().unwrap().iter().any(|p| p["id"] == preset["id"]));

    // ---------- admin ----------
    let (s, st) = h.call(M::GET, "/v1/admin/stats?days=7", Some(&tok_admin), None).await;
    assert_eq!(s, StatusCode::OK, "{st}");
    assert!(st["totals"]["messages"].as_i64().unwrap() >= 1);
    let row = st["users"].as_array().unwrap().iter().find(|u| u["user_id"] == json!(user_a)).unwrap();
    assert_eq!(row["messages"], json!(1));
    let (s, _) = h
        .call(M::PUT, "/v1/admin/settings/auth", Some(&tok_admin), Some(json!({ "google_allowed_domains": ["allowed.test"], "google_signup": "invite" })))
        .await;
    assert_eq!(s, StatusCode::OK);
    let q = h.google(&email, &sub, None, v).await;
    assert_eq!(q.get("error").map(String::as_str), Some("access_denied"), "allowlist applies to existing accounts too");
    h.call(M::PUT, "/v1/admin/settings/auth", Some(&tok_admin), Some(json!({}))).await;
    // Disabling signs out and blocks Google sign-in.
    let (s, _) = h.call(M::PATCH, &format!("/v1/admin/users/{user_a}"), Some(&tok_admin), Some(json!({ "disabled": true }))).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = h.call(M::GET, "/v1/me", Some(&tok_a), None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let q = h.google(&email, &sub, None, v).await;
    assert_eq!(q.get("error").map(String::as_str), Some("account_disabled"));
    // Google-only accounts delete themselves by confirming their email.
    let (s, _) = h.call(M::DELETE, "/v1/me", Some(&tok_p), Some(json!({ "confirm_email": "wrong@x" }))).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = h.call(M::DELETE, "/v1/me", Some(&tok_p), Some(json!({ "confirm_email": pemail }))).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    h.cleanup().await;
}
