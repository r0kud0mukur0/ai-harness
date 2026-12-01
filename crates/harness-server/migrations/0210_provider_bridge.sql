-- Deliberately separate from device sessions: these capabilities can only ask
-- the local model a bounded, tool-free question. They cannot read account data.
CREATE TABLE provider_bridge_tokens (
 token_hash BYTEA PRIMARY KEY,
 owner_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
 session_id UUID NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
 expires_at TIMESTAMPTZ NOT NULL,
 last_call_at TIMESTAMPTZ
);
CREATE INDEX provider_bridge_owner ON provider_bridge_tokens(owner_id);
