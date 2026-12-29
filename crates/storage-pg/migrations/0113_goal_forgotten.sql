-- A closed Goal can be forgotten and restored as a memory can: a mark hides it
-- and every row stays. The mark belongs to the series, so `goal_head` holds it,
-- and every version carries it too, because the row policy of `goal` decides
-- about a version without reading its series.
--
-- Additive: both columns are nullable and have no default, so no row is
-- rewritten and no existing Goal is forgotten.
ALTER TABLE proxiima_core.goal_head
    ADD COLUMN forgotten_at timestamptz;
ALTER TABLE proxiima_core.goal
    ADD COLUMN forgotten_at timestamptz;

-- A forget and a restore take the change Facts of the series with it, because
-- one of a pause holds its reason. Writers of Goals wait while the index is
-- built over one short row for each Goal version.
CREATE INDEX goal_change_v1_series_idx
    ON proxiima_core.goal_change_v1 (series);

COMMENT ON COLUMN proxiima_core.goal_head.forgotten_at IS 'When the series was forgotten, or NULL. Only a closed series is.';
COMMENT ON COLUMN proxiima_core.goal.forgotten_at IS 'The mark of the version''s series.';
