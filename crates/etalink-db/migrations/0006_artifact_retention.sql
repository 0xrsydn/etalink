-- Migration 0006: scheduled artifact deletion.
--
-- `delete_after` (Unix seconds) schedules an artifact's deletion. NULL means
-- the artifact is kept until it is deleted explicitly. From its
-- `delete_after` second on, an artifact is treated exactly like a tombstoned
-- one by every read and write: reads compare against the clock, so access
-- ends on time without any job. `etalink-server cleanup` later records the
-- tombstone (deleted_at = delete_after) and removes the objects through the
-- existing tombstone cleanup.
ALTER TABLE artifacts ADD COLUMN delete_after INTEGER
    CHECK (delete_after IS NULL OR delete_after > created_at);
