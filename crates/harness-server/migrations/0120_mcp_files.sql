-- Draft MCP transfers remain private owner files; no automatic indexing/sharing.
ALTER TABLE files DROP CONSTRAINT files_kind_check;
ALTER TABLE files ADD CONSTRAINT files_kind_check CHECK (kind IN ('document', 'image', 'file'));
ALTER TABLE mcp_servers ADD COLUMN files_capability jsonb;
ALTER TABLE mcp_tasks ADD COLUMN files_enabled boolean NOT NULL DEFAULT false;
ALTER TABLE mcp_tasks ADD COLUMN files_download_started boolean NOT NULL DEFAULT false;
