-- `Proxiima.Goals.prerequisiteRevision`: each Goal version holds the Goal
-- series it waits on before it starts, by their stable series handles. A
-- version stores the whole list in force, carried from its predecessor
-- unless its own request replaced it, so a read and the start guard take it
-- from the one row. It is a series reference like `parent_handle`, not a pin:
-- it names no version, grounds nothing, and an erased or abandoned series it
-- names reads as blocked (`Proxiima.Goals.prerequisiteReadiness`).
--
-- Additive: every existing row reads as waiting on nothing, which is what an
-- earlier release could declare, and no row is rewritten. The GIN index
-- serves the reverse read: the Goals that wait on a series.
ALTER TABLE proxiima_core.goal
    ADD COLUMN prerequisite_handles uuid[] DEFAULT '{}'::uuid[] NOT NULL,
    ADD CONSTRAINT goal_prerequisites_no_null_chk
        CHECK (array_position(prerequisite_handles, NULL::uuid) IS NULL),
    ADD CONSTRAINT goal_prerequisites_not_own_chk
        CHECK (NOT (handle = ANY (prerequisite_handles)));

CREATE INDEX goal_prerequisite_gin ON proxiima_core.goal USING gin (prerequisite_handles);
