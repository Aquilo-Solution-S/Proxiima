-- `Proxiima.Goals.rowStatement`: a Goal version's row says what it states
-- about the evidence of its series by itself. An Achieved row appends its
-- list; otherwise a non-empty list, or this mark of a supplied empty list,
-- revises the evidence; anything else is silent. Only a modify that supplies
-- `evidence: []` sets it (`Causa.storedRow`); without it that modify and one
-- that omits evidence store the same empty row.
--
-- A column and not `goal_replay_declaration`, which records the modify's
-- `evidence: null | [...]` for every request this store admitted: owner
-- export does not carry the declaration and import does not write it
-- (`spiice0.rs`), so a read that joined it would replay an imported Goal
-- differently from its source. The column is a goal row's own and travels
-- with it.
--
-- Additive: every existing row reads as before (`false`), and no row is
-- rewritten.
ALTER TABLE proxiima_core.goal
    ADD COLUMN evidence_cleared boolean DEFAULT false NOT NULL,
    ADD CONSTRAINT goal_evidence_cleared_empty_chk
        CHECK (NOT evidence_cleared OR evidence_t = '{}'::uuid[]);
