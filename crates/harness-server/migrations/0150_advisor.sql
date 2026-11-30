-- Advisor: an opt-in, user-configured review model that gives bounded, read-only
-- second opinions tied to the exact message/run revision it reviewed. Settings
-- and the review log are per-user and guarded by the same RLS policy as the
-- chat tables (0001) — one account can never see or write another's rows.

CREATE TABLE advisor_settings (
    owner_id            UUID PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
    enabled             BOOLEAN NOT NULL DEFAULT FALSE,  -- explicit opt-in; off by default
    model               TEXT,                            -- chosen from the engine's discovered models; NULL = not chosen
    max_tokens          INTEGER NOT NULL DEFAULT 2048 CHECK (max_tokens BETWEEN 256 AND 8192),
    max_reviews_per_day INTEGER NOT NULL DEFAULT 20 CHECK (max_reviews_per_day BETWEEN 1 AND 200),
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- One row per requested review, including failures after the engine was called.
-- Advice is an opinion record only: writing it never touches messages, runs,
-- memory or artifacts.
CREATE TABLE advisor_reviews (
    id              UUID PRIMARY KEY,
    owner_id        UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    conversation_id UUID NOT NULL REFERENCES conversations (id) ON DELETE CASCADE,
    message_id      UUID NOT NULL REFERENCES messages (id) ON DELETE CASCADE,
    run_id          UUID,           -- the run that wrote the reviewed message (assistant replies)
    model           TEXT NOT NULL,  -- the exact model that wrote this advice (attribution)
    status          TEXT NOT NULL CHECK (status IN ('done', 'failed')),
    advice          TEXT NOT NULL DEFAULT '',
    error           TEXT,
    reviewed        JSONB NOT NULL, -- the exact message/run revision that was reviewed
    bounds          JSONB NOT NULL, -- the token/call limits the review ran under
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX advisor_reviews_owner ON advisor_reviews (owner_id, created_at DESC);
CREATE INDEX advisor_reviews_message ON advisor_reviews (message_id, created_at DESC);

DO $$
DECLARE t TEXT;
BEGIN
    FOREACH t IN ARRAY ARRAY['advisor_settings', 'advisor_reviews'] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', t);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', t);
        EXECUTE format(
            'CREATE POLICY tenant_isolation ON %I USING (owner_id = nullif(current_setting(''harness.user_id'', true), '''')::uuid) '
            'WITH CHECK (owner_id = nullif(current_setting(''harness.user_id'', true), '''')::uuid)', t);
    END LOOP;
END $$;
