-- Migration 0009: view counts of public links.
--
-- Written only while the server counts views (`[public.view_counts]`). One row
-- per publication and UTC day. `day` is the Unix time of 00:00 UTC that day.
--   * `views`: opens of the link's root by a browser.
--   * `visitors`: distinct visitors among those opens that day, estimated from
--     a salted hash the server keeps in memory for the day only. Neither the
--     hash nor an address or a user agent is stored.
--   * `previews`: fetches of the root by known link preview services.
--   * `last_viewed_at`: the latest counted view that day, NULL when the day
--     has previews only.
-- Rows outlive a withdrawal, so the owner keeps the history of a link, and are
-- deleted with the tombstone of the artifact.
CREATE TABLE publication_views (
    publication_id TEXT NOT NULL REFERENCES publications (publication_id),
    day            INTEGER NOT NULL CHECK (day % 86400 = 0),
    views          INTEGER NOT NULL CHECK (views >= 0),
    visitors       INTEGER NOT NULL CHECK (visitors >= 0),
    previews       INTEGER NOT NULL CHECK (previews >= 0),
    last_viewed_at INTEGER,
    PRIMARY KEY (publication_id, day)
) WITHOUT ROWID;
