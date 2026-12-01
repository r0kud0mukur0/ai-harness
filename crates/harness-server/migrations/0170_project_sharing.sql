CREATE TABLE project_members (
    project_id UUID NOT NULL,
    owner_id UUID NOT NULL,
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    visibility TEXT NOT NULL CHECK (visibility IN ('all','selected')),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY(project_id,user_id),
    FOREIGN KEY(owner_id,project_id) REFERENCES projects(owner_id,id) ON DELETE CASCADE,
    CHECK(owner_id <> user_id)
);
CREATE TABLE project_member_chats (
    project_id UUID NOT NULL,
    user_id UUID NOT NULL,
    conversation_id UUID NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    PRIMARY KEY(project_id,user_id,conversation_id),
    FOREIGN KEY(project_id,user_id) REFERENCES project_members(project_id,user_id) ON DELETE CASCADE
);
ALTER TABLE project_members ENABLE ROW LEVEL SECURITY;
ALTER TABLE project_members FORCE ROW LEVEL SECURITY;
CREATE POLICY member_read ON project_members FOR SELECT USING (
    owner_id = nullif(current_setting('harness.user_id',true),'')::uuid OR
    user_id = nullif(current_setting('harness.user_id',true),'')::uuid);
CREATE POLICY member_owner ON project_members FOR ALL USING (
    owner_id = nullif(current_setting('harness.user_id',true),'')::uuid)
    WITH CHECK(owner_id = nullif(current_setting('harness.user_id',true),'')::uuid);
ALTER TABLE project_member_chats ENABLE ROW LEVEL SECURITY;
ALTER TABLE project_member_chats FORCE ROW LEVEL SECURITY;
CREATE POLICY member_chat_read ON project_member_chats FOR SELECT USING (
    EXISTS(SELECT 1 FROM project_members m WHERE m.project_id=project_member_chats.project_id AND m.user_id=project_member_chats.user_id));
CREATE POLICY member_chat_owner ON project_member_chats FOR ALL USING (
    EXISTS(SELECT 1 FROM project_members m WHERE m.project_id=project_member_chats.project_id AND m.user_id=project_member_chats.user_id AND m.owner_id=nullif(current_setting('harness.user_id',true),'')::uuid))
    WITH CHECK(EXISTS(SELECT 1 FROM project_members m WHERE m.project_id=project_member_chats.project_id AND m.user_id=project_member_chats.user_id AND m.owner_id=nullif(current_setting('harness.user_id',true),'')::uuid));
CREATE POLICY project_member_read ON projects FOR SELECT USING (
    EXISTS(SELECT 1 FROM project_members m WHERE m.project_id=id AND m.user_id=nullif(current_setting('harness.user_id',true),'')::uuid));

-- Invoker functions preserve RLS. They never change user identity or expose
-- the project owner's other resources (agents, files, credentials, memories).
CREATE FUNCTION harness_shared_chat(p UUID,c UUID) RETURNS BOOLEAN LANGUAGE sql STABLE AS $$
 SELECT EXISTS(SELECT 1 FROM project_members m WHERE m.project_id=p
 AND m.user_id=nullif(current_setting('harness.user_id',true),'')::uuid
 AND (m.visibility='all' OR EXISTS(SELECT 1 FROM project_member_chats s WHERE s.project_id=p AND s.user_id=m.user_id AND s.conversation_id=c)))
$$;
CREATE POLICY shared_chat_read ON conversations FOR SELECT USING (deleted_at IS NULL AND harness_shared_chat(project_id,id));
CREATE POLICY shared_chat_update ON conversations FOR UPDATE USING (deleted_at IS NULL AND harness_shared_chat(project_id,id))
    WITH CHECK(deleted_at IS NULL AND harness_shared_chat(project_id,id));
CREATE POLICY shared_chat_create ON conversations FOR INSERT WITH CHECK (
    EXISTS(SELECT 1 FROM project_members m WHERE m.project_id=conversations.project_id
      AND m.owner_id=conversations.owner_id AND m.user_id=nullif(current_setting('harness.user_id',true),'')::uuid AND m.visibility='all'));

CREATE FUNCTION harness_guard_shared_chat_update() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF OLD.owner_id IS DISTINCT FROM nullif(current_setting('harness.user_id',true),'')::uuid
    AND (to_jsonb(NEW) - ARRAY['active_leaf','updated_at','search','title']) IS DISTINCT FROM
        (to_jsonb(OLD) - ARRAY['active_leaf','updated_at','search','title']) THEN
   RAISE EXCEPTION 'only the project owner can change chat settings' USING ERRCODE='42501';
 END IF;
 IF OLD.owner_id IS DISTINCT FROM nullif(current_setting('harness.user_id',true),'')::uuid
    AND OLD.title IS NOT NULL AND NEW.title IS DISTINCT FROM OLD.title THEN
   RAISE EXCEPTION 'only the project owner can rename this chat' USING ERRCODE='42501';
 END IF;
 RETURN NEW;
END $$;
CREATE TRIGGER guard_shared_chat_update BEFORE UPDATE ON conversations FOR EACH ROW EXECUTE FUNCTION harness_guard_shared_chat_update();

-- A revoked member cannot retain access through messages/runs they authored.
DROP POLICY tenant_isolation ON messages;
DROP POLICY tenant_isolation ON runs;
CREATE POLICY chat_message_read ON messages FOR SELECT USING (EXISTS(SELECT 1 FROM conversations c WHERE c.id=conversation_id AND c.deleted_at IS NULL));
CREATE POLICY chat_message_write ON messages FOR ALL USING (
 owner_id=nullif(current_setting('harness.user_id',true),'')::uuid AND EXISTS(SELECT 1 FROM conversations c WHERE c.id=conversation_id AND c.deleted_at IS NULL))
 WITH CHECK(owner_id=nullif(current_setting('harness.user_id',true),'')::uuid AND EXISTS(SELECT 1 FROM conversations c WHERE c.id=conversation_id AND c.deleted_at IS NULL));
CREATE POLICY chat_run_read ON runs FOR SELECT USING (EXISTS(SELECT 1 FROM conversations c WHERE c.id=conversation_id AND c.deleted_at IS NULL));
CREATE POLICY chat_run_write ON runs FOR ALL USING (
 owner_id=nullif(current_setting('harness.user_id',true),'')::uuid AND EXISTS(SELECT 1 FROM conversations c WHERE c.id=conversation_id AND c.deleted_at IS NULL))
 WITH CHECK(owner_id=nullif(current_setting('harness.user_id',true),'')::uuid AND EXISTS(SELECT 1 FROM conversations c WHERE c.id=conversation_id AND c.deleted_at IS NULL));
CREATE POLICY project_owner_run_close ON runs FOR UPDATE USING (
 EXISTS(SELECT 1 FROM conversations c WHERE c.id=conversation_id AND c.owner_id=nullif(current_setting('harness.user_id',true),'')::uuid))
 WITH CHECK(EXISTS(SELECT 1 FROM conversations c WHERE c.id=conversation_id AND c.owner_id=nullif(current_setting('harness.user_id',true),'')::uuid));
CREATE POLICY project_owner_message_close ON messages FOR UPDATE USING (
 EXISTS(SELECT 1 FROM conversations c WHERE c.id=conversation_id AND c.owner_id=nullif(current_setting('harness.user_id',true),'')::uuid))
 WITH CHECK(EXISTS(SELECT 1 FROM conversations c WHERE c.id=conversation_id AND c.owner_id=nullif(current_setting('harness.user_id',true),'')::uuid));
