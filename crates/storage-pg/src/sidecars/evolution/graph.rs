use proxiima_core::StorageError;
use sqlx::{Postgres, Transaction};

use super::refused;
use crate::error::map_err;

/// `Proxiima.Edges.pinAdmissionWitness` and `Causa.schema_migration_validates_retained_store`.
/// A goal-change Fact is no fork anchor, and an erased read or evidence target
/// is kept only by the original row, rewritten in place (`Proxiima.Goals.changeFactRead`).
pub(super) async fn validate(tx: &mut Transaction<'_, Postgres>) -> Result<(), StorageError> {
    // `Proxiima.Edges.pinField`.
    let invalid: bool = sqlx::query_scalar("SELECT EXISTS (
        SELECT 1 FROM proxiima_core.memory_including_forgotten m
        WHERE EXISTS (SELECT 1 FROM proxiima_core.schema_evolution_authority a WHERE a.xact=pg_current_xact_id() AND a.record_kind='memory' AND a.target_id=m.t)
        AND (
          (m.kind='abstraction' AND cardinality(m.origins)=0)
          OR (m.kind<>'fact' AND cardinality(m.origins||m.refs)=0)
          OR (m.blob_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM proxiima_core.blob b WHERE b.blob_id=m.blob_id AND b.owner_id=m.owner_id))
          OR EXISTS (
            SELECT 1 FROM (
              SELECT id,'origin' role FROM unnest(m.origins) p(id)
              UNION ALL SELECT id,'reference' FROM unnest(m.refs) p(id)
              UNION ALL SELECT id,'goal' FROM unnest(m.goal_refs) p(id)
              UNION ALL SELECT id,'guidance' FROM unnest(m.guided_by) p(id)
              UNION ALL SELECT id,'read' FROM unnest(m.reads) p(id)
              UNION ALL SELECT m.forked_from,'fork' WHERE m.forked_from IS NOT NULL
            ) pin
            LEFT JOIN proxiima_core.memory_including_forgotten target ON target.t=pin.id
            LEFT JOIN proxiima_core.goal target_goal ON target_goal.t=pin.id
            LEFT JOIN proxiima_core.erased_pin_target witness ON witness.t=pin.id
            CROSS JOIN LATERAL (SELECT COALESCE(target.kind::text,CASE WHEN target_goal.t IS NOT NULL THEN 'goal' END,witness.kind::text) kind) actual
            WHERE (target.t IS NULL AND target_goal.t IS NULL AND NOT (
                    witness.t IS NOT NULL AND CASE WHEN pin.role='read'
                      THEN EXISTS (SELECT 1 FROM proxiima_core.schema_evolution_authority a WHERE a.xact=pg_current_xact_id() AND a.record_kind='memory' AND a.source_id=m.t AND a.target_id=m.t)
                      ELSE proxiima_core.schema_evolution_existing_pin_permits('memory',m.t,pin.id) END))
               OR (pin.role IN ('origin','reference','fork') AND pin.id>=m.t)
               OR NOT COALESCE(CASE pin.role
                    WHEN 'origin' THEN actual.kind=ANY(proxiima_core.memory_pin_kinds('origins',m.kind))
                    WHEN 'reference' THEN actual.kind=ANY(proxiima_core.memory_pin_kinds('refs',m.kind))
                    WHEN 'goal' THEN actual.kind=ANY(proxiima_core.memory_pin_kinds('goal_refs',m.kind))
                    WHEN 'guidance' THEN actual.kind=ANY(proxiima_core.memory_pin_kinds('guided_by',m.kind)) AND (target_goal.t IS NULL OR target_goal.owner_id=m.owner_id)
                    WHEN 'fork' THEN actual.kind=m.kind::text AND target.schema_id IS DISTINCT FROM 'core/goal-change-v1'
                    WHEN 'read' THEN actual.kind=ANY(proxiima_core.memory_pin_kinds('reads',m.kind))
                  END,false)
          )
        ))")
        .fetch_one(&mut **tx).await.map_err(map_err)?;
    if invalid {
        return Err(refused(
            "migration target violates provenance, layer, citation, or pin time",
        ));
    }
    validate_goal_pins(tx).await?;
    validate_goal_parents(tx).await?;
    validate_goal_prerequisites(tx).await?;
    validate_goal_follows(tx).await
}

/// Every follow-up of an owner this transaction touched still names an
/// Achieved series of its owner, judged as an import judges its heads
/// (`crate::verbs::goal_write::owner_follows_refusal`): a step that retires
/// or reopens a followed series, or leaves a follow-up it does not rewrite
/// pointing at a series it moved, is refused.
async fn validate_goal_follows(tx: &mut Transaction<'_, Postgres>) -> Result<(), StorageError> {
    let owners: Vec<uuid::Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT a.record_owner FROM proxiima_core.schema_evolution_authority a
          WHERE a.xact = pg_current_xact_id() AND a.record_kind = 'goal'",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(map_err)?;
    if crate::verbs::goal_write::owner_follows_refusal(tx.as_mut(), &owners)
        .await?
        .is_some()
    {
        return Err(refused(
            "a Goal follows up a series this evolution retires or leaves other than Achieved: \
             keep the series (MigrationSeries::Retain) or evolve the follow-up in the same run",
        ));
    }
    Ok(())
}

/// No Goal is left waiting on a series this transaction retired, which only
/// a version the transaction rewrites could be re-pointed from, and the Goal
/// history of every owner it touched keeps the rules an owner import judges
/// it by (`crate::verbs::goal_write::prerequisites::owner_history_refusal`):
/// a merge of two series can close a cycle no declaration was admitted with
/// (`Proxiima.Goals.prerequisiteRelationAdmitted`), and a step that gives a
/// recorded set a parent leaves a history no write stores
/// (`Proxiima.Goals.parentRevision`), so what an evolution commits an
/// export carries to another store.
async fn validate_goal_prerequisites(
    tx: &mut Transaction<'_, Postgres>,
) -> Result<(), StorageError> {
    let stranded: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM proxiima_core.goal g
              WHERE g.prerequisite_handles && ARRAY(
                  SELECT a.source_handle FROM proxiima_core.schema_evolution_authority a
                   WHERE a.xact = pg_current_xact_id() AND a.record_kind = 'goal'
                     AND a.source_handle IS NOT NULL
                     AND NOT EXISTS (SELECT 1 FROM proxiima_core.goal_head h
                                      WHERE h.handle = a.source_handle)))",
    )
    .fetch_one(&mut **tx)
    .await
    .map_err(map_err)?;
    if stranded {
        return Err(refused(
            "a Goal this evolution does not rewrite waits on a Goal series it retires: keep \
             the series (MigrationSeries::Retain) or evolve the waiting Goal in the same run",
        ));
    }
    let owners: Vec<uuid::Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT record_owner FROM proxiima_core.schema_evolution_authority
          WHERE xact = pg_current_xact_id() AND record_kind = 'goal'",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(map_err)?;
    match crate::verbs::goal_write::prerequisites::owner_history_refusal(tx, &owners).await? {
        Some(refusal) => Err(refused(format!(
            "migration target breaks a Goal rule: {refusal}"
        ))),
        None => Ok(()),
    }
}

// `Proxiima.SchemaEvolution.goalPinRoles`.
async fn validate_goal_pins(tx: &mut Transaction<'_, Postgres>) -> Result<(), StorageError> {
    let invalid: bool = sqlx::query_scalar("SELECT EXISTS (
        SELECT 1 FROM proxiima_core.goal g
        CROSS JOIN LATERAL (
          SELECT g.assignment_t id,'assignment' role WHERE g.assignment_t IS NOT NULL
          UNION ALL SELECT g.close_fact_t,'close' WHERE g.close_fact_t IS NOT NULL
          UNION ALL SELECT g.write_act_t,'write' WHERE g.write_act_t IS NOT NULL
          UNION ALL SELECT id,'evidence' FROM unnest(g.evidence_t) p(id)
          UNION ALL SELECT id,'dependency' FROM unnest(g.dependency_t) p(id)
          UNION ALL SELECT id,'motivation' FROM unnest(g.motivated_by) p(id)
        ) pin
        LEFT JOIN proxiima_core.memory_including_forgotten target ON target.t=pin.id
        LEFT JOIN proxiima_core.goal target_goal ON target_goal.t=pin.id
        LEFT JOIN proxiima_core.erased_pin_target witness ON witness.t=pin.id
        CROSS JOIN LATERAL (SELECT COALESCE(target.kind::text,CASE WHEN target_goal.t IS NOT NULL THEN 'goal' END,witness.kind::text) kind) actual
        WHERE EXISTS (SELECT 1 FROM proxiima_core.schema_evolution_authority a WHERE a.xact=pg_current_xact_id() AND a.record_kind='goal' AND a.target_id=g.t)
          AND ((target.t IS NULL AND target_goal.t IS NULL AND NOT (
                 witness.t IS NOT NULL AND CASE WHEN pin.role='evidence'
                   THEN EXISTS (SELECT 1 FROM proxiima_core.schema_evolution_authority a WHERE a.xact=pg_current_xact_id() AND a.record_kind='goal' AND a.source_id=g.t AND a.target_id=g.t)
                   ELSE proxiima_core.schema_evolution_existing_pin_permits('goal',g.t,pin.id) END))
            OR NOT COALESCE(CASE pin.role
                 WHEN 'assignment' THEN actual.kind='perspective' AND (target.t IS NULL OR target.owner_id=g.owner_id)
                 WHEN 'motivation' THEN actual.kind='perspective' AND (target.t IS NULL OR target.owner_id=g.owner_id)
                 WHEN 'close' THEN actual.kind='fact' AND (target.t IS NULL OR target.owner_id=g.owner_id)
                 WHEN 'write' THEN actual.kind='fact' AND (target.t IS NULL OR target.owner_id=g.owner_id)
                 WHEN 'evidence' THEN actual.kind IN ('fact','abstraction')
                 WHEN 'dependency' THEN actual.kind='goal'
               END,false)))")
        .fetch_one(&mut **tx).await.map_err(map_err)?;
    if invalid {
        return Err(refused(
            "migration target violates Goal pin kind, ownership, or retained provenance",
        ));
    }
    Ok(())
}

async fn validate_goal_parents(tx: &mut Transaction<'_, Postgres>) -> Result<(), StorageError> {
    // `Proxiima.Goals.GoalState.isOpen`: express open as not-terminal so validation
    // never names an enum label added earlier in the same migration
    // transaction (PostgreSQL SQLSTATE 55P04).
    let invalid: bool = sqlx::query_scalar("SELECT
        EXISTS (SELECT 1 FROM proxiima_core.goal g LEFT JOIN proxiima_core.goal_head parent ON parent.handle=g.parent_handle
                   WHERE g.parent_handle IS NOT NULL AND (parent.handle IS NULL OR parent.owner_id<>g.owner_id))
        OR EXISTS (SELECT 1 FROM proxiima_core.goal GROUP BY handle HAVING count(DISTINCT parent_handle)>1 OR (count(parent_handle)>0 AND count(parent_handle)<count(*)))
        OR EXISTS (SELECT 1 FROM proxiima_core.goal terminal JOIN proxiima_core.goal later ON later.handle=terminal.handle AND later.t>terminal.t
                   WHERE terminal.state IN ('Achieved','Abandoned'))
        OR EXISTS (SELECT 1 FROM proxiima_core.goal child JOIN proxiima_core.goal_head ch ON ch.t=child.t
                   JOIN proxiima_core.goal_head ph ON ph.handle=child.parent_handle JOIN proxiima_core.goal parent ON parent.t=ph.t
                   WHERE child.state NOT IN ('Achieved','Abandoned') AND parent.state IN ('Achieved','Abandoned'))")
        .fetch_one(&mut **tx).await.map_err(map_err)?;
    if invalid {
        return Err(refused(
            "migration target violates Goal parents or lifecycle",
        ));
    }
    let cycle: bool = sqlx::query_scalar("WITH RECURSIVE ancestors AS (
        SELECT DISTINCT handle,parent_handle,ARRAY[handle] path,false cycle FROM proxiima_core.goal WHERE parent_handle IS NOT NULL
        UNION ALL SELECT a.handle,g.parent_handle,a.path||g.handle,g.handle=ANY(a.path)
          FROM ancestors a JOIN proxiima_core.goal_head h ON h.handle=a.parent_handle JOIN proxiima_core.goal g ON g.t=h.t
          WHERE NOT a.cycle AND a.parent_handle IS NOT NULL
    ) SELECT EXISTS (SELECT 1 FROM ancestors WHERE cycle)")
        .fetch_one(&mut **tx).await.map_err(map_err)?;
    if cycle {
        return Err(refused("migration creates a Goal parent cycle"));
    }
    Ok(())
}
