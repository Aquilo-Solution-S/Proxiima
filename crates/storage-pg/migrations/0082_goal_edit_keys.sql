-- A Goal edit's key lives in a key space of its own, scoped to the Goal it
-- edits, so no caller's key meets it: neither one this release admits nor one
-- an earlier release stored unvalidated (`Proxiima.Goals.requestReplay`). Each
-- space has its own partial unique index over the key the old one covered, so
-- every index tuple keeps its size and a key the old index held still fits.
-- Every stored row stays in the callers' space, so an edit retried across this
-- release is a key miss.
--
-- An edit's key is held by its replay declaration alone. The Goal version an
-- edit writes stores its own id as its request_id, unique without an index.
ALTER TABLE proxiima_core.goal
    ADD COLUMN edit_request boolean DEFAULT false NOT NULL,
    DROP CONSTRAINT goal_owner_id_request_id_key;
CREATE UNIQUE INDEX goal_caller_request_key
    ON proxiima_core.goal (owner_id, request_id) WHERE NOT edit_request;

-- A primary key cannot be partial; the declaration's identity is the same
-- pair of indexes.
ALTER TABLE proxiima_core.goal_replay_declaration
    ADD COLUMN edit_request boolean DEFAULT false NOT NULL,
    DROP CONSTRAINT goal_replay_declaration_pkey;
CREATE UNIQUE INDEX goal_replay_declaration_caller_key
    ON proxiima_core.goal_replay_declaration (owner_id, request_id) WHERE NOT edit_request;
CREATE UNIQUE INDEX goal_replay_declaration_edit_key
    ON proxiima_core.goal_replay_declaration (owner_id, request_id) WHERE edit_request;
