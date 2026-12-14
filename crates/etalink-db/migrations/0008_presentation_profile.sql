-- Migration 0008: presentation profiles.
--
-- `presentation_profile` comes from the optional `presentationProfile`
-- manifest member: the wire name of a Presentation Profile such as
-- `data-viewer-v1`. NULL means the default profile, which is the state of
-- every row written before this migration. There is deliberately no CHECK on
-- the value: a value this build cannot parse is read as a malformed stored
-- value and fails closed, so the decoder, not the schema, is the rule.
ALTER TABLE uploads ADD COLUMN presentation_profile TEXT;
ALTER TABLE versions ADD COLUMN presentation_profile TEXT;
