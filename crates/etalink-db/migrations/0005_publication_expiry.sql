-- Migration 0005: publications that expire.
--
-- `expires_at` (Unix seconds) ends a publication without a withdrawal. NULL
-- means the publication never expires, which keeps every existing link as it
-- was. A publication is active while `withdrawn_at IS NULL` and `expires_at`
-- is NULL or later than the current time; reads compare against the clock, so
-- a link stops on its expiry second without any job.
--
-- The partial unique indexes from 0004 cannot compare against the clock, so an
-- expired row would still occupy its slot. Every write that touches an
-- artifact's publications therefore first records expired rows as withdrawn at
-- their expiry time; see `expire_publications` in the store.
ALTER TABLE publications ADD COLUMN expires_at INTEGER
    CHECK (expires_at IS NULL OR expires_at > published_at);
