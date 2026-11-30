CREATE TABLE mcp_tasks (
    id                  UUID PRIMARY KEY,
    owner_id            UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    server_id           UUID NOT NULL,
    server_name         TEXT NOT NULL,
    run_id              UUID NOT NULL,
    conversation_id     UUID NOT NULL,
    provider_task_id    TEXT NOT NULL CHECK (length(provider_task_id) BETWEEN 1 AND 512),
    tool_name           TEXT NOT NULL,
    status              TEXT NOT NULL CHECK (status IN ('working', 'input_required', 'cancel_requested', 'completed', 'failed', 'cancelled', 'expired', 'unknown')),
    status_message      TEXT,
    progress            JSONB,
    result              JSONB,
    result_preview      TEXT,
    result_truncated    BOOLEAN NOT NULL DEFAULT FALSE,
    error               TEXT,
    poll_interval_ms    INTEGER NOT NULL DEFAULT 1000 CHECK (poll_interval_ms BETWEEN 1000 AND 30000),
    provider_created_at TEXT,
    provider_updated_at TEXT,
    expires_at          TIMESTAMPTZ NOT NULL,
    cancel_requested_at TIMESTAMPTZ,
    input_rounds        SMALLINT NOT NULL DEFAULT 0 CHECK (input_rounds BETWEEN 0 AND 8),
    input_keys          TEXT[] NOT NULL DEFAULT '{}' CHECK (cardinality(input_keys) <= 64),
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (owner_id, server_id, provider_task_id)
);
CREATE INDEX mcp_tasks_owner_updated ON mcp_tasks (owner_id, updated_at DESC);
CREATE INDEX mcp_tasks_active ON mcp_tasks (status) WHERE status IN ('working', 'input_required', 'cancel_requested');
CREATE INDEX mcp_tasks_server ON mcp_tasks (server_id) WHERE status IN ('working', 'input_required', 'cancel_requested');
CREATE INDEX mcp_tasks_run ON mcp_tasks (run_id) WHERE status IN ('working', 'input_required', 'cancel_requested');

CREATE TABLE mcp_elicitations (
    id              UUID PRIMARY KEY,
    owner_id        UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    server_id       UUID NOT NULL,
    server_name     TEXT NOT NULL,
    run_id          UUID NOT NULL,
    conversation_id UUID NOT NULL,
    task_id         UUID REFERENCES mcp_tasks (id) ON DELETE CASCADE,
    request_key     TEXT NOT NULL CHECK (length(request_key) <= 512),
    mode            TEXT NOT NULL CHECK (mode IN ('form', 'url')),
    message         TEXT NOT NULL,
    schema          JSONB,
    url             TEXT,
    status          TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'accepted', 'declined', 'cancelled', 'expired', 'unsupported')),
    response        JSONB,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at      TIMESTAMPTZ NOT NULL,
    resolved_at     TIMESTAMPTZ,
    CHECK ((mode = 'form' AND schema IS NOT NULL AND url IS NULL) OR (mode = 'url' AND schema IS NULL AND url IS NOT NULL))
);
CREATE INDEX mcp_elicitations_owner_pending ON mcp_elicitations (owner_id, created_at) WHERE status = 'pending';
CREATE UNIQUE INDEX mcp_elicitations_task_key ON mcp_elicitations (task_id, request_key) WHERE task_id IS NOT NULL;
CREATE INDEX mcp_elicitations_run ON mcp_elicitations (run_id) WHERE status = 'pending';
CREATE INDEX mcp_elicitations_server ON mcp_elicitations (server_id) WHERE status = 'pending';

DO $$
DECLARE t TEXT;
BEGIN
    FOREACH t IN ARRAY ARRAY['mcp_tasks', 'mcp_elicitations'] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', t);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', t);
        EXECUTE format(
            'CREATE POLICY tenant_isolation ON %I USING (owner_id = nullif(current_setting(''harness.user_id'', true), '''')::uuid) '
            'WITH CHECK (owner_id = nullif(current_setting(''harness.user_id'', true), '''')::uuid)', t);
        EXECUTE format('CREATE POLICY system_maintenance ON %I USING (current_setting(''harness.system'', true) = ''on'')', t);
    END LOOP;
END $$;
