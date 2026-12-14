-- Physical cleanup is separate from the access-denying tombstone.
ALTER TABLE tombstones ADD COLUMN cleanup_completed_at INTEGER;
CREATE INDEX tombstones_cleanup ON tombstones (cleanup_completed_at, deleted_at, artifact_id);
