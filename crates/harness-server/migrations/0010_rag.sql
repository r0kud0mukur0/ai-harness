-- Files, knowledge bases and retrieval chunks (RAG).
--
-- Visibility rules, all enforced by row-level security:
--   * files, chunks, knowledge bases and their file lists belong to owner_id;
--     only the owner can write them.
--   * a knowledge base shared with a user (kb_shares) becomes readable to that
--     user, together with its file list, its files and their chunks. Read-only.
-- The vector extension is created by deploy/postgres-init.sql as the superuser.
CREATE EXTENSION IF NOT EXISTS vector;

-- The signed-in user of this transaction (NULL outside tenant_tx).
CREATE FUNCTION rag_uid() RETURNS uuid LANGUAGE sql STABLE AS
$$ SELECT nullif(current_setting('harness.user_id', true), '')::uuid $$;

CREATE TABLE files (
    id          UUID PRIMARY KEY,
    owner_id    UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name        TEXT NOT NULL,
    mime        TEXT NOT NULL,
    size_bytes  BIGINT NOT NULL,
    sha256      TEXT NOT NULL,
    kind        TEXT NOT NULL CHECK (kind IN ('document', 'image')),
    status      TEXT NOT NULL CHECK (status IN ('processing', 'ready', 'failed')),
    error       TEXT,
    -- Extracted plain text (documents only); pages are separated by form feeds.
    text        TEXT,
    pages       INTEGER,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX files_owner_created ON files (owner_id, created_at DESC);

CREATE TABLE knowledge_bases (
    id          UUID PRIMARY KEY,
    owner_id    UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name        TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX knowledge_bases_owner ON knowledge_bases (owner_id);

-- owner_id is the knowledge base owner (denormalised so policies need no join).
CREATE TABLE kb_shares (
    kb_id      UUID NOT NULL REFERENCES knowledge_bases (id) ON DELETE CASCADE,
    owner_id   UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    grantee_id UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (kb_id, grantee_id),
    CHECK (grantee_id <> owner_id)
);
CREATE INDEX kb_shares_grantee ON kb_shares (grantee_id);

CREATE TABLE knowledge_files (
    kb_id    UUID NOT NULL REFERENCES knowledge_bases (id) ON DELETE CASCADE,
    file_id  UUID NOT NULL REFERENCES files (id) ON DELETE CASCADE,
    owner_id UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    added_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (kb_id, file_id)
);
CREATE INDEX knowledge_files_file ON knowledge_files (file_id);

-- multilingual-e5-small: 384 dimensions.
CREATE TABLE chunks (
    id        UUID PRIMARY KEY,
    owner_id  UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    file_id   UUID NOT NULL REFERENCES files (id) ON DELETE CASCADE,
    idx       INTEGER NOT NULL,
    page      INTEGER,
    content   TEXT NOT NULL,
    embedding vector(384) NOT NULL,
    tsv       TSVECTOR GENERATED ALWAYS AS (to_tsvector('simple', content)) STORED,
    UNIQUE (file_id, idx)
);
CREATE INDEX chunks_embedding ON chunks USING hnsw (embedding vector_cosine_ops);
CREATE INDEX chunks_tsv ON chunks USING GIN (tsv);

-- Files and knowledge bases a message was sent with: [{"type":"file"|"knowledge","id":…,"name":…}].
ALTER TABLE messages ADD COLUMN attachments JSONB;

-- Knowledge bases shared with the current user.
CREATE FUNCTION rag_shared_kbs() RETURNS SETOF uuid LANGUAGE sql STABLE AS
$$ SELECT kb_id FROM kb_shares WHERE grantee_id = rag_uid() $$;

-- Files reachable through a knowledge base shared with the current user. The
-- policies it passes through (knowledge_files, kb_shares) never refer back to
-- files or chunks, so there is no policy recursion.
CREATE FUNCTION rag_shared_files() RETURNS SETOF uuid LANGUAGE sql STABLE AS
$$ SELECT kf.file_id FROM knowledge_files kf JOIN kb_shares s ON s.kb_id = kf.kb_id WHERE s.grantee_id = rag_uid() $$;

DO $$
DECLARE t TEXT;
BEGIN
    FOREACH t IN ARRAY ARRAY['files', 'knowledge_bases', 'kb_shares', 'knowledge_files', 'chunks'] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', t);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', t);
    END LOOP;
END $$;

-- Owners read and write their own rows. A row that points at another row
-- (share → base, link → base + file, chunk → file) must point at rows the
-- writer owns too; otherwise a grantee could write a row under their own
-- owner_id that links someone else's base or file and pass access on.
CREATE POLICY owner_all ON files USING (owner_id = rag_uid()) WITH CHECK (owner_id = rag_uid());
CREATE POLICY owner_all ON knowledge_bases USING (owner_id = rag_uid()) WITH CHECK (owner_id = rag_uid());
CREATE POLICY owner_all ON kb_shares USING (owner_id = rag_uid()) WITH CHECK (
    owner_id = rag_uid()
    AND EXISTS (SELECT 1 FROM knowledge_bases k WHERE k.id = kb_id AND k.owner_id = rag_uid()));
CREATE POLICY owner_all ON knowledge_files USING (owner_id = rag_uid()) WITH CHECK (
    owner_id = rag_uid()
    AND EXISTS (SELECT 1 FROM knowledge_bases k WHERE k.id = kb_id AND k.owner_id = rag_uid())
    AND EXISTS (SELECT 1 FROM files f WHERE f.id = file_id AND f.owner_id = rag_uid()));
CREATE POLICY owner_all ON chunks USING (owner_id = rag_uid()) WITH CHECK (
    owner_id = rag_uid()
    AND EXISTS (SELECT 1 FROM files f WHERE f.id = file_id AND f.owner_id = rag_uid()));

-- Extra read access for grantees. Permissive policies are OR-ed; FOR SELECT keeps them read-only.
CREATE POLICY grantee_read ON knowledge_bases FOR SELECT USING (id IN (SELECT rag_shared_kbs()));
CREATE POLICY grantee_read ON kb_shares FOR SELECT USING (grantee_id = rag_uid());
-- A grantee may leave a share (delete their own row), nothing else.
CREATE POLICY grantee_leave ON kb_shares FOR DELETE USING (grantee_id = rag_uid());
CREATE POLICY grantee_read ON knowledge_files FOR SELECT USING (kb_id IN (SELECT rag_shared_kbs()));
CREATE POLICY grantee_read ON files FOR SELECT USING (id IN (SELECT rag_shared_files()));
CREATE POLICY grantee_read ON chunks FOR SELECT USING (file_id IN (SELECT rag_shared_files()));

-- Background ingestion and startup recovery run as the system.
CREATE POLICY system_maintenance ON files USING (current_setting('harness.system', true) = 'on');
