-- Migration 0007: link preview fields.
--
-- `description` and `preview_image` come from the optional `description` and
-- `previewImage` manifest members. NULL means the member was absent, which is
-- the state of every row written before this migration. `preview_image` is a
-- bundle-relative path that names one file of the same upload or version.
ALTER TABLE uploads ADD COLUMN description TEXT;
ALTER TABLE uploads ADD COLUMN preview_image TEXT;
ALTER TABLE versions ADD COLUMN description TEXT;
ALTER TABLE versions ADD COLUMN preview_image TEXT;
