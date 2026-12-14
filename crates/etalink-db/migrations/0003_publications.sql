-- Migration 0003: public Publications of committed versions.
--
-- A publication makes one committed version readable by anyone who holds its
-- URL. `publication_id` (`pub_…`) is the unguessable part of that URL.
--   * At most one active (not withdrawn) publication exists per version.
--   * Withdrawal is terminal for that publication: publishing again inserts a
--     new row with a new identifier, so a withdrawn URL never works again.
--   * A tombstoned artifact denies every public read even when a publication
--     row is still active; tombstoning also withdraws active publications.
CREATE TABLE publications (
    publication_id TEXT PRIMARY KEY,
    version_id     TEXT NOT NULL REFERENCES versions (version_id),
    artifact_id    TEXT NOT NULL REFERENCES artifacts (artifact_id),
    namespace      TEXT NOT NULL,
    credential_id  TEXT NOT NULL REFERENCES credentials (credential_id),
    published_at   INTEGER NOT NULL,
    withdrawn_at   INTEGER,
    CHECK (withdrawn_at IS NULL OR withdrawn_at >= published_at)
);

CREATE UNIQUE INDEX publications_active_version
    ON publications (version_id) WHERE withdrawn_at IS NULL;
CREATE INDEX publications_artifact ON publications (artifact_id, withdrawn_at);
