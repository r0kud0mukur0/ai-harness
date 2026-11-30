//! Owner-isolated meetings, incremental captions, and short-lived capture grants.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use rand::RngCore;
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{FromRow, PgPool};
use url::Url;
use uuid::Uuid;

use crate::db::{self, Tx, new_id};

pub const MAX_BATCH_SEGMENTS: usize = 50;
pub const MAX_SEGMENT_BYTES: usize = 8_000;
pub const MAX_SPEAKER_BYTES: usize = 200;
pub const MAX_MEETING_SEGMENTS: i64 = 5_000;
pub const MAX_TRANSCRIPT_BYTES: i64 = 2_000_000;
pub const MAX_NOTES_BYTES: usize = 100_000;
pub const MAX_NOTES_INPUT_BYTES: usize = 120_000;

const COLS: &str = "id, owner_id, title, meet_url, status, created_at, updated_at, started_at, stopped_at, \
last_capture_at, capture_expires_at, transcript_revision, notes, action_items, notes_revision, \
notes_source_revision, notes_model, notes_generated_at";

#[derive(Clone, Debug, Serialize, FromRow)]
pub struct Meeting {
    pub id: Uuid,
    #[serde(skip_serializing)]
    pub owner_id: Uuid,
    pub title: String,
    pub meet_url: Option<String>,
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub stopped_at: Option<DateTime<Utc>>,
    pub last_capture_at: Option<DateTime<Utc>>,
    pub capture_expires_at: Option<DateTime<Utc>>,
    pub transcript_revision: i64,
    pub notes: String,
    pub action_items: String,
    pub notes_revision: i64,
    pub notes_source_revision: Option<i64>,
    pub notes_model: Option<String>,
    pub notes_generated_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, Serialize, FromRow)]
pub struct Segment {
    pub meeting_id: Uuid,
    pub client_id: String,
    pub revision: i64,
    pub transcript_seq: i64,
    pub text: String,
    pub speaker: Option<String>,
    pub captured_at: DateTime<Utc>,
    pub received_at: DateTime<Utc>,
}

#[derive(Clone, Debug)]
pub struct Caption {
    pub client_id: String,
    pub revision: i64,
    pub text: String,
    pub speaker: Option<String>,
    pub captured_at: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
pub struct IngestResult {
    pub accepted: usize,
    pub duplicates: usize,
    pub stale: usize,
    pub transcript_revision: i64,
}

#[derive(Debug)]
pub enum CaptureError {
    Unauthorized,
    BadRequest(String),
    Limit(String),
    Db(sqlx::Error),
}

impl From<sqlx::Error> for CaptureError {
    fn from(value: sqlx::Error) -> Self {
        Self::Db(value)
    }
}

pub fn title(value: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() || value.len() > 200 || value.chars().count() > 200 {
        return Err("title must be between 1 and 200 characters".into());
    }
    Ok(value.to_string())
}

pub fn meet_url(value: Option<&str>) -> Result<Option<String>, String> {
    let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) else { return Ok(None) };
    let parsed = Url::parse(value).map_err(|_| "enter a valid Google Meet URL".to_string())?;
    let valid = parsed.scheme() == "https"
        && parsed.host_str() == Some("meet.google.com")
        && parsed.port().is_none()
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.query().is_none()
        && parsed.fragment().is_none();
    let code = parsed.path().trim_matches('/');
    let groups: Vec<&str> = code.split('-').collect();
    let valid_code = groups.len() == 3
        && groups[0].len() == 3
        && groups[1].len() == 4
        && groups[2].len() == 3
        && groups.iter().all(|g| g.bytes().all(|b| b.is_ascii_lowercase()));
    if !valid || !valid_code {
        return Err("Meet URL must be https://meet.google.com/abc-defg-hij".into());
    }
    Ok(Some(format!("https://meet.google.com/{code}")))
}

fn notes_size(value: &str, label: &str) -> Result<(), String> {
    if value.len() > MAX_NOTES_BYTES {
        Err(format!("{label} must be at most {MAX_NOTES_BYTES} bytes"))
    } else {
        Ok(())
    }
}

pub async fn create(tx: &mut Tx, owner: Uuid, raw_title: &str, url: Option<&str>) -> Result<Meeting, String> {
    let title = title(raw_title)?;
    let url = meet_url(url)?;
    sqlx::query_as(&format!(
        "INSERT INTO meetings (id, owner_id, title, meet_url) VALUES ($1, $2, $3, $4) RETURNING {COLS}"
    ))
    .bind(new_id())
    .bind(owner)
    .bind(title)
    .bind(url)
    .fetch_one(&mut **tx)
    .await
    .map_err(|e| e.to_string())
}

pub async fn get(tx: &mut Tx, id: Uuid) -> sqlx::Result<Meeting> {
    sqlx::query_as(&format!("SELECT {COLS} FROM meetings WHERE id = $1")).bind(id).fetch_one(&mut **tx).await
}

pub async fn list(tx: &mut Tx, limit: i64) -> sqlx::Result<Vec<Meeting>> {
    sqlx::query_as(&format!("SELECT {COLS} FROM meetings ORDER BY updated_at DESC, id DESC LIMIT $1"))
        .bind(limit)
        .fetch_all(&mut **tx)
        .await
}

pub struct MeetingPatch<'a> {
    pub title: Option<&'a str>,
    pub meet_url: Option<Option<&'a str>>,
    pub notes: Option<&'a str>,
    pub action_items: Option<&'a str>,
    pub expected_notes_revision: Option<i64>,
    pub notes_source_revision: Option<Option<i64>>,
    pub notes_model: Option<Option<&'a str>>,
    pub notes_generated_at: Option<Option<DateTime<Utc>>>,
}

pub async fn patch(tx: &mut Tx, id: Uuid, value: MeetingPatch<'_>) -> Result<Option<Meeting>, String> {
    let current = get(tx, id).await.map_err(|e| e.to_string())?;
    if value.expected_notes_revision.is_some_and(|r| r != current.notes_revision) {
        return Ok(None);
    }
    let title = match value.title {
        Some(v) => Some(title(v)?),
        None => None,
    };
    let url = match value.meet_url {
        Some(v) => Some(meet_url(v)?),
        None => None,
    };
    if let Some(v) = value.notes {
        notes_size(v, "notes")?;
    }
    if let Some(v) = value.action_items {
        notes_size(v, "action items")?;
    }
    let notes_changed = value.notes.is_some() || value.action_items.is_some();
    let meeting = sqlx::query_as(&format!(
        "UPDATE meetings SET title = COALESCE($2, title), meet_url = CASE WHEN $3 THEN $4 ELSE meet_url END,
         notes = COALESCE($5, notes), action_items = COALESCE($6, action_items),
         notes_revision = notes_revision + $7,
         notes_source_revision = CASE WHEN $8 THEN $9 ELSE notes_source_revision END,
         notes_model = CASE WHEN $10 THEN $11 ELSE notes_model END,
         notes_generated_at = CASE WHEN $12 THEN $13 ELSE notes_generated_at END,
         updated_at = now()
         WHERE id = $1 AND notes_revision = $14 RETURNING {COLS}"
    ))
    .bind(id)
    .bind(title)
    .bind(value.meet_url.is_some())
    .bind(url.flatten())
    .bind(value.notes)
    .bind(value.action_items)
    .bind(i64::from(notes_changed))
    .bind(value.notes_source_revision.is_some())
    .bind(value.notes_source_revision.flatten())
    .bind(value.notes_model.is_some())
    .bind(value.notes_model.flatten())
    .bind(value.notes_generated_at.is_some())
    .bind(value.notes_generated_at.flatten())
    .bind(value.expected_notes_revision.unwrap_or(current.notes_revision))
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    Ok(meeting)
}

pub async fn delete(tx: &mut Tx, id: Uuid) -> sqlx::Result<bool> {
    Ok(sqlx::query("DELETE FROM meetings WHERE id = $1").bind(id).execute(&mut **tx).await?.rows_affected() > 0)
}

fn capture_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    format!("hm_{}", URL_SAFE_NO_PAD.encode(bytes))
}

fn capture_hash(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

fn valid_capture_token(token: &str) -> bool {
    token.len() == 46
        && token.starts_with("hm_")
        && token[3..].bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub async fn start(tx: &mut Tx, owner: Uuid, id: Uuid) -> sqlx::Result<Option<(Meeting, String)>> {
    let _locked = sqlx::query("SELECT id FROM meetings WHERE id = $1 FOR UPDATE").bind(id).fetch_optional(&mut **tx).await?;
    let token = capture_token();
    let meeting: Option<Meeting> = sqlx::query_as(&format!(
        "UPDATE meetings SET status = 'live', started_at = now(), stopped_at = NULL,
         capture_expires_at = now() + interval '8 hours', updated_at = now()
         WHERE id = $1 AND owner_id = $2 RETURNING {COLS}"
    ))
    .bind(id)
    .bind(owner)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(meeting) = meeting else { return Ok(None) };
    sqlx::query(
        "INSERT INTO meeting_capture_grants (meeting_id, owner_id, token_hash, expires_at) VALUES ($1, $2, $3, $4)
         ON CONFLICT (meeting_id) DO UPDATE SET owner_id = EXCLUDED.owner_id, token_hash = EXCLUDED.token_hash,
         expires_at = EXCLUDED.expires_at",
    )
    .bind(id)
    .bind(meeting.owner_id)
    .bind(capture_hash(&token))
    .bind(meeting.capture_expires_at)
    .execute(&mut **tx)
    .await?;
    Ok(Some((meeting, token)))
}

async fn stop_locked(tx: &mut Tx, id: Uuid) -> sqlx::Result<Option<Meeting>> {
    let _locked = sqlx::query("SELECT id FROM meetings WHERE id = $1 FOR UPDATE").bind(id).fetch_optional(&mut **tx).await?;
    let meeting = sqlx::query_as(&format!(
        "UPDATE meetings SET status = 'stopped', stopped_at = now(), capture_expires_at = NULL,
         updated_at = now() WHERE id = $1 RETURNING {COLS}"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    sqlx::query("DELETE FROM meeting_capture_grants WHERE meeting_id = $1").bind(id).execute(&mut **tx).await?;
    Ok(meeting)
}

pub async fn stop(tx: &mut Tx, id: Uuid) -> sqlx::Result<Option<Meeting>> {
    stop_locked(tx, id).await
}

async fn capture_owner(pool: &PgPool, id: Uuid, token: &str) -> Result<Uuid, CaptureError> {
    if !valid_capture_token(token) {
        return Err(CaptureError::Unauthorized);
    }
    sqlx::query_scalar(
        "SELECT owner_id FROM meeting_capture_grants WHERE meeting_id = $1 AND token_hash = $2 AND expires_at > now()",
    )
    .bind(id)
    .bind(capture_hash(token))
    .fetch_optional(pool)
    .await?
    .ok_or(CaptureError::Unauthorized)
}

async fn live_capture(tx: &mut Tx, owner: Uuid, id: Uuid, token: &str) -> Result<(), CaptureError> {
    if !valid_capture_token(token) {
        return Err(CaptureError::Unauthorized);
    }
    let live: Option<Uuid> = sqlx::query_scalar(
        "SELECT m.id FROM meetings m JOIN users u ON u.id = m.owner_id
         JOIN meeting_capture_grants g ON g.meeting_id = m.id AND g.owner_id = m.owner_id
         WHERE m.id = $1 AND m.owner_id = $2 AND m.status = 'live' AND NOT u.disabled
           AND g.token_hash = $3 AND g.expires_at > now() AND m.capture_expires_at > now()
           AND m.started_at <= now() AND m.started_at + interval '8 hours' > now()
         FOR UPDATE OF m",
    )
    .bind(id)
    .bind(owner)
    .bind(capture_hash(token))
    .fetch_optional(&mut **tx)
    .await?;
    live.map(|_| ()).ok_or(CaptureError::Unauthorized)
}

pub async fn stop_capture(pool: &PgPool, id: Uuid, token: &str) -> Result<(), CaptureError> {
    let owner = capture_owner(pool, id, token).await?;
    let mut tx = db::tenant_tx(pool, owner).await?;
    live_capture(&mut tx, owner, id, token).await?;
    stop_locked(&mut tx, id).await?;
    tx.commit().await?;
    Ok(())
}

pub async fn ingest(pool: &PgPool, id: Uuid, token: &str, captions: Vec<Caption>) -> Result<IngestResult, CaptureError> {
    let owner = capture_owner(pool, id, token).await?;
    let mut tx = db::tenant_tx(pool, owner).await?;
    live_capture(&mut tx, owner, id, token).await?;

    let (mut count, mut bytes): (i64, i64) = sqlx::query_as(
        "SELECT count(*), COALESCE(sum(octet_length(text)), 0)::bigint FROM meeting_segments WHERE meeting_id = $1",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    let mut result = IngestResult { accepted: 0, duplicates: 0, stale: 0, transcript_revision: 0 };

    for caption in captions {
        if caption.client_id.is_empty()
            || caption.client_id.len() > 128
            || !caption.client_id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'#'))
            || caption.revision < 1
            || caption.text.is_empty()
            || caption.text.len() > MAX_SEGMENT_BYTES
            || caption.speaker.as_ref().is_some_and(|s| s.len() > MAX_SPEAKER_BYTES)
        {
            return Err(CaptureError::BadRequest("invalid caption segment".into()));
        }
        let existing: Option<(i64, String, Option<String>)> =
            sqlx::query_as("SELECT revision, text, speaker FROM meeting_segments WHERE meeting_id = $1 AND client_id = $2")
                .bind(id)
                .bind(&caption.client_id)
                .fetch_optional(&mut *tx)
                .await?;
        if let Some((revision, text, speaker)) = &existing {
            if *revision == caption.revision {
                if *text != caption.text || *speaker != caption.speaker {
                    return Err(CaptureError::BadRequest("the same caption revision has different content".into()));
                }
                result.duplicates += 1;
                continue;
            }
            if *revision > caption.revision {
                result.stale += 1;
                continue;
            }
        }
        let new_count = count + i64::from(existing.is_none());
        let new_bytes = bytes + caption.text.len() as i64 - existing.as_ref().map_or(0, |(_, text, _)| text.len() as i64);
        if new_count > MAX_MEETING_SEGMENTS || new_bytes > MAX_TRANSCRIPT_BYTES {
            return Err(CaptureError::Limit("meeting transcript limit reached".into()));
        }

        let seq: i64 = sqlx::query_scalar(
            "UPDATE meetings SET transcript_revision = transcript_revision + 1, last_capture_at = now(), updated_at = now()
             WHERE id = $1 RETURNING transcript_revision",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO meeting_segments (meeting_id, owner_id, client_id, revision, transcript_seq, text, speaker, captured_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT (meeting_id, client_id) DO UPDATE SET revision = EXCLUDED.revision,
             transcript_seq = EXCLUDED.transcript_seq, text = EXCLUDED.text, speaker = EXCLUDED.speaker,
             received_at = now(), updated_at = now()",
        )
        .bind(id)
        .bind(owner)
        .bind(&caption.client_id)
        .bind(caption.revision)
        .bind(seq)
        .bind(&caption.text)
        .bind(&caption.speaker)
        .bind(caption.captured_at)
        .execute(&mut *tx)
        .await?;
        count = new_count;
        bytes = new_bytes;
        result.accepted += 1;
        result.transcript_revision = seq;
    }
    if result.transcript_revision == 0 {
        result.transcript_revision = sqlx::query_scalar("SELECT transcript_revision FROM meetings WHERE id = $1")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(result)
}

pub async fn segments(tx: &mut Tx, id: Uuid, after: i64, limit: i64) -> sqlx::Result<Vec<Segment>> {
    sqlx::query_as(
        "SELECT meeting_id, client_id, revision, transcript_seq, text, speaker, captured_at, received_at
         FROM meeting_segments WHERE meeting_id = $1 AND transcript_seq > $2
         ORDER BY transcript_seq LIMIT $3",
    )
    .bind(id)
    .bind(after)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await
}

pub async fn all_segments(tx: &mut Tx, id: Uuid) -> sqlx::Result<Vec<Segment>> {
    let mut result = segments(tx, id, 0, MAX_MEETING_SEGMENTS).await?;
    result.sort_by(|a, b| a.captured_at.cmp(&b.captured_at).then_with(|| a.client_id.cmp(&b.client_id)));
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_meet_urls_without_credentials_or_redirects() {
        assert_eq!(meet_url(Some("https://meet.google.com/abc-defg-hij")).unwrap().unwrap(), "https://meet.google.com/abc-defg-hij");
        for bad in [
            "http://meet.google.com/abc-defg-hij",
            "https://evil.example/abc-defg-hij",
            "https://meet.google.com.evil.example/abc-defg-hij",
            "https://meet.google.com/abc-defg-hij?token=secret",
            "https://meet.google.com/abc-defg-hij/extra",
        ] {
            assert!(meet_url(Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn capture_tokens_are_long_and_hashes_are_not_tokens() {
        for _ in 0..20 {
            let token = capture_token();
            assert!(valid_capture_token(&token));
            assert_eq!(token.len(), 46);
            assert_eq!(capture_hash(&token).len(), 32);
            assert_ne!(token.as_bytes(), capture_hash(&token));
        }
    }

    macro_rules! need_db {
        () => {
            match std::env::var("HARNESS_TEST_DATABASE_URL") {
                Ok(url) => db::connect(&url).await.expect("meeting test database"),
                Err(_) => {
                    eprintln!("skipped: HARNESS_TEST_DATABASE_URL is not set");
                    return;
                }
            }
        };
    }

    async fn user(pool: &PgPool) -> Uuid {
        let email = format!("meet-{}@example.test", Uuid::now_v7().simple());
        crate::accounts::create_user(pool, &email, "Meeting test", "user", None).await.unwrap().id
    }

    async fn cleanup(pool: &PgPool, owners: &[Uuid]) {
        sqlx::query("DELETE FROM users WHERE id = ANY($1)").bind(owners).execute(pool).await.unwrap();
        pool.close().await;
    }

    fn caption(id: &str, revision: i64, text: &str) -> Caption {
        Caption { client_id: id.into(), revision, text: text.into(), speaker: None, captured_at: Utc::now() }
    }

    async fn live_meeting(pool: &PgPool, owner: Uuid) -> (Uuid, String) {
        let mut tx = db::tenant_tx(pool, owner).await.unwrap();
        let meeting = create(&mut tx, owner, "Owner test", Some("https://meet.google.com/abc-defg-hij")).await.unwrap();
        // Transaction time predates the application clock, including when a lock waited.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let (started, token) = start(&mut tx, owner, meeting.id).await.unwrap().unwrap();
        assert_eq!(started.capture_expires_at.unwrap() - started.started_at.unwrap(), chrono::Duration::hours(8));
        let grant_expiry: DateTime<Utc> = sqlx::query_scalar("SELECT expires_at FROM meeting_capture_grants WHERE meeting_id = $1")
            .bind(meeting.id).fetch_one(&mut *tx).await.unwrap();
        assert_eq!(Some(grant_expiry), started.capture_expires_at);
        tx.commit().await.unwrap();
        (meeting.id, token)
    }

    #[tokio::test]
    async fn postgres_rls_isolates_parents_children_and_capture_tokens() {
        let _fixtures = db::TEST_FIXTURES.read().await;
        let pool = need_db!();
        let (a, b) = (user(&pool).await, user(&pool).await);
        let (id, token) = live_meeting(&pool, a).await;
        let result = ingest(&pool, id, &token, vec![caption("a:1", 1, "private caption")]).await.unwrap();
        assert_eq!(result.accepted, 1);

        let mut tx = db::tenant_tx(&pool, a).await.unwrap();
        let meeting = get(&mut tx, id).await.unwrap();
        let json = serde_json::to_string(&meeting).unwrap();
        assert!(!json.contains(&token));
        assert!(!json.contains("token_hash"));
        assert_eq!(segments(&mut tx, id, 0, 10).await.unwrap().len(), 1);
        tx.commit().await.unwrap();

        let mut tx = db::tenant_tx(&pool, b).await.unwrap();
        assert!(matches!(get(&mut tx, id).await, Err(sqlx::Error::RowNotFound)));
        let visible: i64 = sqlx::query_scalar("SELECT count(*) FROM meeting_segments WHERE meeting_id = $1")
            .bind(id).fetch_one(&mut *tx).await.unwrap();
        assert_eq!(visible, 0);
        let changed = sqlx::query("UPDATE meetings SET title = 'stolen' WHERE id = $1")
            .bind(id).execute(&mut *tx).await.unwrap().rows_affected();
        assert_eq!(changed, 0);
        let cross = sqlx::query(
            "INSERT INTO meeting_segments (meeting_id, owner_id, client_id, revision, transcript_seq, text, captured_at)
             VALUES ($1, $2, 'cross', 1, 99, 'cross', now())",
        ).bind(id).bind(b).execute(&mut *tx).await;
        assert!(cross.is_err(), "RLS/composite ownership rejects cross-tenant children");
        drop(tx);
        assert!(matches!(ingest(&pool, id, "hm_invalid", vec![caption("x", 1, "x")]).await, Err(CaptureError::Unauthorized)));

        let hash: Vec<u8> = sqlx::query_scalar("SELECT token_hash FROM meeting_capture_grants WHERE meeting_id = $1")
            .bind(id).fetch_one(&pool).await.unwrap();
        assert_eq!(hash, capture_hash(&token));
        assert_ne!(hash, token.as_bytes());
        let mut tx = db::tenant_tx(&pool, a).await.unwrap();
        assert!(delete(&mut tx, id).await.unwrap());
        tx.commit().await.unwrap();
        let grants: i64 = sqlx::query_scalar("SELECT count(*) FROM meeting_capture_grants WHERE meeting_id = $1")
            .bind(id).fetch_one(&pool).await.unwrap();
        assert_eq!(grants, 0);
        cleanup(&pool, &[a, b]).await;
    }

    #[tokio::test]
    async fn postgres_replay_cumulative_edits_repeated_phrases_and_cursors() {
        let _fixtures = db::TEST_FIXTURES.read().await;
        let pool = need_db!();
        let owner = user(&pool).await;
        let (id, token) = live_meeting(&pool, owner).await;
        assert_eq!(ingest(&pool, id, &token, vec![caption("session:1", 1, "Hello")]).await.unwrap().accepted, 1);
        assert_eq!(ingest(&pool, id, &token, vec![caption("session:1", 2, "Hello world")]).await.unwrap().accepted, 1);
        let replay = ingest(&pool, id, &token, vec![caption("session:1", 2, "Hello world")]).await.unwrap();
        assert_eq!((replay.accepted, replay.duplicates, replay.stale), (0, 1, 0));
        let stale = ingest(&pool, id, &token, vec![caption("session:1", 1, "Hello")]).await.unwrap();
        assert_eq!(stale.stale, 1);
        assert!(matches!(ingest(&pool, id, &token, vec![caption("session:1", 2, "changed")]).await, Err(CaptureError::BadRequest(_))));
        ingest(&pool, id, &token, vec![caption("session:2", 1, "repeat"), caption("session:3", 1, "repeat")]).await.unwrap();
        assert!(matches!(ingest(&pool, id, &token, vec![caption("bad id", 1, "x")]).await, Err(CaptureError::BadRequest(_))));
        assert!(matches!(ingest(&pool, id, &token, vec![caption("bad", 1, "")]).await, Err(CaptureError::BadRequest(_))));

        let mut tx = db::tenant_tx(&pool, owner).await.unwrap();
        let all = segments(&mut tx, id, 0, 10).await.unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all.iter().find(|s| s.client_id == "session:1").unwrap().text, "Hello world");
        assert_eq!(all.iter().filter(|s| s.text == "repeat").count(), 2);
        let first = segments(&mut tx, id, 0, 1).await.unwrap();
        let rest = segments(&mut tx, id, first[0].transcript_seq, 10).await.unwrap();
        assert_eq!(rest.len(), 2);
        assert!(rest.iter().all(|s| s.transcript_seq > first[0].transcript_seq));
        tx.commit().await.unwrap();
        cleanup(&pool, &[owner]).await;
    }

    #[tokio::test]
    async fn postgres_snapshot_keeps_capture_order_when_older_captions_are_revised() {
        let _fixtures = db::TEST_FIXTURES.read().await;
        let pool = need_db!();
        let owner = user(&pool).await;
        let (id, token) = live_meeting(&pool, owner).await;
        let mut first = caption("chronology:1", 1, "First caption");
        first.captured_at = Utc::now() - chrono::Duration::seconds(3);
        let mut second = caption("chronology:2", 1, "Second caption");
        second.captured_at = first.captured_at + chrono::Duration::seconds(1);
        ingest(&pool, id, &token, vec![first.clone(), second]).await.unwrap();
        ingest(&pool, id, &token, vec![caption("chronology:1", 2, "First caption edited")]).await.unwrap();
        let mut tx = db::tenant_tx(&pool, owner).await.unwrap();
        let chronological = all_segments(&mut tx, id).await.unwrap();
        assert_eq!(chronological.iter().map(|s| s.text.as_str()).collect::<Vec<_>>(), ["First caption edited", "Second caption"]);
        assert_eq!(chronological[0].captured_at.timestamp_micros(), first.captured_at.timestamp_micros());
        let updates = segments(&mut tx, id, 2, 10).await.unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].client_id, "chronology:1");
        assert_eq!(updates[0].transcript_seq, 3);
        tx.commit().await.unwrap();
        cleanup(&pool, &[owner]).await;
    }

    #[tokio::test]
    async fn postgres_stop_restart_expiry_and_time_window_revoke_writes() {
        let _fixtures = db::TEST_FIXTURES.read().await;
        let pool = need_db!();
        let owner = user(&pool).await;
        let (id, old_token) = live_meeting(&pool, owner).await;
        let mut tx = db::tenant_tx(&pool, owner).await.unwrap();
        stop(&mut tx, id).await.unwrap();
        tx.commit().await.unwrap();
        assert!(matches!(ingest(&pool, id, &old_token, vec![caption("after-stop", 1, "no")]).await, Err(CaptureError::Unauthorized)));

        let mut tx = db::tenant_tx(&pool, owner).await.unwrap();
        let (_, new_token) = start(&mut tx, owner, id).await.unwrap().unwrap();
        tx.commit().await.unwrap();
        assert_ne!(old_token, new_token);
        assert!(matches!(ingest(&pool, id, &old_token, vec![caption("old", 1, "no")]).await, Err(CaptureError::Unauthorized)));
        ingest(&pool, id, &new_token, vec![caption("new", 1, "yes")]).await.unwrap();
        sqlx::query("UPDATE meeting_capture_grants SET expires_at = now() - interval '1 second' WHERE meeting_id = $1")
            .bind(id).execute(&pool).await.unwrap();
        assert!(matches!(ingest(&pool, id, &new_token, vec![caption("expired", 1, "no")]).await, Err(CaptureError::Unauthorized)));

        let mut tx = db::tenant_tx(&pool, owner).await.unwrap();
        let (_, third_token) = start(&mut tx, owner, id).await.unwrap().unwrap();
        sqlx::query("UPDATE meetings SET started_at = now() - interval '9 hours', capture_expires_at = now() - interval '1 hour' WHERE id = $1")
            .bind(id).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert!(matches!(ingest(&pool, id, &third_token, vec![caption("late", 1, "no")]).await, Err(CaptureError::Unauthorized)));
        cleanup(&pool, &[owner]).await;
    }

    #[tokio::test]
    async fn postgres_stop_wins_a_concurrent_ingest_without_partial_rows() {
        let _fixtures = db::TEST_FIXTURES.read().await;
        let pool = need_db!();
        let owner = user(&pool).await;
        let (id, token) = live_meeting(&pool, owner).await;
        let mut stop_tx = db::tenant_tx(&pool, owner).await.unwrap();
        let _lock = sqlx::query("SELECT id FROM meetings WHERE id = $1 FOR UPDATE").bind(id).fetch_one(&mut *stop_tx).await.unwrap();
        let writer_pool = pool.clone();
        let writer_token = token.clone();
        let writer = tokio::spawn(async move { ingest(&writer_pool, id, &writer_token, vec![caption("race", 1, "must not persist")]).await });
        tokio::time::sleep(std::time::Duration::from_millis(75)).await;
        stop_locked(&mut stop_tx, id).await.unwrap();
        stop_tx.commit().await.unwrap();
        assert!(matches!(writer.await.unwrap(), Err(CaptureError::Unauthorized)));
        let mut tx = db::tenant_tx(&pool, owner).await.unwrap();
        assert!(segments(&mut tx, id, 0, 10).await.unwrap().is_empty());
        tx.commit().await.unwrap();
        cleanup(&pool, &[owner]).await;
    }

    #[tokio::test]
    async fn postgres_enforces_meeting_byte_segment_and_caption_bounds() {
        let _fixtures = db::TEST_FIXTURES.read().await;
        let pool = need_db!();
        let owner = user(&pool).await;
        let (segment_full, token) = live_meeting(&pool, owner).await;
        let mut tx = db::tenant_tx(&pool, owner).await.unwrap();
        sqlx::query(
            "INSERT INTO meeting_segments (meeting_id, owner_id, client_id, revision, transcript_seq, text, captured_at)
             SELECT $1, $2, 'seed-' || g, 1, g, 'x', now() FROM generate_series(1, 5000) g",
        ).bind(segment_full).bind(owner).execute(&mut *tx).await.unwrap();
        sqlx::query("UPDATE meetings SET transcript_revision = 5000 WHERE id = $1").bind(segment_full).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert!(matches!(ingest(&pool, segment_full, &token, vec![caption("overflow", 1, "x")]).await, Err(CaptureError::Limit(_))));

        let (bytes_full, token) = live_meeting(&pool, owner).await;
        let mut tx = db::tenant_tx(&pool, owner).await.unwrap();
        sqlx::query(
            "INSERT INTO meeting_segments (meeting_id, owner_id, client_id, revision, transcript_seq, text, captured_at)
             SELECT $1, $2, 'seed-' || g, 1, g, repeat('x', 8000), now() FROM generate_series(1, 250) g",
        ).bind(bytes_full).bind(owner).execute(&mut *tx).await.unwrap();
        sqlx::query("UPDATE meetings SET transcript_revision = 250 WHERE id = $1").bind(bytes_full).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert!(matches!(ingest(&pool, bytes_full, &token, vec![caption("overflow", 1, "x")]).await, Err(CaptureError::Limit(_))));
        assert!(matches!(ingest(&pool, bytes_full, &token, vec![caption("huge", 1, &"x".repeat(8001))]).await, Err(CaptureError::BadRequest(_))));
        cleanup(&pool, &[owner]).await;
    }
}
