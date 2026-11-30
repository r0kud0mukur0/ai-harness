-- Durable admission and exactly-once completion, independent of conversation deletion.
CREATE TABLE autonomy_reservations (
    run_id UUID PRIMARY KEY,
    owner_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    admission_day DATE NOT NULL DEFAULT (now() AT TIME ZONE 'UTC')::date,
    kind TEXT NOT NULL CHECK (kind IN ('schedule', 'subagent')),
    reserved_tokens BIGINT NOT NULL CHECK (reserved_tokens > 0),
    state TEXT NOT NULL DEFAULT 'active' CHECK (state IN ('active', 'completed', 'recovered')),
    tokens BIGINT CHECK (tokens >= 0),
    measured_tokens BIGINT CHECK (measured_tokens >= 0),
    estimated_tokens BIGINT CHECK (estimated_tokens >= 0),
    estimated BOOLEAN,
    steps INTEGER,
    seconds DOUBLE PRECISION,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    completed_at TIMESTAMPTZ
);
CREATE INDEX autonomy_reservations_active ON autonomy_reservations(owner_id, admission_day) WHERE state = 'active';
ALTER TABLE autonomy_reservations ENABLE ROW LEVEL SECURITY;
ALTER TABLE autonomy_reservations FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON autonomy_reservations
 USING (owner_id = nullif(current_setting('harness.user_id', true), '')::uuid)
 WITH CHECK (owner_id = nullif(current_setting('harness.user_id', true), '')::uuid);
CREATE POLICY system_maintenance ON autonomy_reservations USING (current_setting('harness.system', true) = 'on');

-- Historical aggregate usage has no trustworthy measured/estimated split; leave it unclassified.
ALTER TABLE token_ledger ADD COLUMN measured_tokens BIGINT NOT NULL DEFAULT 0;
ALTER TABLE token_ledger ADD COLUMN estimated_tokens BIGINT NOT NULL DEFAULT 0;
ALTER TABLE schedule_runs ADD COLUMN estimated BOOLEAN;
INSERT INTO system_state(key, value) VALUES ('estop', '{"paused":false}') ON CONFLICT DO NOTHING;
