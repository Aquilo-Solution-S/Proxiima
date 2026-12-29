-- Core trigger definitions. The definitions pass replaces only the core triggers declared here.
-- Constraint triggers are dropped immediately before recreation; no drop-all pass is required.
-- Every trigger is grouped under its owning proxiima_core table.

-- The shared fence precedes the completion read.
CREATE OR REPLACE TRIGGER memory_schema_evolution_source_fence
    BEFORE INSERT ON proxiima_core.memory
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.assert_schema_evolution_source_writable();

CREATE OR REPLACE TRIGGER goal_head_schema_evolution_source_fence
    BEFORE INSERT ON proxiima_core.goal_head
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.assert_schema_evolution_source_writable();

CREATE OR REPLACE TRIGGER blob_schema_evolution_source_fence
    BEFORE INSERT ON proxiima_core.blob
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.assert_schema_evolution_source_writable();

CREATE OR REPLACE TRIGGER schema_evolution_authority_writer
    BEFORE INSERT OR UPDATE OR DELETE ON proxiima_core.schema_evolution_authority
    FOR EACH ROW EXECUTE FUNCTION proxiima_core.assert_schema_evolution_authority_writer();
DROP TRIGGER IF EXISTS schema_evolution_authority_drained ON proxiima_core.schema_evolution_authority;
CREATE CONSTRAINT TRIGGER schema_evolution_authority_drained
    AFTER INSERT ON proxiima_core.schema_evolution_authority
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.assert_schema_evolution_authority_drained();

-- agent_derivation_v1
-- Generated declaration family: integrity.rs::declaration_trigger.
CREATE OR REPLACE TRIGGER agent_derivation_v1_declared_by_memory
    BEFORE INSERT ON proxiima_core.agent_derivation_v1
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.assert_memory_declares_sidecar('t');
-- Generated delete guard family: integrity.rs::delete_guard_trigger.
DROP TRIGGER IF EXISTS agent_derivation_v1_declared_by_memory_on_delete ON proxiima_core.agent_derivation_v1;
CREATE CONSTRAINT TRIGGER agent_derivation_v1_declared_by_memory_on_delete
    AFTER DELETE ON proxiima_core.agent_derivation_v1
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.assert_row_not_still_declared('proxiima_core.agent_derivation_v1', 't');
-- Generated key repoint family: integrity.rs::key_repoint_trigger.
CREATE OR REPLACE TRIGGER agent_derivation_v1_declared_by_memory_on_update
    BEFORE UPDATE OF t ON proxiima_core.agent_derivation_v1
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.assert_memory_declares_sidecar('t');
CREATE OR REPLACE TRIGGER agent_derivation_v1_append_only BEFORE UPDATE ON proxiima_core.agent_derivation_v1 FOR EACH ROW EXECUTE FUNCTION proxiima_core.enforce_row_append_only();


-- agent_note_v1
-- Generated declaration family: integrity.rs::declaration_trigger.
CREATE OR REPLACE TRIGGER agent_note_v1_declared_by_memory
    BEFORE INSERT ON proxiima_core.agent_note_v1
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.assert_memory_declares_sidecar('t');
-- Generated delete guard family: integrity.rs::delete_guard_trigger.
DROP TRIGGER IF EXISTS agent_note_v1_declared_by_memory_on_delete ON proxiima_core.agent_note_v1;
CREATE CONSTRAINT TRIGGER agent_note_v1_declared_by_memory_on_delete
    AFTER DELETE ON proxiima_core.agent_note_v1
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.assert_row_not_still_declared('proxiima_core.agent_note_v1', 't');
-- Generated key repoint family: integrity.rs::key_repoint_trigger.
CREATE OR REPLACE TRIGGER agent_note_v1_declared_by_memory_on_update
    BEFORE UPDATE OF t ON proxiima_core.agent_note_v1
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.assert_memory_declares_sidecar('t');
CREATE OR REPLACE TRIGGER agent_note_v1_append_only BEFORE UPDATE ON proxiima_core.agent_note_v1 FOR EACH ROW EXECUTE FUNCTION proxiima_core.enforce_row_append_only();


-- decision_v1
-- Generated declaration family: integrity.rs::declaration_trigger.
CREATE OR REPLACE TRIGGER decision_v1_declared_by_memory
    BEFORE INSERT ON proxiima_core.decision_v1
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.assert_memory_declares_sidecar('t');
-- Generated delete guard family: integrity.rs::delete_guard_trigger.
DROP TRIGGER IF EXISTS decision_v1_declared_by_memory_on_delete ON proxiima_core.decision_v1;
CREATE CONSTRAINT TRIGGER decision_v1_declared_by_memory_on_delete
    AFTER DELETE ON proxiima_core.decision_v1
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.assert_row_not_still_declared('proxiima_core.decision_v1', 't');
-- Generated key repoint family: integrity.rs::key_repoint_trigger.
CREATE OR REPLACE TRIGGER decision_v1_declared_by_memory_on_update
    BEFORE UPDATE OF t ON proxiima_core.decision_v1
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.assert_memory_declares_sidecar('t');
-- A move out of a personal space clears `corrects` and `given_text`
-- (`Proxiima.Decisions.afterMove`); nothing else of a decision changes.
CREATE OR REPLACE TRIGGER decision_v1_append_only BEFORE UPDATE OF t, statement ON proxiima_core.decision_v1 FOR EACH ROW EXECUTE FUNCTION proxiima_core.enforce_row_append_only();

-- decision_sentence_original
CREATE OR REPLACE TRIGGER decision_sentence_original_proven
    AFTER UPDATE OF proof ON proxiima_core.decision_sentence_original
    FOR EACH ROW
    WHEN (OLD.proof = 'noted' AND NEW.proof = 'proven')
    EXECUTE FUNCTION proxiima_core.tell_the_proof();

-- decision_statement
CREATE OR REPLACE TRIGGER decision_statement_append_only BEFORE UPDATE ON proxiima_core.decision_statement FOR EACH ROW EXECUTE FUNCTION proxiima_core.enforce_row_append_only();


-- delegated_authority_grants
CREATE OR REPLACE TRIGGER delegated_authority_writer_immutable
    BEFORE UPDATE OF "by", via ON proxiima_core.delegated_authority_grants
    FOR EACH ROW EXECUTE FUNCTION proxiima_core.enforce_row_append_only();


-- embedding_heads
CREATE OR REPLACE TRIGGER embedding_heads_deleted_index_debt
    AFTER DELETE ON proxiima_core.embedding_heads
    REFERENCING OLD TABLE AS deleted_heads
    FOR EACH STATEMENT EXECUTE FUNCTION proxiima_core.embedding_heads_deleted_index_debt();
CREATE OR REPLACE TRIGGER embedding_heads_moved_index_debt
    AFTER UPDATE OF owner_id ON proxiima_core.embedding_heads
    FOR EACH ROW WHEN (OLD.owner_id IS DISTINCT FROM NEW.owner_id)
    EXECUTE FUNCTION proxiima_core.embedding_head_moved_index_debt();


-- erased_pin_target
CREATE OR REPLACE TRIGGER erased_pin_target_append_only BEFORE DELETE OR UPDATE ON proxiima_core.erased_pin_target FOR EACH ROW EXECUTE FUNCTION proxiima_core.erased_pin_target_append_only();
CREATE OR REPLACE TRIGGER erased_pin_target_insert_guard BEFORE INSERT ON proxiima_core.erased_pin_target FOR EACH ROW EXECUTE FUNCTION proxiima_core.assert_erased_pin_target_insert();


-- goal
CREATE OR REPLACE TRIGGER goal_motivation_index_sync
    AFTER INSERT ON proxiima_core.goal
    FOR EACH ROW EXECUTE FUNCTION proxiima_core.sync_goal_motivation_index();
-- `Proxiima.Identity.schemaAuthority`.
CREATE OR REPLACE TRIGGER goal_stamp_schema
    BEFORE INSERT ON proxiima_core.goal
    FOR EACH ROW EXECUTE FUNCTION proxiima_core.goal_stamp_schema();
CREATE OR REPLACE TRIGGER goal_motivation_index_sync_update
    AFTER UPDATE OF motivated_by ON proxiima_core.goal
    FOR EACH ROW EXECUTE FUNCTION proxiima_core.sync_goal_motivation_index();
CREATE OR REPLACE TRIGGER goal_projection_sync
    AFTER INSERT OR UPDATE OF title, text, schema_id, forgotten_at ON proxiima_core.goal
    FOR EACH ROW EXECUTE FUNCTION proxiima_core.sync_goal_projection();
-- A series keeps its handle; each admission appends an immutable, time-ordered ID.
CREATE OR REPLACE TRIGGER goal_append_only BEFORE UPDATE ON proxiima_core.goal FOR EACH ROW EXECUTE FUNCTION proxiima_core.schema_evolution_goal_guard();
CREATE OR REPLACE TRIGGER goal_erased_pin_target BEFORE DELETE ON proxiima_core.goal FOR EACH ROW EXECUTE FUNCTION proxiima_core.goal_erase_witness();
CREATE OR REPLACE TRIGGER goal_no_later_after_terminal BEFORE INSERT ON proxiima_core.goal FOR EACH ROW EXECUTE FUNCTION proxiima_core.goal_no_later_after_terminal();
CREATE OR REPLACE TRIGGER goal_parent_fixed BEFORE INSERT ON proxiima_core.goal FOR EACH ROW EXECUTE FUNCTION proxiima_core.goal_parent_fixed();
CREATE OR REPLACE TRIGGER goal_pin_target_checks BEFORE INSERT ON proxiima_core.goal FOR EACH ROW EXECUTE FUNCTION proxiima_core.goal_pin_target_checks();
DROP TRIGGER IF EXISTS goal_pin_target_checks_on_update ON proxiima_core.goal;
CREATE CONSTRAINT TRIGGER goal_pin_target_checks_on_update
    AFTER UPDATE OF dependency_t, evidence_t, motivated_by, assignment_t, close_fact_t, write_act_t
    ON proxiima_core.goal DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.goal_pin_target_checks();
DROP TRIGGER IF EXISTS goal_schema_head_alignment_on_update ON proxiima_core.goal;
-- `Proxiima.Identity.seriesContract`. Check alignment with the Goal head at transaction end.
CREATE CONSTRAINT TRIGGER goal_schema_head_alignment_on_update
    AFTER UPDATE OF schema_id, handle, owner_id ON proxiima_core.goal
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.goal_schema_head_alignment();


-- goal_change_v1
-- Generated declaration family: integrity.rs::declaration_trigger.
CREATE OR REPLACE TRIGGER goal_change_v1_declared_by_memory
    BEFORE INSERT ON proxiima_core.goal_change_v1
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.assert_memory_declares_sidecar('t');
-- Generated delete guard family: integrity.rs::delete_guard_trigger.
DROP TRIGGER IF EXISTS goal_change_v1_declared_by_memory_on_delete ON proxiima_core.goal_change_v1;
CREATE CONSTRAINT TRIGGER goal_change_v1_declared_by_memory_on_delete
    AFTER DELETE ON proxiima_core.goal_change_v1
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.assert_row_not_still_declared('proxiima_core.goal_change_v1', 't');
-- Generated key repoint family: integrity.rs::key_repoint_trigger.
CREATE OR REPLACE TRIGGER goal_change_v1_declared_by_memory_on_update
    BEFORE UPDATE OF t ON proxiima_core.goal_change_v1
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.assert_memory_declares_sidecar('t');
CREATE OR REPLACE TRIGGER goal_change_v1_append_only BEFORE UPDATE ON proxiima_core.goal_change_v1 FOR EACH ROW EXECUTE FUNCTION proxiima_core.enforce_row_append_only();


-- goal_head
-- A series keeps its handle; each admission appends an immutable, time-ordered ID.
CREATE OR REPLACE TRIGGER goal_head_t_only BEFORE UPDATE ON proxiima_core.goal_head FOR EACH ROW EXECUTE FUNCTION proxiima_core.goal_head_t_only();
CREATE OR REPLACE TRIGGER goal_head_forgotten
    AFTER UPDATE OF forgotten_at ON proxiima_core.goal_head
    FOR EACH ROW WHEN (OLD.forgotten_at IS DISTINCT FROM NEW.forgotten_at)
    EXECUTE FUNCTION proxiima_core.goal_head_forgotten();
-- A host vector index learns which version is current, as it does for a memory.
-- A deleted head leaves none: its versions and their vectors go before it.
CREATE OR REPLACE TRIGGER goal_head_changed_index_debt
    AFTER UPDATE OF t ON proxiima_core.goal_head
    FOR EACH ROW WHEN (OLD.t IS DISTINCT FROM NEW.t)
    EXECUTE FUNCTION proxiima_core.memory_head_changed_index_debt();


-- goal_replay_declaration
CREATE OR REPLACE TRIGGER goal_replay_declaration_append_only BEFORE UPDATE ON proxiima_core.goal_replay_declaration FOR EACH ROW EXECUTE FUNCTION proxiima_core.schema_evolution_replay_guard();


-- group_edges
CREATE OR REPLACE TRIGGER group_edge_before_write BEFORE INSERT OR DELETE OR UPDATE ON proxiima_core.group_edges FOR EACH ROW EXECUTE FUNCTION proxiima_core.group_edge_before_write();
CREATE OR REPLACE TRIGGER group_edge_projection AFTER INSERT OR DELETE OR UPDATE ON proxiima_core.group_edges FOR EACH ROW EXECUTE FUNCTION proxiima_core.group_projection_after_write();
CREATE OR REPLACE TRIGGER group_edge_truncate_guard BEFORE TRUNCATE ON proxiima_core.group_edges FOR EACH STATEMENT EXECUTE FUNCTION proxiima_core.group_truncate_guard();


-- group_lock_request
CREATE OR REPLACE TRIGGER group_lock_request_cleanup AFTER INSERT ON proxiima_core.group_lock_request FOR EACH ROW EXECUTE FUNCTION proxiima_core.group_lock_request_cleanup();
CREATE OR REPLACE TRIGGER group_lock_request_trigger BEFORE INSERT ON proxiima_core.group_lock_request FOR EACH ROW EXECUTE FUNCTION proxiima_core.group_lock_request_trigger();


-- group_memberships
CREATE OR REPLACE TRIGGER group_membership_before_write BEFORE INSERT OR DELETE OR UPDATE ON proxiima_core.group_memberships FOR EACH ROW EXECUTE FUNCTION proxiima_core.group_membership_before_write();
CREATE OR REPLACE TRIGGER group_membership_projection AFTER INSERT OR DELETE OR UPDATE ON proxiima_core.group_memberships FOR EACH ROW EXECUTE FUNCTION proxiima_core.group_projection_after_write();
CREATE OR REPLACE TRIGGER group_membership_truncate_guard BEFORE TRUNCATE ON proxiima_core.group_memberships FOR EACH STATEMENT EXECUTE FUNCTION proxiima_core.group_truncate_guard();


-- group_role_projection
CREATE OR REPLACE TRIGGER group_projection_truncate_guard BEFORE TRUNCATE ON proxiima_core.group_role_projection FOR EACH STATEMENT EXECUTE FUNCTION proxiima_core.group_truncate_guard();
CREATE OR REPLACE TRIGGER group_projection_write_guard BEFORE INSERT OR DELETE OR UPDATE ON proxiima_core.group_role_projection FOR EACH ROW EXECUTE FUNCTION proxiima_core.group_projection_write_guard();


-- ingest_keys
CREATE OR REPLACE TRIGGER ingest_keys_append_only BEFORE UPDATE ON proxiima_core.ingest_keys FOR EACH ROW EXECUTE FUNCTION proxiima_core.schema_evolution_ingest_key_guard();


-- installation
CREATE OR REPLACE TRIGGER installation_identity_immutable BEFORE DELETE OR UPDATE ON proxiima_core.installation FOR EACH ROW EXECUTE FUNCTION proxiima_core.enforce_installation_immutable();


-- interpretation_v1
-- Generated declaration family: integrity.rs::declaration_trigger.
CREATE OR REPLACE TRIGGER interpretation_v1_declared_by_memory
    BEFORE INSERT ON proxiima_core.interpretation_v1
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.assert_memory_declares_sidecar('t');
-- Generated delete guard family: integrity.rs::delete_guard_trigger.
DROP TRIGGER IF EXISTS interpretation_v1_declared_by_memory_on_delete ON proxiima_core.interpretation_v1;
CREATE CONSTRAINT TRIGGER interpretation_v1_declared_by_memory_on_delete
    AFTER DELETE ON proxiima_core.interpretation_v1
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.assert_row_not_still_declared('proxiima_core.interpretation_v1', 't');
-- Generated key repoint family: integrity.rs::key_repoint_trigger.
CREATE OR REPLACE TRIGGER interpretation_v1_declared_by_memory_on_update
    BEFORE UPDATE OF t ON proxiima_core.interpretation_v1
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.assert_memory_declares_sidecar('t');
CREATE OR REPLACE TRIGGER interpretation_v1_append_only BEFORE UPDATE ON proxiima_core.interpretation_v1 FOR EACH ROW EXECUTE FUNCTION proxiima_core.enforce_row_append_only();


-- memory
-- Generated presence family: integrity.rs::presence_trigger.
DROP TRIGGER IF EXISTS memory_declares_proxiima_core_agent_derivation_v1 ON proxiima_core.memory;
CREATE CONSTRAINT TRIGGER memory_declares_proxiima_core_agent_derivation_v1
    AFTER INSERT OR UPDATE OF sidecar_tables ON proxiima_core.memory
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW
    WHEN ('proxiima_core.agent_derivation_v1' = ANY (NEW.sidecar_tables))
    EXECUTE FUNCTION proxiima_core.assert_declared_sidecar_present('proxiima_core.agent_derivation_v1', 't');
DROP TRIGGER IF EXISTS memory_declares_proxiima_core_agent_note_v1 ON proxiima_core.memory;
CREATE CONSTRAINT TRIGGER memory_declares_proxiima_core_agent_note_v1
    AFTER INSERT OR UPDATE OF sidecar_tables ON proxiima_core.memory
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW
    WHEN ('proxiima_core.agent_note_v1' = ANY (NEW.sidecar_tables))
    EXECUTE FUNCTION proxiima_core.assert_declared_sidecar_present('proxiima_core.agent_note_v1', 't');
DROP TRIGGER IF EXISTS memory_declares_proxiima_core_decision_v1 ON proxiima_core.memory;
CREATE CONSTRAINT TRIGGER memory_declares_proxiima_core_decision_v1
    AFTER INSERT OR UPDATE OF sidecar_tables ON proxiima_core.memory
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW
    WHEN ('proxiima_core.decision_v1' = ANY (NEW.sidecar_tables))
    EXECUTE FUNCTION proxiima_core.assert_declared_sidecar_present('proxiima_core.decision_v1', 't');
DROP TRIGGER IF EXISTS memory_declares_proxiima_core_interpretation_v1 ON proxiima_core.memory;
CREATE CONSTRAINT TRIGGER memory_declares_proxiima_core_interpretation_v1
    AFTER INSERT OR UPDATE OF sidecar_tables ON proxiima_core.memory
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW
    WHEN ('proxiima_core.interpretation_v1' = ANY (NEW.sidecar_tables))
    EXECUTE FUNCTION proxiima_core.assert_declared_sidecar_present('proxiima_core.interpretation_v1', 't');
DROP TRIGGER IF EXISTS memory_declares_proxiima_core_utterance_v1 ON proxiima_core.memory;
CREATE CONSTRAINT TRIGGER memory_declares_proxiima_core_utterance_v1
    AFTER INSERT OR UPDATE OF sidecar_tables ON proxiima_core.memory
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW
    WHEN ('proxiima_core.utterance_v1' = ANY (NEW.sidecar_tables))
    EXECUTE FUNCTION proxiima_core.assert_declared_sidecar_present('proxiima_core.utterance_v1', 't');
DROP TRIGGER IF EXISTS memory_declares_proxiima_core_upload_v1 ON proxiima_core.memory;
CREATE CONSTRAINT TRIGGER memory_declares_proxiima_core_upload_v1
    AFTER INSERT OR UPDATE OF sidecar_tables ON proxiima_core.memory
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW
    WHEN ('proxiima_core.upload_v1' = ANY (NEW.sidecar_tables))
    EXECUTE FUNCTION proxiima_core.assert_declared_sidecar_present('proxiima_core.upload_v1', 't');
DROP TRIGGER IF EXISTS memory_declares_proxiima_core_write_act_v1 ON proxiima_core.memory;
CREATE CONSTRAINT TRIGGER memory_declares_proxiima_core_write_act_v1
    AFTER INSERT OR UPDATE OF sidecar_tables ON proxiima_core.memory
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW
    WHEN ('proxiima_core.write_act_v1' = ANY (NEW.sidecar_tables))
    EXECUTE FUNCTION proxiima_core.assert_declared_sidecar_present('proxiima_core.write_act_v1', 't');
DROP TRIGGER IF EXISTS memory_declares_proxiima_core_goal_change_v1 ON proxiima_core.memory;
CREATE CONSTRAINT TRIGGER memory_declares_proxiima_core_goal_change_v1
    AFTER INSERT OR UPDATE OF sidecar_tables ON proxiima_core.memory
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW
    WHEN ('proxiima_core.goal_change_v1' = ANY (NEW.sidecar_tables))
    EXECUTE FUNCTION proxiima_core.assert_declared_sidecar_present('proxiima_core.goal_change_v1', 't');
-- `Proxiima.Identity.seriesContract` and `Proxiima.Identity.schemaAuthority`.
-- Memory admits intermediate row images allowed by schema evolution.
CREATE OR REPLACE TRIGGER memory_align_head BEFORE INSERT ON proxiima_core.memory FOR EACH ROW EXECUTE FUNCTION proxiima_core.memory_align_head();
-- `Proxiima.Memory.versionAction` and `Proxiima.Identity.versionWriter`.
-- `Causa.restore_forget`.
CREATE OR REPLACE TRIGGER memory_append_only BEFORE UPDATE ON proxiima_core.memory FOR EACH ROW EXECUTE FUNCTION proxiima_core.memory_owner_or_append_only();
-- Holder counters (`Proxiima.HolderCaps`): what a memory row does to its
-- series' counts, reconciled at commit (see holder_reconcile). A new version,
-- a restore or a repointed blob can raise a holder's holdings ('adds'); a
-- forget, an erase, a handle move and everything a schema evolution writes
-- can only settle them ('settles') and is never refused. A new series is its
-- first memory row.
DROP TRIGGER IF EXISTS memory_holder_insert ON proxiima_core.memory;
CREATE CONSTRAINT TRIGGER memory_holder_insert
    AFTER INSERT ON proxiima_core.memory
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    WHEN (NOT proxiima_core.schema_evolution_lane_open())
    EXECUTE FUNCTION proxiima_core.holder_reconcile('adds');
DROP TRIGGER IF EXISTS memory_holder_change ON proxiima_core.memory;
CREATE CONSTRAINT TRIGGER memory_holder_change
    AFTER UPDATE OF forgotten_at, blob_id ON proxiima_core.memory
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    WHEN (NEW.forgotten_at IS NULL
          AND (OLD.forgotten_at IS NOT NULL OR NEW.blob_id IS DISTINCT FROM OLD.blob_id)
          AND NOT proxiima_core.schema_evolution_lane_open())
    EXECUTE FUNCTION proxiima_core.holder_reconcile('adds');
DROP TRIGGER IF EXISTS memory_holder_settle ON proxiima_core.memory;
CREATE CONSTRAINT TRIGGER memory_holder_settle
    AFTER UPDATE OF forgotten_at, blob_id ON proxiima_core.memory
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    WHEN (NEW.forgotten_at IS NOT NULL OR proxiima_core.schema_evolution_lane_open())
    EXECUTE FUNCTION proxiima_core.holder_reconcile('settles');
DROP TRIGGER IF EXISTS memory_holder_evolution ON proxiima_core.memory;
CREATE CONSTRAINT TRIGGER memory_holder_evolution
    AFTER INSERT ON proxiima_core.memory
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    WHEN (proxiima_core.schema_evolution_lane_open())
    EXECUTE FUNCTION proxiima_core.holder_reconcile('settles');
DROP TRIGGER IF EXISTS memory_holder_handle ON proxiima_core.memory;
CREATE CONSTRAINT TRIGGER memory_holder_handle
    AFTER UPDATE OF handle ON proxiima_core.memory
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    WHEN (NEW.handle IS DISTINCT FROM OLD.handle)
    EXECUTE FUNCTION proxiima_core.holder_reconcile('settles');
DROP TRIGGER IF EXISTS memory_holder_erase ON proxiima_core.memory;
CREATE CONSTRAINT TRIGGER memory_holder_erase
    AFTER DELETE ON proxiima_core.memory
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.holder_reconcile('settles');

-- Cognitive writes leave existing cited-object data intact. See `Proxiima.SchemaEvolution` for captured remaps.
CREATE OR REPLACE TRIGGER blob_schema_evolution_guard
    BEFORE UPDATE ON proxiima_core.blob
    FOR EACH ROW EXECUTE FUNCTION proxiima_core.schema_evolution_blob_guard();
CREATE OR REPLACE TRIGGER memory_erased_pin_target BEFORE DELETE ON proxiima_core.memory FOR EACH ROW EXECUTE FUNCTION proxiima_core.memory_erase_witness();
CREATE OR REPLACE TRIGGER memory_pin_checks BEFORE INSERT ON proxiima_core.memory FOR EACH ROW EXECUTE FUNCTION proxiima_core.memory_pin_checks();
CREATE OR REPLACE TRIGGER memory_sidecar_stamp_declared BEFORE INSERT OR UPDATE OF sidecar_tables ON proxiima_core.memory FOR EACH ROW WHEN ((new.sidecar_tables <> '{}'::text[])) EXECUTE FUNCTION proxiima_core.assert_sidecar_stamp_declared();


-- holder_cap
-- The commit-time check of every holder a transaction raised; see
-- holder_cap_commit_check, which fires it once the reconciles have run.
CREATE OR REPLACE TRIGGER holder_cap_commit_check
    AFTER UPDATE ON proxiima_core.holder_cap
    FOR EACH STATEMENT
    WHEN (current_setting('app.proxiima_holder_commit', true) = 'on')
    EXECUTE FUNCTION proxiima_core.holder_cap_check();
CREATE OR REPLACE TRIGGER holder_cap_hold
    AFTER UPDATE ON proxiima_core.holder_cap
    FOR EACH STATEMENT
    WHEN (NULLIF(current_setting('app.proxiima_holder_hold', true), '') IS NOT NULL)
    EXECUTE FUNCTION proxiima_core.holder_hold_locks();

-- memory_head
-- A series keeps its handle; each admission appends an immutable, time-ordered ID.
CREATE OR REPLACE TRIGGER memory_head_t_only BEFORE UPDATE ON proxiima_core.memory_head FOR EACH ROW EXECUTE FUNCTION proxiima_core.memory_head_t_only();
-- Holder counters: a series moved to another owner is reconciled at commit
-- like a memory row (see the triggers on memory); a schema evolution's move
-- is never refused.
DROP TRIGGER IF EXISTS memory_head_holder ON proxiima_core.memory_head;
CREATE CONSTRAINT TRIGGER memory_head_holder
    AFTER UPDATE OF owner_id ON proxiima_core.memory_head
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    WHEN (NEW.owner_id IS DISTINCT FROM OLD.owner_id
          AND NOT proxiima_core.schema_evolution_lane_open())
    EXECUTE FUNCTION proxiima_core.holder_reconcile('adds');
-- A schema evolution moves series by writing heads beside memory rows, and may
-- settle its constraint events before its last head is written, so its head
-- inserts and deletes reconcile as well.
-- A repointed head changes which version its series counts as. It is counted
-- and never refused ('settles'): a forget that falls back to an older version
-- must not be, so a host that repoints a head itself can hold more than its
-- cap until its next adding write.
DROP TRIGGER IF EXISTS memory_head_holder_t ON proxiima_core.memory_head;
CREATE CONSTRAINT TRIGGER memory_head_holder_t
    AFTER UPDATE OF t ON proxiima_core.memory_head
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    WHEN (NEW.t IS DISTINCT FROM OLD.t)
    EXECUTE FUNCTION proxiima_core.holder_reconcile('settles');
DROP TRIGGER IF EXISTS memory_head_holder_lane ON proxiima_core.memory_head;
CREATE CONSTRAINT TRIGGER memory_head_holder_lane
    AFTER INSERT OR DELETE ON proxiima_core.memory_head
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    WHEN (proxiima_core.schema_evolution_lane_open())
    EXECUTE FUNCTION proxiima_core.holder_reconcile('settles');
DROP TRIGGER IF EXISTS memory_head_holder_evolution ON proxiima_core.memory_head;
CREATE CONSTRAINT TRIGGER memory_head_holder_evolution
    AFTER UPDATE OF owner_id ON proxiima_core.memory_head
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    WHEN (NEW.owner_id IS DISTINCT FROM OLD.owner_id
          AND proxiima_core.schema_evolution_lane_open())
    EXECUTE FUNCTION proxiima_core.holder_reconcile('settles');
-- The store's count of owner moves (`proxiima_core.memory_owner_moves()`): any
-- write that moves a series to another owner counts it once the transaction
-- commits, a rolled-back one counts nothing.
DROP TRIGGER IF EXISTS memory_head_owner_moves ON proxiima_core.memory_head;
CREATE CONSTRAINT TRIGGER memory_head_owner_moves
    AFTER UPDATE OF owner_id ON proxiima_core.memory_head
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    WHEN (NEW.owner_id IS DISTINCT FROM OLD.owner_id)
    EXECUTE FUNCTION proxiima_core.count_memory_owner_move();
CREATE OR REPLACE TRIGGER memory_head_changed_index_debt
    AFTER UPDATE OF t ON proxiima_core.memory_head
    FOR EACH ROW WHEN (OLD.t IS DISTINCT FROM NEW.t)
    EXECUTE FUNCTION proxiima_core.memory_head_changed_index_debt();
CREATE OR REPLACE TRIGGER memory_head_deleted_index_debt
    AFTER DELETE ON proxiima_core.memory_head
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.memory_head_changed_index_debt();
DROP TRIGGER IF EXISTS memory_align_head_on_update ON proxiima_core.memory;
-- `Proxiima.Identity.seriesContract` and `Proxiima.Identity.schemaAuthority`.
CREATE CONSTRAINT TRIGGER memory_align_head_on_update
    AFTER UPDATE OF schema_id, handle ON proxiima_core.memory
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.memory_align_head();
DROP TRIGGER IF EXISTS memory_pin_checks_on_update ON proxiima_core.memory;
CREATE CONSTRAINT TRIGGER memory_pin_checks_on_update
    AFTER UPDATE OF origins, refs, goal_refs, guided_by, reads, forked_from ON proxiima_core.memory
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.memory_pin_checks();


-- owners
CREATE OR REPLACE TRIGGER owner_group_kind_guard BEFORE INSERT OR UPDATE ON proxiima_core.owners FOR EACH ROW EXECUTE FUNCTION proxiima_core.owner_group_kind_guard();
CREATE OR REPLACE TRIGGER owners_append_only BEFORE UPDATE ON proxiima_core.owners FOR EACH ROW EXECUTE FUNCTION proxiima_core.enforce_row_append_only();


-- projection
-- Generated projection trigger: projection.rs::projection_artifacts.
CREATE OR REPLACE TRIGGER projection_remember_lang
    BEFORE INSERT ON proxiima_core.projection
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.remember_lexical_language();

-- publication_origin
-- `Proxiima.Publication.immutablePublication`.
CREATE OR REPLACE TRIGGER publication_origin_identity_immutable BEFORE UPDATE ON proxiima_core.publication_origin FOR EACH ROW EXECUTE FUNCTION proxiima_core.enforce_publication_origin_immutable();


-- publication_outbox
-- `Proxiima.Publication.immutablePublication`.
CREATE OR REPLACE TRIGGER publication_outbox_capture_immutable BEFORE UPDATE ON proxiima_core.publication_outbox FOR EACH ROW EXECUTE FUNCTION proxiima_core.enforce_publication_immutable();


-- upload_v1
-- Generated declaration family: integrity.rs::declaration_trigger.
CREATE OR REPLACE TRIGGER upload_v1_declared_by_memory
    BEFORE INSERT ON proxiima_core.upload_v1
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.assert_memory_declares_sidecar('t');
-- Generated delete guard family: integrity.rs::delete_guard_trigger.
DROP TRIGGER IF EXISTS upload_v1_declared_by_memory_on_delete ON proxiima_core.upload_v1;
CREATE CONSTRAINT TRIGGER upload_v1_declared_by_memory_on_delete
    AFTER DELETE ON proxiima_core.upload_v1
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.assert_row_not_still_declared('proxiima_core.upload_v1', 't');
-- Generated key repoint family: integrity.rs::key_repoint_trigger.
CREATE OR REPLACE TRIGGER upload_v1_declared_by_memory_on_update
    BEFORE UPDATE OF t ON proxiima_core.upload_v1
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.assert_memory_declares_sidecar('t');
CREATE OR REPLACE TRIGGER upload_v1_append_only BEFORE UPDATE ON proxiima_core.upload_v1 FOR EACH ROW EXECUTE FUNCTION proxiima_core.enforce_row_append_only();

-- utterance_v1
-- Generated declaration family: integrity.rs::declaration_trigger.
CREATE OR REPLACE TRIGGER utterance_v1_declared_by_memory
    BEFORE INSERT ON proxiima_core.utterance_v1
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.assert_memory_declares_sidecar('t');
-- Generated delete guard family: integrity.rs::delete_guard_trigger.
DROP TRIGGER IF EXISTS utterance_v1_declared_by_memory_on_delete ON proxiima_core.utterance_v1;
CREATE CONSTRAINT TRIGGER utterance_v1_declared_by_memory_on_delete
    AFTER DELETE ON proxiima_core.utterance_v1
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.assert_row_not_still_declared('proxiima_core.utterance_v1', 't');
-- Generated key repoint family: integrity.rs::key_repoint_trigger.
CREATE OR REPLACE TRIGGER utterance_v1_declared_by_memory_on_update
    BEFORE UPDATE OF t ON proxiima_core.utterance_v1
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.assert_memory_declares_sidecar('t');
CREATE OR REPLACE TRIGGER utterance_v1_append_only BEFORE UPDATE ON proxiima_core.utterance_v1 FOR EACH ROW EXECUTE FUNCTION proxiima_core.enforce_row_append_only();

-- write_act_v1
-- Generated declaration family: integrity.rs::declaration_trigger.
CREATE OR REPLACE TRIGGER write_act_v1_declared_by_memory
    BEFORE INSERT ON proxiima_core.write_act_v1
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.assert_memory_declares_sidecar('t');
-- Generated delete guard family: integrity.rs::delete_guard_trigger.
DROP TRIGGER IF EXISTS write_act_v1_declared_by_memory_on_delete ON proxiima_core.write_act_v1;
CREATE CONSTRAINT TRIGGER write_act_v1_declared_by_memory_on_delete
    AFTER DELETE ON proxiima_core.write_act_v1
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.assert_row_not_still_declared('proxiima_core.write_act_v1', 't');
-- Generated key repoint family: integrity.rs::key_repoint_trigger.
CREATE OR REPLACE TRIGGER write_act_v1_declared_by_memory_on_update
    BEFORE UPDATE OF t ON proxiima_core.write_act_v1
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.assert_memory_declares_sidecar('t');

-- store_identity
-- A persisted store number is never updated or deleted.
CREATE OR REPLACE TRIGGER store_identity_immutable
    BEFORE UPDATE OR DELETE ON proxiima_core.store_identity
    FOR EACH ROW EXECUTE FUNCTION proxiima_core.enforce_store_identity_immutable();

-- publication_counter
CREATE OR REPLACE TRIGGER publication_counter_forward_only
    BEFORE UPDATE ON proxiima_core.publication_counter
    FOR EACH ROW
    EXECUTE FUNCTION proxiima_core.publication_counter_forward_only();
