-- A listing on the observation clock takes an owner's newest observations of
-- each schema. No index held Facts in that order, so it read every Fact the
-- caller can read and sorted the ones that matched. This one also finds the old turns that
-- memory_utterance_age_idx (0106) was made for, which it replaces.
--
-- CREATE INDEX takes SHARE until the migration commits: reads continue, writes
-- to memory wait. On 460,000 invented Facts the build took 0.4 s. The DROP's
-- exclusive lock comes last and covers no build. An insert of a turn costs what
-- it did, one of another Fact about 3 microseconds more.
CREATE INDEX memory_owner_schema_occurred_idx
    ON proxiima_core.memory (owner_id, schema_id, occurred_at, t)
 WHERE occurred_at IS NOT NULL;
DROP INDEX proxiima_core.memory_utterance_age_idx;
