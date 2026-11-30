-- Remote control: CLI agent sessions and the approval audit log.

-- A conversation driven by `harness-cli agent` on someone's computer. The
-- model's tools (shell, files) run on that computer; any signed-in client can
-- watch, send messages, stop runs and answer approvals.
CREATE TABLE agent_sessions (
    id              UUID PRIMARY KEY,
    owner_id        UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    conversation_id UUID NOT NULL UNIQUE REFERENCES conversations (id) ON DELETE CASCADE,
    host            TEXT NOT NULL,
    cwd             TEXT NOT NULL,
    os              TEXT NOT NULL DEFAULT '',
    shell           TEXT NOT NULL DEFAULT '',
    -- ask: reads run, writes and shell need approval; edits: writes run too; yolo: everything runs.
    mode            TEXT NOT NULL DEFAULT 'ask' CHECK (mode IN ('ask', 'edits', 'yolo')),
    -- "Always allow" answers: [{"tool": "write_file"}, {"tool": "run_shell", "command": "cargo test"}]
    allow_rules     JSONB NOT NULL DEFAULT '[]',
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_seen_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX agent_sessions_owner ON agent_sessions (owner_id, last_seen_at DESC);

-- Every approval prompt and its answer (who, when), for any kind of tool.
CREATE TABLE approvals (
    id          UUID PRIMARY KEY,
    owner_id    UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    run_id      UUID NOT NULL,
    tool        TEXT NOT NULL,
    summary     TEXT NOT NULL,
    arguments   JSONB NOT NULL DEFAULT '{}',
    decision    TEXT CHECK (decision IN ('approved', 'denied', 'cancelled', 'expired')),
    always      TEXT,
    decided_by  TEXT,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    decided_at  TIMESTAMPTZ
);
CREATE INDEX approvals_run ON approvals (run_id);

DO $$
DECLARE t TEXT;
BEGIN
    FOREACH t IN ARRAY ARRAY['agent_sessions', 'approvals'] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', t);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', t);
        EXECUTE format(
            'CREATE POLICY tenant_isolation ON %I USING (owner_id = nullif(current_setting(''harness.user_id'', true), '''')::uuid) '
            'WITH CHECK (owner_id = nullif(current_setting(''harness.user_id'', true), '''')::uuid)', t);
    END LOOP;
END $$;

-- Startup recovery closes approvals left open by a previous process.
CREATE POLICY system_maintenance ON approvals USING (current_setting('harness.system', true) = 'on');
