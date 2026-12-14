-- Migration 0001: metadata and policy schema (task B2).
--
-- Conventions
--   * Every timestamp is a non-negative integer of Unix seconds (UTC).
--   * Identifiers keep their wire form (`art_…`, `ver_…`, `upl_…`, `fl_…`,
--     `cred_…`) so a stored value can never be re-interpreted as another kind.
--   * Digests and secret hashes are lowercase hexadecimal SHA-256 text.
--   * No table stores a credential secret, share material, publication state, or
--     an object-storage key. Storage placement is derived from identifiers by
--     the object store and never leaves the server.
--   * `versions` and `version_files` are append-only: an upload commits them
--     once and no statement in this crate updates or deletes them.
--   * `media_type` carries the media type the server approved for the stored
--     bytes. This crate never derives a media type from a path, an extension, or
--     a client-supplied value, and a type outside the artifact kind's allowlist
--     (task B1) is never committed.

-- Publisher credentials. Only the SHA-256 digest of the presented secret is
-- stored; the secret itself exists only in the response of `create_credential`.
CREATE TABLE credentials (
    credential_id TEXT PRIMARY KEY,
    namespace     TEXT NOT NULL,
    secret_hash   TEXT NOT NULL CHECK (length(secret_hash) = 64),
    created_at    INTEGER NOT NULL,
    expires_at    INTEGER,
    revoked_at    INTEGER,
    -- Cumulative byte quota: the declared bytes of this credential's pending
    -- reservations plus the committed bytes of its versions whose artifact is
    -- not tombstoned must stay at or below this value. NULL records no
    -- cumulative quota; a recorded quota is always positive, because a zero
    -- quota could never admit an upload.
    max_total_bytes INTEGER CHECK (max_total_bytes IS NULL OR max_total_bytes > 0)
);

CREATE UNIQUE INDEX credentials_secret_hash ON credentials (secret_hash);
CREATE INDEX credentials_namespace ON credentials (namespace, credential_id);

-- Functional scopes are `upload`, `read_private`, and `delete`. `share`,
-- `publish_public`, and `revoke` are reserved: they may be recorded, and no
-- operation in this wave consults them.
CREATE TABLE credential_scopes (
    credential_id TEXT NOT NULL REFERENCES credentials (credential_id) ON DELETE CASCADE,
    scope         TEXT NOT NULL CHECK (scope IN (
        'upload', 'read_private', 'delete', 'share', 'publish_public', 'revoke'
    )),
    PRIMARY KEY (credential_id, scope)
);

-- An artifact row is created when an upload reserves it. A tombstoned artifact
-- denies every read even if its objects still exist.
CREATE TABLE artifacts (
    artifact_id TEXT PRIMARY KEY,
    namespace   TEXT NOT NULL,
    created_at  INTEGER NOT NULL
);

CREATE INDEX artifacts_namespace ON artifacts (namespace, artifact_id);

CREATE TABLE tombstones (
    artifact_id TEXT PRIMARY KEY REFERENCES artifacts (artifact_id) ON DELETE CASCADE,
    deleted_at  INTEGER NOT NULL
);

-- Upload reservations. `state` is the committed state machine:
--   pending -> finalized | expired | aborted
-- A `pending` reservation whose `expires_at` has passed behaves as `expired`
-- even before a sweep writes that state.
CREATE TABLE uploads (
    upload_id     TEXT PRIMARY KEY,
    artifact_id   TEXT NOT NULL REFERENCES artifacts (artifact_id),
    version_id    TEXT NOT NULL UNIQUE,
    credential_id TEXT NOT NULL REFERENCES credentials (credential_id),
    namespace     TEXT NOT NULL,
    state         TEXT NOT NULL CHECK (state IN ('pending', 'finalized', 'expired', 'aborted')),
    created_at    INTEGER NOT NULL,
    expires_at    INTEGER NOT NULL,
    finalized_at  INTEGER,
    expired_at    INTEGER,
    aborted_at    INTEGER,
    -- Set by `mark_upload_aborted` only, after every object of the reservation
    -- has been deleted (or was never created). Cleanup eligibility is decided by
    -- this column, not by the stored-file records: an object written just before
    -- a crash has no progress record, so an `aborted` reservation without this
    -- mark must stay visible to a later cleanup run.
    cleanup_completed_at INTEGER,
    title         TEXT NOT NULL,
    kind          TEXT NOT NULL CHECK (kind IN ('web', 'media', 'file')),
    entrypoint    TEXT,
    CHECK ((state = 'finalized') = (finalized_at IS NOT NULL)),
    CHECK ((state = 'expired') = (expired_at IS NOT NULL)),
    CHECK ((state = 'aborted') = (aborted_at IS NOT NULL)),
    CHECK (cleanup_completed_at IS NULL OR state = 'aborted')
);

CREATE INDEX uploads_credential_state ON uploads (credential_id, state, expires_at);
CREATE INDEX uploads_cleanup ON uploads (cleanup_completed_at, expires_at, upload_id);

-- One declared file of a reservation. `stored_*` columns and `media_type` are
-- set by `record_stored_file` and cleared when cleanup aborts the reservation;
-- the declared columns survive so an idempotent `begin_upload` replay can return
-- the original reservation. `media_type` is NULL until the stored bytes have a
-- server-approved type, and is never guessed from the path.
CREATE TABLE upload_files (
    upload_id           TEXT NOT NULL REFERENCES uploads (upload_id) ON DELETE CASCADE,
    file_id             TEXT NOT NULL,
    position            INTEGER NOT NULL CHECK (position >= 0),
    path                TEXT NOT NULL,
    declared_size_bytes INTEGER NOT NULL CHECK (declared_size_bytes >= 0),
    media_type          TEXT,
    stored_size_bytes   INTEGER CHECK (stored_size_bytes >= 0),
    stored_sha256       TEXT CHECK (stored_sha256 IS NULL OR length(stored_sha256) = 64),
    stored_at           INTEGER,
    PRIMARY KEY (upload_id, file_id),
    UNIQUE (upload_id, position),
    UNIQUE (upload_id, path),
    CHECK ((stored_size_bytes IS NULL) = (stored_sha256 IS NULL)),
    CHECK ((stored_size_bytes IS NULL) = (stored_at IS NULL)),
    CHECK ((stored_size_bytes IS NULL) = (media_type IS NULL))
);

CREATE INDEX upload_files_stored ON upload_files (upload_id, stored_at);

-- Committed, immutable versions. `seq` orders versions of one artifact and is
-- assigned when the upload commits.
CREATE TABLE versions (
    version_id  TEXT PRIMARY KEY,
    artifact_id TEXT NOT NULL REFERENCES artifacts (artifact_id),
    upload_id   TEXT NOT NULL REFERENCES uploads (upload_id),
    seq         INTEGER NOT NULL CHECK (seq > 0),
    title       TEXT NOT NULL,
    kind        TEXT NOT NULL CHECK (kind IN ('web', 'media', 'file')),
    entrypoint  TEXT,
    created_at  INTEGER NOT NULL,
    UNIQUE (artifact_id, seq)
);

CREATE INDEX versions_upload ON versions (upload_id);

-- The committed inventory of a version, in the order the client declared.
CREATE TABLE version_files (
    version_id TEXT NOT NULL REFERENCES versions (version_id),
    file_id    TEXT NOT NULL,
    position   INTEGER NOT NULL CHECK (position >= 0),
    path       TEXT NOT NULL,
    size_bytes INTEGER NOT NULL CHECK (size_bytes >= 0),
    sha256     TEXT NOT NULL CHECK (length(sha256) = 64),
    media_type TEXT NOT NULL,
    PRIMARY KEY (version_id, position),
    UNIQUE (version_id, file_id),
    UNIQUE (version_id, path)
);

-- Idempotency records for `POST /v1/uploads`. A key belongs to one credential
-- and one request fingerprint; the fingerprint is a digest, never a stored
-- request body.
CREATE TABLE idempotency_records (
    credential_id       TEXT NOT NULL REFERENCES credentials (credential_id) ON DELETE CASCADE,
    idempotency_key     TEXT NOT NULL,
    fingerprint_version INTEGER NOT NULL,
    fingerprint         TEXT NOT NULL CHECK (length(fingerprint) = 64),
    upload_id           TEXT NOT NULL REFERENCES uploads (upload_id),
    created_at          INTEGER NOT NULL,
    PRIMARY KEY (credential_id, idempotency_key)
);

-- Audit trail. `detail` carries identifiers, counts, and result codes only:
-- never a credential secret, a request body, an artifact path, or content.
CREATE TABLE audit_events (
    event_id            INTEGER PRIMARY KEY AUTOINCREMENT,
    at                  INTEGER NOT NULL,
    action              TEXT NOT NULL,
    outcome             TEXT NOT NULL CHECK (outcome IN ('allowed', 'denied')),
    actor_credential_id TEXT,
    namespace           TEXT,
    subject             TEXT,
    detail              TEXT
);

CREATE INDEX audit_events_at ON audit_events (at, event_id);
