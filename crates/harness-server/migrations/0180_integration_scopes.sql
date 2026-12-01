CREATE TABLE integration_scopes (
 owner_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
 kind TEXT NOT NULL CHECK(kind IN ('skill','mcp')),
 resource_id UUID NOT NULL,
 all_projects BOOLEAN NOT NULL DEFAULT true,
 project_ids UUID[] NOT NULL DEFAULT '{}',
 PRIMARY KEY(owner_id,kind,resource_id),
 CHECK ((all_projects AND cardinality(project_ids)=0) OR (NOT all_projects AND cardinality(project_ids) BETWEEN 1 AND 200))
);
ALTER TABLE integration_scopes ENABLE ROW LEVEL SECURITY;
ALTER TABLE integration_scopes FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON integration_scopes
 USING(owner_id=nullif(current_setting('harness.user_id',true),'')::uuid)
 WITH CHECK(owner_id=nullif(current_setting('harness.user_id',true),'')::uuid);
