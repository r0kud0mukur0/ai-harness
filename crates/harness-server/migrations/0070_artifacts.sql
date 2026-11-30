CREATE TABLE artifacts (
    id         UUID PRIMARY KEY,
    owner_id   UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    kind       TEXT NOT NULL CHECK (kind IN ('whiteboard', 'sheet', 'dashboard')),
    title      TEXT NOT NULL CHECK (char_length(title) BETWEEN 1 AND 160),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (id, owner_id)
);

CREATE TABLE artifact_documents (
    artifact_id UUID PRIMARY KEY REFERENCES artifacts (id) ON DELETE CASCADE,
    owner_id    UUID NOT NULL,
    revision    BIGINT NOT NULL CHECK (revision > 0),
    document    JSONB NOT NULL CHECK (jsonb_typeof(document) = 'object' AND pg_column_size(document) <= 524288),
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    FOREIGN KEY (artifact_id, owner_id) REFERENCES artifacts (id, owner_id) ON DELETE CASCADE
);

CREATE TABLE artifact_revisions (
    artifact_id UUID NOT NULL REFERENCES artifacts (id) ON DELETE CASCADE,
    revision    BIGINT NOT NULL CHECK (revision > 0),
    owner_id    UUID NOT NULL,
    actor_id    UUID REFERENCES users (id) ON DELETE SET NULL,
    actor_email TEXT NOT NULL,
    document    JSONB NOT NULL CHECK (jsonb_typeof(document) = 'object' AND pg_column_size(document) <= 524288),
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (artifact_id, revision),
    FOREIGN KEY (artifact_id, owner_id) REFERENCES artifacts (id, owner_id) ON DELETE CASCADE
);
CREATE INDEX artifact_revisions_owner ON artifact_revisions (owner_id, artifact_id, revision DESC);

CREATE TABLE artifact_members (
    artifact_id UUID NOT NULL REFERENCES artifacts (id) ON DELETE CASCADE,
    user_id     UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    owner_id    UUID NOT NULL,
    role        TEXT NOT NULL CHECK (role IN ('view', 'edit')),
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (artifact_id, user_id),
    FOREIGN KEY (artifact_id, owner_id) REFERENCES artifacts (id, owner_id) ON DELETE CASCADE,
    CHECK (user_id <> owner_id)
);
CREATE INDEX artifact_members_user ON artifact_members (user_id, artifact_id);

CREATE FUNCTION preserve_artifact_identity() RETURNS trigger AS $$
BEGIN
    IF NEW.id <> OLD.id OR NEW.owner_id <> OLD.owner_id OR NEW.kind <> OLD.kind OR NEW.created_at <> OLD.created_at THEN
        RAISE EXCEPTION 'artifact identity and ownership are immutable' USING ERRCODE = 'insufficient_privilege';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER artifacts_preserve_identity BEFORE UPDATE ON artifacts FOR EACH ROW EXECUTE FUNCTION preserve_artifact_identity();

CREATE FUNCTION preserve_artifact_document_identity() RETURNS trigger AS $$
BEGIN
    IF NEW.artifact_id <> OLD.artifact_id OR NEW.owner_id <> OLD.owner_id THEN
        RAISE EXCEPTION 'artifact content ownership is immutable' USING ERRCODE = 'insufficient_privilege';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER artifact_documents_preserve_identity BEFORE UPDATE ON artifact_documents FOR EACH ROW EXECUTE FUNCTION preserve_artifact_document_identity();
CREATE TRIGGER artifact_revisions_immutable BEFORE UPDATE ON artifact_revisions FOR EACH ROW EXECUTE FUNCTION preserve_artifact_document_identity();

DO $$
DECLARE t TEXT;
BEGIN
    FOREACH t IN ARRAY ARRAY['artifacts', 'artifact_documents', 'artifact_revisions', 'artifact_members'] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', t);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', t);
    END LOOP;
END $$;

CREATE POLICY artifact_read ON artifacts FOR SELECT USING (
    owner_id = nullif(current_setting('harness.user_id', true), '')::uuid
    OR EXISTS (
        SELECT 1 FROM artifact_members m
        WHERE m.artifact_id = artifacts.id AND m.user_id = nullif(current_setting('harness.user_id', true), '')::uuid
    )
);
CREATE POLICY artifact_create ON artifacts FOR INSERT WITH CHECK (
    owner_id = nullif(current_setting('harness.user_id', true), '')::uuid
);
CREATE POLICY artifact_update ON artifacts FOR UPDATE USING (
    owner_id = nullif(current_setting('harness.user_id', true), '')::uuid
) WITH CHECK (owner_id = nullif(current_setting('harness.user_id', true), '')::uuid);
CREATE POLICY artifact_delete ON artifacts FOR DELETE USING (
    owner_id = nullif(current_setting('harness.user_id', true), '')::uuid
);

CREATE POLICY artifact_document_read ON artifact_documents FOR SELECT USING (
    owner_id = nullif(current_setting('harness.user_id', true), '')::uuid
    OR EXISTS (
        SELECT 1 FROM artifact_members m
        WHERE m.artifact_id = artifact_documents.artifact_id AND m.user_id = nullif(current_setting('harness.user_id', true), '')::uuid
    )
);
CREATE POLICY artifact_document_create ON artifact_documents FOR INSERT WITH CHECK (
    owner_id = nullif(current_setting('harness.user_id', true), '')::uuid
);
CREATE POLICY artifact_document_update ON artifact_documents FOR UPDATE USING (
    owner_id = nullif(current_setting('harness.user_id', true), '')::uuid
    OR EXISTS (
        SELECT 1 FROM artifact_members m
        WHERE m.artifact_id = artifact_documents.artifact_id AND m.user_id = nullif(current_setting('harness.user_id', true), '')::uuid AND m.role = 'edit'
    )
) WITH CHECK (
    owner_id = nullif(current_setting('harness.user_id', true), '')::uuid
    OR EXISTS (
        SELECT 1 FROM artifact_members m
        WHERE m.artifact_id = artifact_documents.artifact_id AND m.user_id = nullif(current_setting('harness.user_id', true), '')::uuid AND m.role = 'edit'
    )
);

CREATE POLICY artifact_revision_read ON artifact_revisions FOR SELECT USING (
    owner_id = nullif(current_setting('harness.user_id', true), '')::uuid
    OR EXISTS (
        SELECT 1 FROM artifact_members m
        WHERE m.artifact_id = artifact_revisions.artifact_id AND m.user_id = nullif(current_setting('harness.user_id', true), '')::uuid
    )
);
CREATE POLICY artifact_revision_create ON artifact_revisions FOR INSERT WITH CHECK (
    actor_id = nullif(current_setting('harness.user_id', true), '')::uuid
    AND (
        owner_id = nullif(current_setting('harness.user_id', true), '')::uuid
        OR EXISTS (
            SELECT 1 FROM artifact_members m
            WHERE m.artifact_id = artifact_revisions.artifact_id AND m.user_id = nullif(current_setting('harness.user_id', true), '')::uuid AND m.role = 'edit'
        )
    )
);

CREATE POLICY artifact_member_read ON artifact_members FOR SELECT USING (
    user_id = nullif(current_setting('harness.user_id', true), '')::uuid
    OR owner_id = nullif(current_setting('harness.user_id', true), '')::uuid
);
CREATE POLICY artifact_member_create ON artifact_members FOR INSERT WITH CHECK (
    owner_id = nullif(current_setting('harness.user_id', true), '')::uuid
);
CREATE POLICY artifact_member_update ON artifact_members FOR UPDATE USING (
    owner_id = nullif(current_setting('harness.user_id', true), '')::uuid
) WITH CHECK (owner_id = nullif(current_setting('harness.user_id', true), '')::uuid);
CREATE POLICY artifact_member_delete ON artifact_members FOR DELETE USING (
    owner_id = nullif(current_setting('harness.user_id', true), '')::uuid
);
