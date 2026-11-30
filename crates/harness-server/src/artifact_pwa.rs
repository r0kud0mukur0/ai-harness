//! Public, generic shell metadata only. Artifact content uses authenticated APIs.
use crate::{
    AppState,
    error::{ApiError, ApiResult},
};
use axum::{
    extract::{Path, State},
    http::header,
    response::{Html, IntoResponse, Response},
};
use serde_json::json;
use uuid::Uuid;

pub async fn public_asset(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let public = request.uri().query().is_none()
        && matches!(
            request.uri().path(),
            "/artifact-offline.html"
                | "/artifact-offline.js"
                | "/app.css"
                | "/icon.svg"
                | "/artifact-icon-192.png"
                | "/artifact-icon-512.png"
        );
    let mut response = next.run(request).await;
    if public && response.status().is_success() {
        response.headers_mut().insert(
            "x-harness-public-asset",
            axum::http::HeaderValue::from_static("artifact-shell-v1"),
        );
    }
    response
}

pub async fn shell(State(st): State<AppState>, Path(_id): Path<Uuid>) -> ApiResult<Response> {
    let dir = st.cfg.web_dir.as_ref().ok_or(ApiError::NotFound)?;
    let html = tokio::fs::read_to_string(dir.join("index.html"))
        .await
        .map_err(|_| ApiError::NotFound)?;
    Ok((
        [
            (header::CONTENT_SECURITY_POLICY, crate::api::WEB_CSP),
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        Html(html),
    )
        .into_response())
}

pub async fn manifest(Path(id): Path<Uuid>) -> impl IntoResponse {
    let start = format!("/artifact-app/{id}");
    ([(header::CONTENT_TYPE,"application/manifest+json"),(header::CACHE_CONTROL,"no-store"),(header::X_CONTENT_TYPE_OPTIONS,"nosniff")],json!({
        "id":start,"start_url":start,"scope":"/artifact-app/","name":"Harness artifact","short_name":"Artifact",
        "description":"A private Harness artifact. Sign in and connect to view or edit.","display":"standalone",
        "background_color":"#fafafd","theme_color":"#4338ca",
        "icons":[{"src":"/artifact-icon-192.png","sizes":"192x192","type":"image/png","purpose":"any"},{"src":"/artifact-icon-512.png","sizes":"512x512","type":"image/png","purpose":"any"}]
    }).to_string())
}
