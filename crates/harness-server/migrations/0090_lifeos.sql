CREATE TABLE lifeos_profiles (
    owner_id UUID PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
    mission TEXT NOT NULL DEFAULT '' CHECK (length(mission) <= 4000),
    values_text TEXT NOT NULL DEFAULT '' CHECK (length(values_text) <= 4000),
    current_situation TEXT NOT NULL DEFAULT '' CHECK (length(current_situation) <= 4000),
    desired_state TEXT NOT NULL DEFAULT '' CHECK (length(desired_state) <= 4000),
    constraints TEXT NOT NULL DEFAULT '' CHECK (length(constraints) <= 4000),
    include_in_chat BOOLEAN NOT NULL DEFAULT FALSE,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE lifeos_items (
    id UUID PRIMARY KEY,
    owner_id UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK (kind IN ('project', 'goal', 'work_item')),
    title TEXT NOT NULL CHECK (length(title) BETWEEN 1 AND 160),
    current_state TEXT NOT NULL DEFAULT '' CHECK (length(current_state) <= 4000),
    desired_state TEXT NOT NULL DEFAULT '' CHECK (length(desired_state) <= 4000),
    actual_value DOUBLE PRECISION CHECK (actual_value IS NULL OR actual_value NOT IN ('NaN'::float8, 'Infinity'::float8, '-Infinity'::float8)),
    target_value DOUBLE PRECISION CHECK (target_value IS NULL OR target_value NOT IN ('NaN'::float8, 'Infinity'::float8, '-Infinity'::float8)),
    unit TEXT NOT NULL DEFAULT '' CHECK (length(unit) <= 40),
    due_date DATE,
    status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'in_progress', 'completed', 'archived')),
    parent_id UUID,
    include_in_chat BOOLEAN NOT NULL DEFAULT FALSE,
    revision INTEGER NOT NULL DEFAULT 1,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (owner_id, id),
    FOREIGN KEY (owner_id, parent_id) REFERENCES lifeos_items (owner_id, id) ON DELETE CASCADE,
    CHECK (parent_id IS NULL OR parent_id <> id)
);
CREATE INDEX lifeos_items_owner ON lifeos_items (owner_id, status, updated_at DESC);
CREATE INDEX lifeos_items_parent ON lifeos_items (owner_id, parent_id);

CREATE UNIQUE INDEX conversations_owner_id_id ON conversations (owner_id, id);
CREATE UNIQUE INDEX messages_owner_id_id ON messages (owner_id, id);
CREATE UNIQUE INDEX runs_owner_id_id ON runs (owner_id, id);

CREATE TABLE lifeos_criteria (
    id UUID PRIMARY KEY,
    owner_id UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    item_id UUID NOT NULL,
    conversation_id UUID,
    kind TEXT NOT NULL DEFAULT 'criterion' CHECK (kind IN ('criterion', 'constraint')),
    text TEXT NOT NULL CHECK (length(text) BETWEEN 1 AND 1000),
    status TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'pass', 'fail')),
    previous_status TEXT CHECK (previous_status IN ('pending', 'pass', 'fail')),
    stale BOOLEAN NOT NULL DEFAULT FALSE,
    evidence TEXT NOT NULL DEFAULT '' CHECK (length(evidence) <= 4000),
    source_kind TEXT NOT NULL DEFAULT 'user_attested' CHECK (source_kind IN ('user_attested', 'message', 'run', 'tool', 'test')),
    observed_at TIMESTAMPTZ,
    evidence_message_id UUID,
    evidence_run_id UUID,
    revision INTEGER NOT NULL DEFAULT 1,
    reviewed_item_revision INTEGER,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    FOREIGN KEY (owner_id, item_id) REFERENCES lifeos_items (owner_id, id) ON DELETE CASCADE,
    FOREIGN KEY (owner_id, conversation_id) REFERENCES conversations (owner_id, id) ON DELETE CASCADE,
    FOREIGN KEY (owner_id, evidence_message_id) REFERENCES messages (owner_id, id) ON DELETE CASCADE,
    FOREIGN KEY (owner_id, evidence_run_id) REFERENCES runs (owner_id, id) ON DELETE CASCADE,
    CHECK (status = 'pending' OR observed_at IS NOT NULL),
    CHECK (source_kind NOT IN ('tool', 'test') OR evidence_message_id IS NOT NULL OR evidence_run_id IS NOT NULL)
);
CREATE INDEX lifeos_criteria_item ON lifeos_criteria (owner_id, item_id, created_at);
CREATE INDEX lifeos_criteria_conversation ON lifeos_criteria (owner_id, conversation_id);

CREATE TABLE lifeos_captures (
    id UUID PRIMARY KEY,
    owner_id UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    source TEXT NOT NULL DEFAULT 'paste' CHECK (length(source) BETWEEN 1 AND 80),
    content TEXT NOT NULL DEFAULT '' CHECK (length(content) <= 20000),
    source_url TEXT CHECK (source_url IS NULL OR length(source_url) <= 2048),
    captured_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    source_timestamp TIMESTAMPTZ,
    valid_from TIMESTAMPTZ,
    valid_until TIMESTAMPTZ,
    dedupe_hash TEXT NOT NULL CHECK (dedupe_hash ~ '^[0-9a-f]{64}$'),
    state TEXT NOT NULL DEFAULT 'new' CHECK (state IN ('new', 'processing', 'ready', 'quarantined', 'failed', 'routed')),
    summary TEXT CHECK (summary IS NULL OR length(summary) <= 1000),
    suggested_destination JSONB,
    quarantine_flags JSONB NOT NULL DEFAULT '[]',
    error TEXT CHECK (error IS NULL OR length(error) <= 1000),
    retry_count INTEGER NOT NULL DEFAULT 0,
    routed_item_id UUID,
    routed_card_id UUID,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (owner_id, source, dedupe_hash),
    FOREIGN KEY (owner_id, routed_item_id) REFERENCES lifeos_items (owner_id, id) ON DELETE RESTRICT,
    CHECK (length(content) > 0 OR source_url IS NOT NULL),
    CHECK (valid_from IS NULL OR valid_until IS NULL OR valid_from < valid_until)
);
CREATE INDEX lifeos_captures_owner ON lifeos_captures (owner_id, captured_at DESC);
CREATE INDEX lifeos_captures_pending ON lifeos_captures (state, updated_at) WHERE state IN ('new', 'processing', 'failed');

CREATE TABLE lifeos_feedback (
    id UUID PRIMARY KEY,
    owner_id UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    message_id UUID NOT NULL,
    run_id UUID NOT NULL,
    rating INTEGER CHECK (rating BETWEEN -1 AND 1),
    correction TEXT NOT NULL DEFAULT '' CHECK (length(correction) <= 2000),
    privacy_stripped BOOLEAN NOT NULL DEFAULT FALSE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (owner_id, message_id),
    FOREIGN KEY (owner_id, message_id) REFERENCES messages (owner_id, id) ON DELETE CASCADE,
    FOREIGN KEY (owner_id, run_id) REFERENCES runs (owner_id, id) ON DELETE CASCADE,
    CHECK (rating IS NOT NULL OR length(correction) > 0)
);

ALTER TABLE learning_events ADD COLUMN source_capture_id UUID REFERENCES lifeos_captures (id) ON DELETE RESTRICT;
ALTER TABLE learning_events ADD COLUMN source_feedback_id UUID REFERENCES lifeos_feedback (id) ON DELETE SET NULL;
ALTER TABLE memory_entries ADD COLUMN source_capture_id UUID REFERENCES lifeos_captures (id) ON DELETE RESTRICT;
ALTER TABLE memory_entries ADD COLUMN source_feedback_id UUID REFERENCES lifeos_feedback (id) ON DELETE SET NULL;

ALTER TABLE conversations ADD COLUMN learning_context_taint JSONB NOT NULL DEFAULT '[]';
ALTER TABLE conversations ADD COLUMN learning_private_context BOOLEAN NOT NULL DEFAULT FALSE;

CREATE UNIQUE INDEX lifeos_captures_owner_id_id ON lifeos_captures (owner_id, id);
CREATE UNIQUE INDEX lifeos_feedback_owner_id_id ON lifeos_feedback (owner_id, id);
CREATE UNIQUE INDEX learning_events_owner_id_id ON learning_events (owner_id, id);
ALTER TABLE learning_events ADD FOREIGN KEY (owner_id, source_capture_id) REFERENCES lifeos_captures (owner_id, id);
ALTER TABLE learning_events ADD FOREIGN KEY (owner_id, source_feedback_id) REFERENCES lifeos_feedback (owner_id, id);
ALTER TABLE memory_entries ADD FOREIGN KEY (owner_id, source_capture_id) REFERENCES lifeos_captures (owner_id, id);
ALTER TABLE memory_entries ADD FOREIGN KEY (owner_id, source_feedback_id) REFERENCES lifeos_feedback (owner_id, id);
ALTER TABLE lifeos_captures ADD FOREIGN KEY (owner_id, routed_card_id) REFERENCES learning_events (owner_id, id) ON DELETE SET NULL (routed_card_id);

DO $$
DECLARE t TEXT;
BEGIN
    FOREACH t IN ARRAY ARRAY['lifeos_profiles', 'lifeos_items', 'lifeos_criteria', 'lifeos_captures', 'lifeos_feedback'] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', t);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', t);
        EXECUTE format(
            'CREATE POLICY tenant_isolation ON %I USING (owner_id = nullif(current_setting(''harness.user_id'', true), '''')::uuid) '
            'WITH CHECK (owner_id = nullif(current_setting(''harness.user_id'', true), '''')::uuid)', t);
    END LOOP;
END $$;

CREATE POLICY system_maintenance ON lifeos_captures
    USING (current_setting('harness.system', true) = 'on')
    WITH CHECK (current_setting('harness.system', true) = 'on');
