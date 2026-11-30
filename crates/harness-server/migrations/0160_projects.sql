-- Owner-private coding projects. Roots are routing defaults inside an existing
-- per-account execution boundary, not new hostile-tenant isolation boundaries.
CREATE UNIQUE INDEX agent_sessions_owner_id_unique ON agent_sessions(owner_id,id);
CREATE TABLE projects (
    id UUID PRIMARY KEY,
    owner_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL CHECK (char_length(name) BETWEEN 1 AND 120),
    kind TEXT NOT NULL CHECK (kind IN ('sandbox','agent')),
    workspace_root TEXT NOT NULL,
    agent_session_id UUID,
    agent_host TEXT,
    archived BOOLEAN NOT NULL DEFAULT false,
    revision BIGINT NOT NULL DEFAULT 1 CHECK (revision > 0),
    map_freshness TEXT NOT NULL DEFAULT 'unobserved' CHECK (map_freshness IN ('unobserved','partial','stale','unknown')),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE(owner_id,id),
    FOREIGN KEY(owner_id,agent_session_id) REFERENCES agent_sessions(owner_id,id) ON DELETE SET NULL (agent_session_id),
    CHECK (kind <> 'sandbox' OR (agent_session_id IS NULL AND agent_host IS NULL AND workspace_root = '/workspace/projects/' || id::text))
);
CREATE INDEX projects_owner ON projects(owner_id,id DESC);
ALTER TABLE conversations ADD COLUMN project_id UUID;
ALTER TABLE conversations ADD CONSTRAINT conversations_project_owner_fk
    FOREIGN KEY(owner_id,project_id) REFERENCES projects(owner_id,id);
CREATE INDEX conversations_project ON conversations(project_id,updated_at DESC) WHERE project_id IS NOT NULL;

CREATE TABLE project_map_nodes (
    id UUID PRIMARY KEY,
    owner_id UUID NOT NULL,
    project_id UUID NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('core','feature','file')),
    label TEXT NOT NULL CHECK (char_length(label) BETWEEN 1 AND 120),
    description TEXT NOT NULL DEFAULT '' CHECK (char_length(description) <= 5000),
    path TEXT CHECK (char_length(path) BETWEEN 1 AND 512),
    basis TEXT NOT NULL CHECK (basis IN ('declared','inferred','observed')),
    evidence JSONB NOT NULL,
    freshness TEXT NOT NULL DEFAULT 'declared' CHECK (freshness IN ('declared','observed','stale')),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE(owner_id,project_id,id),
    FOREIGN KEY(owner_id,project_id) REFERENCES projects(owner_id,id) ON DELETE CASCADE,
    CHECK ((kind = 'file') = (path IS NOT NULL))
);
CREATE UNIQUE INDEX project_core ON project_map_nodes(project_id) WHERE kind = 'core';
CREATE UNIQUE INDEX project_file ON project_map_nodes(project_id,path) WHERE kind = 'file';
CREATE TABLE project_map_edges (
    id UUID PRIMARY KEY,
    owner_id UUID NOT NULL,
    project_id UUID NOT NULL,
    from_id UUID NOT NULL,
    to_id UUID NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('contains','implements','depends_on','tests')),
    basis TEXT NOT NULL CHECK (basis IN ('declared','inferred','observed')),
    note TEXT NOT NULL DEFAULT '' CHECK (char_length(note) <= 5000),
    evidence JSONB NOT NULL,
    freshness TEXT NOT NULL DEFAULT 'declared' CHECK (freshness IN ('declared','observed','stale')),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    FOREIGN KEY(owner_id,project_id,from_id) REFERENCES project_map_nodes(owner_id,project_id,id) ON DELETE CASCADE,
    FOREIGN KEY(owner_id,project_id,to_id) REFERENCES project_map_nodes(owner_id,project_id,id) ON DELETE CASCADE,
    UNIQUE(project_id,from_id,to_id,kind),
    CHECK(from_id <> to_id)
);
DO $$ DECLARE t TEXT; BEGIN
    FOREACH t IN ARRAY ARRAY['projects','project_map_nodes','project_map_edges'] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY',t);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY',t);
        EXECUTE format('CREATE POLICY tenant_isolation ON %I USING (owner_id = nullif(current_setting(''harness.user_id'',true),'''')::uuid) WITH CHECK (owner_id = nullif(current_setting(''harness.user_id'',true),'''')::uuid)',t);
    END LOOP;
END $$;
