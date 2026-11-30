-- Add group/direct generic grants to the existing read-only RAG policies.
-- Neither helper queries knowledge_bases, avoiding recursive RLS evaluation.
CREATE OR REPLACE FUNCTION rag_shared_kbs() RETURNS SETOF uuid LANGUAGE sql STABLE AS
$$
    SELECT kb_id FROM kb_shares WHERE grantee_id = rag_uid()
    UNION
    SELECT resource_id FROM grants
    WHERE resource_type = 'kb' AND harness_granted('kb', resource_id)
$$;

CREATE OR REPLACE FUNCTION rag_shared_files() RETURNS SETOF uuid LANGUAGE sql STABLE AS
$$ SELECT file_id FROM knowledge_files WHERE kb_id IN (SELECT rag_shared_kbs()) $$;

-- Only the authenticated admin grant handler enables this transaction-local
-- flag, to check resource existence/ownership before managing a grant.
CREATE POLICY admin_grant_lookup ON knowledge_bases FOR SELECT
    USING (current_setting('harness.grants_admin', true) = 'on');
CREATE POLICY admin_grant_lookup ON model_presets FOR SELECT
    USING (current_setting('harness.grants_admin', true) = 'on');
CREATE POLICY admin_grant_lookup ON prompts FOR SELECT
    USING (current_setting('harness.grants_admin', true) = 'on');
