-- Explicitly reviewed meeting-derived edits. No grants or model-written memory.
CREATE TABLE meeting_artifact_proposals (
    id UUID PRIMARY KEY,
    owner_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    meeting_id UUID NOT NULL,
    source_title TEXT NOT NULL,
    transcript_revision BIGINT NOT NULL,
    notes_revision BIGINT NOT NULL,
    target_id UUID,
    target_revision BIGINT,
    kind TEXT NOT NULL CHECK (kind IN ('whiteboard','sheet','dashboard')),
    title TEXT NOT NULL CHECK (char_length(title) BETWEEN 1 AND 160),
    state TEXT NOT NULL CHECK (state IN ('generating','pending','applied','discarded','failed')),
    operations JSONB,
    preview_document JSONB,
    content_hash TEXT,
    model TEXT,
    error TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at TIMESTAMPTZ NOT NULL DEFAULT now() + interval '90 seconds',
    generated_at TIMESTAMPTZ,
    applied_at TIMESTAMPTZ,
    result_artifact_id UUID,
    result_revision BIGINT,
    FOREIGN KEY (owner_id, meeting_id) REFERENCES meetings(owner_id,id) ON DELETE CASCADE,
    CHECK ((target_id IS NULL AND target_revision IS NULL) OR (target_id IS NOT NULL AND target_revision > 0)),
    CHECK (operations IS NULL OR (jsonb_typeof(operations) = 'array' AND jsonb_array_length(operations) BETWEEN 1 AND 100 AND pg_column_size(operations) <= 131072)),
    CHECK (preview_document IS NULL OR pg_column_size(preview_document) <= 524288),
    CHECK (state <> 'pending' OR (operations IS NOT NULL AND preview_document IS NOT NULL AND content_hash IS NOT NULL)),
    CHECK (state <> 'applied' OR (result_artifact_id IS NOT NULL AND result_revision > 0 AND applied_at IS NOT NULL))
);
CREATE INDEX meeting_proposals_owner ON meeting_artifact_proposals(owner_id,meeting_id,created_at DESC);
ALTER TABLE meeting_artifact_proposals ENABLE ROW LEVEL SECURITY;
ALTER TABLE meeting_artifact_proposals FORCE ROW LEVEL SECURITY;
CREATE POLICY meeting_proposals_owner ON meeting_artifact_proposals
    USING (owner_id = nullif(current_setting('harness.user_id',true),'')::uuid)
    WITH CHECK (owner_id = nullif(current_setting('harness.user_id',true),'')::uuid);
