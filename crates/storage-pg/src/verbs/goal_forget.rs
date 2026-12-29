//! Forget and restore of a closed Goal series.
//!
//! The mark on `goal_head` hides the series and every version of it from each
//! read outside the lifecycle scope. The change Facts that tell of the series
//! go and come back with it: the one of a pause holds its reason.

use proxiima_core::storage_ports::{OwnerWritePermit, StoredGoal};
use proxiima_core::verbs::goal_write::GoalState;
use proxiima_core::{
    FactPayload, GoalChangeV1, GoalForgetRefusal, GoalHandle, GoalId, OwnerId, OwnerScope,
    SchemaId, StorageError, WriteSpaces,
};
use sqlx::{PgConnection, Postgres, Transaction};
use uuid::Uuid;

use super::forget::{delete_derived_dependents, lock_lifecycle_targets_tx, lock_memory_handles_tx};
use super::goal_write::authority::{GoalWorkSources, begin_goal_work};
use super::goal_write::prerequisites::{RelationHold, lock_owner_relations};
use crate::lifecycle_scope::{LifecycleRead, PgLifecycleScope};
use crate::pg_enums::PgSketchKind;
use crate::{PgStorage, error::map_err};

/// The version `named`, or the head of the series it names, as `owner_scope`
/// reads it with forgotten Goals shown.
pub(crate) async fn goal_in_either_state(
    pool: &sqlx::PgPool,
    owner_scope: Option<&OwnerScope>,
    named: GoalId,
) -> Result<Option<StoredGoal>, StorageError> {
    let mut read = LifecycleRead::begin(pool, owner_scope).await?;
    let (connection, _) = read.parts();
    let goal: Option<(Uuid, Uuid, Uuid, String, String, Option<String>)> = sqlx::query_as(
        "SELECT owner_id, handle, t, schema_id, title, text FROM proxiima_core.goal
          WHERE t = COALESCE((SELECT t FROM proxiima_core.goal_head WHERE handle = $1), $1)",
    )
    .bind(named.into_inner())
    .fetch_optional(connection)
    .await
    .map_err(map_err)?;
    Ok(goal.map(
        |(owner, series, version, schema_id, title, text)| StoredGoal {
            owner: OwnerId::from(owner),
            series: GoalHandle::new(series),
            version: GoalId::new(version),
            schema_id: SchemaId::new(schema_id),
            title,
            text,
        },
    ))
}

/// Forget the closed series `goal` of the permit's owner.
///
/// # Errors
///
/// [`StorageError::NotFound`] for a series the owner does not hold or holds
/// forgotten; [`StorageError::GoalNotForgettable`] for one that is open or
/// that an open Goal waits on; everything [`begin_goal_work`] refuses.
pub(crate) async fn forget_goal(
    storage: &PgStorage,
    goal: GoalHandle,
    permit: &OwnerWritePermit,
) -> Result<(), StorageError> {
    let owner = *permit.owner();
    // The admission takes the owner's route revision lock, as every forget
    // does. A forget queues nothing, so it persists nothing.
    let spaces = WriteSpaces::unrouted(owner);
    let (mut tx, _) = begin_goal_work(storage, permit, &GoalWorkSources::none(), &spaces).await?;
    let lifecycle = PgLifecycleScope::enter(tx.as_mut()).await?;
    let result = forget_in_lifecycle(storage, &mut tx, &owner, goal).await;
    lifecycle.finish(tx.as_mut(), result).await?;
    tx.commit().await.map_err(map_err)
}

/// Restore the forgotten series `goal` of the permit's owner and queue its
/// versions for `spaces`. Answers whether it was forgotten.
///
/// # Errors
///
/// [`StorageError::NotFound`] for a series the owner does not hold;
/// everything [`begin_goal_work`] refuses.
pub(crate) async fn restore_goal(
    storage: &PgStorage,
    goal: GoalHandle,
    spaces: &WriteSpaces,
    permit: &OwnerWritePermit,
) -> Result<bool, StorageError> {
    let owner = *permit.owner();
    let (mut tx, route) =
        begin_goal_work(storage, permit, &GoalWorkSources::none(), spaces).await?;
    let lifecycle = PgLifecycleScope::enter(tx.as_mut()).await?;
    let result = restore_in_lifecycle(storage, &mut tx, &owner, goal, spaces).await;
    let restored = lifecycle.finish(tx.as_mut(), result).await?;
    route.persist(tx.as_mut()).await?;
    tx.commit().await.map_err(map_err)?;
    Ok(restored)
}

/// A closed series whose rows are locked. It takes no later version, so what
/// is read here stays whole until the transaction ends.
struct ClosedSeries {
    versions: Vec<Uuid>,
    /// The change Facts that tell of it, in the series' own state: one a
    /// person forgot by itself is not among those of a live series, nor does
    /// it carry the mark of a forgotten one.
    changes: Vec<Uuid>,
}

async fn forget_in_lifecycle(
    storage: &PgStorage,
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    goal: GoalHandle,
) -> Result<(), StorageError> {
    // Every declaration of a prerequisite or a follow-up holds this lock while
    // it reads the heads it names, so it either commits before the check below
    // or reads the series as forgotten.
    lock_owner_relations(tx.as_mut(), owner, RelationHold::Walking).await?;
    let (state, forgotten) = series_state(tx, owner, goal).await?;
    if forgotten {
        return Err(StorageError::NotFound);
    }
    admit_forget(state, waiting_on(tx, owner, goal).await?)
        .map_err(StorageError::GoalNotForgettable)?;
    let series = lock_series(tx, goal).await?;
    // `Proxiima.ForgetRestore.goalMark`: the change Facts take the mark of
    // their Goal, `now()` in one transaction, which is how a restore knows them.
    mark_head(tx, goal, true).await?;
    sqlx::query("UPDATE proxiima_core.memory SET forgotten_at = now() WHERE t = ANY($1)")
        .bind(&series.changes)
        .execute(tx.as_mut())
        .await
        .map_err(map_err)?;
    let hidden: Vec<Uuid> = series
        .versions
        .iter()
        .chain(&series.changes)
        .copied()
        .collect();
    delete_derived_dependents(tx, &storage.sidecars, &storage.surfaces, &hidden).await?;
    // A Goal keeps its title in its own row, so its sketch is derived.
    sqlx::query("DELETE FROM proxiima_core.sketch WHERE t = ANY($1)")
        .bind(&series.versions)
        .execute(tx.as_mut())
        .await
        .map_err(map_err)?;
    super::publication_outbox::cancel_undelivered_for_forget(tx, &series.changes).await
}

async fn restore_in_lifecycle(
    storage: &PgStorage,
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    goal: GoalHandle,
    spaces: &WriteSpaces,
) -> Result<bool, StorageError> {
    lock_owner_relations(tx.as_mut(), owner, RelationHold::Walking).await?;
    let (_, forgotten) = series_state(tx, owner, goal).await?;
    if !forgotten {
        return Ok(false);
    }
    let series = lock_series(tx, goal).await?;
    sqlx::query("UPDATE proxiima_core.memory SET forgotten_at = NULL WHERE t = ANY($1)")
        .bind(&series.changes)
        .execute(tx.as_mut())
        .await
        .map_err(map_err)?;
    // The versions follow, and with them their search rows.
    mark_head(tx, goal, false).await?;
    storage
        .sidecars
        .rebuild_projections_of_live(tx, &series.changes)
        .await?;
    let titles: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT t, title FROM proxiima_core.goal WHERE t = ANY($1) ORDER BY t")
            .bind(&series.versions)
            .fetch_all(tx.as_mut())
            .await
            .map_err(map_err)?;
    let sketches: Vec<(Uuid, &str)> = titles
        .iter()
        .map(|(t, title)| (*t, title.as_str()))
        .collect();
    let owner = owner.into_inner();
    super::sketch::upsert_sketches(tx, owner, PgSketchKind::Goal, &sketches).await?;
    let mut embedded = series.versions;
    if !storage
        .non_embeddable_schemas
        .iter()
        .any(|schema| schema == GoalChangeV1::SCHEMA_ID)
    {
        embedded.extend(series.changes);
    }
    super::fact_embeddings::enqueue_embedding_jobs_in_tx(tx, owner, &embedded, spaces.spaces())
        .await?;
    Ok(true)
}

/// Whether a series in `state` that the open Goals `waiting` wait on may be
/// forgotten.
// `Proxiima.ForgetRestore.goalForgetAdmission`.
fn admit_forget(state: GoalState, waiting: Vec<GoalId>) -> Result<(), GoalForgetRefusal> {
    if state.is_open() {
        Err(GoalForgetRefusal::Open)
    } else if waiting.is_empty() {
        Ok(())
    } else {
        Err(GoalForgetRefusal::Awaited { waiting })
    }
}

/// The state of `owner`'s series `goal` at its head, and whether it is
/// forgotten.
async fn series_state(
    tx: &mut PgConnection,
    owner: &OwnerId,
    goal: GoalHandle,
) -> Result<(GoalState, bool), StorageError> {
    sqlx::query_as(
        "SELECT g.state, h.forgotten_at IS NOT NULL
           FROM proxiima_core.goal_head h
           JOIN proxiima_core.goal g ON g.t = h.t
          WHERE h.handle = $1 AND h.owner_id = $2",
    )
    .bind(goal.into_inner())
    .bind(owner.into_inner())
    .fetch_optional(tx)
    .await
    .map_err(map_err)?
    .ok_or(StorageError::NotFound)
}

/// The current versions of `owner`'s open Goals that wait on `goal`.
async fn waiting_on(
    tx: &mut PgConnection,
    owner: &OwnerId,
    goal: GoalHandle,
) -> Result<Vec<GoalId>, StorageError> {
    let waiting: Vec<Uuid> = sqlx::query_scalar(
        "SELECT waiting.t
           FROM proxiima_core.goal waiting
           JOIN proxiima_core.goal_head head ON head.t = waiting.t
          WHERE waiting.prerequisite_handles @> ARRAY[$1::uuid]
            AND waiting.owner_id = $2
            AND waiting.state NOT IN ('Achieved', 'Abandoned')
          ORDER BY waiting.handle",
    )
    .bind(goal.into_inner())
    .bind(owner.into_inner())
    .fetch_all(tx)
    .await
    .map_err(map_err)?;
    Ok(waiting.into_iter().map(GoalId::new).collect())
}

/// Lock the rows a forget or a restore of the closed series `goal` writes, in
/// the order every lifecycle verb takes them
/// (`Proxiima.ForgetRestore.footprintOrder`). Nothing pins a change Fact, and
/// each is the one version of its series, so no dependent is locked and no
/// memory head moves.
async fn lock_series(
    tx: &mut PgConnection,
    goal: GoalHandle,
) -> Result<ClosedSeries, StorageError> {
    let versions: Vec<Uuid> =
        sqlx::query_scalar("SELECT t FROM proxiima_core.goal WHERE handle = $1 ORDER BY t")
            .bind(goal.into_inner())
            .fetch_all(&mut *tx)
            .await
            .map_err(map_err)?;
    let told: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT m.t, m.handle
           FROM proxiima_core.goal_change_v1 change
           JOIN proxiima_core.memory_including_forgotten m ON m.t = change.t
          WHERE change.series = $1",
    )
    .bind(goal.into_inner())
    .fetch_all(&mut *tx)
    .await
    .map_err(map_err)?;
    let (told, handles): (Vec<Uuid>, Vec<Uuid>) = told.into_iter().unzip();
    lock_memory_handles_tx(tx, &handles).await?;
    let named: Vec<Uuid> = versions.iter().chain(&told).copied().collect();
    lock_lifecycle_targets_tx(tx, &named).await?;
    sqlx::query("SELECT 1 FROM proxiima_core.goal_head WHERE handle = $1 FOR UPDATE")
        .bind(goal.into_inner())
        .execute(&mut *tx)
        .await
        .map_err(map_err)?;
    let changes: Vec<Uuid> = sqlx::query_scalar(
        "SELECT m.t
           FROM proxiima_core.memory m
           JOIN proxiima_core.goal_head h ON h.handle = $2
          WHERE m.t = ANY($1) AND m.forgotten_at IS NOT DISTINCT FROM h.forgotten_at
          ORDER BY m.t
            FOR UPDATE OF m",
    )
    .bind(&told)
    .bind(goal.into_inner())
    .fetch_all(&mut *tx)
    .await
    .map_err(map_err)?;
    Ok(ClosedSeries { versions, changes })
}

/// Write the series' mark; the trigger `goal_head_forgotten` carries it to
/// every version.
async fn mark_head(
    tx: &mut PgConnection,
    goal: GoalHandle,
    forgotten: bool,
) -> Result<(), StorageError> {
    let marked = sqlx::query(
        "UPDATE proxiima_core.goal_head SET forgotten_at = CASE WHEN $2 THEN now() END
          WHERE handle = $1",
    )
    .bind(goal.into_inner())
    .bind(forgotten)
    .execute(tx)
    .await
    .map_err(map_err)?;
    // An erase that committed while the locks were awaited left no series.
    if marked.rows_affected() == 1 {
        Ok(())
    } else {
        Err(StorageError::NotFound)
    }
}

/// Refuse to bring back alone a Fact that tells of a forgotten Goal: the pause
/// reason in it would be readable while the Goal is not.
///
/// # Errors
///
/// [`StorageError::ConstraintViolation`] naming the way to it.
pub(super) async fn admit_change_fact_restore(
    tx: &mut PgConnection,
    t: Uuid,
    schema_id: &str,
) -> Result<(), StorageError> {
    if schema_id != GoalChangeV1::SCHEMA_ID {
        return Ok(());
    }
    let hidden: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM proxiima_core.goal_change_v1 change
               JOIN proxiima_core.goal_head h ON h.handle = change.series
              WHERE change.t = $1 AND h.forgotten_at IS NOT NULL)",
    )
    .bind(t)
    .fetch_one(tx)
    .await
    .map_err(map_err)?;
    if hidden {
        Err(StorageError::ConstraintViolation(
            "this Fact tells of a forgotten Goal: restore the Goal, and it comes back".into(),
        ))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forget_admission_matches_ledger_vectors() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../core/tests/ledger_vectors.json"))
                .expect("ledger vectors");
        let rows = vectors["Proxiima.ForgetRestore.goalForgetAdmission"]
            .as_array()
            .expect("the vectors of the decision");
        assert!(!rows.is_empty());
        for row in rows {
            let state = row["in"][0].as_str().expect("a state").parse();
            let awaited = row["in"][1].as_bool().expect("awaited");
            let waiting = Vec::from_iter(awaited.then(|| GoalId::new(Uuid::from_u128(7))));
            let refusal = match admit_forget(state.expect("a Goal state"), waiting) {
                Ok(()) => serde_json::Value::Null,
                Err(GoalForgetRefusal::Open) => "goalIsOpen".into(),
                Err(GoalForgetRefusal::Awaited { .. }) => "openGoalWaits".into(),
            };
            assert_eq!(refusal, row["out"], "{row}");
        }
    }
}
