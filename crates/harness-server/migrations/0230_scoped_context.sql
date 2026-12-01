-- Chat- and project-level context: artifacts and knowledge belong to a chat
-- or a project, user-wide and project custom instructions, and a scanned code
-- graph per project. Everything stays owner-private (RLS on owner_id).

-- Artifacts remember where they were made. Links are cleared, not cascaded:
-- deleting a chat or project never deletes the artifact itself.
ALTER TABLE artifacts ADD COLUMN conversation_id UUID;
ALTER TABLE artifacts ADD COLUMN project_id UUID;
ALTER TABLE artifacts ADD CONSTRAINT artifacts_conversation_owner_fk
    FOREIGN KEY (owner_id, conversation_id) REFERENCES conversations (owner_id, id) ON DELETE SET NULL (conversation_id);
ALTER TABLE artifacts ADD CONSTRAINT artifacts_project_owner_fk
    FOREIGN KEY (owner_id, project_id) REFERENCES projects (owner_id, id) ON DELETE SET NULL (project_id);
CREATE INDEX artifacts_conversation ON artifacts (conversation_id) WHERE conversation_id IS NOT NULL;
CREATE INDEX artifacts_project ON artifacts (project_id) WHERE project_id IS NOT NULL;

-- Knowledge (a file or a knowledge base) pinned to a chat or a project. Every
-- reply in that chat, or in any chat of that project, searches it.
CREATE TABLE context_knowledge (
    id              UUID PRIMARY KEY,
    owner_id        UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    conversation_id UUID,
    project_id      UUID,
    file_id         UUID REFERENCES files (id) ON DELETE CASCADE,
    kb_id           UUID REFERENCES knowledge_bases (id) ON DELETE CASCADE,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    FOREIGN KEY (owner_id, conversation_id) REFERENCES conversations (owner_id, id) ON DELETE CASCADE,
    FOREIGN KEY (owner_id, project_id) REFERENCES projects (owner_id, id) ON DELETE CASCADE,
    CHECK ((conversation_id IS NULL) <> (project_id IS NULL)),
    CHECK ((file_id IS NULL) <> (kb_id IS NULL))
);
CREATE UNIQUE INDEX context_knowledge_unique ON context_knowledge
    (owner_id, coalesce(conversation_id, project_id), coalesce(file_id, kb_id));
CREATE INDEX context_knowledge_conversation ON context_knowledge (conversation_id) WHERE conversation_id IS NOT NULL;
CREATE INDEX context_knowledge_project ON context_knowledge (project_id) WHERE project_id IS NOT NULL;

-- Custom instructions applied to every chat of the user.
CREATE TABLE user_instructions (
    owner_id     UUID PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
    instructions TEXT NOT NULL DEFAULT '' CHECK (char_length(instructions) <= 8000),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Custom instructions applied to every chat in a project.
ALTER TABLE projects ADD COLUMN instructions TEXT NOT NULL DEFAULT ''
    CHECK (char_length(instructions) <= 8000);

-- Result of the last repository scan (folders, files, imports) for the diagram.
CREATE TABLE project_code_graphs (
    project_id UUID PRIMARY KEY,
    owner_id   UUID NOT NULL,
    graph      JSONB NOT NULL CHECK (jsonb_typeof(graph) = 'object' AND pg_column_size(graph) <= 4194304),
    scanned_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    FOREIGN KEY (owner_id, project_id) REFERENCES projects (owner_id, id) ON DELETE CASCADE
);

DO $$ DECLARE t TEXT; BEGIN
    FOREACH t IN ARRAY ARRAY['context_knowledge','user_instructions','project_code_graphs'] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY',t);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY',t);
        EXECUTE format('CREATE POLICY tenant_isolation ON %I USING (owner_id = nullif(current_setting(''harness.user_id'',true),'''')::uuid) WITH CHECK (owner_id = nullif(current_setting(''harness.user_id'',true),'''')::uuid)',t);
    END LOOP;
END $$;
