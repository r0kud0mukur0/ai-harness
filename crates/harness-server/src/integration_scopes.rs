//! Per-account project assignments. Assigning a connector never grants its credentials to project members.
use crate::{
    AppState,
    auth::AuthUser,
    db::{self, Tx},
    error::{ApiError, ApiResult},
};
use axum::{
    Json,
    extract::{Path, State},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Clone, Debug, Serialize, Deserialize, sqlx::FromRow)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    pub all_projects: bool,
    pub project_ids: Vec<Uuid>,
}
impl Default for Scope {
    fn default() -> Self {
        Self {
            all_projects: true,
            project_ids: vec![],
        }
    }
}
impl Scope {
    fn valid(&self) -> bool {
        if self.all_projects {
            self.project_ids.is_empty()
        } else {
            !self.project_ids.is_empty() && self.project_ids.len() <= 200
        }
    }
    fn allows(&self, project: Option<Uuid>) -> bool {
        self.all_projects || project.is_some_and(|id| self.project_ids.contains(&id))
    }
}
fn kind_ok(kind: &str) -> ApiResult<()> {
    if matches!(kind, "skill" | "mcp") {
        Ok(())
    } else {
        Err(ApiError::NotFound)
    }
}
async fn owned(tx: &mut Tx, owner: Uuid, kind: &str, id: Uuid) -> ApiResult<()> {
    kind_ok(kind)?;
    let query = if kind == "skill" {
        "SELECT EXISTS(SELECT 1 FROM skills WHERE id=$1 AND owner_id=$2)"
    } else {
        "SELECT EXISTS(SELECT 1 FROM mcp_servers WHERE id=$1 AND owner_id=$2)"
    };
    if sqlx::query_scalar::<_, bool>(query)
        .bind(id)
        .bind(owner)
        .fetch_one(&mut **tx)
        .await?
    {
        Ok(())
    } else {
        Err(ApiError::NotFound)
    }
}
pub async fn scope(tx: &mut Tx, kind: &str, id: Uuid) -> sqlx::Result<Scope> {
    Ok(sqlx::query_as(
        "SELECT all_projects,project_ids FROM integration_scopes WHERE kind=$1 AND resource_id=$2",
    )
    .bind(kind)
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
    .unwrap_or_default())
}
/// Missing/inaccessible conversations fail closed, even for an all-project assignment.
pub async fn allowed(tx: &mut Tx, kind: &str, id: Uuid, conversation: Uuid) -> sqlx::Result<bool> {
    let project: Option<Uuid> = sqlx::query_scalar(
        "SELECT project_id FROM conversations WHERE id=$1 AND deleted_at IS NULL",
    )
    .bind(conversation)
    .fetch_one(&mut **tx)
    .await?;
    Ok(scope(tx, kind, id).await?.allows(project))
}
pub async fn require(
    st: &AppState,
    owner: Uuid,
    kind: &str,
    id: Uuid,
    conversation: Uuid,
) -> anyhow::Result<()> {
    let mut tx = db::tenant_tx(&st.db, owner).await?;
    let ok = allowed(&mut tx, kind, id, conversation).await?;
    tx.commit().await?;
    anyhow::ensure!(
        ok,
        "This integration is not assigned to this chat's project"
    );
    Ok(())
}
pub async fn get(
    State(st): State<AppState>,
    u: AuthUser,
    Path((kind, id)): Path<(String, Uuid)>,
) -> ApiResult<Json<Scope>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    owned(&mut tx, u.user.id, &kind, id).await?;
    let value = scope(&mut tx, &kind, id).await?;
    tx.commit().await?;
    Ok(Json(value))
}
pub async fn put(
    State(st): State<AppState>,
    u: AuthUser,
    Path((kind, id)): Path<(String, Uuid)>,
    Json(mut value): Json<Scope>,
) -> ApiResult<Json<Scope>> {
    if !value.valid() {
        return Err(ApiError::BadRequest(
            "Choose all projects, or between 1 and 200 projects".into(),
        ));
    }
    value.project_ids.sort_unstable();
    value.project_ids.dedup();
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    owned(&mut tx, u.user.id, &kind, id).await?;
    for project in &value.project_ids {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM projects WHERE id=$1 AND NOT archived)",
        )
        .bind(project)
        .fetch_one(&mut *tx)
        .await?;
        if !exists {
            return Err(ApiError::BadRequest(
                "A selected project is not accessible or is archived".into(),
            ));
        }
    }
    sqlx::query("INSERT INTO integration_scopes(owner_id,kind,resource_id,all_projects,project_ids) VALUES($1,$2,$3,$4,$5) ON CONFLICT(owner_id,kind,resource_id) DO UPDATE SET all_projects=EXCLUDED.all_projects,project_ids=EXCLUDED.project_ids")
        .bind(u.user.id).bind(&kind).bind(id).bind(value.all_projects).bind(&value.project_ids).execute(&mut *tx).await?;
    tx.commit().await?;
    if kind == "mcp" {
        st.sbx.mcp.stop_calls_server(id);
    }
    Ok(Json(value))
}
pub async fn list(State(st): State<AppState>, u: AuthUser) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let rows:Vec<(String,Uuid,bool,Vec<Uuid>)>=sqlx::query_as("SELECT kind,resource_id,all_projects,project_ids FROM integration_scopes ORDER BY kind,resource_id").fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(
        json!({"data":rows.into_iter().map(|(kind,id,all,projects)|json!({"kind":kind,"resource_id":id,"all_projects":all,"project_ids":projects})).collect::<Vec<_>>()}),
    ))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scope_matrix() {
        let a = Uuid::now_v7();
        let b = Uuid::now_v7();
        let c = Uuid::now_v7();
        let all = Scope::default();
        assert!(all.valid());
        assert!(all.allows(None));
        assert!(all.allows(Some(c)));
        let selected = Scope {
            all_projects: false,
            project_ids: vec![a, b],
        };
        assert!(selected.valid());
        assert!(selected.allows(Some(a)));
        assert!(selected.allows(Some(b)));
        assert!(!selected.allows(None));
        assert!(!selected.allows(Some(c)));
        assert!(
            !Scope {
                all_projects: false,
                project_ids: vec![]
            }
            .valid()
        );
        assert!(
            !Scope {
                all_projects: true,
                project_ids: vec![a]
            }
            .valid()
        );
    }
}
