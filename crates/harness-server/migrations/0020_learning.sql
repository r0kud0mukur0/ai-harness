-- Learning loop (Phase 3): memory, skills with a ledger, learned cards, curator state.
-- Every table is per-user and guarded by the same RLS policy as the chat tables.

-- array_to_string is only STABLE; generated columns need an IMMUTABLE expression.
CREATE FUNCTION learning_join_words(TEXT[]) RETURNS TEXT LANGUAGE sql IMMUTABLE PARALLEL SAFE
    AS $$ SELECT array_to_string($1, ' ') $$;

-- Content-addressed blobs (skill snapshots and supporting files). Per owner, so RLS applies.
CREATE TABLE blobs (
    owner_id   UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    sha256     TEXT NOT NULL CHECK (sha256 ~ '^[0-9a-f]{64}$'),
    content    TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (owner_id, sha256)
);

-- Memory entries. `store` follows Hermes: 'memory' = the agent's notes, 'user' = who the user is.
CREATE TABLE memory_entries (
    id                     UUID PRIMARY KEY,
    owner_id               UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    store                  TEXT NOT NULL CHECK (store IN ('memory', 'user')),
    content                TEXT NOT NULL CHECK (length(content) BETWEEN 1 AND 2000),
    -- active = injected; archived = kept but not injected (curator/user); removed = soft-deleted, undoable
    status                 TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'archived', 'removed')),
    -- who wrote it: user (UI), agent (memory tool in a chat), review (background review), import, curator
    origin                 TEXT NOT NULL CHECK (origin IN ('user', 'agent', 'review', 'import', 'curator')),
    source_conversation_id UUID REFERENCES conversations (id) ON DELETE SET NULL,
    source_run_id          UUID,
    -- did untrusted content (web pages, search results, tool output) reach the context that wrote it?
    tainted                BOOLEAN NOT NULL DEFAULT FALSE,
    taint_reasons          JSONB NOT NULL DEFAULT '[]',
    use_count              INTEGER NOT NULL DEFAULT 0,
    last_used_at           TIMESTAMPTZ,
    created_at             TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at             TIMESTAMPTZ NOT NULL DEFAULT now(),
    search                 TSVECTOR GENERATED ALWAYS AS (to_tsvector('english', content)) STORED
);
CREATE INDEX memory_entries_owner ON memory_entries (owner_id, status, store);
CREATE INDEX memory_entries_search ON memory_entries USING GIN (search);

-- Skills: markdown procedures (agentskills.io / Hermes SKILL.md format).
CREATE TABLE skills (
    id                     UUID PRIMARY KEY,
    owner_id               UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name                   TEXT NOT NULL CHECK (name ~ '^[a-z0-9][a-z0-9._-]{0,63}$'),
    category               TEXT NOT NULL DEFAULT 'general',
    description            TEXT NOT NULL CHECK (length(description) BETWEEN 1 AND 1024),
    triggers               TEXT[] NOT NULL DEFAULT '{}',
    body                   TEXT NOT NULL,
    version                INTEGER NOT NULL DEFAULT 1,
    -- active = offered to the agent; stale = unused for a while (still offered); archived = hidden
    state                  TEXT NOT NULL DEFAULT 'active' CHECK (state IN ('active', 'stale', 'archived')),
    pinned                 BOOLEAN NOT NULL DEFAULT FALSE,  -- curator and agent never archive/delete it
    locked                 BOOLEAN NOT NULL DEFAULT FALSE,  -- agent and review never modify it
    origin                 TEXT NOT NULL CHECK (origin IN ('user', 'agent', 'review', 'import')),
    license                TEXT,
    metadata               JSONB NOT NULL DEFAULT '{}',
    tainted                BOOLEAN NOT NULL DEFAULT FALSE,
    source_conversation_id UUID REFERENCES conversations (id) ON DELETE SET NULL,
    use_count              INTEGER NOT NULL DEFAULT 0,
    last_used_at           TIMESTAMPTZ,
    created_at             TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at             TIMESTAMPTZ NOT NULL DEFAULT now(),
    search                 TSVECTOR GENERATED ALWAYS AS (
        setweight(to_tsvector('english', replace(name, '-', ' ')), 'A') ||
        setweight(to_tsvector('english', description), 'A') ||
        setweight(to_tsvector('english', learning_join_words(triggers)), 'A') ||
        setweight(to_tsvector('english', left(body, 20000)), 'C')) STORED,
    UNIQUE (owner_id, name)
);
CREATE INDEX skills_search ON skills USING GIN (search);

-- Supporting files next to SKILL.md (references/, templates/, scripts/ …), content in blobs.
CREATE TABLE skill_files (
    owner_id   UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    skill_id   UUID NOT NULL REFERENCES skills (id) ON DELETE CASCADE,
    path       TEXT NOT NULL CHECK (path !~ '(^/|\.\.)' AND length(path) BETWEEN 1 AND 256),
    sha256     TEXT NOT NULL,
    size       INTEGER NOT NULL,
    PRIMARY KEY (skill_id, path),
    FOREIGN KEY (owner_id, sha256) REFERENCES blobs (owner_id, sha256)
);

-- Append-only skill history. before/after are blob hashes of a full JSON snapshot of the skill.
CREATE TABLE skill_ledger (
    id          UUID PRIMARY KEY,
    owner_id    UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    skill_id    UUID,              -- survives deletion of the skill (no FK on purpose)
    skill_name  TEXT NOT NULL,
    version     INTEGER NOT NULL,
    actor       TEXT NOT NULL CHECK (actor IN ('user', 'agent', 'review', 'curator', 'import')),
    action      TEXT NOT NULL CHECK (action IN ('create', 'patch', 'edit', 'write_file', 'remove_file', 'delete',
                                                'archive', 'restore', 'rollback', 'pin', 'unpin', 'lock', 'unlock', 'stale')),
    before_hash TEXT,
    after_hash  TEXT,
    evidence    JSONB NOT NULL DEFAULT '{}',
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX skill_ledger_skill ON skill_ledger (owner_id, skill_name, created_at DESC);

-- "Learned" cards: every change the learning loop applied or proposes.
-- status: applied (live, can be undone), pending (waits for approval), rejected, undone, expired.
CREATE TABLE learning_events (
    id              UUID PRIMARY KEY,
    owner_id        UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    kind            TEXT NOT NULL CHECK (kind IN ('memory', 'skill')),
    action          TEXT NOT NULL,
    status          TEXT NOT NULL CHECK (status IN ('applied', 'pending', 'rejected', 'undone', 'expired')),
    origin          TEXT NOT NULL CHECK (origin IN ('agent', 'review', 'curator', 'import')),
    summary         TEXT NOT NULL,
    -- what to do (pending) and how to reverse it (applied)
    proposal        JSONB NOT NULL DEFAULT '{}',
    undo            JSONB NOT NULL DEFAULT '{}',
    memory_id       UUID,
    skill_name      TEXT,
    ledger_id       UUID,
    conversation_id UUID REFERENCES conversations (id) ON DELETE SET NULL,
    run_id          UUID,
    tainted         BOOLEAN NOT NULL DEFAULT FALSE,
    taint_reasons   JSONB NOT NULL DEFAULT '[]',
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    decided_at      TIMESTAMPTZ
);
CREATE INDEX learning_events_owner ON learning_events (owner_id, created_at DESC);
CREATE INDEX learning_events_conversation ON learning_events (conversation_id, created_at);

-- Per-conversation review bookkeeping (when the background review last looked).
CREATE TABLE learning_review_state (
    conversation_id   UUID PRIMARY KEY REFERENCES conversations (id) ON DELETE CASCADE,
    owner_id          UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    reviewed_through  TIMESTAMPTZ,       -- messages up to here have been reviewed
    turns_since       INTEGER NOT NULL DEFAULT 0,
    tool_steps_since  INTEGER NOT NULL DEFAULT 0,
    last_review_at    TIMESTAMPTZ,
    last_result       JSONB
);

-- Per-user learning settings and curator bookkeeping.
CREATE TABLE learning_settings (
    owner_id         UUID PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
    memory_enabled   BOOLEAN NOT NULL DEFAULT TRUE,   -- inject + memory tool
    review_enabled   BOOLEAN NOT NULL DEFAULT TRUE,   -- background review
    auto_apply       BOOLEAN NOT NULL DEFAULT TRUE,   -- untainted review writes apply at once
    last_curated_at  TIMESTAMPTZ,
    last_curator_report JSONB
);

DO $$
DECLARE t TEXT;
BEGIN
    FOREACH t IN ARRAY ARRAY['blobs', 'memory_entries', 'skills', 'skill_files', 'learning_events',
                             'learning_review_state', 'learning_settings'] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', t);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', t);
        EXECUTE format(
            'CREATE POLICY tenant_isolation ON %I USING (owner_id = nullif(current_setting(''harness.user_id'', true), '''')::uuid) '
            'WITH CHECK (owner_id = nullif(current_setting(''harness.user_id'', true), '''')::uuid)', t);
    END LOOP;
END $$;

-- The ledger is append-only: only SELECT and INSERT policies, so UPDATE and DELETE match no rows.
ALTER TABLE skill_ledger ENABLE ROW LEVEL SECURITY;
ALTER TABLE skill_ledger FORCE ROW LEVEL SECURITY;
CREATE POLICY ledger_read ON skill_ledger FOR SELECT
    USING (owner_id = nullif(current_setting('harness.user_id', true), '')::uuid);
CREATE POLICY ledger_append ON skill_ledger FOR INSERT
    WITH CHECK (owner_id = nullif(current_setting('harness.user_id', true), '')::uuid);

-- The curator enumerates owners with learning data (ids only) under harness.system.
CREATE POLICY system_maintenance ON learning_settings USING (current_setting('harness.system', true) = 'on');
CREATE POLICY system_maintenance ON memory_entries FOR SELECT USING (current_setting('harness.system', true) = 'on');
CREATE POLICY system_maintenance ON skills FOR SELECT USING (current_setting('harness.system', true) = 'on');
