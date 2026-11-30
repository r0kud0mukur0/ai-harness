//! Files and knowledge bases: `/v1/files…` and `/v1/knowledge…`.

use axum::{
    Json,
    body::Body,
    extract::{Multipart, Path, Query, State},
    http::{HeaderValue, StatusCode, header},
    response::Response,
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::FromRow;
use uuid::Uuid;

use crate::{
    AppState,
    auth::AuthUser,
    db::{self, new_id},
    error::{ApiError, ApiResult},
    rag::{self, FILE_COLS, FileInfo, Rag},
};

fn rag(st: &AppState) -> ApiResult<&std::sync::Arc<Rag>> {
    st.rag.as_ref().ok_or_else(|| ApiError::NotFound)
}

// ---------- files ----------

pub async fn upload(State(st): State<AppState>, u: AuthUser, mut mp: Multipart) -> ApiResult<(StatusCode, Json<Value>)> {
    let rag = rag(&st)?.clone();
    let max = rag.cfg.max_upload_bytes;
    let mut file: Option<(String, String, Vec<u8>)> = None;
    let mut knowledge: Option<Uuid> = None;
    while let Some(mut field) = mp.next_field().await.map_err(|e| ApiError::BadRequest(format!("bad multipart body: {e}")))? {
        match field.name().unwrap_or("") {
            "file" => {
                let name = field.file_name().unwrap_or("upload").to_string();
                let mime = field.content_type().unwrap_or("").to_string();
                let mut data = Vec::new();
                while let Some(chunk) = field.chunk().await.map_err(|e| ApiError::BadRequest(format!("upload interrupted: {e}")))? {
                    if chunk.len() > max.saturating_sub(data.len()) {
                        return Err(ApiError::PayloadTooLarge(format!("files are limited to {} MB", max / (1024 * 1024))));
                    }
                    data.extend_from_slice(&chunk);
                }
                file = Some((name, mime, data));
            }
            "knowledge_id" => {
                let v = field.text().await.map_err(|e| ApiError::BadRequest(e.to_string()))?;
                knowledge = Some(v.trim().parse().map_err(|_| ApiError::BadRequest("knowledge_id is not a valid id".into()))?);
            }
            _ => {}
        }
    }
    let (name, mime, data) = file.ok_or_else(|| ApiError::BadRequest("no \"file\" field in the form".into()))?;
    if data.is_empty() {
        return Err(ApiError::BadRequest("the file is empty".into()));
    }
    match rag.save_upload(u.user.id, &name, &mime, data, knowledge).await? {
        Ok(info) => Ok((StatusCode::CREATED, Json(json!(info)))),
        Err(msg) if msg.contains("not found") => Err(ApiError::NotFound),
        Err(msg) if msg.starts_with("file exceeds") => Err(ApiError::PayloadTooLarge(msg)),
        Err(msg) => Err(ApiError::Unsupported(msg)),
    }
}

#[derive(Deserialize)]
pub struct FileList {
    limit: Option<i64>,
    before: Option<DateTime<Utc>>,
    kind: Option<String>,
}

/// The caller's own files, newest first.
pub async fn list(State(st): State<AppState>, u: AuthUser, Query(q): Query<FileList>) -> ApiResult<Json<Value>> {
    rag(&st)?;
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let data: Vec<FileInfo> = sqlx::query_as(&format!(
        "SELECT {FILE_COLS} FROM files WHERE owner_id = $1 AND ($2::timestamptz IS NULL OR created_at < $2)
           AND ($3::text IS NULL OR kind = $3) ORDER BY created_at DESC LIMIT $4"
    ))
    .bind(u.user.id)
    .bind(q.before)
    .bind(q.kind.as_deref())
    .bind(limit)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let next = (data.len() as i64 == limit).then(|| data.last().map(|f| f.created_at)).flatten();
    Ok(Json(json!({ "data": data, "next_before": next })))
}

pub async fn get(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    rag(&st)?;
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let f: FileInfo = sqlx::query_as(&format!("SELECT {FILE_COLS} FROM files WHERE id = $1")).bind(id).fetch_one(&mut *tx).await?;
    let kbs: Vec<Uuid> = sqlx::query_scalar("SELECT kb_id FROM knowledge_files WHERE file_id = $1").bind(id).fetch_all(&mut *tx).await?;
    tx.commit().await?;
    let mut v = json!(f);
    v["knowledge_ids"] = json!(kbs);
    Ok(Json(v))
}

/// Raw bytes (images for display, or the original document). Served as an attachment
/// except for images, with `nosniff`, so a stored HTML file cannot run as a page.
pub async fn content(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Response> {
    let (info, bytes) = rag(&st)?.read_blob(u.user.id, id).await?.ok_or(ApiError::NotFound)?;
    let raster = rag::extract::image_mime(&bytes).filter(|mime| matches!(*mime, "image/png" | "image/jpeg" | "image/gif" | "image/webp"));
    let inline = info.kind == "image" && raster.is_some();
    let ctype = if inline { raster.unwrap() } else { "application/octet-stream" };
    let disp = format!(
        "{}; filename*=UTF-8''{}",
        if inline { "inline" } else { "attachment" },
        urlencode(&info.name)
    );
    let mut resp = Response::new(Body::from(bytes));
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(ctype));
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("sandbox; default-src 'none'; base-uri 'none'; frame-ancestors 'none'"));
    if let Ok(v) = HeaderValue::from_str(&disp) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=3600"));
    Ok(resp)
}

/// Extracted text (documents), for previews and clients.
pub async fn text(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    rag(&st)?;
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let (name, text, status): (String, Option<String>, String) =
        sqlx::query_as("SELECT name, text, status FROM files WHERE id = $1").bind(id).fetch_one(&mut *tx).await?;
    tx.commit().await?;
    let pages: Option<Vec<&str>> = text.as_deref().map(|t| t.split('\u{c}').map(str::trim).collect());
    Ok(Json(json!({ "id": id, "name": name, "status": status, "pages": pages })))
}

pub async fn delete(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    if rag(&st)?.delete_file(u.user.id, id).await? { Ok(StatusCode::NO_CONTENT) } else { Err(ApiError::NotFound) }
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

// ---------- knowledge bases ----------

#[derive(Debug, serde::Serialize, FromRow)]
pub struct Kb {
    id: Uuid,
    owner_id: Uuid,
    owner_name: Option<String>,
    name: String,
    description: String,
    file_count: i64,
    shared_with_me: bool,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

/// Owner names come from `users` (no RLS); everything else is filtered by RLS.
const KB_SELECT: &str = "SELECT k.id, k.owner_id, u.name AS owner_name, k.name, k.description,
       (SELECT count(*) FROM knowledge_files kf WHERE kf.kb_id = k.id) AS file_count,
       (k.owner_id <> rag_uid()) AS shared_with_me, k.created_at, k.updated_at
  FROM knowledge_bases k LEFT JOIN users u ON u.id = k.owner_id";

/// The caller's own access paths to a knowledge base. Never lists other grantees.
/// `grants` and `group_members` carry no RLS; both subqueries filter by the caller.
const KB_ACCESS_SELECT: &str = "SELECT k.id, k.owner_id,
       EXISTS (SELECT 1 FROM kb_shares s WHERE s.kb_id = k.id AND s.grantee_id = $1) AS direct_share,
       ARRAY(SELECT g.id FROM grants g
             WHERE g.resource_type = 'kb' AND g.resource_id = k.id
               AND g.principal_type = 'user' AND g.principal_id = $1) AS direct_grant_ids,
       EXISTS (SELECT 1 FROM grants g JOIN group_members gm ON gm.group_id = g.principal_id
             WHERE g.resource_type = 'kb' AND g.resource_id = k.id
               AND g.principal_type = 'group' AND gm.user_id = $1) AS group_managed
  FROM knowledge_bases k";

fn access_json(owner: bool, direct_share: bool, direct_grant_ids: Vec<Uuid>, group_managed: bool) -> Value {
    json!({
        "owner": owner,
        "direct_share": direct_share,
        "direct_grant_ids": direct_grant_ids,
        "group_managed": group_managed,
        "can_leave": !owner && (direct_share || !direct_grant_ids.is_empty()),
    })
}

fn owner_access() -> Value {
    access_json(true, false, vec![], false)
}

async fn kb_access(tx: &mut db::Tx, me: Uuid, id: Uuid) -> ApiResult<Value> {
    let (_id, owner, direct_share, direct_grant_ids, group_managed): (Uuid, Uuid, bool, Vec<Uuid>, bool) =
        sqlx::query_as(&format!("{KB_ACCESS_SELECT} WHERE k.id = $2"))
            .bind(me)
            .bind(id)
            .fetch_one(&mut **tx)
            .await?;
    Ok(access_json(owner == me, direct_share, direct_grant_ids, group_managed))
}

pub async fn kb_list(State(st): State<AppState>, u: AuthUser) -> ApiResult<Json<Value>> {
    rag(&st)?;
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let data: Vec<Kb> = sqlx::query_as(&format!("{KB_SELECT} ORDER BY shared_with_me, k.updated_at DESC")).fetch_all(&mut *tx).await?;
    let access: Vec<(Uuid, Uuid, bool, Vec<Uuid>, bool)> = sqlx::query_as(KB_ACCESS_SELECT).bind(u.user.id).fetch_all(&mut *tx).await?;
    tx.commit().await?;
    let access: std::collections::HashMap<Uuid, (Uuid, bool, Vec<Uuid>, bool)> =
        access.into_iter().map(|(id, owner, share, grants, group)| (id, (owner, share, grants, group))).collect();
    let data: Vec<Value> = data
        .into_iter()
        .map(|kb| {
            let (owner, direct_share, direct_grant_ids, group_managed) =
                access.get(&kb.id).cloned().unwrap_or((kb.owner_id, false, vec![], false));
            let mut v = json!(kb);
            v["access"] = access_json(owner == u.user.id, direct_share, direct_grant_ids, group_managed);
            v
        })
        .collect();
    Ok(Json(json!({ "data": data })))
}

#[derive(Deserialize)]
pub struct KbBody {
    name: Option<String>,
    description: Option<String>,
}

pub async fn kb_create(State(st): State<AppState>, u: AuthUser, Json(b): Json<KbBody>) -> ApiResult<(StatusCode, Json<Value>)> {
    rag(&st)?;
    let name = b.name.as_deref().map(str::trim).filter(|n| !n.is_empty()).ok_or_else(|| ApiError::BadRequest("name is required".into()))?;
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let id = new_id();
    sqlx::query("INSERT INTO knowledge_bases (id, owner_id, name, description) VALUES ($1, $2, $3, $4)")
        .bind(id)
        .bind(u.user.id)
        .bind(clip(name, 200))
        .bind(clip(b.description.as_deref().unwrap_or(""), 2000))
        .execute(&mut *tx)
        .await?;
    let kb: Kb = sqlx::query_as(&format!("{KB_SELECT} WHERE k.id = $1")).bind(id).fetch_one(&mut *tx).await?;
    tx.commit().await?;
    let mut v = json!(kb);
    v["access"] = owner_access();
    Ok((StatusCode::CREATED, Json(v)))
}

pub async fn kb_get(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    rag(&st)?;
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let kb: Kb = sqlx::query_as(&format!("{KB_SELECT} WHERE k.id = $1")).bind(id).fetch_one(&mut *tx).await?;
    let files: Vec<FileInfo> = sqlx::query_as(&format!(
        "SELECT {FILE_COLS} FROM files WHERE id IN (SELECT file_id FROM knowledge_files WHERE kb_id = $1) ORDER BY name"
    ))
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    // Only the owner sees who it is shared with (grantees see just their own row).
    let shares: Vec<(Uuid, String, String, DateTime<Utc>)> = if kb.shared_with_me {
        vec![]
    } else {
        sqlx::query_as(
            "SELECT s.grantee_id, u.email, u.name, s.created_at FROM kb_shares s JOIN users u ON u.id = s.grantee_id
             WHERE s.kb_id = $1 ORDER BY s.created_at",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?
    };
    let access = kb_access(&mut tx, u.user.id, id).await?;
    tx.commit().await?;
    let shares: Vec<Value> =
        shares.into_iter().map(|(id, email, name, at)| json!({ "user_id": id, "email": email, "name": name, "created_at": at })).collect();
    let mut knowledge = json!(kb);
    knowledge["access"] = access;
    Ok(Json(json!({ "knowledge": knowledge, "files": files, "shares": shares })))
}

pub async fn kb_patch(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>, Json(b): Json<KbBody>) -> ApiResult<Json<Value>> {
    rag(&st)?;
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    owned(&mut tx, id, u.user.id).await?;
    let name = b.name.as_deref().map(str::trim).filter(|n| !n.is_empty()).map(|n| clip(n, 200));
    sqlx::query("UPDATE knowledge_bases SET name = COALESCE($2, name), description = COALESCE($3, description), updated_at = now() WHERE id = $1")
        .bind(id)
        .bind(name)
        .bind(b.description.as_deref().map(|d| clip(d, 2000)))
        .execute(&mut *tx)
        .await?;
    let kb: Kb = sqlx::query_as(&format!("{KB_SELECT} WHERE k.id = $1")).bind(id).fetch_one(&mut *tx).await?;
    tx.commit().await?;
    let mut v = json!(kb);
    v["access"] = owner_access();
    Ok(Json(v))
}

#[derive(Deserialize, Default)]
pub struct KbDelete {
    /// Also delete the files that are in no other knowledge base.
    #[serde(default)]
    delete_files: bool,
}

pub async fn kb_delete(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>, Query(q): Query<KbDelete>) -> ApiResult<StatusCode> {
    let rag = rag(&st)?;
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    owned(&mut tx, id, u.user.id).await?;
    let orphans: Vec<Uuid> = if q.delete_files {
        sqlx::query_scalar(
            "SELECT file_id FROM knowledge_files kf WHERE kb_id = $1
               AND NOT EXISTS (SELECT 1 FROM knowledge_files o WHERE o.file_id = kf.file_id AND o.kb_id <> $1)",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?
    } else {
        vec![]
    };
    sqlx::query("DELETE FROM knowledge_bases WHERE id = $1").bind(id).execute(&mut *tx).await?;
    tx.commit().await?;
    for f in orphans {
        rag.delete_file(u.user.id, f).await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct AddFile {
    file_id: Uuid,
}

pub async fn kb_add_file(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>, Json(b): Json<AddFile>) -> ApiResult<StatusCode> {
    rag(&st)?;
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    owned(&mut tx, id, u.user.id).await?;
    // Only your own files go into your knowledge bases.
    let mine: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM files WHERE id = $1 AND owner_id = $2)")
        .bind(b.file_id)
        .bind(u.user.id)
        .fetch_one(&mut *tx)
        .await?;
    if !mine {
        return Err(ApiError::NotFound);
    }
    rag::add_to_kb(&mut tx, id, b.file_id, u.user.id).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn kb_remove_file(State(st): State<AppState>, u: AuthUser, Path((id, file)): Path<(Uuid, Uuid)>) -> ApiResult<StatusCode> {
    rag(&st)?;
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    owned(&mut tx, id, u.user.id).await?;
    let r = sqlx::query("DELETE FROM knowledge_files WHERE kb_id = $1 AND file_id = $2").bind(id).bind(file).execute(&mut *tx).await?;
    tx.commit().await?;
    if r.rows_affected() == 0 { Err(ApiError::NotFound) } else { Ok(StatusCode::NO_CONTENT) }
}

#[derive(Deserialize)]
pub struct Share {
    email: String,
}

pub async fn kb_share(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>, Json(b): Json<Share>) -> ApiResult<(StatusCode, Json<Value>)> {
    rag(&st)?;
    let email = b.email.trim().to_lowercase();
    let grantee: Option<(Uuid, String)> = sqlx::query_as("SELECT id, name FROM users WHERE email = $1 AND NOT disabled AND role <> 'pending'")
        .bind(&email)
        .fetch_optional(&st.db)
        .await?;
    let (gid, gname) = grantee.ok_or_else(|| ApiError::BadRequest("no Harness user has that email".into()))?;
    if gid == u.user.id {
        return Err(ApiError::BadRequest("you already own this knowledge base".into()));
    }
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    owned(&mut tx, id, u.user.id).await?;
    sqlx::query("INSERT INTO kb_shares (kb_id, owner_id, grantee_id) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING")
        .bind(id)
        .bind(u.user.id)
        .bind(gid)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(json!({ "user_id": gid, "email": email, "name": gname }))))
}

/// The owner removes a grantee, or a grantee leaves (user_id = themselves).
pub async fn kb_unshare(State(st): State<AppState>, u: AuthUser, Path((id, user)): Path<(Uuid, Uuid)>) -> ApiResult<StatusCode> {
    rag(&st)?;
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    if user != u.user.id {
        owned(&mut tx, id, u.user.id).await?;
    }
    // RLS: the owner may delete any share of their base, a grantee only their own.
    let r = sqlx::query("DELETE FROM kb_shares WHERE kb_id = $1 AND grantee_id = $2").bind(id).bind(user).execute(&mut *tx).await?;
    tx.commit().await?;
    if r.rows_affected() == 0 { Err(ApiError::NotFound) } else { Ok(StatusCode::NO_CONTENT) }
}

/// A recipient removes only their own direct access (legacy share and direct user
/// grants). Group grants are left alone: leaving a group is an admin action, and
/// mixed access truthfully reports that group access remains.
pub async fn kb_leave_access(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    rag(&st)?;
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    // RLS hides bases the caller cannot read; a missing row is 404.
    let visible: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM knowledge_bases WHERE id = $1)")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    if !visible {
        return Err(ApiError::NotFound);
    }
    let share = sqlx::query("DELETE FROM kb_shares WHERE kb_id = $1 AND grantee_id = $2")
        .bind(id)
        .bind(u.user.id)
        .execute(&mut *tx)
        .await?;
    // `grants` has no RLS; the principal filter is the caller's own direct grants only.
    let grants = sqlx::query(
        "DELETE FROM grants WHERE resource_type = 'kb' AND resource_id = $1
           AND principal_type = 'user' AND principal_id = $2",
    )
    .bind(id)
    .bind(u.user.id)
    .execute(&mut *tx)
    .await?;
    let group_managed: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM grants g JOIN group_members gm ON gm.group_id = g.principal_id
                        WHERE g.resource_type = 'kb' AND g.resource_id = $1
                          AND g.principal_type = 'group' AND gm.user_id = $2)",
    )
    .bind(id)
    .bind(u.user.id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    let removed = share.rows_affected() + grants.rows_affected();
    if removed == 0 && !group_managed {
        return Err(ApiError::NotFound);
    }
    Ok(Json(json!({ "removed": removed, "group_managed": group_managed })))
}

#[derive(Deserialize)]
pub struct SearchBody {
    query: String,
    limit: Option<i64>,
}

/// Hybrid search inside one knowledge base (also for checking retrieval quality).
pub async fn kb_search(State(st): State<AppState>, u: AuthUser, Path(id): Path<Uuid>, Json(b): Json<SearchBody>) -> ApiResult<Json<Value>> {
    let rag = rag(&st)?;
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let files: Vec<Uuid> = sqlx::query_scalar("SELECT file_id FROM knowledge_files WHERE kb_id = $1").bind(id).fetch_all(&mut *tx).await?;
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM knowledge_bases WHERE id = $1)").bind(id).fetch_one(&mut *tx).await?;
    tx.commit().await?;
    if !exists {
        return Err(ApiError::NotFound);
    }
    let hits = rag.search(u.user.id, &files, &b.query, b.limit.unwrap_or(8).clamp(1, 50)).await?;
    let data: Vec<Value> = hits
        .into_iter()
        .map(|h| json!({ "file_id": h.file_id, "file_name": h.file_name, "page": h.page, "chunk": h.idx, "content": h.content, "score": h.score }))
        .collect();
    Ok(Json(json!({ "data": data })))
}

async fn owned(tx: &mut db::Tx, kb: Uuid, me: Uuid) -> ApiResult<()> {
    // Grantees can see the row but not change it; make that a 403 rather than a silent no-op.
    let owner: Option<Uuid> = sqlx::query_scalar("SELECT owner_id FROM knowledge_bases WHERE id = $1").bind(kb).fetch_optional(&mut **tx).await?;
    match owner {
        None => Err(ApiError::NotFound),
        Some(o) if o != me => Err(ApiError::Forbidden("this knowledge base is shared with you read-only".into())),
        Some(_) => Ok(()),
    }
}

fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}
