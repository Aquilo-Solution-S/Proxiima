//! Moving a memory series to another owner.

use super::cited_blobs::{
    BlobMountSource, CitedBlobUploads, MountedRows, find_destination_blob,
    mount_blob_for_destination, mount_upload_rows, move_blob_rows_in_place, read_cited_blob_source,
};
use super::fences::{lock_object_keys_tx, lock_owner_fences_exclusive_tx};
use super::owner_registry::ensure_owner_row;
use super::upload_completion::ensure_series_uploads_published;
use super::upload_keys::{
    CANONICAL_PREFIX, TRANSFER_PREFIX, other_upload_implies_key_sql, upload_implied_keys_sql,
};
use crate::error::{map_err, with_bounded_retry};
use crate::platform_scope::{MembershipRole, PgPlatformScope};
use crate::verbs::decision_sentences;
use crate::verbs::fact_embeddings::{
    RouteAdmission, RouteSpaces, admit_route_revision_tx, enqueue_series_heads_in_tx,
    purge_series_embedding_spaces_in_tx,
};
use proxiima_core::authz::AuthzVeto;
use proxiima_core::owner_inverse::OwnerSurfaces;
use proxiima_core::spiice::{TransferLeg, TransferRule};
use proxiima_core::storage_ports::{GroupMovePermit, MemoryTransferVeto};
use proxiima_core::verbs::decision::{GivenChange, ShareOutcome};
use proxiima_core::{
    EntityId, EntityKind, GroupMoveCounts, MemoryId, OwnerId, PgIdent, PreparedGroupMove, SqlText,
    StorageError, WriteSpaces,
};
use sqlx::{Acquire, PgPool, Postgres, Transaction};
use std::collections::BTreeSet;

pub(super) fn entity_kind(stored: &str) -> Result<EntityKind, StorageError> {
    match stored {
        "fact" => Ok(EntityKind::Fact),
        "abstraction" => Ok(EntityKind::Abstraction),
        "perspective" => Ok(EntityKind::Perspective),
        "goal" => Ok(EntityKind::Goal),
        other => Err(StorageError::Internal(format!(
            "unknown entity kind {other}"
        ))),
    }
}

/// Transfer under `Proxiima.OwnerAuthority.transferOrder`, changing every version and the head
/// in place while preserving identities, writer attribution and forgotten status.
/// Follow surfaces move with the series. Retained sidecars stay with their
/// row owner for export and erasure; transfer and forget/restore skip them.
///
/// Returns `true` iff a row under `from_owner` matched and was updated.
///
/// Cited `blob` rows move when no other live series under a different owner
/// still cites them. Embeddings / jobs follow the transferred `t`s so ANN
/// (`emb.owner_id`) stays Tesla-valve. `ingest_keys` for those `t`s are
/// deleted so the prior owner can mint a new series.
///
/// A Goal never transfers. See `Proxiima.OwnerAuthority.transferAdmitted`.
///
/// # Errors
///
/// `Conflict` when a cited blob is still referenced by another live series or
/// the source owner still has an upload whose publication is unresolved.
/// `ConstraintViolation` for a Goal entity, for a memory whose schema
/// declares `NotTransferable`, and for unique / check violations.
pub(crate) async fn transfer_to_owner(
    pool: &PgPool,
    platform: &crate::PgPlatformScope,
    permit: &proxiima_core::storage_ports::OwnerWritePermit,
    surfaces: &OwnerSurfaces,
    entity: EntityId,
    to_owner: OwnerId,
    embeddings: RouteSpaces<'_>,
) -> Result<bool, StorageError> {
    let from_owner = *permit.owner();
    // The backstop, DRIVEN by the declaration rather than merely agreeing
    // with it: the entity picks the surface that speaks for its series, and
    // that surface's resolved leg decides. Re-declare `proxiima_core.goal` as
    // a rule that moves rows and goals start transferring, which is what
    // "enforced by the declaration" has to mean if it is to mean anything.
    let memory_id = match entity {
        EntityId::Memory(memory_id) => memory_id,
        EntityId::Goal(_) => {
            return Err(refuse_untransferable_entity(surfaces, GOAL_SPINE));
        }
    };
    if let TransferLeg::Refused { .. } = surfaces.transfer_leg(MEMORY_SPINE) {
        return Err(refuse_untransferable_entity(surfaces, MEMORY_SPINE));
    }
    if from_owner == to_owner {
        return Err(StorageError::ConstraintViolation(
            "transfer destination is the current owner".into(),
        ));
    }
    let from_id = from_owner.into_inner();
    with_bounded_retry(move || async move {
        let mut tx =
            crate::platform_scope::begin_owner_lifecycle_transaction(pool, platform, permit)
                .await?;
        // The destination's route revision lock comes before its fence.
        let route = crate::verbs::fact_embeddings::admit_route_revision_tx(
            tx.as_mut(),
            &to_owner,
            embeddings.spaces,
        )
        .await?;
        // `Proxiima.OwnerAuthority.capturedTransfer`.
        // Transfers participate in the owner fence before probing, locking,
        // or re-homing any series row.  Both endpoints are acquired in the
        // same sorted order, so an owner erase cannot pass the transfer's
        // boundary half-way through and crossed transfers cannot deadlock.
        lock_owner_fences_exclusive_tx(&mut tx, &[from_owner, to_owner]).await?;
        let transferred = transfer_memory_t(
            &mut tx,
            surfaces,
            memory_id.into_inner(),
            from_id,
            to_owner,
            embeddings,
        )
        .await?;
        if !transferred {
            // A false persist can follow real writes: when the head is gone
            // or changed owner after the series reads, blob/content
            // rows are already re-homed to the destination in this
            // transaction. Roll back so they revert to
            // the prior owner.
            tx.rollback().await?;
            return Ok(false);
        }
        route.persist(tx.as_mut()).await?;
        tx.commit().await?;
        Ok(transferred)
    })
    .await
}

/// Move a decision into the group the permit was authorized to share it with,
/// as [`transfer_to_owner`] moves a memory, and give the group exactly the
/// sentences `give` names, under `Proxiima.OwnerAuthority.shareOrder`.
///
/// # Errors
///
/// As [`transfer_to_owner`].
pub(crate) async fn share_decision(
    pool: &PgPool,
    platform: &crate::PgPlatformScope,
    permit: &proxiima_core::storage_ports::OwnerWritePermit,
    surfaces: &OwnerSurfaces,
    decision: MemoryId,
    give: &[uuid::Uuid],
    embeddings: RouteSpaces<'_>,
) -> Result<ShareOutcome, StorageError> {
    let sayer = *permit.owner();
    let group = permit.share_destination().ok_or_else(|| {
        StorageError::ConstraintViolation("share destination lacks engine consent".into())
    })?;
    with_bounded_retry(move || async move {
        let mut tx =
            crate::platform_scope::begin_owner_lifecycle_transaction(pool, platform, permit)
                .await?;
        // Moving a series registers an unknown owner as a person, so the
        // group is looked up before anything moves.
        // `Proxiima.OwnerAuthority.a_share_never_reaches_a_person`.
        let known: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM proxiima_core.owners
                             WHERE owner_id = $1 AND kind = 'group')",
        )
        .bind(group.into_inner())
        .fetch_one(&mut **tx)
        .await
        .map_err(map_err)?;
        if !known {
            return Ok(ShareOutcome::NotAGroup);
        }
        let route = admit_route_revision_tx(tx.as_mut(), &group, embeddings.spaces).await?;
        lock_owner_fences_exclusive_tx(&mut tx, &[sayer, group]).await?;
        let (t, from) = (decision.into_inner(), sayer.into_inner());
        if !transfer_memory_t(&mut tx, surfaces, t, from, group, embeddings).await? {
            return Ok(ShareOutcome::NotInOwnSpace);
        }
        // Read under the series lock the move took.
        let head: uuid::Uuid = sqlx::query_scalar(
            "SELECT h.t FROM proxiima_core.memory_head h
               JOIN proxiima_core.memory_including_forgotten m USING (handle)
              WHERE m.t = $1",
        )
        .bind(t)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_err)?;
        if head != t {
            return Ok(ShareOutcome::HeadMoved(MemoryId::new(head)));
        }
        let given =
            decision_sentences::set_given(&mut tx, sayer, decision, GivenChange::Exactly(give))
                .await?;
        let outcome = decision_sentences::shared(given)?;
        // Every return without a commit rolls the move back.
        if let ShareOutcome::Shared(_) = outcome {
            route.persist(tx.as_mut()).await?;
            tx.commit().await?;
        }
        Ok(outcome)
    })
    .await
}

/// Move every series of the permit's group into its caller's personal
/// space, each the way [`transfer_to_owner`] moves one, under
/// `Proxiima.OwnerAuthority.groupMoveOrder`. A series
/// `Proxiima.OwnerAuthority.transferAdmitted` refuses stays, and so do the
/// group's Goals; the answer counts them beside the moved. `veto` is asked
/// for every version that would move before any row moves.
///
/// `Proxiima.OwnerAuthority.groupMoveFences`: both owner fences, held
/// exclusively, keep every writer off both owners' rows, so the move takes
/// no handle or version lock, and the cited objects are decided once for
/// the whole move ([`move_cited_objects`]).
///
/// # Errors
///
/// `Forbidden` with the veto's reason when `veto` refuses a version, and
/// otherwise as [`transfer_to_owner`] for any one series; either leaves
/// every series where it was.
pub(crate) async fn move_group_to_personal(
    pool: &PgPool,
    platform: &crate::PgPlatformScope,
    permit: &GroupMovePermit,
    surfaces: &OwnerSurfaces,
    embeddings: RouteSpaces<'_>,
    veto: &MemoryTransferVeto<'_>,
) -> Result<GroupMoveCounts, StorageError> {
    with_bounded_retry(move || async move {
        let (mut tx, membership) = crate::platform_scope::begin_owner_lifecycle_transaction(
            pool,
            platform,
            permit.group_permit(),
        )
        .await?
        .into_parts();
        let counts = move_group_rows(
            &mut tx,
            *permit.group(),
            permit.destination(),
            surfaces,
            embeddings,
            veto,
            MoveExtent::Eligible,
        )
        .await?;
        if let Some(role) = membership {
            role.moving_group().admit(&mut tx).await?;
        }
        crate::write_wake::commit(tx).await?;
        Ok(counts)
    })
    .await
}

impl PgPlatformScope {
    /// Begin the host's read-committed platform transaction for the complete
    /// move of `movement`'s group into the caller's own space. Its first
    /// statements take the move's first locks, a memory write's own first
    /// two: the destination's embedding route revision, then both owner
    /// fences exclusive (`Proxiima.OwnerAuthority.hostGroupMoveLockOrder`).
    /// Waiting for them it holds nothing a write waits for, so the host's own
    /// locks follow on [`PgGroupMoveTransaction::transaction`] and cross no
    /// write admitted into either owner.
    ///
    /// # Errors
    /// `Forbidden` when the preparation holds no stored Group role to
    /// recheck; a removed owner or a destination route below its minimum;
    /// storage errors from the locks.
    pub async fn begin_group_move<'a>(
        &self,
        movement: &'a PreparedGroupMove<'a>,
    ) -> Result<PgGroupMoveTransaction<'a>, StorageError> {
        let membership = MembershipRole::for_group_move(self, movement)?;
        let mut tx = self.begin().await?;
        // An admission only locks and reads: the move admits the route again
        // under the held lock and persists that admission once its rows moved.
        let _ = take_group_move_first_locks(
            &mut tx,
            movement.group(),
            movement.destination(),
            movement.embedding_spaces(),
        )
        .await?;
        Ok(PgGroupMoveTransaction {
            tx,
            platform: self.clone(),
            membership,
            movement,
        })
    }
}

/// A host's platform transaction that began with a complete group move's
/// first locks ([`PgPlatformScope::begin_group_move`]). It borrows the
/// preparation until it commits or rolls back, as the preparation's route
/// guard must live.
///
/// ```compile_fail
/// fn forge(moving: &proxiima_storage_pg::PgGroupMoveTransaction<'_>) {
///     let _ = &moving.tx;
/// }
/// ```
pub struct PgGroupMoveTransaction<'a> {
    tx: Transaction<'static, Postgres>,
    platform: PgPlatformScope,
    membership: MembershipRole,
    movement: &'a PreparedGroupMove<'a>,
}

impl std::fmt::Debug for PgGroupMoveTransaction<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PgGroupMoveTransaction")
            .field("group", &self.movement.group())
            .field("destination", &self.movement.destination())
            .finish_non_exhaustive()
    }
}

impl PgGroupMoveTransaction<'_> {
    /// The transaction, for the host's own locks and statements, before and
    /// after the move. A [`StorageError::Retryable`] from any of them asks
    /// the host to run its whole transaction again.
    pub fn transaction(&mut self) -> &mut Transaction<'static, Postgres> {
        &mut self.tx
    }

    /// Move the group's entire memory space into the caller's own space.
    /// Recheck the caller's current Group role under membership fences held
    /// until the transaction ends, so the host can end the membership in the
    /// same transaction. A failure rolls back the move's savepoint and leaves
    /// the host's own statements standing.
    ///
    /// # Errors
    /// The caller lost administration or management, a transfer veto was
    /// raised, any memory or Goal must stay, or storage refused the move.
    pub async fn move_whole_group(&mut self) -> Result<u64, StorageError> {
        let movement = self.movement;
        let mut move_tx = self.tx.begin().await.map_err(map_err)?;
        let result = async {
            self.platform.bind_transaction(&mut move_tx).await?;
            move_group_rows(
                &mut move_tx,
                movement.group(),
                movement.destination(),
                movement.surfaces(),
                RouteSpaces {
                    spaces: movement.embedding_spaces(),
                    non_embeddable_schemas: movement.non_embeddable_schemas(),
                },
                &|memory| movement.check_transfer(memory),
                MoveExtent::Whole(&self.membership),
            )
            .await
        }
        .await;
        let counts = match result {
            Ok(counts) => counts,
            Err(error) => {
                move_tx.rollback().await.map_err(map_err)?;
                return Err(error);
            }
        };
        move_tx.commit().await.map_err(map_err)?;
        Ok(counts.moved)
    }

    /// Commit after checking the destination's holdings against its caps
    /// (`Proxiima.HolderCaps.CommittedBy.theEnginesCommit`), then wake the
    /// drains for the embedding work the move enqueued.
    ///
    /// # Errors
    /// As [`crate::commit_with_holder_caps`].
    pub async fn commit_with_holder_caps(self) -> Result<(), StorageError> {
        crate::write_wake::commit(self.tx).await
    }

    /// Commit without a cap check, as a host that redoes a move it had
    /// already accepted commits: the commit counts the move at the
    /// destination and refuses nothing
    /// (`Proxiima.HolderCaps.a_hosts_own_commit_refuses_nothing`), so the
    /// destination may stand over its cap and its next adding write is
    /// refused.
    ///
    /// # Errors
    /// The database's error from the commit.
    pub async fn commit(self) -> Result<(), StorageError> {
        proxiima_core::write_wake::commit_and_wake(async {
            self.tx.commit().await.map_err(map_err)
        })
        .await
    }

    /// Roll back the move and every statement of the host's.
    ///
    /// # Errors
    /// The database's error from the rollback.
    pub async fn rollback(self) -> Result<(), StorageError> {
        self.tx.rollback().await.map_err(map_err)
    }
}

/// The complete move's first locks: the destination's route revision, then
/// both owner fences exclusive, as a memory write takes its own.
async fn take_group_move_first_locks(
    tx: &mut Transaction<'_, Postgres>,
    from_owner: OwnerId,
    to_owner: OwnerId,
    spaces: &WriteSpaces,
) -> Result<RouteAdmission, StorageError> {
    let route = admit_route_revision_tx(tx.as_mut(), &to_owner, spaces).await?;
    lock_owner_fences_exclusive_tx(tx, &[from_owner, to_owner]).await?;
    Ok(route)
}

#[derive(Clone, Copy)]
enum MoveExtent<'a> {
    Eligible,
    Whole(&'a MembershipRole),
}

async fn move_group_rows(
    tx: &mut Transaction<'_, Postgres>,
    from_owner: OwnerId,
    to_owner: OwnerId,
    surfaces: &OwnerSurfaces,
    embeddings: RouteSpaces<'_>,
    veto: &MemoryTransferVeto<'_>,
    extent: MoveExtent<'_>,
) -> Result<GroupMoveCounts, StorageError> {
    if let TransferLeg::Refused { .. } = surfaces.transfer_leg(MEMORY_SPINE) {
        return Err(refuse_untransferable_entity(surfaces, MEMORY_SPINE));
    }
    let (from_id, to_id) = (from_owner.into_inner(), to_owner.into_inner());
    let route = take_group_move_first_locks(tx, from_owner, to_owner, embeddings.spaces).await?;
    // `Proxiima.OwnerAuthority.hostGroupMoveOrder`: an attached move checks the
    // role before exposing its census or invoking per-memory hooks. The
    // membership fences hold through the enclosing transaction's commit.
    if let MoveExtent::Whole(membership) = extent {
        membership.admit(tx).await?;
    }
    let (moving, mut counts) = group_series(tx, surfaces, from_id).await?;
    let goals: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM proxiima_core.goal_head WHERE owner_id = $1",
    )
    .bind(from_id)
    .fetch_one(tx.as_mut())
    .await
    .map_err(map_err)?;
    counts.goals = crate::sidecars::int_to_u64(goals, "group goal count")?;
    if matches!(extent, MoveExtent::Whole(_))
        && (counts.not_transferable != 0 || counts.linked_to_goal != 0 || counts.goals != 0)
    {
        return Err(StorageError::Conflict(
            "some group records cannot transfer".into(),
        ));
    }
    for t in moving.iter().flat_map(|series| &series.ts) {
        veto(MemoryId::new(*t)).map_err(|AuthzVeto(reason)| StorageError::Forbidden(reason))?;
    }
    ensure_owner_row(tx.as_mut(), &to_owner).await?;
    let handles: Vec<uuid::Uuid> = moving.iter().map(|series| series.handle).collect();
    move_cited_objects(tx, surfaces, &handles, from_id, to_id).await?;
    if !move_series_rows(tx, surfaces, &moving, from_id, to_id, embeddings).await? {
        return Err(StorageError::Retryable(
            "a series left the group while the move held its owner fence".into(),
        ));
    }
    counts.moved = proxiima_core::count_u64(moving.len());
    route.persist(tx.as_mut()).await?;
    Ok(counts)
}

/// Every series of `from_id` in handle order, split by
/// `Proxiima.OwnerAuthority.TransferClass`: the ones that move, and the
/// counts of the ones that stay. A series' schema is its head's
/// (`memory_head` holds every version to it).
async fn group_series(
    tx: &mut Transaction<'_, Postgres>,
    surfaces: &OwnerSurfaces,
    from_id: uuid::Uuid,
) -> Result<(Vec<LockedSeries>, GroupMoveCounts), StorageError> {
    let rows: Vec<(uuid::Uuid, uuid::Uuid, String, Vec<uuid::Uuid>)> = sqlx::query_as(
        "SELECT h.handle, h.t, h.schema_id, array_agg(m.t ORDER BY m.t)
           FROM proxiima_core.memory_head h
           JOIN proxiima_core.memory_including_forgotten m
             ON m.handle = h.handle AND m.owner_id = h.owner_id
          WHERE h.owner_id = $1
          GROUP BY h.handle, h.t, h.schema_id
          ORDER BY h.handle",
    )
    .bind(from_id)
    .fetch_all(tx.as_mut())
    .await
    .map_err(map_err)?;
    let handles: Vec<uuid::Uuid> = rows.iter().map(|(handle, ..)| *handle).collect();
    let linked = goal_linked_series(tx, from_id, &handles).await?;
    let mut counts = GroupMoveCounts::default();
    let mut moving = Vec::with_capacity(rows.len());
    for (handle, head_t, schema_id, ts) in rows {
        if surfaces.untransferable_schema(&schema_id).is_some() {
            counts.not_transferable += 1;
        } else if linked.contains(&handle) {
            counts.linked_to_goal += 1;
        } else {
            moving.push(LockedSeries { handle, head_t, ts });
        }
    }
    Ok((moving, counts))
}

/// The kernel spine tables the two [`EntityId`] arms name. A transfer asks
/// the contract what it may do to an entity by asking about the surface
/// that IS the entity's series.
const MEMORY_SPINE: &str = "proxiima_core.memory";
const GOAL_SPINE: &str = "proxiima_core.goal";

/// The refusal a `NotTransferable` surface earns, with the reason its own
/// declaration gave.
///
/// A surface the registry does not carry resolves to
/// [`TransferLeg::Unreachable`], which freeze refuses at boot — so reaching
/// the fallback here means the registry was assembled by hand, and the
/// honest answer is still a refusal.
fn refuse_untransferable_entity(surfaces: &OwnerSurfaces, table: &str) -> StorageError {
    let entity = match table {
        GOAL_SPINE => "goals",
        _ => "these entities",
    };
    match surfaces.transfer_leg(table) {
        // The declared `why` is written headline-first — the sentence a
        // caller needs, a colon, then the rationale an operator needs. The
        // wire refusal carries the headline, so the message is GENERATED
        // from `NotTransferable { why }` rather than restated beside it:
        // rewording the declaration moves this error, which is what the
        // transfer differential golden is for.
        TransferLeg::Refused { why } => StorageError::ConstraintViolation(format!(
            "{entity} do not transfer: {}",
            TransferRule::refusal_headline(why)
        )),
        _ => StorageError::Internal(format!(
            "{table} declares no transfer leg this substrate can perform"
        )),
    }
}

async fn transfer_memory_t(
    tx: &mut Transaction<'_, Postgres>,
    surfaces: &OwnerSurfaces,
    t: uuid::Uuid,
    from_id: uuid::Uuid,
    to_owner: OwnerId,
    embeddings: RouteSpaces<'_>,
) -> Result<bool, StorageError> {
    let row: Option<(uuid::Uuid, String)> = sqlx::query_as(
        "SELECT handle, schema_id
           FROM proxiima_core.memory_including_forgotten
          WHERE t = $1 AND owner_id = $2",
    )
    .bind(t)
    .bind(from_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_err)?;
    let Some((handle, schema_id)) = row else {
        return Ok(false);
    };
    // The backstop for a schema's `NotTransferable`, kernel or Spiice, decided
    // from the row this transaction read and before the destination owner is
    // minted or any row is re-homed: a caller that bypasses the engine is
    // refused, and the refusal commits with nothing.
    if let Some(why) = surfaces.untransferable_schema(&schema_id) {
        return Err(StorageError::ConstraintViolation(format!(
            "memories of schema {schema_id} do not transfer: {}",
            TransferRule::refusal_headline(why)
        )));
    }
    transfer_memory_handle(tx, surfaces, t, handle, from_id, to_owner, embeddings).await
}

const SERIES_TS_SQL: &str =
    "SELECT t FROM proxiima_core.memory_including_forgotten WHERE handle = $1 AND owner_id = $2
     ORDER BY t";

/// Acquire the transfer's complete lifecycle boundary in the global order:
/// owner fences (the caller), every series handle, then every series `t`,
/// then the originals of the sentences a decision rests on.
///
/// The handle lock is what closes the only growth edge. Append, forget,
/// restore, and erase all take it before changing membership, so once it is
/// held the sorted `t` set cannot grow behind the transfer. The membership
/// reread after the `t` locks remains mandatory: it turns an unexpected
/// writer that crossed this boundary into `Retryable` before any transfer
/// leg can mutate a row. The public transfer port retries that whole
/// transaction with [`with_bounded_retry`].
///
/// An empty result means the series left `from_id` while this transaction was
/// waiting for its handle; that is the ordinary false result, not a partial
/// transfer.
async fn lock_series_membership(
    tx: &mut Transaction<'_, Postgres>,
    handle: uuid::Uuid,
    from_id: uuid::Uuid,
) -> Result<Vec<uuid::Uuid>, StorageError> {
    // A transfer is one series and therefore one handle, but keep the
    // complete-set helper at the seam: callers that ever resolve a compound
    // transfer must still hand the lock helper a sorted set, never grow it
    // while taking locks.
    crate::verbs::forget::lock_memory_handles_tx(tx, &[handle]).await?;

    let expected: Vec<uuid::Uuid> = sqlx::query_scalar(SERIES_TS_SQL)
        .bind(handle)
        .bind(from_id)
        .fetch_all(&mut **tx)
        .await
        .map_err(map_err)?;
    if expected.is_empty() {
        return Ok(expected);
    }

    // The handle lock prevents append/forget/restore/erase from changing the
    // series while these lifecycle locks are acquired. The helper sorts and
    // deduplicates, so crossed transfers share one order for every `t`.
    crate::verbs::forget::lock_forget_memories_tx(tx, &expected).await?;
    let actual: Vec<uuid::Uuid> = sqlx::query_scalar(SERIES_TS_SQL)
        .bind(handle)
        .bind(from_id)
        .fetch_all(&mut **tx)
        .await
        .map_err(map_err)?;
    if actual != expected {
        return Err(StorageError::Retryable(
            "series membership changed before transfer lifecycle locks were complete".into(),
        ));
    }
    crate::verbs::decision_sentences::hold_originals(tx, &actual).await?;
    Ok(actual)
}

async fn transfer_memory_handle(
    tx: &mut Transaction<'_, Postgres>,
    surfaces: &OwnerSurfaces,
    requested_t: uuid::Uuid,
    handle: uuid::Uuid,
    from_id: uuid::Uuid,
    to_owner: OwnerId,
    embeddings: RouteSpaces<'_>,
) -> Result<bool, StorageError> {
    // The destination's `owners` row is not seeded anywhere, so mint it (or
    // confirm its kind) BEFORE any statement below binds `to_id` into
    // an `owner_id` FK — `blob`, `content`, `memory_head`,
    // `memory`, `sketch` and embeddings all reference
    // `proxiima_core.owners`.
    let to_id = ensure_owner_row(tx.as_mut(), &to_owner).await?;
    let ts = lock_series_membership(tx, handle, from_id).await?;
    if ts.is_empty() {
        return Ok(false);
    }
    // Checked while the series handle and version locks are held.
    // `Proxiima.OwnerAuthority.transferAdmitted`.
    if !goal_linked_series(tx, from_id, &[handle]).await?.is_empty() {
        return Err(StorageError::ConstraintViolation(
            "a memory series with Goal/Perspective causal relations cannot transfer owners".into(),
        ));
    }
    if !ts.contains(&requested_t) {
        // The probe that resolved the handle may have preceded a complete
        // erase. A handle is reusable, so never transfer a replacement
        // series merely because it now occupies the captured handle.
        return Ok(false);
    }
    // A head is mandatory whenever a row exists, forgotten or not (forget
    // keeps the row and its head, #488). Accepting a missing head here would
    // turn a live-head race into a transfer that moves sidecars without
    // moving the spine.
    let head: Option<(uuid::Uuid, uuid::Uuid)> = sqlx::query_as(
        "SELECT t, owner_id FROM proxiima_core.memory_head
          WHERE handle = $1",
    )
    .bind(handle)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_err)?;
    let Some((expected_head_t, head_owner)) = head else {
        // `ts` is non-empty, so the series has rows and must have a head.
        return Err(StorageError::Retryable(
            "memory head disappeared while the series still had rows".into(),
        ));
    };
    if head_owner != from_id {
        // Preserve the existing live-head denial: a stale owner must not
        // move the series' other rows once its head has left.
        return Ok(false);
    }
    if !ts.contains(&expected_head_t) {
        return Err(StorageError::Retryable(
            "series head advanced after transfer locked its version set".into(),
        ));
    }
    move_cited_objects(tx, surfaces, std::slice::from_ref(&handle), from_id, to_id).await?;
    let series = LockedSeries {
        handle,
        head_t: expected_head_t,
        ts,
    };
    move_series_rows(
        tx,
        surfaces,
        std::slice::from_ref(&series),
        from_id,
        to_id,
        embeddings,
    )
    .await
}

/// One series whose versions `ts` and head `head_t` its caller holds still:
/// a transfer by its handle and version locks, a group move by both
/// owners' exclusive fences.
#[derive(Debug)]
struct LockedSeries {
    handle: uuid::Uuid,
    head_t: uuid::Uuid,
    ts: Vec<uuid::Uuid>,
}

/// Move the rows of every series of `series` from `from_id` to `to_id`,
/// after their cited objects moved ([`move_cited_objects`]): their content,
/// every generated leg, the heads, their publication positions and their
/// embeddings. Each step is one statement over the whole set, so a group
/// move costs the same round trips as a transfer of one series. Returns
/// `false` when the head compare-and-set finds a series gone from `from_id`,
/// after legs that already wrote: the caller rolls back.
async fn move_series_rows(
    tx: &mut Transaction<'_, Postgres>,
    surfaces: &OwnerSurfaces,
    series: &[LockedSeries],
    from_id: uuid::Uuid,
    to_id: uuid::Uuid,
    embeddings: RouteSpaces<'_>,
) -> Result<bool, StorageError> {
    if series.is_empty() {
        return Ok(true);
    }
    let handles: Vec<uuid::Uuid> = series.iter().map(|series| series.handle).collect();
    let heads: Vec<uuid::Uuid> = series.iter().map(|series| series.head_t).collect();
    let ts: Vec<uuid::Uuid> = series
        .iter()
        .flat_map(|series| series.ts.iter().copied())
        .collect();
    // Order, and all of it load-bearing.
    //
    // The two dedupe surfaces run FIRST, the cited objects before this
    // function and the content here, because both read the series' rows,
    // live and forgotten, under the SOURCE owner to find what the series
    // cites, and the generated re-home is what stops those reads from
    // matching.
    //
    // The generated legs run SECOND, and BEFORE the head compare-and-set. A
    // transfer that took the head row first would hold that lock across
    // every remaining statement, and `memory_head` is the row a same-series
    // ingest has to read: the transfer would be serializing ordinary writes
    // behind its own row work. The transfer race regressions pin exactly
    // that, and pin it as a liveness property ("without adding a lock to
    // normal ingest") rather than as an outcome.
    //
    // Doing real writes before the decision is already this transaction's
    // shape: a false persist rolls the whole thing back, which is why
    // `transfer_to_owner` and `move_group_to_personal` roll back rather than
    // commit on a `false`.
    transfer_content_for_handles(tx, surfaces, &handles, from_id, to_id).await?;
    run_generated_transfer_legs(tx, surfaces, from_id, to_id, &ts).await?;
    decision_sentences::withhold_moved(tx, from_id, to_id, &ts).await?;
    if !persist_series_head_transfer(tx, &handles, &heads, from_id, to_id).await? {
        return Ok(false);
    }
    // The series' publication positions follow them, so the destination's
    // next capture continues above every position already handed out.
    sqlx::query(
        "UPDATE proxiima_core.publication_counter
            SET owner_id = $3
          WHERE handle = ANY($1::uuid[]) AND owner_id = $2",
    )
    .bind(&handles)
    .bind(from_id)
    .bind(to_id)
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    // `Proxiima.Embeddings.transferCoverage`. The vectors moved with the series, but they are the destination's
    // only in spaces its route names: the rest go, and each head is queued
    // for each route space it has no vector in.
    purge_series_embedding_spaces_in_tx(tx, to_id, embeddings.spaces.spaces(), &ts).await?;
    enqueue_series_heads_in_tx(tx, to_id, &handles, embeddings).await?;
    Ok(true)
}

/// The head compare-and-set that DECIDES whether the transfer happened:
/// each head of `handles` moves only while it is still `heads`' version
/// under `from_id`.
///
/// This is why `memory_head` is a declared bespoke transfer leg and not a
/// generated one: `rows_affected` carries the question. Fewer heads than
/// series means either a head advanced under us — a retryable race — or a
/// series left the owner entirely, which is the clean `false`. No generated
/// `UPDATE ... WHERE key = ANY($1)` can carry that question, and the two
/// races that hang off the answer are the ones `owner_transfer.rs` pins.
async fn persist_series_head_transfer(
    tx: &mut Transaction<'_, Postgres>,
    handles: &[uuid::Uuid],
    heads: &[uuid::Uuid],
    from_id: uuid::Uuid,
    to_id: uuid::Uuid,
) -> Result<bool, StorageError> {
    let moved = sqlx::query(
        "UPDATE proxiima_core.memory_head h
            SET owner_id = $3
           FROM unnest($1::uuid[], $4::uuid[]) AS s(handle, t)
          WHERE h.handle = s.handle AND h.t = s.t AND h.owner_id = $2",
    )
    .bind(handles)
    .bind(from_id)
    .bind(to_id)
    .bind(heads)
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    if moved.rows_affected() == proxiima_core::count_u64(handles.len()) {
        return Ok(true);
    }
    let owner_still_matches: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM proxiima_core.memory_head
              WHERE handle = ANY($1::uuid[]) AND owner_id = $2
         )",
    )
    .bind(handles)
    .bind(from_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(map_err)?;
    if owner_still_matches {
        return Err(StorageError::Retryable(
            "series head advanced before transfer could persist".into(),
        ));
    }
    Ok(false)
}

/// ONE loop over the declarations, in table order.
///
/// Every statement here is a `TransferLeg` the spiice that declared the
/// surface resolved at registry time:
///
/// - [`TransferLeg::Rehomed`] sets the surface's declared owner column,
///   selecting on the column the key names against the series' `t` set and
///   the source owner. That covers `memory`, `sketch`, the three
///   embedding tables and EVERY spiice's projection with one statement shape,
///   which on the embedding queue also ends the claims of the moved jobs.
/// - [`TransferLeg::Dropped`] deletes them — one member, `ingest_keys`,
///   whose receipt proves admission by the SOURCE and does not travel.
///
/// A spiice adding a `Follow` surface cannot have it silently not follow:
/// the surface is in this loop because it is in the contract, and a surface
/// this loop cannot reach is `SpiiceRegistryError::UnmovableSurface` at boot
/// rather than a row the source owner can still read after the memory became
/// someone else's.
///
/// `RetainAtSource` resolves to `TransferLeg::Retained`, which is excluded
/// from `generated_transfer_legs()`.
async fn run_generated_transfer_legs(
    tx: &mut Transaction<'_, Postgres>,
    surfaces: &OwnerSurfaces,
    from_id: uuid::Uuid,
    to_id: uuid::Uuid,
    ts: &[uuid::Uuid],
) -> Result<(), StorageError> {
    for (table, leg) in surfaces.generated_transfer_legs() {
        sqlx::query(series_leg_sql(table, leg)?)
            .bind(ts)
            .bind(to_id)
            .bind(from_id)
            .execute(&mut **tx)
            .await
            .map_err(map_err)?;
    }
    Ok(())
}

/// The statement one generated transfer leg runs, over the series' `t` set.
///
/// Two shapes, both `$1` = the `t` array, `$2` = the destination owner, and
/// `$3` = the source owner.
/// `Dropped` binds `$2` and `$3` and reads neither as data, which costs two
/// sentinel predicates and buys one call site instead of a second loop whose
/// only difference is a verb.
///
/// Every identifier substituted here is a `&'static str` from a `const`
/// contract that `try_freeze` has already validated, and every one is
/// additionally checked against `information_schema` by
/// `spiice_contract_acceptance::every_column_a_declaration_names_is_a_column_the_catalog_has`.
/// `PgIdent` is the belt to that suspenders: it is what makes the
/// substitution `%I`-equivalent rather than merely well-intentioned.
fn series_leg_sql(table: &str, leg: TransferLeg) -> Result<SqlText, StorageError> {
    let table = PgIdent::table(table)?;
    match leg {
        TransferLeg::Rehomed {
            key_column,
            owner_column,
        } => {
            let owner = PgIdent::column(owner_column)?;
            let key = PgIdent::column(key_column)?;
            let mut sql = SqlText::new("UPDATE ");
            sql.push_ident(&table)
                .push(" SET ")
                .push_ident(&owner)
                .push(" = $2");
            if table.as_str() == EMBEDDING_JOBS_SURFACE {
                // `Proxiima.Embeddings.transferJob`. A claim belongs to the
                // source owner, even when both owners use the same space.
                sql.push(
                    ", status = CASE WHEN status = 'processing' THEN 'pending' ELSE status END,
                       claimed_at = NULL,
                       claim_token = NULL",
                );
            }
            sql.push(" WHERE ")
                .push_ident(&key)
                .push(" = ANY($1::uuid[]) AND ")
                .push_ident(&owner)
                .push(" = $3");
            Ok(sql)
        }
        TransferLeg::Dropped { key_column, .. } => {
            let key = PgIdent::column(key_column)?;
            let mut sql = SqlText::new("DELETE FROM ");
            sql.push_ident(&table)
                .push(" WHERE ")
                .push_ident(&key)
                .push(" = ANY($1::uuid[]) AND $2::uuid IS NOT NULL AND $3::uuid IS NOT NULL");
            Ok(sql)
        }
        other => Err(StorageError::Internal(format!(
            "{} resolved to {other:?}, which is not a generated transfer leg",
            table.as_str()
        ))),
    }
}

/// Transfer cited objects with the handle's references.
///
/// 1. If the destination holds identical bytes, remap to its existing row.
/// 2. If no other live series needs the bytes, move the blob and upload rows in place.
/// 3. If another owner's live series shares the bytes, mount the source object with destination rows and remap.
///
/// Each blob is decided once, against every series of `handles`, before any
/// of them is re-homed: a blob that only memories moving with it cite moves
/// in place, so the source keeps no upload that nothing of its own cites.
///
/// The source's rows are never deleted here.
/// Nothing in S3 is read, written or copied.
/// The erase path owns refcounted byte deletion, so a shared object survives one owner's erase.
async fn move_cited_objects(
    tx: &mut Transaction<'_, Postgres>,
    surfaces: &OwnerSurfaces,
    handles: &[uuid::Uuid],
    from_id: uuid::Uuid,
    to_id: uuid::Uuid,
) -> Result<(), StorageError> {
    ensure_series_uploads_published(tx, handles, from_id).await?;
    let leg = dedupe_leg(surfaces, BLOB_SURFACE)?;
    let blob_ids = lock_cited_object_keys(tx, handles, from_id, to_id).await?;
    if blob_ids.is_empty() {
        return Ok(());
    }
    let shared_blobs = shared_cited_blobs(tx, &blob_ids, handles, to_id).await?;
    for blob_id in blob_ids {
        transfer_one_cited_blob(
            tx,
            leg,
            handles,
            from_id,
            to_id,
            blob_id,
            shared_blobs.contains(&blob_id),
        )
        .await?;
    }
    Ok(())
}

/// Which of `blob_ids` still have a citing memory outside `handles` and not
/// already owned by `to_id`, computed once for the whole moving set.
async fn shared_cited_blobs(
    tx: &mut Transaction<'_, Postgres>,
    blob_ids: &[uuid::Uuid],
    handles: &[uuid::Uuid],
    to_id: uuid::Uuid,
) -> Result<BTreeSet<uuid::Uuid>, StorageError> {
    let shared: Vec<uuid::Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT blob_id
           FROM proxiima_core.memory_including_forgotten
          WHERE blob_id = ANY($1::uuid[])
            AND handle <> ALL($2::uuid[])
            AND owner_id <> $3",
    )
    .bind(blob_ids)
    .bind(handles)
    .bind(to_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(map_err)?;
    Ok(shared.into_iter().collect())
}

/// Lock the object keys of the blobs the series of `handles` under `from_id`
/// cite that an upload of a third owner also implies, and return the blobs
/// in id order.
///
/// Both re-homing legs of [`transfer_one_cited_blob`] put a `blob_uploads`
/// row over an object key that another owner's erase may be deciding about
/// right now: the in-place move hands the row to the destination, and the
/// mount inserts a second row naming the SAME object. A key only the source's
/// and the destination's rows imply needs no lock, as in an owner erase:
/// every other taker of it holds one of their fences, which the caller holds
/// exclusively. So the locks grow with the objects shared beyond the two
/// owners, not with the uploads moved. The sorted set is taken once, before
/// any of it: a lock per leg, or per series of a group move, would grow the
/// set item by item, which is precisely the shape the lock-order rule forbids.
async fn lock_cited_object_keys(
    tx: &mut Transaction<'_, Postgres>,
    handles: &[uuid::Uuid],
    from_id: uuid::Uuid,
    to_id: uuid::Uuid,
) -> Result<Vec<uuid::Uuid>, StorageError> {
    let blob_ids: Vec<uuid::Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT blob_id
           FROM proxiima_core.memory_including_forgotten
          WHERE handle = ANY($1::uuid[]) AND owner_id = $2 AND blob_id IS NOT NULL
          ORDER BY blob_id",
    )
    .bind(handles)
    .bind(from_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(map_err)?;
    if blob_ids.is_empty() {
        return Ok(blob_ids);
    }
    let shared_keys: Vec<String> = sqlx::query_scalar(concat!(
        "SELECT DISTINCT k.object_key
           FROM proxiima_core.blob_uploads u ",
        upload_implied_keys_sql!(3, 4),
        "
          WHERE u.blob_id = ANY($1::uuid[])
            AND k.object_key IS NOT NULL
            AND EXISTS (
                    SELECT 1
                      FROM proxiima_core.blob_uploads other
                     WHERE other.owner_id <> ALL($2::uuid[])
                       AND ",
        other_upload_implies_key_sql!(),
        "
                )
          ORDER BY k.object_key",
    ))
    .bind(&blob_ids)
    .bind(&[from_id, to_id][..])
    .bind(CANONICAL_PREFIX)
    .bind(TRANSFER_PREFIX)
    .fetch_all(&mut **tx)
    .await
    .map_err(map_err)?;
    lock_object_keys_tx(tx, &shared_keys).await?;
    Ok(blob_ids)
}

/// The handles among `handles` under `from_id` with a Goal causal relation:
/// a version a Goal guides, or one a Goal's motivation names, forgotten and
/// superseded versions included. Causal Goal/Perspective links are same-owner
/// references, so such a series cannot move away from its Goal.
/// `Proxiima.OwnerAuthority.transferAdmitted`.
async fn goal_linked_series(
    tx: &mut Transaction<'_, Postgres>,
    from_id: uuid::Uuid,
    handles: &[uuid::Uuid],
) -> Result<BTreeSet<uuid::Uuid>, StorageError> {
    let linked: Vec<uuid::Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT m.handle
           FROM proxiima_core.memory_including_forgotten m
          WHERE m.handle = ANY($1::uuid[])
            AND m.owner_id = $2
            AND (EXISTS (
                     SELECT 1 FROM proxiima_core.goal g WHERE g.t = ANY(m.guided_by)
                 ) OR EXISTS (
                     SELECT 1 FROM proxiima_core.goal g WHERE g.motivated_by @> ARRAY[m.t]
                 ))",
    )
    .bind(handles)
    .bind(from_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(map_err)?;
    Ok(linked.into_iter().collect())
}

/// The tables whose transfer is `FollowOrDedupe`, named where the
/// orchestration lives rather than inside it.
pub(super) const BLOB_SURFACE: &str = "proxiima_core.blob";
const CONTENT_SURFACE: &str = "proxiima_core.content";
/// The queue whose moved rows also lose their claim
/// (`Proxiima.Embeddings.transferJob`).
const EMBEDDING_JOBS_SURFACE: &str = "proxiima_core.embedding_jobs";

/// The dedupe arm's payload, carried as itself.
///
/// [`TransferLeg`] spans every arm a surface can resolve to; the statements
/// below serve exactly one of them. Narrowing once, at the resolve, is what
/// lets everything downstream take the two fields rather than a leg it would
/// have to re-test — the refusal happens where the answer is produced, not
/// at each place it is read.
#[derive(Debug, Clone, Copy)]
pub(super) struct DedupeLeg {
    pub(super) dedupe_key: &'static [&'static str],
    remaps: &'static [&'static str],
}

/// The registry-resolved dedupe leg for one surface, or a typed refusal.
///
/// `freeze` has already proved this resolves — a `FollowOrDedupe` surface
/// that is not in the spiice's bespoke list is `UnmovableSurface` at boot —
/// so the error arm is reachable only from a hand-assembled registry, and
/// refusing is the honest answer there.
pub(super) fn dedupe_leg(surfaces: &OwnerSurfaces, table: &str) -> Result<DedupeLeg, StorageError> {
    match surfaces.transfer_leg(table) {
        TransferLeg::Deduped { dedupe_key, remaps } => Ok(DedupeLeg { dedupe_key, remaps }),
        other => Err(StorageError::Internal(format!(
            "{table} resolved to {other:?}; this statement serves the dedupe arm"
        ))),
    }
}

/// The `SELECT` that answers "does the destination already hold these
/// bytes", generated from the surface's declared `dedupe_key`.
///
/// The key is not decoration: it is the UNIQUE constraint the move would
/// collide with, which is exactly why the arm exists. Declaring it and then
/// hardcoding the same three columns in SQL is how the two drift, and
/// `every_dedupe_key_is_a_uniqueness_the_schema_enforces` asks
/// `pg_constraint` whether each declared key really is one.
///
/// The bind order is the declared column order, and the caller binds
/// exactly `dedupe_key.len()` values — a key of a different length is a
/// contract change that fails here rather than silently matching the wrong
/// row.
pub(super) fn dedupe_lookup_sql(
    table: &str,
    key_column: &str,
    dedupe_key: &[&'static str],
) -> Result<SqlText, StorageError> {
    let table = PgIdent::table(table)?;
    let key = PgIdent::column(key_column)?;
    let mut sql = SqlText::new("SELECT ");
    sql.push_ident(&key)
        .push(" FROM ")
        .push_ident(&table)
        .push(" WHERE ");
    for (n, column) in dedupe_key.iter().enumerate() {
        if n > 0 {
            sql.push(" AND ");
        }
        let placeholder = u16::try_from(n + 1)
            .ok()
            .and_then(std::num::NonZeroU16::new)
            .ok_or_else(|| StorageError::Internal("too many dedupe columns".into()))?;
        sql.push_ident(&PgIdent::column(column)?)
            .push(" = ")
            .push_param(placeholder);
    }
    Ok(sql)
}

/// One referring column repointed from old rows to new ones, generated from
/// the surface's declared `remaps`: `$1` = the series' handles, `$2` and `$3`
/// = each old row with the new row it becomes, in the same position.
///
/// Scoped by `handle` and not by owner: the memory rows have not changed hands
/// at this point in the transfer; they change hands in the generated re-home
/// later in the same transaction. Scoping by owner here
/// would remap nothing or everything depending on the order.
fn remap_sql(entry: &str) -> Result<SqlText, StorageError> {
    let (table, column) = entry
        .split_once('.')
        .ok_or_else(|| StorageError::Internal(format!("remap {entry} is not <table>.<column>")))?;
    let qualified = format!("proxiima_core.{table}");
    let table = PgIdent::table(&qualified)?;
    let column = PgIdent::column(column)?;
    let mut sql = SqlText::new("UPDATE ");
    sql.push_ident(&table)
        .push(" AS r SET ")
        .push_ident(&column)
        .push(
            " = m.to_id FROM unnest($2::uuid[], $3::uuid[]) AS m(from_id, to_id) \
             WHERE r.handle = ANY($1::uuid[]) AND r.",
        )
        .push_ident(&column)
        .push(" = m.from_id");
    Ok(sql)
}

/// One cited blob of the series of `handles`, one of the three cases in
/// [`move_cited_objects`]. `Proxiima.ObjectMaintenance.citedObjectTransfer`.
async fn transfer_one_cited_blob(
    tx: &mut Transaction<'_, Postgres>,
    leg: DedupeLeg,
    handles: &[uuid::Uuid],
    from_id: uuid::Uuid,
    to_id: uuid::Uuid,
    blob_id: uuid::Uuid,
    shared: bool,
) -> Result<(), StorageError> {
    let DedupeLeg { dedupe_key, remaps } = leg;
    let (schema_id, content_hash, _) =
        read_cited_blob_source(tx, blob_id, from_id, CitedBlobUploads::Owner).await?;

    // Case 1: the destination already owns an identical row. The three
    // columns compared are `blob`'s declared `dedupe_key`, read off the
    // contract rather than restated here.
    let source = BlobMountSource {
        owner_id: from_id,
        blob_id,
        schema_id: &schema_id,
        content_hash: &content_hash,
        selected_upload_id: None,
    };
    let existing = find_destination_blob(tx, dedupe_key, to_id, &schema_id, &content_hash).await?;
    if let Some(dest_blob_id) = existing {
        if dest_blob_id != blob_id {
            mount_upload_rows(tx, to_id, dest_blob_id, source, MountedRows::BytesItLacks).await?;
            remap_handle_refs(tx, remaps, handles, &[(blob_id, dest_blob_id)]).await?;
        }
        return Ok(());
    }

    if !shared {
        return move_blob_rows_in_place(tx, blob_id, from_id, to_id, &schema_id, &content_hash)
            .await;
    }

    let dest_blob_id = mount_blob_for_destination(tx, to_id, source).await?;
    remap_handle_refs(tx, remaps, handles, &[(blob_id, dest_blob_id)]).await
}

/// Repoint the referring columns of the series of `handles` from each old
/// row of `remapped` to the new row beside it.
///
/// `remaps` IS the loop. The declaration lists the referring columns
/// this crate can see; a column that points at the row by convention rather
/// than by constraint cannot be listed there, because the spiice declaring
/// it is not the spiice declaring this surface. Freeze refuses the one way
/// such a column could arise, a cited-object schema declaring a sidecar
/// table (`SpiiceRegistryError::CitationSidecarNotRemappable`).
async fn remap_handle_refs(
    tx: &mut Transaction<'_, Postgres>,
    remaps: &'static [&'static str],
    handles: &[uuid::Uuid],
    remapped: &[(uuid::Uuid, uuid::Uuid)],
) -> Result<(), StorageError> {
    let (old_ids, new_ids): (Vec<uuid::Uuid>, Vec<uuid::Uuid>) = remapped.iter().copied().unzip();
    for entry in remaps {
        sqlx::query(remap_sql(entry)?)
            .bind(handles)
            .bind(&old_ids)
            .bind(&new_ids)
            .execute(&mut **tx)
            .await
            .map_err(map_err)?;
    }
    Ok(())
}

/// The Content the series of `$1` under `$2` name, each with the
/// destination `$3`'s row of the same schema and hash, minted where `$3`
/// holds none, for every row that is not already `$3`'s.
///
/// The minted rows come back from the insert, the rows `$3` already held
/// from the join: a statement reads the snapshot it started with, which
/// holds no row its own insert wrote. No other writer adds Content for `$3`
/// meanwhile, since every one holds `$3`'s owner fence and the transfer holds
/// it exclusively.
const CONTENT_REHOME_SQL: &str = "
WITH series_content AS (
     SELECT c.content_id, c.schema_id, c.content_hash
       FROM proxiima_core.content c
      WHERE c.content_id IN (
                SELECT m.content_id
                  FROM proxiima_core.memory_including_forgotten m
                 WHERE m.handle = ANY($1::uuid[]) AND m.owner_id = $2
                   AND m.content_id IS NOT NULL)
 ),
 minted AS (
     INSERT INTO proxiima_core.content (owner_id, schema_id, content_hash)
     SELECT DISTINCT $3::uuid, s.schema_id, s.content_hash
       FROM series_content s
     ON CONFLICT (owner_id, schema_id, content_hash) DO NOTHING
     RETURNING content_id, schema_id, content_hash
 ),
 rehomed AS (
     SELECT s.content_id AS old_id, COALESCE(m.content_id, d.content_id) AS new_id
       FROM series_content s
       LEFT JOIN minted m
         ON m.schema_id = s.schema_id AND m.content_hash = s.content_hash
       LEFT JOIN proxiima_core.content d
         ON d.owner_id = $3 AND d.schema_id = s.schema_id AND d.content_hash = s.content_hash
 )
 SELECT old_id, new_id FROM rehomed WHERE old_id IS DISTINCT FROM new_id ORDER BY old_id";

/// Re-home Content under the destination so `Memory.owner = Content.owner`
/// after the transfer: the series of `handles` name the destination's row of
/// the same bytes instead of the source's, and a source row no memory names
/// any more goes. Shared payloads stay on the origin owner; only these
/// series are remapped.
async fn transfer_content_for_handles(
    tx: &mut Transaction<'_, Postgres>,
    surfaces: &OwnerSurfaces,
    handles: &[uuid::Uuid],
    from_id: uuid::Uuid,
    to_id: uuid::Uuid,
) -> Result<(), StorageError> {
    let DedupeLeg { remaps, .. } = dedupe_leg(surfaces, CONTENT_SURFACE)?;
    let remapped: Vec<(uuid::Uuid, uuid::Uuid)> = sqlx::query_as(CONTENT_REHOME_SQL)
        .bind(handles)
        .bind(from_id)
        .bind(to_id)
        .fetch_all(&mut **tx)
        .await
        .map_err(map_err)?;
    if remapped.is_empty() {
        return Ok(());
    }
    // The same generated remap the blob arm runs, off `content`'s own
    // declared `remaps`. No owner filter is needed: this runs BEFORE the
    // generated re-home, so every row of the handles is still the source's.
    remap_handle_refs(tx, remaps, handles, &remapped).await?;
    let old_ids: Vec<uuid::Uuid> = remapped.iter().map(|(old_id, _)| *old_id).collect();
    crate::verbs::content::gc_unreferenced_content_batch(tx, &old_ids).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shipped() -> OwnerSurfaces {
        let registry = proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests();
        OwnerSurfaces::for_registry(&registry)
    }

    /// The substrate half of the transfer partition's completeness, and the
    /// exact counterpart of `owner_erase`'s
    /// `every_declared_surface_has_a_leg_this_crate_can_run`.
    ///
    /// Freeze decides in core that every surface reaches SOME leg. What core
    /// cannot know is whether THIS crate can execute the answer: a `Rehomed`
    /// leg whose SQL this file declines to build would be skipped in exactly
    /// the way freeze prevents spiice-side. So every generated leg is
    /// asked for its statement here, and every non-generated one must be a
    /// table a named site in this file claims.
    #[test]
    fn every_declared_surface_has_a_transfer_leg_this_crate_can_run() {
        let surfaces = shipped();
        assert!(
            surfaces.surfaces().len() > 20,
            "the registry should carry the whole core contract, got {}",
            surfaces.surfaces().len()
        );
        for surface in surfaces.surfaces() {
            match surfaces.transfer_leg(surface.table) {
                TransferLeg::Unreachable => panic!(
                    "{} resolves to Unreachable, which freeze should have refused",
                    surface.table
                ),
                leg @ (TransferLeg::Rehomed { .. } | TransferLeg::Dropped { .. }) => {
                    series_leg_sql(surface.table, leg).unwrap_or_else(|e| {
                        panic!(
                            "{} is a generated leg this crate cannot build: {e}",
                            surface.table
                        )
                    });
                }
                TransferLeg::Deduped { .. } => assert!(
                    [BLOB_SURFACE, CONTENT_SURFACE].contains(&surface.table),
                    "{} is a dedupe leg no site in this file orchestrates",
                    surface.table
                ),
                TransferLeg::Bespoke => assert!(
                    [
                        "proxiima_core.memory_head",
                        "proxiima_core.blob_uploads",
                        "proxiima_core.publication_counter",
                    ]
                    .contains(&surface.table),
                    "{} claims a bespoke transfer leg this file does not write",
                    surface.table
                ),
                TransferLeg::StaysOnKey
                | TransferLeg::Retained { .. }
                | TransferLeg::Refused { .. } => {}
            }
        }
    }

    /// The generated set only ever contains the two legs that are statements.
    /// A `StaysOnKey` surface appearing here would run an `UPDATE` over rows
    /// whose owner is already correct by construction.
    #[test]
    fn the_generated_set_is_exactly_the_legs_that_are_statements() {
        let surfaces = shipped();
        let generated = surfaces.generated_transfer_legs();
        assert!(!generated.is_empty(), "the core spine has rows that move");
        for (table, leg) in &generated {
            assert!(
                matches!(
                    leg,
                    TransferLeg::Rehomed { .. } | TransferLeg::Dropped { .. }
                ),
                "{table} is in the generated set as {leg:?}"
            );
        }
        let mut tables: Vec<&str> = generated.iter().map(|(table, _)| *table).collect();
        let sorted = {
            let mut copy = tables.clone();
            copy.sort_unstable();
            copy
        };
        assert_eq!(tables, sorted, "the generated legs run in table order");
        tables.dedup();
        assert_eq!(tables.len(), generated.len(), "one leg per table");
    }

    /// A rehome sets the surface's ONE declared owner column, named as the
    /// declaration names it rather than as `owner_id` by convention.
    #[test]
    fn a_rehomed_leg_sets_the_owner_column_the_surface_declares() {
        let sql = series_leg_sql(
            "test_spiice.thing",
            TransferLeg::Rehomed {
                key_column: "t",
                owner_column: "custodian_id",
            },
        )
        .expect("a rehome is generated");
        assert_eq!(
            sql.as_str(),
            "UPDATE test_spiice.thing SET custodian_id = $2 \
             WHERE t = ANY($1::uuid[]) AND custodian_id = $3"
        );
    }

    /// Both generated shapes bind the same three parameters in the same order,
    /// which is what lets `run_generated_transfer_legs` be one loop.
    #[test]
    fn a_dropped_leg_binds_the_same_three_parameters_as_a_rehome() {
        let sql = series_leg_sql(
            "test_spiice.thing",
            TransferLeg::Dropped {
                key_column: "t",
                why: "unused here",
            },
        )
        .expect("a drop is generated");
        assert_eq!(
            sql.as_str(),
            "DELETE FROM test_spiice.thing WHERE t = ANY($1::uuid[]) \
             AND $2::uuid IS NOT NULL AND $3::uuid IS NOT NULL"
        );
    }

    /// The legs that are not statements are refused rather than approximated.
    #[test]
    fn a_leg_that_is_not_a_statement_is_refused_not_guessed() {
        for leg in [
            TransferLeg::StaysOnKey,
            TransferLeg::Bespoke,
            TransferLeg::Unreachable,
            TransferLeg::Retained { why: "x" },
            TransferLeg::Refused { why: "x" },
        ] {
            assert!(
                series_leg_sql("test_spiice.thing", leg).is_err(),
                "{leg:?} produced a statement"
            );
        }
    }

    /// The lookup's placeholders follow the DECLARED column order, because
    /// that is the order the caller binds in.
    #[test]
    fn the_dedupe_lookup_numbers_placeholders_in_declared_order() {
        let sql = dedupe_lookup_sql(
            "proxiima_core.blob",
            "blob_id",
            &["owner_id", "schema_id", "content_hash"],
        )
        .expect("the declared key generates");
        assert_eq!(
            sql.as_str(),
            "SELECT blob_id FROM proxiima_core.blob WHERE owner_id = $1 \
             AND schema_id = $2 AND content_hash = $3"
        );
    }

    /// A remap names the REFERRING table, which is not the surface being
    /// deduped: `blob`'s remap is a column on `memory`.
    #[test]
    fn a_remap_repoints_the_referring_table_not_the_surface() {
        assert_eq!(
            remap_sql("memory.blob_id")
                .expect("a remap generates")
                .as_str(),
            "UPDATE proxiima_core.memory AS r SET blob_id = m.to_id \
             FROM unnest($2::uuid[], $3::uuid[]) AS m(from_id, to_id) \
             WHERE r.handle = ANY($1::uuid[]) AND r.blob_id = m.from_id"
        );
        assert!(
            remap_sql("blob_id").is_err(),
            "a remap without a table half is not a remap"
        );
    }

    /// Every `remaps` entry spiice #0 declares generates, and every one names
    /// a table other than its own surface.
    #[test]
    fn every_declared_remap_generates_a_statement() {
        let mut seen = 0;
        for surface in shipped().surfaces() {
            let TransferRule::FollowOrDedupe { remaps, .. } = surface.transfer else {
                continue;
            };
            for entry in remaps {
                remap_sql(entry)
                    .unwrap_or_else(|e| panic!("{} declares remap {entry}: {e}", surface.table));
                let (table, _) = entry.split_once('.').expect("checked by remap_sql");
                assert_ne!(
                    format!("proxiima_core.{table}"),
                    surface.table,
                    "a remap repoints a REFERRING column, not the surface's own"
                );
                seen += 1;
            }
        }
        assert_eq!(
            seen, 2,
            "blob and content each declare one referring column"
        );
    }

    /// Goals refuse by DECLARATION, and the refusal quotes the declared
    /// reason rather than a message written next to the `if`.
    #[test]
    fn the_goal_refusal_carries_the_declared_reason() {
        let surfaces = shipped();
        let TransferLeg::Refused { why } = surfaces.transfer_leg(GOAL_SPINE) else {
            panic!("the goal spine declares NotTransferable");
        };
        let StorageError::ConstraintViolation(message) =
            refuse_untransferable_entity(&surfaces, GOAL_SPINE)
        else {
            panic!("an untransferable entity is a constraint the substrate holds");
        };
        let headline = TransferRule::refusal_headline(why);
        assert!(
            message.ends_with(headline),
            "the refusal ({message}) should carry the declaration's headline ({headline})"
        );
        assert_eq!(
            message, "goals do not transfer: a goal series cannot change owner",
            "and the wire text is pinned, because the differential golden reads it"
        );

        // A table nothing declares untransferable falls to Internal rather
        // than borrowing the goal wording.
        assert!(matches!(
            refuse_untransferable_entity(&surfaces, MEMORY_SPINE),
            StorageError::Internal(_)
        ));
    }
}
