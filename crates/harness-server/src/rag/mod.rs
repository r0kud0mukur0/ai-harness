//! Files, knowledge bases and retrieval-augmented chat.
//!
//! * Uploads are stored on disk at `<data dir>/files/<owner>/<file id>` and
//!   described by a `files` row. Documents are extracted, chunked and embedded
//!   in a background task (`processing` → `ready` | `failed`).
//! * Retrieval is hybrid: pgvector cosine distance and Postgres full-text
//!   (`simple` configuration, so Arabic and code tokens work), merged by
//!   reciprocal rank fusion in one SQL statement.
//! * A chat message can carry files and knowledge bases. Before the first
//!   engine call the run injects either the whole text (small attachments) or
//!   the best chunks, numbered so the model cites them as `[1]`, `[2]`; the
//!   same numbers come back as the reply's `sources`.
//! * `kb_search` and `read_document` give the agent loop the same data.
//!
//! Every query runs in a tenant transaction; RLS decides what a user can see
//! (their own rows plus knowledge bases shared with them, read-only).

pub mod embed;
pub mod extract;

use std::{path::PathBuf, sync::{Arc, atomic::{AtomicBool, Ordering}}, time::Duration};

use anyhow::{Context, anyhow, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Digest;
use sqlx::{FromRow, PgPool};
use uuid::Uuid;
use tokio::{io::AsyncReadExt, sync::Notify};

use crate::{
    db::{self, Tx, new_id},
    engine::ChatMessage,
};

pub use embed::Embedder;

#[derive(Clone, Debug)]
pub struct RagConfig {
    pub data_dir: PathBuf,
    pub max_upload_bytes: usize,
    /// Chunks injected per message when attachments are too large to inline.
    pub top_k: i64,
    /// Attachments whose extracted text totals at most this many characters are inlined whole.
    pub full_context_chars: usize,
    pub chunk_chars: usize,
    pub chunk_overlap: usize,
}

impl RagConfig {
    /// `HARNESS_DATA_DIR` (default `./data`), `HARNESS_MAX_UPLOAD_MB` (25),
    /// `HARNESS_RAG_TOP_K` (8), `HARNESS_RAG_FULL_CONTEXT_CHARS` (24000).
    pub fn from_env() -> anyhow::Result<Self> {
        let num = |k: &str, d: usize| -> anyhow::Result<usize> {
            match std::env::var(k).ok().filter(|v| !v.trim().is_empty()) {
                Some(v) => v.trim().parse().with_context(|| format!("{k} must be a number")),
                None => Ok(d),
            }
        };
        Ok(Self {
            data_dir: std::env::var("HARNESS_DATA_DIR").ok().filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| "data".into()),
            max_upload_bytes: num("HARNESS_MAX_UPLOAD_MB", 25)?.checked_mul(1024 * 1024).filter(|n| *n > 0 && *n <= usize::MAX - 1024 * 1024).context("HARNESS_MAX_UPLOAD_MB is out of range")?,
            top_k: num("HARNESS_RAG_TOP_K", 8)? as i64,
            full_context_chars: num("HARNESS_RAG_FULL_CONTEXT_CHARS", 24_000)?,
            chunk_chars: 1200,
            chunk_overlap: 200,
        })
    }
}

pub struct Rag {
    pub cfg: RagConfig,
    pub embedder: Embedder,
    db: PgPool,
    worker_started: AtomicBool,
    work_available: Arc<Notify>,
}

/// One row of `files` as the API shows it.
#[derive(Debug, Clone, Serialize, FromRow)]
pub struct FileInfo {
    pub id: Uuid,
    pub owner_id: Uuid,
    pub name: String,
    pub mime: String,
    pub size_bytes: i64,
    pub kind: String,
    pub status: String,
    pub error: Option<String>,
    pub pages: Option<i32>,
    pub chars: Option<i32>,
    pub created_at: DateTime<Utc>,
}

pub const FILE_COLS: &str =
    "id, owner_id, name, mime, size_bytes, kind, status, error, pages, length(text)::int AS chars, created_at";

/// A file or knowledge base attached to a message.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Attachment {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// What a run may read: the attachments of its branch.
#[derive(Debug, Clone, Default)]
pub struct Scope {
    pub files: Vec<Uuid>,
    pub knowledge: Vec<Uuid>,
    /// Citation numbers handed out in this run, shared by retrieval and the
    /// tools so the same excerpt keeps one number and numbers never collide.
    cites: Arc<std::sync::Mutex<Vec<String>>>,
}

impl Scope {
    pub fn new(files: Vec<Uuid>, knowledge: Vec<Uuid>) -> Self {
        Self { files, knowledge, ..Self::default() }
    }

    /// The citation number for an excerpt, and whether it is new in this run.
    pub fn cite(&self, file_id: Uuid, page: Option<i32>, part: Option<i64>) -> (usize, bool) {
        let key = format!("{file_id}:{page:?}:{part:?}");
        let mut cites = self.cites.lock().unwrap_or_else(|e| e.into_inner());
        match cites.iter().position(|k| *k == key) {
            Some(i) => (i + 1, false),
            None => {
                cites.push(key);
                (cites.len(), true)
            }
        }
    }

    pub fn from_attachments<'a>(atts: impl IntoIterator<Item = &'a Attachment>) -> Self {
        let mut s = Scope::default();
        for a in atts {
            let list = if a.kind == "knowledge" { &mut s.knowledge } else { &mut s.files };
            if !list.contains(&a.id) {
                list.push(a.id);
            }
        }
        s
    }
    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.knowledge.is_empty()
    }
}

#[derive(Debug, Clone, FromRow)]
pub struct Hit {
    pub file_id: Uuid,
    pub file_name: String,
    pub page: Option<i32>,
    pub idx: i32,
    pub content: String,
    pub score: f64,
}

#[derive(Default)]
pub struct Augmentation {
    pub sources: Vec<Value>,
    /// Includes filename, image and failure notes even when there are no citations.
    pub injected: bool,
    pub private: bool,
}

impl Rag {
    pub fn new(cfg: RagConfig, embedder: Embedder, db: PgPool) -> Arc<Self> {
        Arc::new(Self { cfg, embedder, db, worker_started: AtomicBool::new(false), work_available: Arc::new(Notify::new()) })
    }

    /// From the environment. `HARNESS_RAG=0` turns files and retrieval off;
    /// `HARNESS_EMBEDDER=hashing` swaps the model for a test embedding.
    pub fn from_env(db: PgPool) -> anyhow::Result<Option<Arc<Self>>> {
        if std::env::var("HARNESS_RAG").as_deref() == Ok("0") {
            return Ok(None);
        }
        let cfg = RagConfig::from_env()?;
        std::fs::create_dir_all(cfg.data_dir.join("files"))
            .with_context(|| format!("creating {}", cfg.data_dir.join("files").display()))?;
        let embedder = match std::env::var("HARNESS_EMBEDDER").as_deref() {
            Ok("hashing") => Embedder::hashing(),
            _ => Embedder::bert(cfg.data_dir.join("models").join("multilingual-e5-small")),
        };
        Ok(Some(Self::new(cfg, embedder, db)))
    }

    fn blob_path(&self, owner: Uuid, id: Uuid) -> PathBuf {
        self.cfg.data_dir.join("files").join(owner.to_string()).join(id.to_string())
    }

    pub fn user_dir(&self, owner: Uuid) -> PathBuf {
        self.cfg.data_dir.join("files").join(owner.to_string())
    }

    // ---------- uploads ----------

    /// Store an upload and start ingesting it. Optionally add it to one of the caller's knowledge bases.
    pub async fn save_upload(
        self: &Arc<Self>,
        owner: Uuid,
        name: &str,
        mime: &str,
        bytes: Vec<u8>,
        knowledge: Option<Uuid>,
    ) -> anyhow::Result<Result<FileInfo, String>> {
        if bytes.len() > self.cfg.max_upload_bytes {
            return Ok(Err(format!("file exceeds the {} byte upload limit", self.cfg.max_upload_bytes)));
        }
        if bytes.is_empty() { return Ok(Err("the file is empty".into())); }
        let name = sanitize_name(name);
        let format = match extract::detect(&name, mime, &bytes[..bytes.len().min(4096)]) {
            Ok(f) => f,
            Err(e) => return Ok(Err(e.to_string())),
        };
        let mime = if format == extract::Format::Image {
            extract::image_mime(&bytes).expect("detected image has a canonical type").to_string()
        } else if mime.is_empty() || mime == "application/octet-stream" { guess_mime(&name, format) } else { mime.to_string() };
        let id = new_id();
        let path = self.blob_path(owner, id);
        tokio::fs::create_dir_all(path.parent().unwrap()).await?;
        tokio::fs::write(&path, &bytes).await.with_context(|| format!("writing {}", path.display()))?;
        let sha = hex::encode(sha2::Sha256::digest(&bytes));
        let status = if format == extract::Format::Image { "ready" } else { "processing" };

        let mut tx = db::tenant_tx(&self.db, owner).await?;
        if let Some(kb) = knowledge {
            if !owns_kb(&mut tx, kb, owner).await? {
                let _ = tokio::fs::remove_file(&path).await;
                return Ok(Err("knowledge base not found".into()));
            }
        }
        let info: FileInfo = sqlx::query_as(&format!(
            "INSERT INTO files (id, owner_id, name, mime, size_bytes, sha256, kind, status) VALUES ($1,$2,$3,$4,$5,$6,$7,$8)
             RETURNING {FILE_COLS}"
        ))
        .bind(id)
        .bind(owner)
        .bind(&name)
        .bind(&mime)
        .bind(bytes.len() as i64)
        .bind(&sha)
        .bind(format.kind())
        .bind(status)
        .fetch_one(&mut *tx)
        .await?;
        if let Some(kb) = knowledge {
            add_to_kb(&mut tx, kb, id, owner).await?;
        }
        tx.commit().await?;
        if status == "processing" {
            self.start_worker();
            self.work_available.notify_one();
        }
        Ok(Ok(info))
    }

    /// Extract, chunk and embed one file; records `ready` or `failed`.
    async fn ingest(&self, owner: Uuid, id: Uuid, name: &str, mime: &str) -> bool {
        let t0 = std::time::Instant::now();
        let r = self.ingest_inner(owner, id, name, mime).await;
        let (status, err) = match &r {
            Ok(n) => {
                tracing::info!(file = %id, chunks = n, secs = t0.elapsed().as_secs_f64(), "file ingested");
                ("ready", None)
            }
            Err(e) => {
                tracing::warn!(file = %id, error = format!("{e:#}"), "file ingestion failed");
                ("failed", Some(format!("{e:#}")))
            }
        };
        let saved = async {
            let mut tx = db::tenant_tx(&self.db, owner).await?;
            sqlx::query("UPDATE files SET status = $2, error = $3 WHERE id = $1").bind(id).bind(status).bind(err).execute(&mut *tx).await?;
            tx.commit().await
        }
        .await;
        if let Err(e) = &saved {
            tracing::error!(file = %id, error = ?e, "saving ingestion status failed");
        }
        saved.is_ok()
    }

    async fn ingest_inner(&self, owner: Uuid, id: Uuid, name: &str, mime: &str) -> anyhow::Result<usize> {
        let bytes = self.read_stored_blob(owner, id).await?;
        let format = extract::detect(name, mime, &bytes[..bytes.len().min(4096)])?;
        let pages = tokio::task::spawn_blocking(move || extract::extract(format, &bytes)).await??;
        let text = pages.join("\n\u{c}\n");
        if text.trim().is_empty() {
            bail!("no text found in this file (a scanned PDF needs OCR, which Harness does not do yet)");
        }
        let pieces = extract::chunk(&pages, self.cfg.chunk_chars, self.cfg.chunk_overlap)?;
        let mut vectors = Vec::with_capacity(pieces.len());
        for batch in pieces.chunks(64) {
            vectors.extend(self.embedder.passages(batch.iter().map(|p| p.text.clone()).collect()).await?);
        }
        let mut tx = db::tenant_tx(&self.db, owner).await?;
        sqlx::query("DELETE FROM chunks WHERE file_id = $1").bind(id).execute(&mut *tx).await?;
        for (i, (p, v)) in pieces.iter().zip(&vectors).enumerate() {
            sqlx::query("INSERT INTO chunks (id, owner_id, file_id, idx, page, content, embedding) VALUES ($1,$2,$3,$4,$5,$6,$7::vector)")
                .bind(new_id())
                .bind(owner)
                .bind(id)
                .bind(i as i32)
                .bind(p.page)
                .bind(&p.text)
                .bind(embed::to_pgvector(v))
                .execute(&mut *tx)
                .await?;
        }
        let page_count = (pages.len() > 1).then_some(pages.len() as i32);
        sqlx::query("UPDATE files SET text = $2, pages = $3 WHERE id = $1").bind(id).bind(&text).bind(page_count).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(pieces.len())
    }

    async fn next_pending(&self) -> anyhow::Result<Option<(Uuid, Uuid, String, String)>> {
        let mut tx = db::system_tx(&self.db).await?;
        let row = sqlx::query_as("SELECT id, owner_id, name, mime FROM files WHERE status = 'processing' ORDER BY created_at, id LIMIT 1")
            .fetch_optional(&mut *tx).await?;
        tx.commit().await?;
        Ok(row)
    }

    fn start_worker(self: &Arc<Self>) {
        if self.worker_started.swap(true, Ordering::AcqRel) { return; }
        let weak = Arc::downgrade(self);
        let available = self.work_available.clone();
        tokio::spawn(async move {
            while let Some(this) = weak.upgrade() {
                match this.next_pending().await {
                    Ok(Some((id, owner, name, mime))) => {
                        if this.ingest(owner, id, &name, &mime).await { continue; }
                    }
                    Ok(None) => {}
                    Err(error) => tracing::warn!(%error, "reading the document ingestion queue failed"),
                }
                drop(this);
                tokio::select! {
                    _ = available.notified() => {},
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {},
                }
            }
        });
    }

    /// Startup and retry use durable processing rows; one worker reads one blob at a time.
    pub async fn resume_pending(self: &Arc<Self>) -> anyhow::Result<()> {
        self.next_pending().await?;
        self.start_worker();
        self.work_available.notify_one();
        Ok(())
    }

    async fn read_stored_blob(&self, owner: Uuid, id: Uuid) -> anyhow::Result<Vec<u8>> {
        let file = tokio::fs::File::open(self.blob_path(owner, id)).await.context("reading the stored file")?;
        let mut bytes = Vec::new();
        file.take(self.cfg.max_upload_bytes as u64 + 1).read_to_end(&mut bytes).await?;
        if bytes.len() > self.cfg.max_upload_bytes {
            bail!("stored file exceeds the {} byte upload limit", self.cfg.max_upload_bytes);
        }
        Ok(bytes)
    }

    pub async fn delete_file(&self, owner: Uuid, id: Uuid) -> anyhow::Result<bool> {
        let mut tx = db::tenant_tx(&self.db, owner).await?;
        let gone = sqlx::query("DELETE FROM files WHERE id = $1 AND owner_id = $2").bind(id).bind(owner).execute(&mut *tx).await?;
        tx.commit().await?;
        if gone.rows_affected() == 0 {
            return Ok(false);
        }
        let _ = tokio::fs::remove_file(self.blob_path(owner, id)).await;
        Ok(true)
    }

    /// Raw bytes of a file the caller can see (own, or in a knowledge base shared with them).
    pub async fn read_blob(&self, viewer: Uuid, id: Uuid) -> anyhow::Result<Option<(FileInfo, Vec<u8>)>> {
        let mut tx = db::tenant_tx(&self.db, viewer).await?;
        let info: Option<FileInfo> =
            sqlx::query_as(&format!("SELECT {FILE_COLS} FROM files WHERE id = $1")).bind(id).fetch_optional(&mut *tx).await?;
        tx.commit().await?;
        let Some(info) = info else { return Ok(None) };
        let bytes = self.read_stored_blob(info.owner_id, id).await?;
        Ok(Some((info, bytes)))
    }

    // ---------- retrieval ----------

    /// Document file ids reachable from `scope` (attached files plus the files of attached knowledge bases).
    async fn scope_files(&self, tx: &mut Tx, scope: &Scope) -> sqlx::Result<Vec<FileInfo>> {
        sqlx::query_as(&format!(
            "SELECT {FILE_COLS} FROM files WHERE id = ANY($1)
                OR id IN (SELECT file_id FROM knowledge_files WHERE kb_id = ANY($2))
             ORDER BY created_at"
        ))
        .bind(&scope.files)
        .bind(&scope.knowledge)
        .fetch_all(&mut **tx)
        .await
    }

    /// Hybrid search over `file_ids` (RLS still applies), best first.
    pub async fn search(&self, viewer: Uuid, file_ids: &[Uuid], query: &str, k: i64) -> anyhow::Result<Vec<Hit>> {
        if file_ids.is_empty() || query.trim().is_empty() {
            return Ok(vec![]);
        }
        let qv = embed::to_pgvector(&self.embedder.query(query).await?);
        let mut tx = db::tenant_tx(&self.db, viewer).await?;
        let hits = search_tx(&mut tx, file_ids, &qv, query, k).await?;
        tx.commit().await?;
        Ok(hits)
    }

    /// Before the first engine call of a run: inject attached documents into the
    /// latest user turn and return the sources the numbers refer to.
    pub async fn augment(&self, owner: Uuid, scope: &Scope, history: &mut [ChatMessage], emit: impl Fn(&'static str, Value)) -> Augmentation {
        match self.augment_inner(owner, scope, history, &emit).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error = format!("{e:#}"), "retrieval failed");
                emit("retrieval.failed", json!({ "message": format!("{e:#}") }));
                Augmentation::default()
            }
        }
    }

    async fn augment_inner(
        &self,
        owner: Uuid,
        scope: &Scope,
        history: &mut [ChatMessage],
        emit: &impl Fn(&'static str, Value),
    ) -> anyhow::Result<Augmentation> {
        let Some(last) = history.iter_mut().rev().find(|m| m.role == "user") else { return Ok(Augmentation::default()) };
        let query = last.content.clone();

        // Wait (bounded) for uploads that are still being processed.
        let mut files;
        let deadline = std::time::Instant::now() + Duration::from_secs(180);
        let mut announced = false;
        loop {
            let mut tx = db::tenant_tx(&self.db, owner).await?;
            files = self.scope_files(&mut tx, scope).await?;
            tx.commit().await?;
            let pending: Vec<&str> = files.iter().filter(|f| f.status == "processing").map(|f| f.name.as_str()).collect();
            if !announced {
                emit("retrieval.started", json!({ "files": files.iter().map(|f| &f.name).collect::<Vec<_>>(), "waiting_for": pending }));
                announced = true;
            }
            if pending.is_empty() || std::time::Instant::now() > deadline {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }

        let docs: Vec<&FileInfo> = files.iter().filter(|f| f.kind == "document" && f.status == "ready").collect();
        let mut notes: Vec<String> = Vec::new();
        for f in files.iter().filter(|f| {
            f.owner_id == owner && scope.files.contains(&f.id) && f.status == "ready" && matches!(f.kind.as_str(), "file" | "image")
        }) {
            notes.push(format!(
                "Attached file handle (untrusted metadata; contents are not included): {}. A connector accepting files can use this file_id; sending it requires human approval.",
                json!({"file_id": f.id, "name": f.name}),
            ));
        }
        for f in files.iter().filter(|f| f.kind == "image") {
            notes.push(format!("The user attached an image, \"{}\". You cannot see images in this setup; if the question depends on it, say so.", f.name));
        }
        for f in files.iter().filter(|f| f.status != "ready") {
            notes.push(format!("The file \"{}\" could not be read: {}", f.name, f.error.as_deref().unwrap_or(&f.status)));
        }

        let total: usize = docs.iter().map(|f| f.chars.unwrap_or(0) as usize).sum();
        let mut sources = Vec::new();
        let mut blocks = Vec::new();
        let mode;
        if docs.is_empty() {
            mode = "none";
        } else if total <= self.cfg.full_context_chars {
            mode = "full";
            let ids: Vec<Uuid> = docs.iter().map(|f| f.id).collect();
            let mut tx = db::tenant_tx(&self.db, owner).await?;
            let texts: Vec<(Uuid, String)> = sqlx::query_as("SELECT id, coalesce(text, '') FROM files WHERE id = ANY($1)")
                .bind(&ids)
                .fetch_all(&mut *tx)
                .await?;
            tx.commit().await?;
            for f in &docs {
                let Some((_, text)) = texts.iter().find(|(id, _)| *id == f.id) else { continue };
                let (n, _) = scope.cite(f.id, None, None);
                blocks.push(format!("[{n}] {} (file id {})\n{}", f.name, f.id, text.replace('\u{c}', "")));
                sources.push(file_source(n, f, None, text));
            }
        } else {
            mode = "search";
            let ids: Vec<Uuid> = docs.iter().map(|f| f.id).collect();
            for h in self.search(owner, &ids, &query, self.cfg.top_k).await? {
                let (n, _) = scope.cite(h.file_id, h.page, Some(h.idx as i64));
                let page = h.page.map(|p| format!(", page {p}")).unwrap_or_default();
                blocks.push(format!("[{n}] {}{page} (file id {})\n{}", h.file_name, h.file_id, h.content));
                sources.push(json!({
                    "kind": "file", "n": n, "title": source_title(&h.file_name, h.page), "file_id": h.file_id,
                    "page": h.page, "chunk": h.idx, "snippet": snippet(&h.content), "score": h.score,
                }));
            }
        }
        emit("retrieval.completed", json!({ "mode": mode, "sources": sources }));

        if blocks.is_empty() && notes.is_empty() {
            return Ok(Augmentation { sources, ..Default::default() });
        }
        let mut ctx = String::new();
        if !blocks.is_empty() {
            ctx.push_str(
                "<documents>\nThe user attached documents. Excerpts are numbered. Answer from them when they are relevant and \
                 cite the numbers inline like [1] or [2][3]. If they do not contain the answer, say so instead of guessing.",
            );
            if mode == "search" {
                ctx.push_str(" These are the most relevant excerpts, not the whole documents; the kb_search and read_document tools can look further.");
            }
            ctx.push_str("\n\n");
            ctx.push_str(&blocks.join("\n\n"));
            ctx.push_str("\n</documents>\n\n");
        }
        for n in &notes {
            ctx.push_str(&format!("({n})\n"));
        }
        let private = crate::learning::privacy::has_private_boundary(&ctx);
        last.content = format!("{ctx}\n{query}");
        Ok(Augmentation { sources, injected: true, private })
    }

    /// Whether the user can see any knowledge base (offer kb_search even without attachments).
    pub async fn has_knowledge(&self, viewer: Uuid) -> bool {
        async {
            let mut tx = db::tenant_tx(&self.db, viewer).await?;
            let n: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM knowledge_bases)").fetch_one(&mut *tx).await?;
            tx.commit().await?;
            anyhow::Ok(n)
        }
        .await
        .unwrap_or(false)
    }

    // ---------- agent tools ----------

    pub fn tool_definitions() -> Vec<Value> {
        vec![
            json!({ "type": "function", "function": {
                "name": "kb_search",
                "description": "Search the user's documents: files attached to this chat and the knowledge bases they own or that were shared with them. \
                                Returns numbered excerpts with file ids; cite them like [1]. Use read_document to read more of a file.",
                "parameters": { "type": "object", "properties": {
                    "query": { "type": "string", "description": "What to look for (any language)" },
                    "knowledge_id": { "type": "string", "description": "Optional: search only this knowledge base" }
                }, "required": ["query"] } } }),
            json!({ "type": "function", "function": {
                "name": "read_document",
                "description": "Read the extracted text of one of the user's documents by file id (from kb_search or the attached documents). \
                                Long files come back in parts: pass page (PDF page number) or offset (character offset) to continue.",
                "parameters": { "type": "object", "properties": {
                    "file_id": { "type": "string" },
                    "page": { "type": "integer" },
                    "offset": { "type": "integer" }
                }, "required": ["file_id"] } } }),
        ]
    }

    pub fn is_tool(name: &str) -> bool {
        matches!(name, "kb_search" | "read_document")
    }

    pub async fn run_tool(&self, owner: Uuid, scope: &Scope, name: &str, args: &Value) -> anyhow::Result<(String, Vec<Value>)> {
        match name {
            "kb_search" => {
                let query = args["query"].as_str().map(str::trim).filter(|q| !q.is_empty()).context("missing argument \"query\"")?;
                let mut tx = db::tenant_tx(&self.db, owner).await?;
                let ids: Vec<Uuid> = match args["knowledge_id"].as_str().filter(|s| !s.is_empty()) {
                    Some(kb) => {
                        let kb: Uuid = kb.parse().context("knowledge_id is not a valid id")?;
                        sqlx::query_scalar("SELECT file_id FROM knowledge_files WHERE kb_id = $1").bind(kb).fetch_all(&mut *tx).await?
                    }
                    None => sqlx::query_scalar(
                        "SELECT id FROM files WHERE kind = 'document' AND (id = ANY($1)
                            OR id IN (SELECT file_id FROM knowledge_files WHERE kb_id = ANY($2) OR kb_id IN (SELECT id FROM knowledge_bases)))",
                    )
                    .bind(&scope.files)
                    .bind(&scope.knowledge)
                    .fetch_all(&mut *tx)
                    .await?,
                };
                tx.commit().await?;
                if ids.is_empty() {
                    return Ok(("No documents are available to search.".into(), vec![]));
                }
                let hits = self.search(owner, &ids, query, self.cfg.top_k).await?;
                if hits.is_empty() {
                    return Ok((format!("No matches for {query:?}."), vec![]));
                }
                let mut text = String::new();
                let mut sources = Vec::new();
                for h in &hits {
                    let (n, new) = scope.cite(h.file_id, h.page, Some(h.idx as i64));
                    let page = h.page.map(|p| format!(", page {p}")).unwrap_or_default();
                    text.push_str(&format!("[{n}] {}{page} (file id {})\n{}\n\n", h.file_name, h.file_id, h.content));
                    if new {
                        sources.push(json!({ "kind": "file", "n": n, "title": source_title(&h.file_name, h.page), "file_id": h.file_id,
                                             "page": h.page, "chunk": h.idx, "snippet": snippet(&h.content) }));
                    }
                }
                Ok((text, sources))
            }
            "read_document" => {
                let id: Uuid = args["file_id"].as_str().context("missing argument \"file_id\"")?.trim().parse().context("file_id is not a valid id")?;
                let mut tx = db::tenant_tx(&self.db, owner).await?;
                let row: Option<(String, Option<String>, String, Option<String>)> =
                    sqlx::query_as("SELECT name, text, status, error FROM files WHERE id = $1").bind(id).fetch_optional(&mut *tx).await?;
                tx.commit().await?;
                let (name, text, status, error) = row.ok_or_else(|| anyhow!("no such file"))?;
                let text = match (text, status.as_str()) {
                    (Some(t), _) => t,
                    (None, "processing") => bail!("{name} is still being processed; try again shortly"),
                    (None, _) => bail!("{name} has no text ({})", error.unwrap_or_else(|| "it is an image".into())),
                };
                let (part, page, from, total) = read_part(&text, args["page"].as_i64(), args["offset"].as_i64(), 12_000);
                // Reads of the same page (or offset) share a number; distinct from search chunks.
                let (n, new) = scope.cite(id, page, Some(-1 - from as i64));
                let header = match page {
                    Some(p) => format!("[{n}] {name}, page {p} (characters {from}–{} of {total})\n\n", from + part.chars().count()),
                    None => format!("[{n}] {name} (characters {from}–{} of {total})\n\n", from + part.chars().count()),
                };
                let src = json!({ "kind": "file", "n": n, "title": source_title(&name, page), "file_id": id, "page": page, "snippet": snippet(&part) });
                Ok((format!("{header}{part}"), if new { vec![src] } else { vec![] }))
            }
            other => bail!("unknown tool {other:?}"),
        }
    }
}

async fn search_tx(tx: &mut Tx, file_ids: &[Uuid], qv: &str, query: &str, k: i64) -> sqlx::Result<Vec<Hit>> {
    // Reciprocal rank fusion (k = 60) of the vector and full-text rankings.
    sqlx::query_as(
        "WITH vec AS (
            SELECT id, row_number() OVER (ORDER BY embedding <=> $2::vector) AS r
            FROM chunks WHERE file_id = ANY($1) ORDER BY embedding <=> $2::vector LIMIT 40
         ), q AS (SELECT websearch_to_tsquery('simple', $3) AS q),
         fts AS (
            SELECT c.id, row_number() OVER (ORDER BY ts_rank_cd(c.tsv, q.q) DESC) AS r
            FROM chunks c, q WHERE c.file_id = ANY($1) AND c.tsv @@ q.q
            ORDER BY ts_rank_cd(c.tsv, q.q) DESC LIMIT 40
         ), fused AS (
            SELECT id, sum(1.0 / (60 + r))::float8 AS score FROM (SELECT * FROM vec UNION ALL SELECT * FROM fts) u GROUP BY id
         )
         SELECT c.file_id, f.name AS file_name, c.page, c.idx, c.content, fused.score
         FROM fused JOIN chunks c ON c.id = fused.id JOIN files f ON f.id = c.file_id
         ORDER BY fused.score DESC, c.file_id, c.idx LIMIT $4",
    )
    .bind(file_ids)
    .bind(qv)
    .bind(query)
    .bind(k)
    .fetch_all(&mut **tx)
    .await
}

/// A slice of a document: by page (form-feed separated) or character offset.
fn read_part(text: &str, page: Option<i64>, offset: Option<i64>, max: usize) -> (String, Option<i32>, usize, usize) {
    let total = text.chars().count();
    if let Some(p) = page.filter(|p| *p >= 1) {
        let pages: Vec<&str> = text.split('\u{c}').collect();
        if let Some(body) = pages.get(p as usize - 1) {
            let before: usize = pages[..p as usize - 1].iter().map(|s| s.chars().count() + 1).sum();
            return (body.trim().chars().take(max).collect(), Some(p as i32), before, total);
        }
    }
    let from = offset.unwrap_or(0).clamp(0, total as i64) as usize;
    let part: String = text.chars().skip(from).take(max).collect::<String>().replace('\u{c}', "");
    (part, None, from, total)
}

fn file_source(n: usize, f: &FileInfo, page: Option<i32>, text: &str) -> Value {
    json!({ "kind": "file", "n": n, "title": source_title(&f.name, page), "file_id": f.id, "page": page, "snippet": snippet(text) })
}

fn source_title(name: &str, page: Option<i32>) -> String {
    match page {
        Some(p) => format!("{name} · p. {p}"),
        None => name.to_string(),
    }
}

fn snippet(s: &str) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= 240 { flat } else { format!("{}…", flat.chars().take(240).collect::<String>()) }
}

pub fn sanitize_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let clean: String = base.chars().filter(|c| !c.is_control()).take(200).collect();
    let clean = clean.trim().to_string();
    if clean.is_empty() || clean == "." || clean == ".." { "upload".into() } else { clean }
}

fn guess_mime(name: &str, f: extract::Format) -> String {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match (f, ext.as_str()) {
        (extract::Format::Pdf, _) => "application/pdf",
        (extract::Format::Docx, _) => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        (extract::Format::Html, _) => "text/html",
        (extract::Format::Image, _) => "application/octet-stream",
        (_, "md" | "markdown") => "text/markdown",
        _ => "text/plain",
    }
    .to_string()
}

pub async fn owns_kb(tx: &mut Tx, kb: Uuid, owner: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM knowledge_bases WHERE id = $1 AND owner_id = $2)")
        .bind(kb)
        .bind(owner)
        .fetch_one(&mut **tx)
        .await
}

pub async fn add_to_kb(tx: &mut Tx, kb: Uuid, file: Uuid, owner: Uuid) -> sqlx::Result<()> {
    sqlx::query("INSERT INTO knowledge_files (kb_id, file_id, owner_id) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING")
        .bind(kb)
        .bind(file)
        .bind(owner)
        .execute(&mut **tx)
        .await?;
    sqlx::query("UPDATE knowledge_bases SET updated_at = now() WHERE id = $1").bind(kb).execute(&mut **tx).await?;
    Ok(())
}

/// Check message attachments against what the sender can see and fill in names.
pub async fn resolve_attachments(tx: &mut Tx, atts: &[Attachment]) -> Result<Vec<Attachment>, String> {
    let mut out = Vec::new();
    for a in atts {
        let name: Option<String> = match a.kind.as_str() {
            "file" => sqlx::query_scalar("SELECT name FROM files WHERE id = $1").bind(a.id).fetch_optional(&mut **tx).await,
            "knowledge" => sqlx::query_scalar("SELECT name FROM knowledge_bases WHERE id = $1").bind(a.id).fetch_optional(&mut **tx).await,
            other => return Err(format!("unknown attachment type {other:?} (use \"file\" or \"knowledge\")")),
        }
        .map_err(|e| e.to_string())?;
        let Some(name) = name else { return Err(format!("{} {} not found", a.kind, a.id)) };
        if !out.iter().any(|o: &Attachment| o.id == a.id) {
            out.push(Attachment { kind: a.kind.clone(), id: a.id, name: Some(name) });
        }
    }
    if out.len() > 20 {
        return Err("at most 20 attachments per message".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
