mod admin;
mod activity;
mod advisor;
mod auth;
mod autonomy;
mod chat;
mod sandbox;
mod remote;
mod ship;
mod projects;
mod chat_workspace;
mod learning;
mod lifeos;
mod files;
mod oauth;
mod sharing;
mod workspace;
mod meetings;
mod meeting_proposals;
mod mcp;

use axum::{
    Extension, Json, Router,
    extract::State,
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{delete, get, patch, post, put},
};
use serde_json::json;
use axum::http::{HeaderValue, header};
use tower_http::{services::ServeDir, set_header::SetResponseHeaderLayer, trace::TraceLayer};

use crate::{AppState, access, artifacts, tailscale};

/// The web UI renders model output; scripts may only come from this origin.
pub(crate) const WEB_CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: https:; connect-src 'self'; object-src 'none'; base-uri 'none'; frame-src 'self' https: http:; frame-ancestors 'self'";

/// The tunnel-facing app: except for `/healthz` and `/v1/info`, every request
/// needs a Cloudflare Access JWT or the Tailscale gate (when configured).
pub fn router(state: AppState) -> Router {
    routes(&state)
        .layer(middleware::from_fn_with_state(state.clone(), access::require_access))
        .layer(middleware::from_fn_with_state(state.clone(), tailscale::require_tailscale))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// The LAN-facing app (HTTPS on the VM's own address): no Access in the path,
/// so only private source addresses are let in. Burrow sign-in still applies.
pub fn lan_router(state: AppState, nets: std::sync::Arc<Vec<ipnet::IpNet>>) -> Router {
    routes(&state)
        .layer(middleware::from_fn(move |req, next| crate::tls::require_lan(nets.clone(), req, next)))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

fn routes(state: &AppState) -> Router<AppState> {
    let web = state.cfg.web_dir.clone();
    // Multipart overhead on top of the file itself.
    let upload_limit = state.rag.as_ref().map(|r| r.cfg.max_upload_bytes).unwrap_or(0) + 1024 * 1024;
    let mut r = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/v1/info", get(info))
        .route("/v1/provider-bridge/completions", post(crate::provider_bridge::complete))
        .route("/v1/conversations/{id}/workspace/files", get(chat_workspace::files))
        .route("/v1/conversations/{id}/workspace/browser", post(chat_workspace::browser))
        .route("/v1/conversations/{id}/workspace/terminals", get(chat_workspace::terminal_list).post(chat_workspace::terminal_open))
        .route("/v1/conversations/{id}/workspace/terminals/{session}", get(chat_workspace::terminal_read).post(chat_workspace::terminal_input))
        .route("/v1/conversations/{id}/workspace/changes", get(chat_workspace::changes))
        .route("/v1/connection", get(connection))
        .route("/readyz", get(readyz))
        // accounts
        .route("/v1/auth/login", post(auth::login))
        .route("/v1/auth/register", post(auth::register))
        .route("/v1/auth/logout", post(auth::logout))
        .route("/v1/auth/sessions", get(auth::list_sessions))
        .route("/v1/auth/sessions/{id}", delete(auth::revoke_session))
        .route("/v1/me", get(auth::me).delete(auth::delete_account))
        .route("/v1/me/password", post(auth::change_password))
        // admin
        .route("/v1/admin/users", get(auth::admin_list_users).post(auth::admin_create_user))
        .route("/v1/admin/users/{id}", patch(auth::admin_update_user).delete(auth::admin_delete_user))
        .route("/v1/admin/users/{id}/password", post(auth::admin_reset_password))
        .route("/v1/admin/audit", get(auth::admin_list_audit))
        .route("/v1/admin/invites", get(auth::admin_list_invites).post(auth::admin_create_invite))
        // chat
        .route("/v1/models", get(chat::models))
        .route("/v1/conversations", get(chat::list_conversations).post(chat::create_conversation))
        .route("/v1/projects", get(projects::list).post(projects::create))
        .route("/v1/projects/{id}", get(projects::get).patch(projects::patch))
        .route("/v1/projects/{id}/conversations", get(projects::conversations))
        .route("/v1/projects/{id}/map", get(projects::map).patch(projects::edit_map))
        .route("/v1/projects/{id}/impact", get(projects::impact))
        .route("/v1/projects/{id}/members", get(crate::project_sharing::members).post(crate::project_sharing::grant))
        .route("/v1/projects/{id}/members/{member}", delete(crate::project_sharing::revoke))
        // chat- and project-level context: pinned knowledge and custom instructions
        .route("/v1/me/instructions", get(crate::context::get_instructions).put(crate::context::put_instructions))
        .route("/v1/conversations/{id}/knowledge", get(crate::context::chat_knowledge).post(crate::context::add_chat_knowledge))
        .route("/v1/conversations/{id}/knowledge/{pin}", delete(crate::context::remove_chat_knowledge))
        .route("/v1/projects/{id}/knowledge", get(crate::context::project_knowledge).post(crate::context::add_project_knowledge))
        .route("/v1/projects/{id}/knowledge/{pin}", delete(crate::context::remove_project_knowledge))
        .route("/v1/projects/{id}/scan", post(crate::project_scan::scan))
        .route("/v1/projects/{id}/codegraph", get(crate::project_scan::codegraph))
        .route("/v1/projects/{id}/integrations", get(crate::project_scan::integrations))
        // Claude Code / Codex sign-in inside the account's workspace runtime
        .route("/v1/providers", get(crate::provider_auth::list))
        .route("/v1/providers/{provider}", get(crate::provider_auth::get))
        .route("/v1/providers/{provider}/login", post(crate::provider_auth::login).delete(crate::provider_auth::cancel))
        .route("/v1/providers/{provider}/login/input", post(crate::provider_auth::input))
        .route("/v1/providers/{provider}/logout", post(crate::provider_auth::logout))
        .route(
            "/v1/conversations/{id}",
            get(chat::get_conversation).patch(chat::patch_conversation).delete(chat::delete_conversation),
        )
        .route("/v1/conversations/{id}/messages", post(chat::send_message))
        .route("/v1/messages/{id}/regenerate", post(chat::regenerate))
        .route("/v1/messages/{id}/edit", post(chat::edit))
        // advisor: opt-in, bounded, attributed second opinions
        .route("/v1/advisor/settings", get(advisor::get_settings).patch(advisor::patch_settings))
        .route("/v1/advisor/models", get(advisor::models))
        .route("/v1/advisor/reviews", get(advisor::list_reviews).post(advisor::create_review))
        .route("/v1/advisor/reviews/{id}", get(advisor::get_review))
        .route("/v1/runs", get(remote::list_runs))
        .route("/v1/runs/{id}/events", get(chat::run_events))
        .route("/v1/runs/{id}/cancel", post(chat::cancel_run))
        // collaborative artifacts
        .route("/v1/artifacts", get(artifacts::list).post(artifacts::create))
        .route(
            "/v1/artifacts/{id}",
            get(artifacts::get).patch(artifacts::patch).delete(artifacts::remove),
        )
        .route("/v1/artifacts/{id}/revision", get(artifacts::revision))
        .route("/v1/artifacts/{id}/computed", get(artifacts::computed))
        .route("/v1/artifacts/{id}/history", get(artifacts::revisions))
        .route("/v1/artifacts/{id}/history/{revision}/restore", post(artifacts::restore))
        .route("/v1/artifacts/{id}/members", get(artifacts::members).post(artifacts::grant))
        .route("/v1/artifacts/{id}/members/{member_id}", delete(artifacts::revoke))
        // sandbox: egress, secrets, MCP
        .route("/v1/sandbox", get(sandbox::overview))
        .route("/v1/sandbox/egress/rules", get(sandbox::list_rules).post(sandbox::create_rule))
        .route("/v1/sandbox/egress/rules/{id}", delete(sandbox::delete_rule))
        .route("/v1/sandbox/egress/log", get(sandbox::egress_log))
        .route("/v1/me/secrets", get(sandbox::list_secrets))
        .route("/v1/me/secrets/{name}", axum::routing::put(sandbox::put_secret).delete(sandbox::delete_secret))
        .route("/v1/integration-scopes", get(crate::integration_scopes::list))
        .route("/v1/integration-scopes/{kind}/{id}", get(crate::integration_scopes::get).put(crate::integration_scopes::put))
        .route("/v1/mcp/servers", get(sandbox::list_mcp).post(sandbox::create_mcp))
        .route("/v1/mcp/servers/{id}", patch(sandbox::patch_mcp).delete(sandbox::delete_mcp))
        .route("/v1/mcp/servers/{id}/refresh", post(sandbox::refresh_mcp))
        .route("/v1/mcp/servers/{id}/signin", post(sandbox::start_mcp_signin).delete(sandbox::delete_mcp_signin))
        .route("/v1/mcp/catalog", get(sandbox::mcp_catalog))
        .route("/v1/mcp/oauth/callback", get(sandbox::mcp_oauth_callback))
        .route("/v1/mcp/servers/{id}/skills", get(mcp::list_skills))
        .route("/v1/mcp/servers/{id}/skills/read", get(mcp::read_skill))
        .route("/v1/mcp/tasks", get(mcp::list_tasks))
        .route("/v1/mcp/files", post(mcp::upload_file).layer(axum::extract::DefaultBodyLimit::max(upload_limit)))
        .route("/v1/mcp/tasks/{id}", get(mcp::get_task))
        .route("/v1/mcp/tasks/{id}/result", get(mcp::result))
        .route("/v1/mcp/tasks/{id}/cancel", post(mcp::cancel_task))
        .route("/v1/mcp/elicitations", get(mcp::list_elicitations))
        .route("/v1/mcp/elicitations/{id}", get(mcp::get_elicitation))
        .route("/v1/mcp/elicitations/{id}/answer", post(mcp::answer_elicitation).layer(axum::extract::DefaultBodyLimit::max(64 * 1024)))
        .route("/v1/admin/users/{id}/sandbox", axum::routing::put(sandbox::admin_set_user_sandbox))
        // remote control: live sync, approvals, CLI agent sessions
        .route("/v1/events", get(remote::events))
        .route("/v1/approvals", get(remote::list_approvals))
        .route("/v1/runs/{id}/approvals/{approval_id}", post(remote::answer_approval))
        .route("/v1/agent/sessions", get(remote::list_sessions).post(remote::create_session))
        .route(
            "/v1/agent/sessions/{id}",
            get(remote::get_session).patch(remote::patch_session).delete(remote::delete_session),
        )
        .route("/v1/agent/sessions/{id}/connect", get(remote::connect))
        .route("/v1/agent/tool-results", post(remote::tool_result))
        .route("/v1/agent/tool-output", post(remote::tool_output))
        // files and knowledge bases
        .route("/v1/files", get(files::list).post(files::upload).layer(axum::extract::DefaultBodyLimit::max(upload_limit)))
        .route("/v1/files/{id}", get(files::get).delete(files::delete))
        .route("/v1/files/{id}/content", get(files::content))
        .route("/v1/files/{id}/text", get(files::text))
        .route("/v1/knowledge", get(files::kb_list).post(files::kb_create))
        .route("/v1/knowledge/{id}", get(files::kb_get).patch(files::kb_patch).delete(files::kb_delete))
        .route("/v1/knowledge/{id}/files", post(files::kb_add_file))
        .route("/v1/knowledge/{id}/files/{file_id}", delete(files::kb_remove_file))
        .route("/v1/knowledge/{id}/shares", post(files::kb_share))
        .route("/v1/knowledge/{id}/shares/{user_id}", delete(files::kb_unshare))
        .route("/v1/knowledge/{id}/access", delete(files::kb_leave_access))
        .route("/v1/knowledge/{id}/search", post(files::kb_search))
        .merge(learning_routes())
        .merge(lifeos_routes())
        .merge(meeting_routes())
        // Google sign-in (importer workstream)
        .route("/v1/auth/providers", get(oauth::providers))
        .route("/oauth/authorize", get(oauth::authorize))
        .route(crate::oidc::CALLBACK_PATH, get(oauth::google_callback))
        .route("/v1/auth/token", post(oauth::token))
        .route("/v1/auth/apple", post(oauth::apple_sign_in))
        .route("/v1/me/google", delete(oauth::unlink_google))
        .route("/v1/admin/settings/auth", get(oauth::get_auth_settings).put(oauth::put_auth_settings))
        .route("/v1/admin/stats", get(admin::stats))
        // unified activity view and monthly recap (read-only)
        .route("/v1/activity", get(activity::list))
        .route("/v1/activity/recap", get(activity::recap))
        .route("/v1/activity/export", get(activity::export))
        // folders, tags, prompts, presets
        .route("/v1/folders", get(workspace::list_folders).post(workspace::create_folder))
        .route("/v1/folders/{id}", patch(workspace::patch_folder).delete(workspace::delete_folder))
        .route("/v1/conversations/{id}/tags", put(workspace::put_tags))
        .route("/v1/tags", get(workspace::list_tags))
        .route("/v1/prompts", get(workspace::list_prompts).post(workspace::create_prompt))
        .route("/v1/prompts/{id}", get(workspace::get_prompt).patch(workspace::patch_prompt).delete(workspace::delete_prompt))
        .route("/v1/prompts/{id}/versions", get(workspace::prompt_versions))
        .route("/v1/presets", get(workspace::list_presets).post(workspace::create_preset))
        .route("/v1/presets/{id}", get(workspace::get_preset).patch(workspace::patch_preset).delete(workspace::delete_preset))
        // sharing, groups, grants
        .route(
            "/v1/conversations/{id}/share",
            get(sharing::get_share).post(sharing::create_share).delete(sharing::delete_share),
        )
        .route("/v1/shares", get(sharing::list_shares))
        .route("/v1/shared/{token}", get(sharing::read_shared))
        .route("/s/{token}", get(sharing::share_page))
        .route("/v1/groups", get(sharing::list_groups))
        .route("/v1/admin/groups", get(sharing::admin_list_groups).post(sharing::admin_create_group))
        .route("/v1/admin/groups/{id}", patch(sharing::admin_patch_group).delete(sharing::admin_delete_group))
        .route("/v1/admin/groups/{id}/members", put(sharing::admin_set_members))
        .route("/v1/grants", get(sharing::list_grants).post(sharing::create_grant))
        .route("/v1/grants/{id}", delete(sharing::delete_grant));
    r = r.route("/v1/conversations/{id}/mode", get(crate::chat_mode::get).put(crate::chat_mode::put));
    r = autonomy_routes(r);
    // /ship: prepare + publish a PR from a connected workspace, monitor 7 days
    r = r.route("/v1/ship", get(ship::list).post(ship::create))
        .route("/v1/ship/{id}", get(ship::get).patch(ship::patch).delete(ship::delete))
        .route("/v1/ship/{id}/publish", post(ship::publish))
        .route("/v1/ship/{id}/prepare", post(ship::prepare_again))
        .route("/v1/ship/{id}/monitor", post(ship::monitor));
    if let Some(dir) = web {
        r = r.route("/artifact-app/{id}", get(crate::artifact_pwa::shell))
            .route("/artifact-app/{id}/manifest.webmanifest", get(crate::artifact_pwa::manifest));
        // Same origin as the API: the browser already carries the Access cookie.
        let site = Router::new()
            .fallback_service(ServeDir::new(dir))
            // /ui-<version>/x serves x: each deploy stamps a new version into index.html,
            // so browsers and proxies that cache scripts never mix two releases.
            .layer(middleware::from_fn(strip_asset_version))
            .layer(SetResponseHeaderLayer::overriding(header::CACHE_CONTROL, HeaderValue::from_static("no-cache")))
            .layer(middleware::from_fn(crate::artifact_pwa::public_asset))
            .layer(SetResponseHeaderLayer::overriding(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(WEB_CSP)))
            .layer(SetResponseHeaderLayer::overriding(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")))
            .layer(SetResponseHeaderLayer::overriding(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer")));
        r = r.fallback_service(site);
    }
    r
}

fn meeting_routes() -> Router<AppState> {
    use meetings as m;
    Router::new()
        .route("/v1/meetings", get(m::list).post(m::create))
        .route("/v1/meetings/{id}", get(m::get).patch(m::patch).delete(m::delete))
        .route("/v1/meetings/{id}/segments", get(m::segments))
        .route("/v1/meetings/{id}/start", post(m::start))
        .route("/v1/meetings/{id}/stop", post(m::stop))
        .route("/v1/meetings/{id}/revoke", post(m::stop))
        .route("/v1/meetings/{id}/ingest", post(m::ingest).layer(axum::extract::DefaultBodyLimit::max(256 * 1024)))
        .route("/v1/meetings/{id}/generate-notes", post(m::generate_notes))
        .route("/v1/meetings/{id}/export", get(m::export))
        .route("/v1/meetings/{id}/proposals", get(meeting_proposals::list).post(meeting_proposals::create))
        .route("/v1/meetings/{id}/proposals/{proposal}", get(meeting_proposals::get).delete(meeting_proposals::discard))
        .route("/v1/meetings/{id}/proposals/{proposal}/apply", post(meeting_proposals::apply))
}

async fn info(
    access: Option<Extension<access::AccessClaims>>,
    tailscale: Option<Extension<tailscale::TailscaleUser>>,
) -> Json<serde_json::Value> {
    Json(json!({
        "name": "Burrow",
        "version": env!("CARGO_PKG_VERSION"),
        "access": access.is_some(),
        "tailscale": tailscale.is_some(),
    }))
}

// This deliberately has no account extractor, and is NOT a network-gate
// exemption: clients can probe their route without sending account secrets.
async fn connection(
    access: Option<Extension<access::AccessClaims>>,
    tailscale: Option<Extension<tailscale::TailscaleUser>>,
) -> Json<serde_json::Value> {
    let Json(mut value) = info(access, tailscale).await;
    value["connection_probe"] = json!(1);
    Json(value)
}

/// Memory, skills and the learning loop (see `## Learning` in docs/API.md).
fn learning_routes() -> Router<AppState> {
    use learning as l;
    Router::new()
        .route("/v1/learning/settings", get(l::get_settings).patch(l::patch_settings))
        .route("/v1/learning/cards", get(l::list_cards))
        .route("/v1/learning/experiments", get(l::experiments))
        .route("/v1/learning/cards/{id}/approve", post(l::approve_card))
        .route("/v1/learning/cards/{id}/reject", post(l::reject_card))
        .route("/v1/learning/cards/{id}/undo", post(l::undo_card))
        .route("/v1/learning/events", get(l::events))
        .route("/v1/learning/review/{conversation_id}", post(l::review_now))
        .route("/v1/learning/curate", post(l::curate_now))
        .route("/v1/learning/import/hermes", post(l::import_hermes))
        .route("/v1/memory", get(l::list_memory).post(l::create_memory))
        .route("/v1/memory/export", get(l::export_memory))
        .route("/v1/memory/{id}", get(l::get_memory).patch(l::patch_memory).delete(l::delete_memory))
        .route("/v1/skills", get(l::list_skills).post(l::create_skill))
        .route("/v1/skills/catalog", get(l::skill_catalog).post(l::install_catalog_skill))
        .route("/v1/skills/ledger", get(l::ledger))
        .route("/v1/skills/ledger/{id}", get(l::ledger_entry))
        .route("/v1/skills/ledger/{id}/rollback", post(l::rollback))
        .route("/v1/skills/{name}", get(l::get_skill).patch(l::patch_skill).delete(l::delete_skill))
        .route("/v1/skills/{name}/file", get(l::get_skill_file))
        .route("/v1/skills/{name}/ledger", get(l::skill_ledger))
}

/// Phase 4: schedules, inbox, push devices, subagents, ESTOP.
fn autonomy_routes(r: Router<AppState>) -> Router<AppState> {
    r.route("/v1/schedules", get(autonomy::list_schedules).post(autonomy::create_schedule))
        .route("/v1/schedules/preview", post(autonomy::preview_schedule))
        .route(
            "/v1/schedules/{id}",
            get(autonomy::get_schedule).patch(autonomy::patch_schedule).delete(autonomy::delete_schedule),
        )
        .route("/v1/schedules/{id}/run", post(autonomy::run_schedule))
        .route("/v1/schedules/{id}/runs", get(autonomy::schedule_runs))
        .route("/v1/inbox", get(autonomy::list_inbox))
        .route("/v1/inbox/read-all", post(autonomy::read_all_inbox))
        .route("/v1/inbox/{id}", patch(autonomy::patch_inbox).delete(autonomy::delete_inbox))
        .route("/v1/devices", get(autonomy::list_devices).post(autonomy::register_device))
        .route("/v1/devices/test", post(autonomy::test_push))
        .route("/v1/devices/{key}", delete(autonomy::delete_device))
        .route("/v1/runs/{id}/children", get(autonomy::run_children))
        .route("/v1/messages/{id}/subagents", get(autonomy::message_subagents))
        .route("/v1/autonomy", get(autonomy::autonomy_status))
        .route("/v1/autonomy/estop", post(autonomy::estop))
        .route("/v1/admin/estop", post(autonomy::admin_estop))
        .route("/v1/admin/users/{id}/autonomy", get(autonomy::admin_get_autonomy).patch(autonomy::admin_patch_autonomy))
}

fn lifeos_routes() -> Router<AppState> {
    use lifeos as l;
    Router::new()
        .route("/v1/plan", get(l::get_plan))
        .route("/v1/plan/profile", axum::routing::put(l::put_profile))
        .route("/v1/plan/export", get(l::export_plan))
        .route("/v1/plan/import", post(l::import_plan))
        .route("/v1/plan/items", post(l::create_item))
        .route("/v1/plan/items/{id}", patch(l::patch_item).delete(l::delete_item))
        .route("/v1/plan/items/{item_id}/criteria", get(l::list_criteria).post(l::create_criterion))
        .route("/v1/plan/criteria/{id}", patch(l::patch_criterion).delete(l::delete_criterion))
        .route("/v1/plan/criteria/{id}/review", post(l::review_criterion))
        .route("/v1/plan/criteria/{id}/reset", post(l::reset_criterion))
        .route("/v1/conversations/{conversation_id}/criteria", get(l::conversation_criteria))
        .route("/v1/captures", get(l::list_captures).post(l::create_capture))
        .route("/v1/captures/{id}", get(l::get_capture).delete(l::delete_capture))
        .route("/v1/captures/{id}/retry", post(l::retry_capture))
        .route("/v1/captures/{id}/route", post(l::route_capture))
        .route("/v1/learning/feedback", get(l::list_feedback).post(l::put_feedback))
        .route("/v1/learning/feedback/{id}/improvement", post(l::generate_improvement))
}

/// Preserve the difference between an absent PATCH field and explicit null.
fn nullable<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where D: serde::Deserializer<'de>, T: serde::Deserialize<'de> {
    Ok(Some(<Option<T> as serde::Deserialize>::deserialize(deserializer)?))
}

async fn readyz(State(st): State<AppState>) -> Response {
    let db_ok = sqlx::query("SELECT 1").execute(&st.db).await.is_ok();
    let engine_ok = st.engine.models().await.is_ok();
    let code = if db_ok && engine_ok { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE };
    (code, Json(json!({ "db": db_ok, "engine": engine_ok }))).into_response()
}

/// Rewrites `/ui-<version>/rest` to `/rest`. The version is any short token of
/// letters, digits, `.`, `_` or `-`; anything else is left for the file server.
pub(crate) fn unversioned_asset_path(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/ui-")?;
    let (version, tail) = rest.split_once('/')?;
    (!version.is_empty() && version.len() <= 40 && version.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)))
        .then(|| &path[path.len() - tail.len() - 1..])
}

async fn strip_asset_version(mut request: axum::extract::Request, next: middleware::Next) -> axum::response::Response {
    if let Some(stripped) = unversioned_asset_path(request.uri().path()) {
        let query = request.uri().query().map(|q| format!("?{q}")).unwrap_or_default();
        if let Ok(uri) = format!("{stripped}{query}").parse() { *request.uri_mut() = uri; }
    }
    next.run(request).await
}

#[cfg(test)]
mod asset_version_tests {
    use super::unversioned_asset_path as strip;
    #[test]
    fn strips_any_release_version() {
        assert_eq!(strip("/ui-20261201b/app.js"), Some("/app.js"));
        assert_eq!(strip("/ui-202612011830/vendor/xterm.css"), Some("/vendor/xterm.css"));
        assert_eq!(strip("/app.js"), None);
        assert_eq!(strip("/ui-/app.js"), None);
        assert_eq!(strip("/ui-a%2e/app.js"), None);
        assert_eq!(strip("/ui-v1"), None);
    }
    #[test]
    fn index_uses_a_versioned_prefix() {
        let html = include_str!("../../../../web/index.html");
        assert!(html.contains("src=\"/ui-") && !html.contains("src=\"/app.js\""));
    }
}

