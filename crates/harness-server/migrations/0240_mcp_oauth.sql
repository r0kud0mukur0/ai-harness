-- Account sign-in for remote connectors.

-- One row per connector a user signed in to. The access token itself is a normal
-- sealed secret (MCP_<NAME>_TOKEN) bound to the connector's host; this row keeps
-- what is needed to refresh it and the short-lived state of a sign-in in progress.
CREATE TABLE mcp_oauth (
    server_id        UUID PRIMARY KEY REFERENCES mcp_servers (id) ON DELETE CASCADE,
    owner_id         UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    issuer           TEXT NOT NULL,
    token_endpoint   TEXT NOT NULL,
    client_id        TEXT NOT NULL,
    client_secret    BYTEA,
    client_nonce     BYTEA,
    refresh_token    BYTEA,
    refresh_nonce    BYTEA,
    scope            TEXT,
    resource         TEXT NOT NULL,
    expires_at       TIMESTAMPTZ,
    connected_at     TIMESTAMPTZ,
    pending_state    TEXT UNIQUE,
    pending_verifier BYTEA,
    pending_nonce    BYTEA,
    pending_at       TIMESTAMPTZ,
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now()
);
ALTER TABLE mcp_oauth ENABLE ROW LEVEL SECURITY;
ALTER TABLE mcp_oauth FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON mcp_oauth
    USING (owner_id = nullif(current_setting('harness.user_id', true), '')::uuid)
    WITH CHECK (owner_id = nullif(current_setting('harness.user_id', true), '')::uuid);
-- The browser callback carries only the state value, so it is matched system-side.
CREATE POLICY system_maintenance ON mcp_oauth USING (current_setting('harness.system', true) = 'on');
