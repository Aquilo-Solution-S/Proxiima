-- `Proxiima.Goals.changeRecord`: each Goal version records the change that
-- wrote it in its own row, in the transaction that writes it: the kind, a
-- pause's pending work and reason, and the optional note on an achieve or an
-- abandon (`Proxiima.Goals.mayCarryNote`). History is then the Goal's own
-- and needs no change Fact, outbox consumer or replay declaration; the row
-- travels with owner export and import, keeps the Goal's readers and
-- leaves with the Goal on owner erasure.
--
-- Additive: every existing row reads as unrecorded (`change_kind` NULL), and
-- no row is rewritten. Nothing is copied from change Facts, whose readers,
-- retention and erasure are a Fact's: what a version did before this
-- migration stays unknown.
--
-- `Proxiima.Goals.followRevision`: a Goal series may follow up one Achieved
-- series of its owner, named at its set and kept by every later version. It
-- is a series reference like `parent_handle`, not a pin: it names no
-- version, grounds nothing, and a series it names that a reader cannot read
-- is not shown (`Proxiima.Goals.relationShown`). Existing rows follow none.
--
-- The texts follow `goal_change_v1_reason_chk`: trimmed by Rust's
-- `char::is_whitespace` and from 1 through 1000 characters
-- (`Proxiima.Goals.pauseReasonMax`, `Proxiima.Goals.changeNoteMax`).
ALTER TABLE proxiima_core.goal
    ADD COLUMN change_kind proxiima_core.goal_change_kind,
    ADD COLUMN change_pending proxiima_core.goal_pending_work,
    ADD COLUMN change_reason text,
    ADD COLUMN change_note text,
    ADD COLUMN follows_handle uuid,
    ADD CONSTRAINT goal_change_unrecorded_chk CHECK (
        change_kind IS NOT NULL
        OR (change_pending IS NULL AND change_reason IS NULL AND change_note IS NULL)
    ),
    -- `Proxiima.Goals.changeLeaves`: the states a recorded change can leave
    -- its version in, as the lifecycle admits them
    -- (`Proxiima.Goals.changeLeaves_is_lifecycle`; for example
    -- `Proxiima.Goals.start_never_leaves_active`).
    ADD CONSTRAINT goal_change_state_chk CHECK (
        change_kind IS NULL
        OR (change_kind::text, state::text) IN (
            ('set', 'Active'), ('decompose_child', 'Active'),
            ('modify', 'Active'), ('modify', 'InProgress'),
            ('start', 'InProgress'), ('release', 'Active'),
            ('pause', 'Paused'), ('resume', 'Active'),
            ('achieve', 'Achieved'), ('abandon', 'Abandoned')
        )
    ),
    ADD CONSTRAINT goal_change_pause_chk CHECK (
        change_kind IS NULL
        OR (
            ((change_kind = 'pause'::proxiima_core.goal_change_kind) = (change_pending IS NOT NULL))
            AND ((change_kind = 'pause'::proxiima_core.goal_change_kind) = (change_reason IS NOT NULL))
        )
    ),
    ADD CONSTRAINT goal_change_note_chk CHECK (
        change_note IS NULL
        OR change_kind = ANY (ARRAY['achieve'::proxiima_core.goal_change_kind,
                                    'abandon'::proxiima_core.goal_change_kind])
    ),
    ADD CONSTRAINT goal_change_reason_text_chk CHECK (
        change_reason IS NULL
        OR (
            (btrim(change_reason, U&'\0009\000A\000B\000C\000D\0020\0085\00A0\1680\2000\2001\2002\2003\2004\2005\2006\2007\2008\2009\200A\2028\2029\202F\205F\3000') = change_reason)
            AND (char_length(change_reason) BETWEEN 1 AND 1000)
        )
    ),
    ADD CONSTRAINT goal_change_note_text_chk CHECK (
        change_note IS NULL
        OR (
            (btrim(change_note, U&'\0009\000A\000B\000C\000D\0020\0085\00A0\1680\2000\2001\2002\2003\2004\2005\2006\2007\2008\2009\200A\2028\2029\202F\205F\3000') = change_note)
            AND (char_length(change_note) BETWEEN 1 AND 1000)
        )
    ),
    ADD CONSTRAINT goal_follows_not_own_chk CHECK (follows_handle IS DISTINCT FROM handle),
    -- `Proxiima.Goals.followRevision`: a decomposition's child follows up
    -- nothing, at any version.
    ADD CONSTRAINT goal_follows_root_chk CHECK (follows_handle IS NULL OR parent_handle IS NULL);

-- The reverse read: the series that follow one up.
CREATE INDEX goal_follows_handle_idx ON proxiima_core.goal USING btree (follows_handle)
    WHERE (follows_handle IS NOT NULL);
