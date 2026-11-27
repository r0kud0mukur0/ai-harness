mod auth;
mod chat;

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{delete, get, patch, post},
};
use serde_json::json;
use axum::http::{HeaderValue, header};
use tower_http::{services::ServeDir, set_header::SetResponseHeaderLayer, trace::TraceLayer};

use crate::{AppState, access};

/// The web UI renders model output; scripts may only come from this origin.
const WEB_CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: https:; connect-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'";

/// The tunnel-facing app: every request needs a Cloudflare Access JWT (when configured).
pub fn router(state: AppState) -> Router {
    routes(&state)
        .layer(middleware::from_fn_with_state(state.clone(), access::require_access))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// The LAN-facing app (HTTPS on the VM's own address): no Access in the path,
/// so only private source addresses are let in. Harness sign-in still applies.
pub fn lan_router(state: AppState, nets: std::sync::Arc<Vec<ipnet::IpNet>>) -> Router {
    routes(&state)
        .layer(middleware::from_fn(move |req, next| crate::tls::require_lan(nets.clone(), req, next)))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

fn routes(state: &AppState) -> Router<AppState> {
    let web = state.cfg.web_dir.clone();
    let mut r = Router::new()
        .route("/healthz", get(|| async { "ok" }))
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
        .route("/v1/admin/users", get(auth::admin_list_users))
        .route("/v1/admin/users/{id}", patch(auth::admin_update_user))
        .route("/v1/admin/invites", get(auth::admin_list_invites).post(auth::admin_create_invite))
        // chat
        .route("/v1/models", get(chat::models))
        .route("/v1/conversations", get(chat::list_conversations).post(chat::create_conversation))
        .route(
            "/v1/conversations/{id}",
            get(chat::get_conversation).patch(chat::patch_conversation).delete(chat::delete_conversation),
        )
        .route("/v1/conversations/{id}/messages", post(chat::send_message))
        .route("/v1/messages/{id}/regenerate", post(chat::regenerate))
        .route("/v1/messages/{id}/edit", post(chat::edit))
        .route("/v1/runs/{id}/events", get(chat::run_events))
        .route("/v1/runs/{id}/cancel", post(chat::cancel_run));
    if let Some(dir) = web {
        // Same origin as the API: the browser already carries the Access cookie.
        let site = Router::new()
            .fallback_service(ServeDir::new(dir))
            .layer(SetResponseHeaderLayer::overriding(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(WEB_CSP)))
            .layer(SetResponseHeaderLayer::overriding(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")))
            .layer(SetResponseHeaderLayer::overriding(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer")));
        r = r.fallback_service(site);
    }
    r
}

async fn readyz(State(st): State<AppState>) -> Response {
    let db_ok = sqlx::query("SELECT 1").execute(&st.db).await.is_ok();
    let engine_ok = st.engine.models().await.is_ok();
    let code = if db_ok && engine_ok { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE };
    (code, Json(json!({ "db": db_ok, "engine": engine_ok }))).into_response()
}
