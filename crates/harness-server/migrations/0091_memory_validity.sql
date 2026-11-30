ALTER TABLE memory_entries ADD COLUMN valid_from TIMESTAMPTZ;
ALTER TABLE memory_entries ADD COLUMN valid_until TIMESTAMPTZ;
ALTER TABLE memory_entries ADD CONSTRAINT memory_entries_validity
    CHECK (valid_from IS NULL OR valid_until IS NULL OR valid_from < valid_until);
CREATE INDEX memory_entries_validity ON memory_entries (owner_id, valid_from, valid_until) WHERE status = 'active';
CREATE UNIQUE INDEX memory_entries_owner_id_id ON memory_entries (owner_id, id);
ALTER TABLE learning_events ADD FOREIGN KEY (owner_id, memory_id) REFERENCES memory_entries (owner_id, id) ON DELETE SET NULL (memory_id);
