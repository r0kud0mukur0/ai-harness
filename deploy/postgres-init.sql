-- Run once as the Postgres superuser to create the application role and database.
-- The app role must NOT be a superuser and must NOT have BYPASSRLS: row-level
-- security is what keeps each user's chats apart, and harness refuses to start
-- if its role could bypass it.
--
--   psql -U postgres -v app_password="'...'" -f postgres-init.sql
CREATE ROLE harness LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOBYPASSRLS PASSWORD :app_password;
CREATE DATABASE harness OWNER harness;
\connect harness
CREATE EXTENSION IF NOT EXISTS vector;
CREATE EXTENSION IF NOT EXISTS citext;
