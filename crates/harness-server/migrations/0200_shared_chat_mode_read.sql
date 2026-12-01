-- Mode is conversation state: members may read it, but only the owner may change it.
CREATE POLICY shared_conversation_mode_read ON conversation_modes FOR SELECT USING (
 EXISTS(SELECT 1 FROM conversations c WHERE c.id=conversation_id AND c.deleted_at IS NULL)
);
