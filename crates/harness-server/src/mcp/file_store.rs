//! Owner-only streaming storage for opaque files. Never indexes remote bytes.
use crate::{
    AppState, db,
    rag::{FILE_COLS, FileInfo},
};
use anyhow::{Context, bail};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use uuid::Uuid;

pub(super) const MAX_FILE: u64 = 25 * 1024 * 1024;
pub(super) const MAX_TOTAL: u64 = 100 * 1024 * 1024;

pub(super) fn limit(st: &AppState) -> anyhow::Result<u64> {
    Ok((st
        .rag
        .as_ref()
        .context("file storage is disabled")?
        .cfg
        .max_upload_bytes as u64)
        .min(MAX_FILE))
}

pub(super) async fn open(
    st: &AppState,
    owner: Uuid,
    id: Uuid,
) -> anyhow::Result<(FileInfo, Vec<u8>, tokio::fs::File)> {
    let rag = st.rag.as_ref().context("file storage is disabled")?;
    let mut tx = db::tenant_tx(&st.db, owner).await?;
    let info: FileInfo = sqlx::query_as(&format!(
        "SELECT {FILE_COLS} FROM files WHERE id=$1 AND owner_id=$2"
    ))
    .bind(id)
    .bind(owner)
    .fetch_optional(&mut *tx)
    .await?
    .context("owner file not found")?;
    let expected: String =
        sqlx::query_scalar("SELECT sha256 FROM files WHERE id=$1 AND owner_id=$2")
            .bind(id)
            .bind(owner)
            .fetch_one(&mut *tx)
            .await?;
    tx.commit().await?;
    if info.size_bytes < 0 || info.size_bytes as u64 > limit(st)? {
        bail!("owner file exceeds transfer limit");
    }
    let mut file = tokio::fs::File::open(rag.user_dir(owner).join(id.to_string()))
        .await
        .context("owner file unavailable")?;
    let mut digest = Sha256::new();
    let mut count = 0u64;
    let mut chunk = [0u8; 32 * 1024];
    loop {
        let n = file.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        count += n as u64;
        if count > info.size_bytes as u64 {
            bail!("owner file size changed");
        }
        digest.update(&chunk[..n]);
    }
    let hash = digest.finalize().to_vec();
    if count != info.size_bytes as u64 || hex::encode(&hash) != expected {
        bail!("owner file integrity check failed");
    }
    file.rewind().await?;
    Ok((info, hash, file))
}

pub(super) struct Pending {
    file: Option<tokio::fs::File>,
    path: PathBuf,
    id: Uuid,
    owner: Uuid,
    count: u64,
    max: u64,
    hash: Sha256,
    retain: bool,
}
impl Drop for Pending {
    fn drop(&mut self) {
        // Close before unlink, including on Windows and cancellation.
        let file = self.file.take();
        if self.retain {
            drop(file);
            return;
        }
        if let Some(file) = file {
            match file.try_into_std() {
                Ok(file) => drop(file),
                Err(file) => {
                    let path = self.path.clone();
                    // Tokio may still own a blocking write; wait for that handle before unlink.
                    tokio::spawn(async move {
                        drop(file.into_std().await);
                        let _ = tokio::fs::remove_file(path).await;
                    });
                    return;
                }
            }
        }
        let _ = std::fs::remove_file(&self.path);
    }
}
impl Pending {
    pub(super) async fn new(st: &AppState, owner: Uuid) -> anyhow::Result<Self> {
        let dir = st
            .rag
            .as_ref()
            .context("file storage is disabled")?
            .user_dir(owner);
        tokio::fs::create_dir_all(&dir).await?;
        let id = db::new_id();
        let path = dir.join(id.to_string());
        let max = limit(st)?;
        // The result owns cleanup even when cancellation races file creation.
        tokio::task::spawn_blocking(move || {
            let file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&path)?;
            Ok::<_, anyhow::Error>(Self {
                file: Some(tokio::fs::File::from_std(file)),
                path,
                id,
                owner,
                count: 0,
                max,
                hash: Sha256::new(),
                retain: false,
            })
        })
        .await
        .context("file creation worker failed")?
    }
    pub(super) async fn write(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        if bytes.len() as u64 > self.max.saturating_sub(self.count) {
            bail!("file exceeds transfer limit");
        }
        self.file.as_mut().unwrap().write_all(bytes).await?;
        self.count += bytes.len() as u64;
        self.hash.update(bytes);
        Ok(())
    }
    pub(super) fn count(&self) -> u64 {
        self.count
    }
    pub(super) fn digest(&self) -> Vec<u8> {
        self.hash.clone().finalize().to_vec()
    }
    fn retain_on_commit(&mut self) {
        self.retain = true;
    }
    pub(super) async fn finish(
        mut self,
        st: &AppState,
        name: String,
        mime: String,
    ) -> anyhow::Result<FileInfo> {
        self.file.as_mut().unwrap().flush().await?;
        self.file.as_mut().unwrap().sync_all().await?;
        drop(self.file.take());
        let st = st.clone();
        // Finish the bounded DB commit even if the waiting HTTP/run future is dropped.
        // Retain validated bytes on an ambiguous commit: deleting could corrupt a committed row.
        tokio::spawn(async move {
            let mut tx=db::tenant_tx(&st.db,self.owner).await?;
            sqlx::query("SET LOCAL statement_timeout='10s'").execute(&mut *tx).await?;
            let active:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE id=$1 AND NOT disabled AND role<>'pending')").bind(self.owner).fetch_one(&mut *tx).await?;
            if !active {bail!("file owner is disabled");}
            let info:FileInfo=sqlx::query_as(&format!("INSERT INTO files(id,owner_id,name,mime,size_bytes,sha256,kind,status) VALUES($1,$2,$3,$4,$5,$6,'file','ready') RETURNING {FILE_COLS}"))
                .bind(self.id).bind(self.owner).bind(name).bind(mime).bind(self.count as i64).bind(hex::encode(self.digest())).fetch_one(&mut *tx).await?;
            self.retain_on_commit();
            tx.commit().await?;
            Ok::<_,anyhow::Error>(info)
        }).await.context("file storage worker failed")?
    }
}
