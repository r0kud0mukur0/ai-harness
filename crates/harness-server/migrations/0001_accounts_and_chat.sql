-- Harness schema v1 (Postgres).
-- Accounts are global; everything a user owns carries owner_id and is guarded by
-- row-level security keyed on the per-transaction setting `harness.user_id`.

CREATE TABLE users (
    id            UUID PRIMARY KEY,
    email         TEXT NOT NULL UNIQUE CHECK (email = lower(email)),
    name          TEXT NOT NULL,
    role          TEXT NOT NULL CHECK (role IN ('admin', 'user', 'pending')),
    password_hash TEXT,
    google_sub    TEXT UNIQUE,
    disabled      BOOLEAN NOT NULL DEFAULT FALSE,
    settings      JSONB NOT NULL DEFAULT '{}',
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_login_at TIMESTAMPTZ
);

-- Opaque bearer sessions (one per signed-in device). Only a SHA-256 of the token is stored.
CREATE TABLE sessions (
    id           UUID PRIMARY KEY,
    user_id      UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    token_hash   BYTEA NOT NULL UNIQUE,
    label        TEXT NOT NULL DEFAULT '',
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_seen_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at   TIMESTAMPTZ NOT NULL,
    revoked_at   TIMESTAMPTZ
);
CREATE INDEX sessions_user ON sessions (user_id);

CREATE TABLE invites (
    id         UUID PRIMARY KEY,
    code_hash  BYTEA NOT NULL UNIQUE,
    role       TEXT NOT NULL CHECK (role IN ('admin', 'user')),
    email      TEXT,
    created_by UUID REFERENCES users (id) ON DELETE SET NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at TIMESTAMPTZ NOT NULL,
    used_at    TIMESTAMPTZ,
    used_by    UUID REFERENCES users (id) ON DELETE SET NULL
);

CREATE TABLE conversations (
    id            UUID PRIMARY KEY,
    owner_id      UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    title         TEXT,
    model         TEXT NOT NULL,
    system_prompt TEXT,
    pinned        BOOLEAN NOT NULL DEFAULT FALSE,
    archived      BOOLEAN NOT NULL DEFAULT FALSE,
    active_leaf   UUID,
    deleted_at    TIMESTAMPTZ,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    search        TSVECTOR GENERATED ALWAYS AS (to_tsvector('simple', coalesce(title, ''))) STORED
);
CREATE INDEX conversations_owner_updated ON conversations (owner_id, updated_at DESC) WHERE deleted_at IS NULL;
CREATE INDEX conversations_search ON conversations USING GIN (search);

CREATE TABLE messages (
    id              UUID PRIMARY KEY,
    owner_id        UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    conversation_id UUID NOT NULL REFERENCES conversations (id) ON DELETE CASCADE,
    parent_id       UUID REFERENCES messages (id) ON DELETE CASCADE,
    role            TEXT NOT NULL CHECK (role IN ('system', 'user', 'assistant', 'tool')),
    content         TEXT NOT NULL DEFAULT '',
    thinking        TEXT,
    model           TEXT,
    tool_calls      JSONB,
    sources         JSONB,
    usage           JSONB,
    status          TEXT NOT NULL CHECK (status IN ('streaming', 'done', 'failed', 'cancelled')),
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    search          TSVECTOR GENERATED ALWAYS AS (to_tsvector('simple', content)) STORED
);
CREATE INDEX messages_conversation ON messages (conversation_id, created_at);
CREATE INDEX messages_parent ON messages (parent_id);
CREATE INDEX messages_search ON messages USING GIN (search);

CREATE TABLE runs (
    id                   UUID PRIMARY KEY,
    owner_id             UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    conversation_id      UUID NOT NULL REFERENCES conversations (id) ON DELETE CASCADE,
    assistant_message_id UUID NOT NULL REFERENCES messages (id) ON DELETE CASCADE,
    kind                 TEXT NOT NULL DEFAULT 'chat',
    status               TEXT NOT NULL CHECK (status IN ('queued', 'running', 'done', 'failed', 'cancelled')),
    error                TEXT,
    idempotency_key      TEXT,
    started_at           TIMESTAMPTZ NOT NULL DEFAULT now(),
    ended_at             TIMESTAMPTZ,
    UNIQUE (owner_id, idempotency_key)
);
CREATE INDEX runs_status ON runs (status) WHERE status IN ('queued', 'running');

-- Row-level security: a row is visible only inside a transaction that set
-- harness.user_id to its owner. FORCE makes it apply to the table owner too.
DO $$
DECLARE t TEXT;
BEGIN
    FOREACH t IN ARRAY ARRAY['conversations', 'messages', 'runs'] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', t);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', t);
        EXECUTE format(
            'CREATE POLICY tenant_isolation ON %I USING (owner_id = nullif(current_setting(''harness.user_id'', true), '''')::uuid) '
            'WITH CHECK (owner_id = nullif(current_setting(''harness.user_id'', true), '''')::uuid)', t);
    END LOOP;
END $$;

-- System maintenance (startup recovery) runs with harness.system = 'on'.
CREATE POLICY system_maintenance ON runs USING (current_setting('harness.system', true) = 'on');
CREATE POLICY system_maintenance ON messages USING (current_setting('harness.system', true) = 'on');
