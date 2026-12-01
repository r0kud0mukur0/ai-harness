//! Project codebase diagram: a read-only scan of the project's repository
//! (folders, files, imports), stored per project, plus the skills and
//! connectors available in the project.

use axum::{
    Json,
    extract::{Path, State},
};
use harness_provisioner::proto::ExecRequest;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    AppState,
    auth::AuthUser,
    db,
    error::{ApiError, ApiResult},
    projects,
};

const SCRIPT: &str = include_str!("project_scan.py");

async fn owned_context(st: &AppState, u: &AuthUser, id: Uuid) -> ApiResult<projects::execution::Context> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let owner: Option<Uuid> = sqlx::query_scalar("SELECT owner_id FROM projects WHERE id = $1")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
    match owner {
        None => return Err(ApiError::NotFound),
        Some(o) if o != u.user.id => {
            return Err(ApiError::Forbidden("Only the project owner can scan its workspace.".into()));
        }
        _ => {}
    }
    let ctx = projects::execution::resolve(&mut tx, id).await?;
    tx.commit().await?;
    Ok(ctx)
}

/// POST /v1/projects/{id}/scan: scan the workspace and store the graph.
pub async fn scan(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let ctx = owned_context(&st, &u, id).await?;
    if ctx.kind != "sandbox" {
        return Err(ApiError::Conflict("Scanning needs a project in the workspace runtime; this one runs on a connected computer.".into()));
    }
    if !st.cfg.tools_enabled || !crate::sandbox_cfg::sandbox_allowed(&st, &u.user).await {
        return Err(ApiError::Forbidden("The workspace runtime is not enabled for this account.".into()));
    }
    let manager = st.sandboxes.as_ref().ok_or_else(|| ApiError::Conflict("This server has no workspace runtime.".into()))?;
    let graph = {
        let _lease = projects::execution::lease(&st.db, u.user.id, &ctx).await?;
        let h = manager.ensure(u.user.id).await.map_err(ApiError::Internal)?;
        let mut req = ExecRequest::new(["python3", "-I", "-"]).stdin(SCRIPT.as_bytes().to_vec()).timeout_ms(90000);
        req.cwd = Some(ctx.workspace_root.clone());
        req.max_output_bytes = Some(4 * 1024 * 1024);
        let out = h.exec_collect(req).await.map_err(anyhow::Error::from)?;
        let text = out.stdout_lossy();
        let graph: Value = serde_json::from_str(text.trim())
            .map_err(|_| ApiError::Upstream("The scan did not finish. The project may be too large or the runtime busy.".into()))?;
        if graph.get("error").is_some() || out.status.code != Some(0) {
            return Err(ApiError::Upstream("The scan failed in the workspace runtime.".into()));
        }
        graph
    };
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let scanned_at: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
        "INSERT INTO project_code_graphs (project_id, owner_id, graph) VALUES ($1, $2, $3)
         ON CONFLICT (project_id) DO UPDATE SET graph = EXCLUDED.graph, scanned_at = now()
         RETURNING scanned_at",
    )
    .bind(id)
    .bind(u.user.id)
    .bind(&graph)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(json!({ "graph": graph, "scanned_at": scanned_at })))
}

/// GET /v1/projects/{id}/codegraph: the last scan (null before the first).
pub async fn codegraph(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    projects::get(&mut tx, id).await?;
    let row: Option<(Value, chrono::DateTime<chrono::Utc>)> =
        sqlx::query_as("SELECT graph, scanned_at FROM project_code_graphs WHERE project_id = $1")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    tx.commit().await?;
    Ok(Json(match row {
        Some((graph, at)) => json!({ "graph": graph, "scanned_at": at }),
        None => json!({ "graph": null, "scanned_at": null }),
    }))
}

/// GET /v1/projects/{id}/integrations: skills and connectors usable in this
/// project, with whether each is assigned to this project or to every project.
pub async fn integrations(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    projects::get(&mut tx, id).await?;
    let skills: Vec<(Uuid, String, String, String, Option<bool>)> = sqlx::query_as(
        "SELECT s.id, s.name, s.category, s.description, sc.all_projects
         FROM skills s
         LEFT JOIN integration_scopes sc ON sc.kind = 'skill' AND sc.resource_id = s.id
         WHERE s.state <> 'archived'
           AND (sc.resource_id IS NULL OR sc.all_projects OR $1 = ANY (sc.project_ids))
         ORDER BY (sc.all_projects IS FALSE) DESC, s.category, s.name
         LIMIT 1000",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    let connectors: Vec<(Uuid, String, String, bool, Value, Option<String>, Option<bool>)> = sqlx::query_as(
        "SELECT m.id, m.name, m.transport, m.owner_id IS NULL, m.tools, m.last_error, sc.all_projects
         FROM mcp_servers m
         LEFT JOIN integration_scopes sc ON sc.kind = 'mcp' AND sc.resource_id = m.id
         WHERE m.enabled
           AND (sc.resource_id IS NULL OR sc.all_projects OR $1 = ANY (sc.project_ids))
         ORDER BY (sc.all_projects IS FALSE) DESC, m.name",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let scope = |all: Option<bool>| if all == Some(false) { "project" } else { "all" };
    Ok(Json(json!({
        "skills": skills.into_iter().map(|(id, name, category, description, all)| json!({
            "id": id, "name": name, "category": category, "description": description, "scope": scope(all),
        })).collect::<Vec<_>>(),
        "connectors": connectors.into_iter().map(|(id, name, transport, global, tools, error, all)| json!({
            "id": id, "name": name, "transport": transport, "global": global,
            "tool_count": tools.as_array().map(|t| t.len()).unwrap_or(0),
            "last_error": error, "scope": scope(all),
        })).collect::<Vec<_>>(),
    })))
}
