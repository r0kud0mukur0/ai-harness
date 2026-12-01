CREATE TABLE learning_experiments (
 id UUID PRIMARY KEY,
 owner_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
 conversation_id UUID NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
 project_id UUID REFERENCES projects(id) ON DELETE CASCADE,
 card_id UUID REFERENCES learning_events(id) ON DELETE SET NULL,
 evidence JSONB NOT NULL,
 created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
ALTER TABLE learning_experiments ENABLE ROW LEVEL SECURITY;
ALTER TABLE learning_experiments FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON learning_experiments
 USING(owner_id=nullif(current_setting('harness.user_id',true),'')::uuid)
 WITH CHECK(owner_id=nullif(current_setting('harness.user_id',true),'')::uuid);
CREATE INDEX learning_experiments_owner ON learning_experiments(owner_id,created_at DESC);
