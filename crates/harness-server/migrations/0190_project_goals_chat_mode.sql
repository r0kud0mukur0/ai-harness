ALTER TABLE lifeos_items ADD COLUMN project_id UUID REFERENCES projects(id);
CREATE INDEX lifeos_items_project ON lifeos_items(project_id);
CREATE TABLE conversation_modes (
 conversation_id UUID PRIMARY KEY REFERENCES conversations(id) ON DELETE CASCADE,
 owner_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
 mode TEXT NOT NULL CHECK (mode IN ('plan','build'))
);
ALTER TABLE conversation_modes ENABLE ROW LEVEL SECURITY;
ALTER TABLE conversation_modes FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON conversation_modes USING (owner_id = nullif(current_setting('harness.user_id',true),'')::uuid) WITH CHECK (owner_id = nullif(current_setting('harness.user_id',true),'')::uuid);
