-- Importer workstream (0050-0059): Google sign-in, folders, tags, prompt library,
-- model presets, groups with grants, share links, admin settings and the
-- OpenWebUI importer's bookkeeping.

-- ---------- server settings (admin-managed, server-internal) ----------
CREATE TABLE server_settings (
    key        TEXT PRIMARY KEY,
    value      JSONB NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_by UUID REFERENCES users (id) ON DELETE SET NULL
);

-- ---------- users ----------
-- placeholder: created by the importer for someone who has not signed in yet;
-- claimed by Google sign-in (same sub or verified email) or by an email invite.
ALTER TABLE users
    ADD COLUMN placeholder BOOLEAN NOT NULL DEFAULT FALSE,
    ADD COLUMN legacy_id   TEXT UNIQUE,
    ADD COLUMN avatar_url  TEXT;

-- ---------- OAuth (server-internal, never read through RLS) ----------
-- A sign-in in flight: Harness is the OAuth client of Google and the
-- authorization server of its own apps (web, iOS) at the same time.
CREATE TABLE oauth_flows (
    state_hash       BYTEA PRIMARY KEY,
    provider         TEXT NOT NULL,
    client_id        TEXT NOT NULL,
    redirect_uri     TEXT NOT NULL,
    client_state     TEXT NOT NULL,
    client_challenge TEXT NOT NULL,
    nonce            TEXT NOT NULL,
    pkce_verifier    TEXT NOT NULL,
    invite           TEXT,
    device_name      TEXT NOT NULL DEFAULT '',
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at       TIMESTAMPTZ NOT NULL
);

-- One-time authorization codes handed to the app; exchanged with the PKCE verifier.
CREATE TABLE oauth_codes (
    code_hash        BYTEA PRIMARY KEY,
    user_id          UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    client_id        TEXT NOT NULL,
    redirect_uri     TEXT NOT NULL,
    client_challenge TEXT NOT NULL,
    device_name      TEXT NOT NULL DEFAULT '',
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at       TIMESTAMPTZ NOT NULL,
    used_at          TIMESTAMPTZ
);

-- ---------- folders ----------
CREATE TABLE folders (
    id         UUID PRIMARY KEY,
    owner_id   UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    parent_id  UUID REFERENCES folders (id) ON DELETE CASCADE,
    name       TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 200),
    expanded   BOOLEAN NOT NULL DEFAULT TRUE,
    legacy_id  TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (owner_id, legacy_id)
);
CREATE INDEX folders_owner ON folders (owner_id);

-- ---------- model presets (system prompt + model + params) ----------
CREATE TABLE model_presets (
    id            UUID PRIMARY KEY,
    owner_id      UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name          TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 200),
    description   TEXT NOT NULL DEFAULT '',
    base_model    TEXT NOT NULL,
    system_prompt TEXT,
    params        JSONB NOT NULL DEFAULT '{}',
    legacy_id     TEXT,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (owner_id, legacy_id)
);

-- ---------- conversations / messages: folder, preset, tags, legacy ids ----------
ALTER TABLE conversations
    ADD COLUMN folder_id UUID REFERENCES folders (id) ON DELETE SET NULL,
    ADD COLUMN preset_id UUID REFERENCES model_presets (id) ON DELETE SET NULL,
    ADD COLUMN params    JSONB,
    ADD COLUMN legacy_id TEXT,
    ADD CONSTRAINT conversations_owner_legacy UNIQUE (owner_id, legacy_id);
CREATE INDEX conversations_folder ON conversations (folder_id) WHERE folder_id IS NOT NULL;

ALTER TABLE messages
    ADD COLUMN legacy_id TEXT,
    ADD CONSTRAINT messages_conversation_legacy UNIQUE (conversation_id, legacy_id);

CREATE TABLE conversation_tags (
    owner_id        UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    conversation_id UUID NOT NULL REFERENCES conversations (id) ON DELETE CASCADE,
    tag             TEXT NOT NULL CHECK (tag = lower(tag) AND length(tag) BETWEEN 1 AND 64),
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (conversation_id, tag)
);
CREATE INDEX conversation_tags_owner ON conversation_tags (owner_id, tag);

-- ---------- prompt library (slash commands) with version history ----------
CREATE TABLE prompts (
    id         UUID PRIMARY KEY,
    owner_id   UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    command    TEXT NOT NULL CHECK (command ~ '^[a-z0-9][a-z0-9_-]{0,63}$'),
    title      TEXT NOT NULL,
    content    TEXT NOT NULL,
    tags       TEXT[] NOT NULL DEFAULT '{}',
    legacy_id  TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (owner_id, command),
    UNIQUE (owner_id, legacy_id)
);

CREATE TABLE prompt_versions (
    id         UUID PRIMARY KEY,
    owner_id   UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    prompt_id  UUID NOT NULL REFERENCES prompts (id) ON DELETE CASCADE,
    title      TEXT NOT NULL,
    content    TEXT NOT NULL,
    note       TEXT NOT NULL DEFAULT '',
    legacy_id  TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (prompt_id, legacy_id)
);
CREATE INDEX prompt_versions_prompt ON prompt_versions (prompt_id, created_at);

-- ---------- groups and grants (admin-managed, server-internal) ----------
CREATE TABLE groups (
    id          UUID PRIMARY KEY,
    name        TEXT NOT NULL UNIQUE,
    description TEXT NOT NULL DEFAULT '',
    permissions JSONB NOT NULL DEFAULT '{}',
    legacy_id   TEXT UNIQUE,
    created_by  UUID REFERENCES users (id) ON DELETE SET NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE group_members (
    group_id   UUID NOT NULL REFERENCES groups (id) ON DELETE CASCADE,
    user_id    UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (group_id, user_id)
);
CREATE INDEX group_members_user ON group_members (user_id);

-- Generic access grant. resource_type 'kb' is reserved for knowledge bases
-- (owned by the RAG workstream); 'preset' and 'prompt' are enforced here.
CREATE TABLE grants (
    id             UUID PRIMARY KEY,
    resource_type  TEXT NOT NULL CHECK (resource_type IN ('preset', 'prompt', 'kb')),
    resource_id    UUID NOT NULL,
    principal_type TEXT NOT NULL CHECK (principal_type IN ('group', 'user')),
    principal_id   UUID NOT NULL,
    permission     TEXT NOT NULL DEFAULT 'read' CHECK (permission IN ('read', 'write')),
    created_by     UUID REFERENCES users (id) ON DELETE SET NULL,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (resource_type, resource_id, principal_type, principal_id)
);
CREATE INDEX grants_resource ON grants (resource_type, resource_id);

-- True when the current tenant may read resource (type, id) through a grant.
CREATE FUNCTION harness_granted(rtype TEXT, rid UUID) RETURNS BOOLEAN
LANGUAGE sql STABLE AS $$
    SELECT EXISTS (
        SELECT 1 FROM grants g
        WHERE g.resource_type = rtype AND g.resource_id = rid
          AND ((g.principal_type = 'user' AND g.principal_id = nullif(current_setting('harness.user_id', true), '')::uuid)
            OR (g.principal_type = 'group' AND g.principal_id IN (
                    SELECT gm.group_id FROM group_members gm
                    WHERE gm.user_id = nullif(current_setting('harness.user_id', true), '')::uuid)))
    )
$$;

-- ---------- read-only share links (server-internal) ----------
-- The token is kept so the owner can copy the link again; links only reach
-- people who already pass Cloudflare Access, and revoking is one UPDATE.
CREATE TABLE conversation_shares (
    id              UUID PRIMARY KEY,
    owner_id        UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    conversation_id UUID NOT NULL UNIQUE REFERENCES conversations (id) ON DELETE CASCADE,
    token           TEXT NOT NULL UNIQUE,
    title           TEXT,
    snapshot        JSONB NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    revoked_at      TIMESTAMPTZ
);
CREATE INDEX conversation_shares_owner ON conversation_shares (owner_id, conversation_id);

-- ---------- importer bookkeeping ----------
-- Legacy items Harness has no home for yet (skills, memories, knowledge and file
-- metadata), kept verbatim with provenance so later workstreams can adopt them.
CREATE TABLE legacy_imports (
    source     TEXT NOT NULL,
    kind       TEXT NOT NULL,
    legacy_id  TEXT NOT NULL,
    owner_id   UUID REFERENCES users (id) ON DELETE CASCADE,
    payload    JSONB NOT NULL,
    adopted_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (source, kind, legacy_id)
);

CREATE TABLE import_runs (
    id          UUID PRIMARY KEY,
    source      TEXT NOT NULL,
    dry_run     BOOLEAN NOT NULL,
    report      JSONB NOT NULL,
    started_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    finished_at TIMESTAMPTZ
);

-- ---------- row-level security ----------
DO $$
DECLARE t TEXT;
BEGIN
    FOREACH t IN ARRAY ARRAY['folders', 'conversation_tags', 'prompt_versions'] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', t);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', t);
        EXECUTE format(
            'CREATE POLICY tenant_isolation ON %I USING (owner_id = nullif(current_setting(''harness.user_id'', true), '''')::uuid) '
            'WITH CHECK (owner_id = nullif(current_setting(''harness.user_id'', true), '''')::uuid)', t);
    END LOOP;
END $$;

-- Presets and prompts: the owner has full access; anyone granted may read.
ALTER TABLE model_presets ENABLE ROW LEVEL SECURITY;
ALTER TABLE model_presets FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON model_presets
    USING (owner_id = nullif(current_setting('harness.user_id', true), '')::uuid)
    WITH CHECK (owner_id = nullif(current_setting('harness.user_id', true), '')::uuid);
CREATE POLICY granted_read ON model_presets FOR SELECT USING (harness_granted('preset', id));

ALTER TABLE prompts ENABLE ROW LEVEL SECURITY;
ALTER TABLE prompts FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON prompts
    USING (owner_id = nullif(current_setting('harness.user_id', true), '')::uuid)
    WITH CHECK (owner_id = nullif(current_setting('harness.user_id', true), '')::uuid);
CREATE POLICY granted_read ON prompts FOR SELECT USING (harness_granted('prompt', id));

-- Admin usage statistics: read-only aggregate access, only in a transaction
-- that set harness.stats = 'on' (see admin.rs; admins only).
CREATE POLICY admin_stats ON conversations FOR SELECT USING (current_setting('harness.stats', true) = 'on');
CREATE POLICY admin_stats ON messages FOR SELECT USING (current_setting('harness.stats', true) = 'on');
CREATE POLICY admin_stats ON runs FOR SELECT USING (current_setting('harness.stats', true) = 'on');
