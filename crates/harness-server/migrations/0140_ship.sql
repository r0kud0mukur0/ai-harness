-- /ship: prepare a pull request from a remote agent session, publish on an
-- explicit user action, and watch it for at most seven days.

-- One row per ship request. `head_revision` is the reviewed commit: publishing
-- re-checks it against the live workspace, so a code or ref change invalidates
-- an outdated review. `monitor` (JSONB) holds {enabled, expires_at,
-- next_check_at, last_seen, last_error} for the bounded PR watcher.
CREATE TABLE ship_requests (
    id            UUID PRIMARY KEY,
    owner_id      UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    -- The connected workspace (harness-cli agent session) this request ships from.
    -- Deleting the session revokes the request and its monitor.
    session_id    UUID NOT NULL REFERENCES agent_sessions (id) ON DELETE CASCADE,
    status        TEXT NOT NULL DEFAULT 'preparing'
                  CHECK (status IN ('preparing', 'ready', 'failed', 'publishing', 'uncertain', 'published', 'cancelled')),
    error         TEXT,
    title         TEXT NOT NULL DEFAULT '',
    body          TEXT NOT NULL DEFAULT '',
    base_branch   TEXT NOT NULL DEFAULT '',
    head_branch   TEXT NOT NULL DEFAULT '',
    head_revision TEXT NOT NULL DEFAULT '',
    -- "owner/repo" parsed from the origin remote; empty when it is not a GitHub remote.
    repo          TEXT NOT NULL DEFAULT '',
    gh_available  BOOLEAN NOT NULL DEFAULT false,
    -- The user-chosen checks command run during preparation ("" = none).
    checks_cmd    TEXT NOT NULL DEFAULT '',
    summary       TEXT NOT NULL DEFAULT '',
    diff_stat     TEXT NOT NULL DEFAULT '',
    diff          TEXT NOT NULL DEFAULT '',
    checks        TEXT NOT NULL DEFAULT '',
    -- The detached run that prepared or published (for live events and cancel).
    run_id        UUID,
    pr_url        TEXT,
    pr_number     INTEGER,
    pr_repo       TEXT,
    pr_head       TEXT,
    published_at  TIMESTAMPTZ,
    monitor       JSONB,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX ship_requests_owner ON ship_requests (owner_id, created_at DESC);
-- The scheduler claims due monitors with FOR UPDATE SKIP LOCKED on this scan.
CREATE INDEX ship_requests_monitor_due ON ship_requests (((monitor->>'next_check_at')))
    WHERE monitor IS NOT NULL AND (monitor->>'enabled')::boolean;

ALTER TABLE ship_requests ENABLE ROW LEVEL SECURITY;
ALTER TABLE ship_requests FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON ship_requests
    USING (owner_id = nullif(current_setting('harness.user_id', true), '')::uuid)
    WITH CHECK (owner_id = nullif(current_setting('harness.user_id', true), '')::uuid);

-- Startup recovery: a run never survives a restart, so in-flight prepares fail
-- and in-flight publishes become uncertain (the PR may or may not exist).
CREATE POLICY system_maintenance ON ship_requests
    USING (current_setting('harness.system', true) = 'on')
    WITH CHECK (current_setting('harness.system', true) = 'on');

-- Ship notices (published, monitor stopped, PR merged/closed, checks failing,
-- changes requested) ride the inbox like job results do.
ALTER TABLE inbox_items DROP CONSTRAINT inbox_items_kind_check;
ALTER TABLE inbox_items ADD CONSTRAINT inbox_items_kind_check CHECK (kind IN ('job_result', 'job_failed', 'notice', 'ship_update'));
