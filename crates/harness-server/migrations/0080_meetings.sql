-- Google Meet companion: explicit per-meeting capture and owner-only transcripts.
-- Plaintext capture tokens never reach Postgres; grants contain only their SHA-256.

CREATE TABLE meetings (
    id                     UUID PRIMARY KEY,
    owner_id               UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    title                  TEXT NOT NULL CHECK (length(title) BETWEEN 1 AND 200),
    meet_url               TEXT,
    status                 TEXT NOT NULL DEFAULT 'stopped' CHECK (status IN ('live', 'stopped')),
    created_at             TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at             TIMESTAMPTZ NOT NULL DEFAULT now(),
    started_at             TIMESTAMPTZ,
    stopped_at             TIMESTAMPTZ,
    last_capture_at        TIMESTAMPTZ,
    capture_expires_at     TIMESTAMPTZ,
    transcript_revision    BIGINT NOT NULL DEFAULT 0,
    notes                  TEXT NOT NULL DEFAULT '' CHECK (octet_length(notes) <= 100000),
    action_items           TEXT NOT NULL DEFAULT '' CHECK (octet_length(action_items) <= 100000),
    notes_revision         BIGINT NOT NULL DEFAULT 0,
    notes_source_revision  BIGINT,
    notes_model            TEXT,
    notes_generated_at     TIMESTAMPTZ,
    UNIQUE (owner_id, id),
    CHECK (
        (status = 'live' AND started_at IS NOT NULL AND capture_expires_at IS NOT NULL
            AND capture_expires_at <= started_at + interval '8 hours')
        OR (status = 'stopped' AND capture_expires_at IS NULL)
    )
);
CREATE INDEX meetings_owner_updated ON meetings (owner_id, updated_at DESC, id DESC);

-- This lookup contains no transcript or account content and is not exposed by an API.
-- Ingestion resolves the owner here, then performs every meeting/segment operation
-- inside that owner's tenant transaction and rechecks the grant while holding a row lock.
CREATE TABLE meeting_capture_grants (
    meeting_id  UUID PRIMARY KEY REFERENCES meetings (id) ON DELETE CASCADE,
    owner_id    UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    token_hash  BYTEA NOT NULL UNIQUE CHECK (octet_length(token_hash) = 32),
    expires_at  TIMESTAMPTZ NOT NULL
);
CREATE INDEX meeting_capture_grants_owner ON meeting_capture_grants (owner_id);

CREATE TABLE meeting_segments (
    meeting_id      UUID NOT NULL,
    owner_id        UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    client_id       TEXT NOT NULL CHECK (length(client_id) BETWEEN 1 AND 128),
    revision        BIGINT NOT NULL CHECK (revision >= 1),
    transcript_seq  BIGINT NOT NULL CHECK (transcript_seq >= 1),
    text            TEXT NOT NULL CHECK (octet_length(text) BETWEEN 1 AND 8000),
    speaker         TEXT CHECK (speaker IS NULL OR octet_length(speaker) <= 200),
    captured_at     TIMESTAMPTZ NOT NULL,
    received_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (meeting_id, client_id),
    UNIQUE (meeting_id, transcript_seq),
    FOREIGN KEY (owner_id, meeting_id) REFERENCES meetings (owner_id, id) ON DELETE CASCADE
);
CREATE INDEX meeting_segments_owner_cursor ON meeting_segments (owner_id, meeting_id, transcript_seq);

DO $$
DECLARE t TEXT;
BEGIN
    FOREACH t IN ARRAY ARRAY['meetings', 'meeting_segments'] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', t);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', t);
        EXECUTE format(
            'CREATE POLICY tenant_isolation ON %I USING (owner_id = nullif(current_setting(''harness.user_id'', true), '''')::uuid) '
            'WITH CHECK (owner_id = nullif(current_setting(''harness.user_id'', true), '''')::uuid)', t);
    END LOOP;
END $$;
