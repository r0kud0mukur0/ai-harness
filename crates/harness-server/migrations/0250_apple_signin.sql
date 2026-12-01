-- Sign in with Apple: the stable Apple user ID, and (when the server has a Sign in
-- with Apple key) the sealed refresh token used only to revoke the link when the
-- account is deleted.
ALTER TABLE users ADD COLUMN apple_sub TEXT UNIQUE;
ALTER TABLE users ADD COLUMN apple_client_id TEXT;
ALTER TABLE users ADD COLUMN apple_refresh_nonce BYTEA;
ALTER TABLE users ADD COLUMN apple_refresh_ct BYTEA;
