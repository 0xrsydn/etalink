-- Migration 0004: publications that follow the newest version.
--
-- `follows_latest = 1` marks an artifact link: it always serves the newest
-- committed version of `artifact_id`. `version_id` records the version that was
-- newest when the link was created. At most one active artifact link exists
-- per artifact, and at most one active pinned link per version.
ALTER TABLE publications ADD COLUMN follows_latest INTEGER NOT NULL DEFAULT 0
    CHECK (follows_latest IN (0, 1));

DROP INDEX publications_active_version;
CREATE UNIQUE INDEX publications_active_version
    ON publications (version_id) WHERE withdrawn_at IS NULL AND follows_latest = 0;
CREATE UNIQUE INDEX publications_active_artifact
    ON publications (artifact_id) WHERE withdrawn_at IS NULL AND follows_latest = 1;
