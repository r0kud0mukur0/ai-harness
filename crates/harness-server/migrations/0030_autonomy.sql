-- Phase 4: autonomy. Scheduled jobs, the inbox, push devices, subagent runs,
-- per-user budgets and the emergency stop. Every user table carries owner_id
-- and the same tenant_isolation policy as 0001; the scheduler and push sender
-- work in system transactions (harness.system = 'on').

-- Where a conversation came from: typed chat, a scheduled job, or a subagent of another run.
-- Only 'chat' conversations appear in the sidebar list; the others open from the inbox or a parent run.
ALTER TABLE conversations
    ADD COLUMN origin TEXT NOT NULL DEFAULT 'chat' CHECK (origin IN ('chat', 'job', 'subagent')),
    ADD COLUMN parent_conversation_id UUID REFERENCES conversations (id) ON DELETE CASCADE;

-- Child runs (delegate_task) point at the run that spawned them.
ALTER TABLE runs ADD COLUMN parent_run_id UUID REFERENCES runs (id) ON DELETE CASCADE;
CREATE INDEX runs_parent ON runs (parent_run_id) WHERE parent_run_id IS NOT NULL;

CREATE TABLE schedules (
    id              UUID PRIMARY KEY,
    owner_id        UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name            TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 120),
    kind            TEXT NOT NULL CHECK (kind IN ('cron', 'interval', 'once', 'rrule')),
    expr            TEXT NOT NULL,
    tz              TEXT NOT NULL DEFAULT 'UTC',
    prompt          TEXT NOT NULL CHECK (length(prompt) BETWEEN 1 AND 20000),
    model           TEXT,
    enabled         BOOLEAN NOT NULL DEFAULT TRUE,
    notify          BOOLEAN NOT NULL DEFAULT TRUE,
    -- Per-job budget; NULL = the server default for jobs.
    max_steps       INTEGER CHECK (max_steps BETWEEN 1 AND 50),
    max_tokens      INTEGER CHECK (max_tokens BETWEEN 100 AND 2000000),
    max_seconds     INTEGER CHECK (max_seconds BETWEEN 10 AND 86400),
    next_run_at     TIMESTAMPTZ,
    last_run_at     TIMESTAMPTZ,
    last_status     TEXT,
    running_run_id  UUID,
    failure_streak  INTEGER NOT NULL DEFAULT 0,
    last_nudge_at   TIMESTAMPTZ,
    -- 'user' (API), or 'chat' when the agent created it with the schedule tool.
    created_via     TEXT NOT NULL DEFAULT 'user' CHECK (created_via IN ('user', 'chat')),
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX schedules_due ON schedules (next_run_at) WHERE enabled AND next_run_at IS NOT NULL;
CREATE INDEX schedules_owner ON schedules (owner_id, created_at);

-- One row per execution of a schedule.
CREATE TABLE schedule_runs (
    id              UUID PRIMARY KEY,
    owner_id        UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    schedule_id     UUID NOT NULL REFERENCES schedules (id) ON DELETE CASCADE,
    run_id          UUID REFERENCES runs (id) ON DELETE SET NULL,
    conversation_id UUID REFERENCES conversations (id) ON DELETE SET NULL,
    trigger         TEXT NOT NULL DEFAULT 'schedule' CHECK (trigger IN ('schedule', 'manual')),
    status          TEXT NOT NULL CHECK (status IN ('running', 'done', 'failed', 'cancelled', 'skipped')),
    error           TEXT,
    tokens          BIGINT NOT NULL DEFAULT 0,
    steps           INTEGER NOT NULL DEFAULT 0,
    seconds         DOUBLE PRECISION NOT NULL DEFAULT 0,
    started_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    ended_at        TIMESTAMPTZ
);
CREATE INDEX schedule_runs_schedule ON schedule_runs (schedule_id, started_at DESC);

CREATE TABLE inbox_items (
    id              UUID PRIMARY KEY,
    owner_id        UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    kind            TEXT NOT NULL CHECK (kind IN ('job_result', 'job_failed', 'notice')),
    title           TEXT NOT NULL,
    body            TEXT NOT NULL DEFAULT '',
    conversation_id UUID REFERENCES conversations (id) ON DELETE SET NULL,
    run_id          UUID REFERENCES runs (id) ON DELETE SET NULL,
    schedule_id     UUID REFERENCES schedules (id) ON DELETE SET NULL,
    read_at         TIMESTAMPTZ,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX inbox_owner_created ON inbox_items (owner_id, created_at DESC);
CREATE INDEX inbox_unread ON inbox_items (owner_id) WHERE read_at IS NULL;

-- APNs device tokens. One token belongs to at most one account (enforced by the server
-- in a system transaction, because RLS hides other users' rows).
CREATE TABLE devices (
    id            UUID PRIMARY KEY,
    owner_id      UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    platform      TEXT NOT NULL DEFAULT 'ios' CHECK (platform IN ('ios')),
    token         TEXT NOT NULL CHECK (token ~ '^[0-9a-f]{32,200}$'),
    environment   TEXT NOT NULL CHECK (environment IN ('sandbox', 'production')),
    bundle_id     TEXT NOT NULL,
    label         TEXT NOT NULL DEFAULT '',
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_seen_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    disabled_at   TIMESTAMPTZ,
    last_error    TEXT,
    UNIQUE (token)
);
CREATE INDEX devices_owner ON devices (owner_id);

-- Per-user autonomy controls. Users may pause/resume themselves; limits are set by admins.
CREATE TABLE autonomy_settings (
    owner_id         UUID PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
    paused           BOOLEAN NOT NULL DEFAULT FALSE,
    paused_at        TIMESTAMPTZ,
    -- Daily allowances for unattended work; NULL = server default.
    daily_tokens     BIGINT CHECK (daily_tokens >= 0),
    daily_runs       INTEGER CHECK (daily_runs >= 0),
    max_schedules    INTEGER CHECK (max_schedules >= 0),
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Engine use by unattended work, per user, per day (UTC) and slot.
CREATE TABLE token_ledger (
    owner_id  UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    day       DATE NOT NULL,
    slot      TEXT NOT NULL CHECK (slot IN ('schedule', 'subagent')),
    tokens    BIGINT NOT NULL DEFAULT 0,
    steps     INTEGER NOT NULL DEFAULT 0,
    seconds   DOUBLE PRECISION NOT NULL DEFAULT 0,
    runs      INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (owner_id, day, slot)
);

-- Server-wide switches (global ESTOP). Server-internal, like user_sandboxes: no user reads it.
CREATE TABLE system_state (
    key        TEXT PRIMARY KEY,
    value      JSONB NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

DO $$
DECLARE t TEXT;
BEGIN
    FOREACH t IN ARRAY ARRAY['schedules', 'schedule_runs', 'inbox_items', 'devices', 'autonomy_settings', 'token_ledger'] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', t);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', t);
        EXECUTE format(
            'CREATE POLICY tenant_isolation ON %I USING (owner_id = nullif(current_setting(''harness.user_id'', true), '''')::uuid) '
            'WITH CHECK (owner_id = nullif(current_setting(''harness.user_id'', true), '''')::uuid)', t);
        -- The scheduler claims due jobs, the push sender reads tokens, admins set limits.
        EXECUTE format('CREATE POLICY system_maintenance ON %I USING (current_setting(''harness.system'', true) = ''on'')', t);
    END LOOP;
END $$;
