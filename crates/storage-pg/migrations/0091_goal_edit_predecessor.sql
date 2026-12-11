-- A Goal edit's declaration names the version it edits in two typed columns,
-- and PostgreSQL holds that version and its series to the Goal rows: the
-- predecessor exists, is of that series and of the declaration's owner. The
-- edit's key is the caller's own key scoped to that series, so it is stored
-- as given and no schema evolution rewrites it. The declaration's JSON body
-- keeps naming the predecessor for the exact comparison of a retry, but only
-- these columns say where the edit hangs, so a declaration an earlier release
-- wrote moves with its predecessor like any other.
--
-- Every edit row takes its predecessor from its declaration and the series
-- from that version; its key loses the series it was spelled with
-- (`<series>:` is 37 characters).
ALTER TABLE proxiima_core.goal
    ADD CONSTRAINT goal_t_handle_owner_key UNIQUE (t, handle, owner_id);

ALTER TABLE proxiima_core.goal_replay_declaration
    ADD COLUMN prior_goal_t uuid,
    ADD COLUMN prior_handle uuid;

DROP INDEX proxiima_core.goal_replay_declaration_edit_key;

-- The row guard refuses an update outside a schema evolution; this one
-- statement runs with it off. A store without an edit row has no use for it.
DO $adopt$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM proxiima_core.goal_replay_declaration WHERE edit_request) THEN
        RETURN;
    END IF;
    EXECUTE 'ALTER TABLE proxiima_core.goal_replay_declaration DISABLE TRIGGER USER';
    UPDATE proxiima_core.goal_replay_declaration d
       SET prior_goal_t = prior.t,
           prior_handle = prior.handle,
           request_id = substr(d.request_id, 38)
      FROM proxiima_core.goal prior
     WHERE d.edit_request
       AND prior.t = (d.declaration->>'prior_goal_id')::uuid;
    EXECUTE 'ALTER TABLE proxiima_core.goal_replay_declaration ENABLE TRIGGER USER';
END
$adopt$;

ALTER TABLE proxiima_core.goal_replay_declaration
    ADD CONSTRAINT goal_replay_declaration_edit_prior_chk
        CHECK (edit_request = (prior_goal_t IS NOT NULL) AND edit_request = (prior_handle IS NOT NULL)),
    ADD CONSTRAINT goal_replay_declaration_prior_fkey
        FOREIGN KEY (prior_goal_t, prior_handle, owner_id)
        REFERENCES proxiima_core.goal (t, handle, owner_id);

CREATE UNIQUE INDEX goal_replay_declaration_edit_key
    ON proxiima_core.goal_replay_declaration (owner_id, prior_handle, request_id) WHERE edit_request;
CREATE INDEX goal_replay_declaration_prior_t_idx
    ON proxiima_core.goal_replay_declaration (prior_goal_t) WHERE edit_request;
