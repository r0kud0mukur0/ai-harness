//! Per-user secrets for sandbox tools (the "secrets broker").
//!
//! Values are sealed with XChaCha20-Poly1305 under a 32-byte key kept in a file
//! outside the database (`HARNESS_SECRETS_KEY_FILE`, created with mode 600 on
//! first start). The owner id and secret name are bound as associated data, so
//! a sealed value cannot be moved to another user or name.
//!
//! Secrets never enter a sandbox. A tool writes `{{secret:NAME}}` in a header of
//! a plain `http://` request sent through the egress proxy; the proxy fills it
//! in only when the destination matches the secret's hosts and then upgrades
//! the request to HTTPS. MCP server headers use the same placeholders.

use std::path::Path;

use anyhow::{Context, bail};
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use rand::RngCore;
use serde::Serialize;
use uuid::Uuid;

use crate::db::Tx;

pub struct Sealer {
    cipher: XChaCha20Poly1305,
}

impl Sealer {
    /// Load the key file, creating it (random, mode 600) if it does not exist.
    pub fn load_or_create(path: &Path) -> anyhow::Result<Self> {
        let key = match std::fs::read(path) {
            Ok(k) => k,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let mut k = vec![0u8; 32];
                rand::thread_rng().fill_bytes(&mut k);
                write_private(path, &k).with_context(|| format!("creating secrets key {}", path.display()))?;
                tracing::warn!(path = %path.display(), "created a new secrets key; back it up, sealed secrets are unreadable without it");
                k
            }
            Err(e) => return Err(e).with_context(|| format!("reading secrets key {}", path.display())),
        };
        if key.len() != 32 {
            bail!("secrets key {} must be exactly 32 bytes", path.display());
        }
        Ok(Self { cipher: XChaCha20Poly1305::new_from_slice(&key).expect("32-byte key") })
    }

    fn aad(owner: Uuid, name: &str) -> Vec<u8> {
        let mut a = owner.as_bytes().to_vec();
        a.extend_from_slice(name.as_bytes());
        a
    }

    pub fn seal(&self, owner: Uuid, name: &str, value: &str) -> anyhow::Result<(Vec<u8>, Vec<u8>)> {
        let mut nonce = [0u8; 24];
        rand::thread_rng().fill_bytes(&mut nonce);
        let ct = self
            .cipher
            .encrypt(XNonce::from_slice(&nonce), Payload { msg: value.as_bytes(), aad: &Self::aad(owner, name) })
            .map_err(|_| anyhow::anyhow!("sealing failed"))?;
        Ok((nonce.to_vec(), ct))
    }

    pub fn open(&self, owner: Uuid, name: &str, nonce: &[u8], ct: &[u8]) -> anyhow::Result<String> {
        if nonce.len() != 24 {
            bail!("bad nonce");
        }
        let pt = self
            .cipher
            .decrypt(XNonce::from_slice(nonce), Payload { msg: ct, aad: &Self::aad(owner, name) })
            .map_err(|_| anyhow::anyhow!("secret {name:?} could not be unsealed (wrong key?)"))?;
        String::from_utf8(pt).context("secret is not UTF-8")
    }
}

#[cfg(unix)]
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    f.write_all(data)
}

#[cfg(not(unix))]
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(path)?;
    f.write_all(data)
}

pub fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 64 && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

#[derive(Serialize, sqlx::FromRow)]
pub struct SecretInfo {
    pub name: String,
    pub hosts: Vec<String>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

pub async fn list(tx: &mut Tx) -> sqlx::Result<Vec<SecretInfo>> {
    sqlx::query_as("SELECT name, hosts, updated_at FROM user_secrets ORDER BY name").fetch_all(&mut **tx).await
}

pub async fn put(tx: &mut Tx, sealer: &Sealer, owner: Uuid, name: &str, value: &str, hosts: &[String]) -> anyhow::Result<SecretInfo> {
    let (nonce, ct) = sealer.seal(owner, name, value)?;
    let row = sqlx::query_as(
        "INSERT INTO user_secrets (owner_id, name, hosts, nonce, ciphertext) VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (owner_id, name) DO UPDATE SET hosts = EXCLUDED.hosts, nonce = EXCLUDED.nonce,
             ciphertext = EXCLUDED.ciphertext, updated_at = now()
         RETURNING name, hosts, updated_at",
    )
    .bind(owner)
    .bind(name)
    .bind(hosts)
    .bind(nonce)
    .bind(ct)
    .fetch_one(&mut **tx)
    .await?;
    Ok(row)
}

pub async fn delete(tx: &mut Tx, name: &str) -> sqlx::Result<bool> {
    Ok(sqlx::query("DELETE FROM user_secrets WHERE name = $1").bind(name).execute(&mut **tx).await?.rows_affected() > 0)
}

/// Every secret of `owner`, unsealed, for the proxy or an MCP connection.
/// Must run in `owner`'s tenant transaction. Unreadable secrets are skipped.
pub async fn bindings(tx: &mut Tx, sealer: &Sealer, owner: Uuid) -> sqlx::Result<Vec<harness_egress::SecretBinding>> {
    let rows: Vec<(String, Vec<String>, Vec<u8>, Vec<u8>)> =
        sqlx::query_as("SELECT name, hosts, nonce, ciphertext FROM user_secrets").fetch_all(&mut **tx).await?;
    let mut out = Vec::new();
    for (name, hosts, nonce, ct) in rows {
        match sealer.open(owner, &name, &nonce, &ct) {
            Ok(value) => out.push(harness_egress::SecretBinding { name, hosts, value }),
            Err(e) => tracing::warn!(%owner, error = %e, "skipping a secret"),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_roundtrip_and_binding() {
        let dir = std::env::temp_dir().join(format!("harness-sealer-{}", Uuid::now_v7()));
        let s = Sealer::load_or_create(&dir.join("key")).unwrap();
        let (a, b) = (Uuid::now_v7(), Uuid::now_v7());
        let (n, ct) = s.seal(a, "gh", "tok").unwrap();
        assert_eq!(s.open(a, "gh", &n, &ct).unwrap(), "tok");
        assert!(s.open(b, "gh", &n, &ct).is_err(), "bound to the owner");
        assert!(s.open(a, "other", &n, &ct).is_err(), "bound to the name");
        // Reloading the same key file opens old values.
        let s2 = Sealer::load_or_create(&dir.join("key")).unwrap();
        assert_eq!(s2.open(a, "gh", &n, &ct).unwrap(), "tok");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn names() {
        assert!(valid_name("GITHUB_TOKEN"));
        assert!(!valid_name("a-b") && !valid_name("") && !valid_name("x y"));
    }
}
