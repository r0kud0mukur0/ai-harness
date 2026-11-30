-- Sandbox workstream: egress rules and log, sealed secrets, MCP servers,
-- conversation summaries (context compaction).
--
-- RLS: rows with owner_id = NULL are "global" (set by an admin). Users can read
-- global rows and read/write their own; global rows are written only inside a
-- system transaction (harness.system = 'on'), which the API opens for admins.

CREATE TABLE egress_rules (
    id         UUID PRIMARY KEY,
    owner_id   UUID REFERENCES users (id) ON DELETE CASCADE,
    pattern    TEXT NOT NULL CHECK (length(pattern) BETWEEN 1 AND 255),
    action     TEXT NOT NULL CHECK (action IN ('allow', 'deny')),
    created_by UUID REFERENCES users (id) ON DELETE SET NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE NULLS NOT DISTINCT (owner_id, pattern, action)
);

CREATE TABLE egress_log (
    id          BIGSERIAL PRIMARY KEY,
    owner_id    UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    at          TIMESTAMPTZ NOT NULL,
    method      TEXT NOT NULL,
    host        TEXT NOT NULL,
    port        INTEGER NOT NULL,
    decision    TEXT NOT NULL CHECK (decision IN ('allowed', 'denied')),
    reason      TEXT NOT NULL DEFAULT '',
    bytes_up    BIGINT NOT NULL DEFAULT 0,
    bytes_down  BIGINT NOT NULL DEFAULT 0,
    duration_ms BIGINT NOT NULL DEFAULT 0,
    secrets     TEXT[] NOT NULL DEFAULT '{}'
);
CREATE INDEX egress_log_owner_at ON egress_log (owner_id, at DESC);
CREATE INDEX egress_log_at ON egress_log (at);

-- Secret values are sealed (XChaCha20-Poly1305, key outside the database,
-- owner id and name bound as associated data). Values are never returned by the API.
CREATE TABLE user_secrets (
    owner_id   UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name       TEXT NOT NULL CHECK (name ~ '^[A-Za-z0-9_]{1,64}$'),
    hosts      TEXT[] NOT NULL CHECK (cardinality(hosts) BETWEEN 1 AND 32),
    nonce      BYTEA NOT NULL,
    ciphertext BYTEA NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (owner_id, name)
);

CREATE TABLE mcp_servers (
    id         UUID PRIMARY KEY,
    owner_id   UUID REFERENCES users (id) ON DELETE CASCADE,
    name       TEXT NOT NULL CHECK (name ~ '^[a-z0-9_]{1,32}$'),
    transport  TEXT NOT NULL CHECK (transport IN ('http', 'stdio')),
    url        TEXT,
    command    TEXT,
    -- Header values may hold {{secret:NAME}} placeholders, filled from the creator's secrets.
    headers    JSONB NOT NULL DEFAULT '{}',
    enabled    BOOLEAN NOT NULL DEFAULT TRUE,
    -- Output of untrusted servers marks the run as tainted (see runs).
    trusted    BOOLEAN NOT NULL DEFAULT FALSE,
    tools      JSONB NOT NULL DEFAULT '[]',
    last_error TEXT,
    checked_at TIMESTAMPTZ,
    created_by UUID REFERENCES users (id) ON DELETE SET NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE NULLS NOT DISTINCT (owner_id, name),
    CHECK ((transport = 'http' AND url IS NOT NULL) OR (transport = 'stdio' AND command IS NOT NULL))
);

CREATE TABLE conversation_summaries (
    id                 UUID PRIMARY KEY,
    owner_id           UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    conversation_id    UUID NOT NULL REFERENCES conversations (id) ON DELETE CASCADE,
    -- The summary replaces every message up to and including this one on its branch.
    through_message_id UUID NOT NULL REFERENCES messages (id) ON DELETE CASCADE,
    summary            TEXT NOT NULL,
    created_at         TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX conversation_summaries_conv ON conversation_summaries (conversation_id, created_at DESC);

-- A starting allow list for package managers and source hosting (admins can edit it).
INSERT INTO egress_rules (id, owner_id, pattern, action) VALUES
    ('01936f00-0000-7000-8000-000000000001', NULL, 'pypi.org', 'allow'),
    ('01936f00-0000-7000-8000-000000000002', NULL, 'files.pythonhosted.org', 'allow'),
    ('01936f00-0000-7000-8000-000000000003', NULL, '*.github.com', 'allow'),
    ('01936f00-0000-7000-8000-000000000004', NULL, '*.githubusercontent.com', 'allow'),
    ('01936f00-0000-7000-8000-000000000005', NULL, 'registry.npmjs.org', 'allow'),
    ('01936f00-0000-7000-8000-000000000006', NULL, 'crates.io', 'allow'),
    ('01936f00-0000-7000-8000-000000000007', NULL, 'static.crates.io', 'allow'),
    ('01936f00-0000-7000-8000-000000000008', NULL, 'index.crates.io', 'allow'),
    ('01936f00-0000-7000-8000-000000000009', NULL, 'deb.debian.org', 'allow');

DO $$
DECLARE t TEXT;
BEGIN
    -- Strictly per-user tables.
    FOREACH t IN ARRAY ARRAY['egress_log', 'user_secrets', 'conversation_summaries'] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', t);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', t);
        EXECUTE format(
            'CREATE POLICY tenant_isolation ON %I USING (owner_id = nullif(current_setting(''harness.user_id'', true), '''')::uuid) '
            'WITH CHECK (owner_id = nullif(current_setting(''harness.user_id'', true), '''')::uuid)', t);
        EXECUTE format('CREATE POLICY system_maintenance ON %I USING (current_setting(''harness.system'', true) = ''on'')', t);
    END LOOP;
    -- Per-user tables with admin-managed global rows.
    FOREACH t IN ARRAY ARRAY['egress_rules', 'mcp_servers'] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', t);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', t);
        EXECUTE format(
            'CREATE POLICY tenant_isolation ON %I USING (owner_id = nullif(current_setting(''harness.user_id'', true), '''')::uuid) '
            'WITH CHECK (owner_id = nullif(current_setting(''harness.user_id'', true), '''')::uuid)', t);
        EXECUTE format('CREATE POLICY read_global ON %I FOR SELECT USING (owner_id IS NULL)', t);
        EXECUTE format('CREATE POLICY system_maintenance ON %I USING (current_setting(''harness.system'', true) = ''on'')', t);
    END LOOP;
END $$;
