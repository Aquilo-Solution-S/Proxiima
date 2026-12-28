// The erase entry point takes (pool, platform scope, cold store, vectors, authorization, plan,
// surfaces, lifecycle) — every argument is a distinct authority the erase has to be handed, and
// bundling them into a struct would only move the arity to its constructor.

use crate::access::upload_keys::{
    CANONICAL_PREFIX, TRANSFER_PREFIX, other_upload_implies_key_sql, upload_implied_keys_sql,
};
use std::collections::BTreeMap;

use proxiima_core::owner_inverse::{
    EraseAuthorization, OwnerEraseCounts, OwnerEraseOutcome, OwnerEraseRefusal, OwnerEraseTarget,
    OwnerSurfaces, PersonContentCounts, StoredPersonContentOutcome,
};
use proxiima_core::spiice::{EraseLeg, HostStateEraseDisposition, KeyShape};
use proxiima_core::storage_ports::{
    HostStateEraseReceipt, HostStateEraseRequest, HostStateEraseScope, HostStateEraseSelection,
    HostStateFactCopyLocator,
};
use proxiima_core::{ColdObjectStore, GroupId, OwnerId, SourceId, StorageError};
use sqlx::{PgPool, Postgres, Transaction};

use crate::access::fences::{
    lock_owner_fence_for_erase_tx, lock_owner_fence_shared_for_erase_tx,
    lock_source_fence_exclusive_tx,
};
use crate::access::owner_columns::lock_group_membership_tx;
use crate::error::{map_err, with_bounded_retry};
use crate::sidecars::int_to_u64;
use crate::verbs::forget::{ColdPurgeEntry, ColdPurgePlan};
use proxiima_core::{PgIdent, SqlText};

type Tx<'a> = Transaction<'a, Postgres>;

/// Which rows an erase selects, `Proxiima.ErasureExport.BulkScope`.
#[derive(Debug, Clone, Copy)]
enum SelectionScope<'a> {
    /// Every row of the owner, and the owner-level rows that make it a
    /// member, a grantee and an attributed publisher.
    Owner,
    /// The rows of one source.
    Source(&'a SourceId),
    /// Every memory and goal of the owner and the files those memories cite,
    /// and nothing that keeps the owner: no owner-level leg, and no upload no
    /// erased memory cites.
    Content,
}

/// The owner-level rows an erase may reach beyond its selected memories,
/// goals and files, `Proxiima.ErasureExport.PersonRow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OwnerLevel {
    /// The owner's group memberships and its parent edge.
    Membership,
    /// Delegations issued to or by the owner, and its access to goals.
    Grant,
    /// The owner's source cursors.
    OwnerSettings,
    /// The original attribution of the owner's Facts that other owners hold.
    CopyProvenanceElsewhere,
    /// The originals of the sentences the owner said, also where a group
    /// holds the decision.
    SentenceOriginal,
}

impl<'a> SelectionScope<'a> {
    /// Whether this scope's erase deletes the owner-level rows `level` names.
    /// A source erase reaches the cursors and copies of its source; a content
    /// erase reaches the originals of the owner's sentences alone, so its owner
    /// stays a member, a grantee and an attributed publisher
    /// (`Proxiima.ErasureExport.PersonalErase.erases`).
    const fn reaches(self, level: OwnerLevel) -> bool {
        match (self, level) {
            (Self::Owner, _)
            | (Self::Source(_), OwnerLevel::OwnerSettings | OwnerLevel::CopyProvenanceElsewhere)
            | (Self::Content, OwnerLevel::SentenceOriginal) => true,
            (
                Self::Source(_),
                OwnerLevel::Membership | OwnerLevel::Grant | OwnerLevel::SentenceOriginal,
            )
            | (
                Self::Content,
                OwnerLevel::Membership
                | OwnerLevel::Grant
                | OwnerLevel::OwnerSettings
                | OwnerLevel::CopyProvenanceElsewhere,
            ) => false,
        }
    }

    /// Whether the erase takes every memory and goal of the owner under its
    /// exclusive fence, as opposed to one source of it.
    const fn whole_owner(self) -> bool {
        match self {
            Self::Owner | Self::Content => true,
            Self::Source(_) => false,
        }
    }

    /// The source bind every scope-narrowed statement carries. A whole-owner
    /// erase binds `NULL`, which the `$n IS NULL` arm of each predicate admits
    /// unconditionally, so one statement serves both scopes instead of a
    /// matched pair that differs by a single `AND`.
    ///
    /// Safe for the source scope too: a non-NULL bind compares with `=`, which
    /// is false for a NULL `source_id`, so unsourced rows stay out of a source
    /// erase exactly as the paired statements had them.
    fn source_bind(self) -> Option<&'a str> {
        match self {
            Self::Owner | Self::Content => None,
            Self::Source(source_id) => Some(source_id.as_str()),
        }
    }
}

/// Begin a bulk-erase transaction.
///
/// A full-owner erase DELETEs across every owner-scoped table and can
/// legitimately run longer than the pool's request-serving
/// `statement_timeout`; `SET LOCAL` scopes that override to this transaction
/// alone. `SET CONSTRAINTS ALL DEFERRED` moves any DEFERRABLE constraint
/// check to commit; a constraint declared NOT DEFERRABLE is unaffected and
/// still checked per statement, which is why the delete order below is
/// load-bearing rather than incidental.
async fn begin_bulk_erase_tx(
    pool: &PgPool,
    platform: &crate::PgPlatformScope,
) -> Result<Tx<'static>, StorageError> {
    let mut tx = crate::platform_scope::begin_platform_transaction(pool, platform).await?;
    // Bound the first lock wait: the long-work statement_timeout override
    // below is for the erase body and must not turn a queued erase into an
    // unbounded wait for its owner's fence. 55P03 is a retryable lock
    // conflict, so the outer erase retries the whole tx.
    crate::platform_scope::set_local_lock_timeout(tx.as_mut(), platform.fence_lock_timeout())
        .await?;
    // `Proxiima.ErasureExport.compatibleFence`.
    sqlx::query("LOCK TABLE proxiima_core.export_erase_fence IN ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await
        .map_err(map_err)?;
    // `Proxiima.SchemaEvolution.eraseFenceOrder`. Wait under the transaction's lock timeout.
    crate::access::fences::lock_evolution_tables_tx(&mut tx).await?;
    sqlx::query("SET LOCAL statement_timeout = 0")
        .execute(&mut *tx)
        .await
        .map_err(map_err)?;
    sqlx::query("SET CONSTRAINTS ALL DEFERRED")
        .execute(&mut *tx)
        .await
        .map_err(map_err)?;
    Ok(tx)
}

/// What one attempt of the erase transaction produced: the committed receipt,
/// and the object debt the post-commit drain still owes.
///
/// Separated from the entry points because the retry boundary is exactly the
/// transaction. Provider work is NOT re-run: destroying an object twice is
/// safe, but re-running a committed erase is not a thing that can be asked
/// for, so the drain stays outside the loop.
enum EraseAttempt {
    Completed(ColdPurgePlan, OwnerEraseOutcome),
    Refused(OwnerEraseOutcome),
}

/// Run one erase transaction, retrying the WHOLE transaction on a transient
/// conflict.
///
/// The erase now takes object-key fences before its row deletes while an
/// upload abort or a stage takes its row lock first, so the two orders cross
/// and `40P01` is a normal outcome rather than a fault. `with_bounded_retry`
/// is the only correct answer to it: roll back, open a fresh transaction, and
/// try again — which is safe here precisely because the closure opens its own
/// transaction, so a deadlocked attempt leaves nothing behind.
async fn erase_with_retry<'a, F, Fut>(
    pool: &'a PgPool,
    platform: &crate::PgPlatformScope,
    cold: &dyn ColdObjectStore,
    attempt: F,
) -> Result<OwnerEraseOutcome, StorageError>
where
    F: Fn(&'a PgPool) -> Fut,
    Fut: std::future::Future<Output = Result<EraseAttempt, StorageError>>,
{
    match with_bounded_retry(|| attempt(pool)).await? {
        EraseAttempt::Refused(outcome) => Ok(outcome),
        EraseAttempt::Completed(cold_purge, outcome) => {
            Ok(finalize_cold_purge(pool, platform, cold, &cold_purge, outcome).await)
        }
    }
}

/// What one erase takes: whose rows, which refusal answers a live owner, and how the statements
/// are narrowed. The four scopes of the port are these two shapes.
#[derive(Debug, Clone)]
pub(crate) struct ErasePlan<'a> {
    owner: OwnerId,
    refusal: OwnerEraseRefusal,
    selection: SelectionScope<'a>,
}

impl<'a> ErasePlan<'a> {
    /// Every row of `owner`, which must be abandoned.
    pub(crate) fn owner(owner: OwnerId) -> Self {
        Self {
            owner,
            refusal: OwnerEraseRefusal::OwnerNotAbandoned,
            selection: SelectionScope::Owner,
        }
    }

    /// The rows of `source_id` under the owner `auth` is sealed for, which must be gone.
    pub(crate) fn source_scope(auth: &EraseAuthorization, source_id: &'a SourceId) -> Self {
        Self {
            owner: auth.audit().owner(),
            refusal: OwnerEraseRefusal::SourceScopeOwnerStillLive,
            selection: SelectionScope::Source(source_id),
        }
    }

    /// Every memory, goal and file of the person `owner`, who stays. An id
    /// with members is a group, never a person.
    pub(crate) fn content(owner: OwnerId) -> Self {
        Self {
            owner,
            refusal: OwnerEraseRefusal::NotAPerson,
            selection: SelectionScope::Content,
        }
    }
}

/// Whether the erase `target` names marks its owner removed: a whole
/// personal erase does, a content erase keeps the person.
/// `Proxiima.ErasureExport.PersonalErase.takes`,
/// `Proxiima.ErasureExport.only_a_removal_marks_the_person_removed`.
const fn marks_removed(target: &OwnerEraseTarget) -> bool {
    match target {
        OwnerEraseTarget::PersonalOwner { .. } => true,
        OwnerEraseTarget::PersonalOwnerContent { .. }
        | OwnerEraseTarget::GroupOwner { .. }
        | OwnerEraseTarget::GroupSourceScope { .. }
        | OwnerEraseTarget::PersonalSourceScope { .. } => false,
    }
}

#[allow(clippy::too_many_arguments)] // each erase names its store's pools, object store and vectors
pub(crate) async fn erase_with_lifecycle(
    pool: &PgPool,
    platform: &crate::PgPlatformScope,
    cold: &dyn ColdObjectStore,
    vectors: &crate::vector_index::StoreVectors,
    auth: &EraseAuthorization,
    plan: ErasePlan<'_>,
    surfaces: &OwnerSurfaces,
    lifecycle: Option<crate::RegisteredHostStateLifecycle>,
    heads: crate::ports::goal_heads::PgGoalHeadRegistration,
) -> Result<OwnerEraseOutcome, StorageError> {
    const MAX_INTENT_INVALIDATION_ROUNDS: usize = 16;

    let ErasePlan {
        owner,
        refusal,
        selection,
    } = plan;
    validate_lifecycle_dispatch(surfaces, lifecycle.as_ref())?;
    erase_with_retry(pool, platform, cold, |pool| {
        let lifecycle = lifecycle.clone();
        let heads = heads.clone();
        let refusal = refusal.clone();
        async move {
            for _ in 0..MAX_INTENT_INVALIDATION_ROUNDS {
                let mut tx = begin_bulk_erase_tx(pool, platform).await?;
                fence_erased_owner(&mut tx, owner, selection).await?;
                if let Some(reason) =
                    erase_precondition(&mut tx, auth, owner, refusal.clone()).await?
                {
                    return Ok(EraseAttempt::Refused(refused(auth, reason)));
                }
                if let Some(reason) = stale_content_decision(&mut tx, auth, owner).await? {
                    return Ok(EraseAttempt::Refused(refused(auth, reason)));
                }
                let selected = erase_selected(
                    &mut tx,
                    owner,
                    selection,
                    surfaces,
                    lifecycle.as_ref(),
                    &heads,
                    vectors,
                )
                .await;
                let (cold_purge, settled_entities) = match selected {
                    Ok(selected) => selected,
                    Err(crate::vector_index::SettleDebtError::InFlightIntents(intents)) => {
                        drop(tx);
                        crate::vector_index::invalidate_publish_intents(pool, platform, &intents)
                            .await?;
                        continue;
                    }
                    Err(crate::vector_index::SettleDebtError::Storage(error)) => return Err(error),
                };
                // `Proxiima.ErasureExport.completionOrder`.
                let outcome = match complete(
                    auth,
                    &mut tx,
                    &cold_purge,
                    vectors,
                    owner,
                    selection,
                    &settled_entities,
                )
                .await
                {
                    Ok(outcome) => outcome,
                    Err(crate::vector_index::SettleDebtError::InFlightIntents(intents)) => {
                        drop(tx);
                        crate::vector_index::invalidate_publish_intents(pool, platform, &intents)
                            .await?;
                        continue;
                    }
                    Err(crate::vector_index::SettleDebtError::Storage(error)) => return Err(error),
                };
                // Last, so nothing the erase does after it meets the mark.
                if marks_removed(auth.audit().target()) {
                    mark_removed(&mut tx, owner).await?;
                }
                tx.commit().await.map_err(map_err)?;
                return Ok(EraseAttempt::Completed(cold_purge, outcome));
            }
            Err(StorageError::Retryable(
                "erase retried too many times while invalidating concurrent vector publish intents"
                    .into(),
            ))
        }
    })
    .await
}

/// Mark a whole erased person removed, under the exclusive owner fence the
/// erase holds, so every later registration of that owner is refused.
/// `Proxiima.ErasureExport.removedOwnerOrder`.
async fn mark_removed(tx: &mut Tx<'_>, owner: OwnerId) -> Result<(), StorageError> {
    sqlx::query(
        "INSERT INTO proxiima_core.removed_owners (owner_id)
         VALUES ($1)
         ON CONFLICT (owner_id) DO NOTHING",
    )
    .bind(owner.into_inner())
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    Ok(())
}

/// The receipt, read off the per-transaction count table and the debt the
/// transaction just enqueued. One place, so the four scopes cannot drift.
async fn complete(
    auth: &EraseAuthorization,
    tx: &mut Tx<'_>,
    cold_purge: &ColdPurgePlan,
    vectors: &crate::vector_index::StoreVectors,
    owner: OwnerId,
    scope: SelectionScope<'_>,
    settled_entities: &[uuid::Uuid],
) -> Result<OwnerEraseOutcome, crate::vector_index::SettleDebtError> {
    // The erase is done only once the index deleted the vectors (#519).
    match scope {
        SelectionScope::Owner | SelectionScope::Content => {
            crate::vector_index::settle_owner_debt(
                tx.as_mut(),
                vectors,
                owner,
                settled_entities,
                crate::vector_index::OwnerUnsentScope::SelectedTempTables,
            )
            .await?;
        }
        SelectionScope::Source(_) => {
            crate::vector_index::settle_entity_debt(tx.as_mut(), vectors, settled_entities).await?;
        }
    }
    let (host_state_deleted, host_state_scrubbed) = final_host_state_counts(tx).await?;
    Ok(OwnerEraseOutcome::Completed {
        operation_id: auth.audit().operation_id(),
        counts: final_counts(tx).await?,
        host_state_deleted,
        host_state_scrubbed,
        cold_object_purge_pending: !cold_purge.is_empty(),
    })
}

// `Proxiima.ErasureExport.completionOrder`.
async fn finalize_cold_purge(
    pool: &PgPool,
    platform: &crate::PgPlatformScope,
    cold: &dyn ColdObjectStore,
    plan: &ColdPurgePlan,
    outcome: OwnerEraseOutcome,
) -> OwnerEraseOutcome {
    let purge =
        super::forget::purge_cold_objects_after_commit_with_platform(pool, platform, cold, plan)
            .await;
    let OwnerEraseOutcome::Completed {
        operation_id,
        counts,
        host_state_deleted,
        host_state_scrubbed,
        ..
    } = outcome
    else {
        return outcome;
    };
    OwnerEraseOutcome::Completed {
        operation_id,
        counts,
        host_state_deleted,
        host_state_scrubbed,
        cold_object_purge_pending: purge.pending,
    }
}

/// The erase precondition, decided by the registered kind of the target id
/// under the owner fence and the membership lock, never by the shape of the
/// caller's request. The membership lock is the id's tree lock, which every
/// registration of the id and every membership write on it takes, and the
/// erase holds it to its commit, so this one read decides the whole erase,
/// under the shared fence of a source-scope erase as under the exclusive
/// fence of a whole one (`Proxiima.SchemaEvolution.eraseFenceOrder`).
///
/// A user owner is erased only with the host drop proof the engine verified.
/// A personal target never erases a registered group. Any other owner (a
/// registered group, or an id never registered) is erased only once it has
/// no members; `still_live` names that refusal.
// `Proxiima.ErasureExport.admitOwnerErase`.
async fn erase_precondition(
    tx: &mut Tx<'_>,
    auth: &EraseAuthorization,
    owner: OwnerId,
    still_live: OwnerEraseRefusal,
) -> Result<Option<OwnerEraseRefusal>, StorageError> {
    let group_id = owner.as_group();
    lock_group_membership_tx(tx, group_id).await?;
    let kind: Option<String> =
        sqlx::query_scalar("SELECT kind::text FROM proxiima_core.owners WHERE owner_id = $1")
            .bind(owner.into_inner())
            .fetch_optional(&mut **tx)
            .await
            .map_err(map_err)?;
    let personal_target = match auth.audit().target() {
        OwnerEraseTarget::PersonalOwner { .. }
        | OwnerEraseTarget::PersonalSourceScope { .. }
        | OwnerEraseTarget::PersonalOwnerContent { .. } => true,
        OwnerEraseTarget::GroupOwner { .. } | OwnerEraseTarget::GroupSourceScope { .. } => false,
    };
    match kind.as_deref() {
        Some("personal") => {
            return Ok(
                (!auth.drop_proof_verified()).then_some(OwnerEraseRefusal::PersonalDropNotVerified)
            );
        }
        Some(_) if personal_target => return Ok(Some(OwnerEraseRefusal::NotAPerson)),
        _ => {}
    }
    if group_member_count(tx, group_id).await? > 0 {
        return Ok(Some(still_live));
    }
    Ok(None)
}

/// Shared SQL definitions for a person's own-space content
/// (`SelectionScope::Content`, `Proxiima.ErasureExport.PersonalErase.erases`)
/// and group-membership check: both `person_content_counts` and
/// `select_targets` / `group_member_count` derive their queries from these
/// macros so the counted set and the erased set cannot drift.
macro_rules! own_memories_from_sql {
    () => {
        "FROM proxiima_core.memory_including_forgotten WHERE owner_id = $1"
    };
}
macro_rules! own_goals_from_sql {
    () => {
        "FROM proxiima_core.goal WHERE owner_id = $1"
    };
}
macro_rules! own_cited_blobs_select_sql {
    () => {
        "SELECT DISTINCT blob_id FROM proxiima_core.memory_including_forgotten WHERE owner_id = $1 AND blob_id IS NOT NULL"
    };
}
macro_rules! group_member_count_sql {
    () => {
        "(SELECT count(*) FROM proxiima_core.group_memberships WHERE group_id = $1) \
         + (SELECT count(*) FROM proxiima_core.group_edges WHERE parent_group_id = $1)"
    };
}

/// A content erase's decision, checked under the exclusive owner fence the
/// erase holds to its commit, so nothing of the owner moves in or is written
/// between the check and the delete. The own space holds a memory or goal
/// written after the cutoff, or the store's count of owner moves is no longer
/// the one the decision read: either way the erase takes nothing. A version's
/// admission instant is the millisecond its id carries, and one admitted in
/// the cutoff's own millisecond counts as after it. Every other target
/// decided on nothing of the kind.
/// `Proxiima.ErasureExport.contentEraseVerdict`,
/// `Proxiima.ErasureExport.a_content_erase_takes_nothing_written_after_its_cutoff`,
/// `Proxiima.ErasureExport.a_content_erase_takes_no_series_moved_in_since_its_decision`.
async fn stale_content_decision(
    tx: &mut Tx<'_>,
    auth: &EraseAuthorization,
    owner: OwnerId,
) -> Result<Option<OwnerEraseRefusal>, StorageError> {
    let (cutoff, decided_moves) = match auth.audit().target() {
        OwnerEraseTarget::PersonalOwnerContent {
            cutoff,
            owner_moves,
            ..
        } => (*cutoff, *owner_moves),
        OwnerEraseTarget::PersonalOwner { .. }
        | OwnerEraseTarget::GroupOwner { .. }
        | OwnerEraseTarget::GroupSourceScope { .. }
        | OwnerEraseTarget::PersonalSourceScope { .. } => return Ok(None),
    };
    let written_after: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM proxiima_core.memory_including_forgotten
              WHERE owner_id = $1
                AND proxiima_core.memory_created_at(t)
                    >= date_trunc('milliseconds', $2::timestamptz)
         )
         OR EXISTS (
             SELECT 1 FROM proxiima_core.goal
              WHERE owner_id = $1
                AND proxiima_core.memory_created_at(t)
                    >= date_trunc('milliseconds', $2::timestamptz)
         )",
    )
    .bind(owner.into_inner())
    .bind(cutoff)
    .fetch_one(&mut **tx)
    .await
    .map_err(map_err)?;
    let moved = owner_moves(tx).await? != decided_moves;
    Ok(content_verdict(written_after, moved))
}

/// What a content erase answers, `Proxiima.ErasureExport.contentEraseVerdict`:
/// a write after the cutoff first, since the person came back, then a series
/// moved since the decision.
const fn content_verdict(written_after_cutoff: bool, moved: bool) -> Option<OwnerEraseRefusal> {
    match (written_after_cutoff, moved) {
        (true, true | false) => Some(OwnerEraseRefusal::WrittenAfterCutoff),
        (false, true) => Some(OwnerEraseRefusal::SeriesMovedSinceDecision),
        (false, false) => None,
    }
}

/// The store's count of memory series whose owner a committed transfer or
/// group move changed. Every change of a series head's owner adds to it as
/// its transaction commits, and a move into an owner holds that owner's fence
/// exclusively, so under the fence a content erase holds the count says
/// whether anything moved in since a decision read it. Read in platform scope;
/// no other caller sees the count.
pub(crate) async fn owner_moves(tx: &mut Tx<'_>) -> Result<u64, StorageError> {
    let moves: Option<i64> = sqlx::query_scalar("SELECT proxiima_core.memory_owner_moves()")
        .fetch_one(&mut **tx)
        .await
        .map_err(map_err)?;
    let moves = moves.ok_or_else(|| {
        StorageError::Internal("the owner move count is not visible to this transaction".into())
    })?;
    int_to_u64(moves, "memory_owner_moves")
}

/// Logical counts of a person's own-space content and the store's owner-move
/// count in one MVCC snapshot: every memory and Goal version owned by
/// `user_id` (forgotten versions included, of every kind and schema), the
/// distinct files those memories cite, the original sentences of decisions,
/// and `memory_owner_moves()`. Derived
/// from the same SQL definitions as `SelectionScope::Content`
/// (`Proxiima.ErasureExport.PersonalErase.erases`), never counting uncited
/// uploads or pending external purge debt. An owner this store has never held
/// answers zero counts; an id held as a group answers
/// [`StoredPersonContentOutcome::NotAPerson`].
pub(crate) async fn person_content_counts(
    tx: &mut Tx<'_>,
    user_id: proxiima_core::UserId,
) -> Result<StoredPersonContentOutcome, StorageError> {
    let owner_id = user_id.into_inner();
    let (kind, group_members, memory_rows, goal_rows, cited_files, sentences, moves): (
        Option<String>,
        i64,
        i64,
        i64,
        i64,
        i64,
        Option<i64>,
    ) = sqlx::query_as(concat!(
        "SELECT
             (SELECT kind::text FROM proxiima_core.owners WHERE owner_id = $1),
             (",
        group_member_count_sql!(),
        "),
             (SELECT count(*) ",
        own_memories_from_sql!(),
        "),
             (SELECT count(*) ",
        own_goals_from_sql!(),
        "),
             (SELECT count(*) FROM (",
        own_cited_blobs_select_sql!(),
        ") cited),
             (SELECT count(*) FROM proxiima_core.decision_sentence_original WHERE owner_id = $1),
             proxiima_core.memory_owner_moves()",
    ))
    .bind(owner_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(map_err)?;
    if matches!(kind.as_deref(), Some(k) if k != "personal")
        || (kind.is_none() && group_members > 0)
    {
        return Ok(StoredPersonContentOutcome::NotAPerson);
    }
    let memories = int_to_u64(memory_rows, "memory_including_forgotten")?
        .checked_add(int_to_u64(goal_rows, "goal")?)
        .ok_or_else(|| StorageError::Internal("person content memory count overflow".into()))?;
    let cited_files = int_to_u64(cited_files, "cited_files")?;
    let moves = moves.ok_or_else(|| {
        StorageError::Internal("the owner move count is not visible to this transaction".into())
    })?;
    let owner_moves = int_to_u64(moves, "memory_owner_moves")?;
    Ok(StoredPersonContentOutcome::Counts {
        counts: PersonContentCounts {
            memories,
            cited_files,
            sentences: int_to_u64(sentences, "decision_sentence_original")?,
        },
        owner_moves,
    })
}

async fn group_member_count(tx: &mut Tx<'_>, group_id: GroupId) -> Result<i64, StorageError> {
    sqlx::query_scalar(concat!("SELECT ", group_member_count_sql!()))
        .bind(group_id.into_inner())
        .fetch_one(&mut **tx)
        .await
        .map_err(map_err)
}

/// Which selection set a generated `ByKey` statement joins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyedSet {
    Memories,
    Goals,
    GoalHandles,
    Blobs,
}

impl KeyedSet {
    const fn table(self) -> &'static str {
        match self {
            Self::Memories => "selected_memories",
            Self::Goals => "selected_goals",
            Self::GoalHandles => "selected_goal_handles",
            Self::Blobs => "selected_blobs",
        }
    }

    const fn column(self) -> &'static str {
        match self {
            Self::Memories => "memory_id",
            Self::Goals => "goal_id",
            Self::GoalHandles => "handle",
            Self::Blobs => "blob_id",
        }
    }
}

/// Which selection set a keyed leg joins, from the key shape the spiice
/// declared.
///
/// The classification itself is [`EraseLeg`], resolved by the contract at
/// registry time and refused at freeze when it comes back
/// `Unreachable`. All that is left here is the mapping from a homed key to
/// the temp table this transaction filled for it.
const fn keyed_set(key: KeyShape) -> Option<(KeyedSet, &'static str)> {
    match key {
        KeyShape::MemoryT { column } => Some((KeyedSet::Memories, column)),
        KeyShape::GoalT { column } => Some((KeyedSet::Goals, column)),
        KeyShape::GoalHandle { column, .. } => Some((KeyedSet::GoalHandles, column)),
        KeyShape::BlobId { column } => Some((KeyedSet::Blobs, column)),
        // An entity `t` has two home tables and therefore two selection
        // sets; the erase fills one per home and can join neither
        // unambiguously. All four such surfaces are declared bespoke erase
        // legs, and a spiice that forgets the exemption gets
        // `UndeletableSurface` rather than this returning a guess.
        KeyShape::EntityT { .. } | KeyShape::OwnerId | KeyShape::Custom(_) => None,
    }
}

/// The key column of an owner-carrying surface a content erase reaches, and
/// the selected ids it matches: every shape keyed on a memory, a goal or a
/// file the erase selects. A surface keyed on the owner alone, or on a key
/// this crate cannot read, is owner-level state (retention, cursors, route
/// debt, a consent whose endpoints the erase deletes by [`delete_goal_links`])
/// and the owner it describes stays. Matched shape by shape, so a new shape is
/// a compile error here rather than a surface the erase silently skips.
const fn content_key(key: KeyShape) -> Option<(&'static str, &'static str)> {
    match key {
        KeyShape::MemoryT { column } => Some((column, "SELECT memory_id FROM selected_memories")),
        KeyShape::GoalT { column } => Some((column, "SELECT goal_id FROM selected_goals")),
        KeyShape::GoalHandle { column, .. } => {
            Some((column, "SELECT handle FROM selected_goal_handles"))
        }
        KeyShape::BlobId { column } => Some((column, "SELECT blob_id FROM selected_blobs")),
        KeyShape::EntityT { column } => Some((
            column,
            "SELECT memory_id FROM selected_memories UNION ALL SELECT goal_id FROM selected_goals",
        )),
        KeyShape::OwnerId | KeyShape::Custom(_) => None,
    }
}

/// The Goal publication consents and work bindings a content erase destroys:
/// every row naming one of its memories, memory series or Goal series, which
/// the deletes of those rows and heads would otherwise cascade away
/// uncounted. Deleted here, before them, and tallied into the counter each
/// surface declares. A consent or binding between endpoints the erase keeps
/// stays.
async fn delete_goal_links(tx: &mut Tx<'_>, surfaces: &OwnerSurfaces) -> Result<(), StorageError> {
    for (table, statement) in [
        (
            "proxiima_core.goal_memory_publication",
            "DELETE FROM proxiima_core.goal_memory_publication
              WHERE memory_t IN (SELECT memory_id FROM selected_memories)
                 OR goal_handle IN (SELECT handle FROM selected_goal_handles)",
        ),
        (
            "proxiima_core.goal_work_binding",
            "DELETE FROM proxiima_core.goal_work_binding
              WHERE memory_handle IN (SELECT handle FROM selected_memory_handles)
                 OR goal_handle IN (SELECT handle FROM selected_goal_handles)",
        ),
    ] {
        let rows = sqlx::query(statement)
            .execute(&mut **tx)
            .await
            .map_err(map_err)?
            .rows_affected();
        if let Some(counter) = surfaces
            .surface(table)
            .and_then(|surface| surface.counter.key())
        {
            record_count(tx, counter, rows).await?;
        }
    }
    Ok(())
}

/// Delete the originals of the owner's sentences, also where a group holds
/// the decision, and those of the decisions the erase takes, which the delete
/// of their sentences would otherwise cascade away uncounted. They are held in
/// the order of a turn that proves them (`Proxiima.Decisions.ProofLock`), so an
/// erase and a turn wait for each other and never cross.
async fn delete_sentence_originals(
    tx: &mut Tx<'_>,
    owner: OwnerId,
    scope: SelectionScope<'_>,
) -> Result<u64, StorageError> {
    Ok(sqlx::query(
        "WITH held AS (
             SELECT t, slot FROM proxiima_core.decision_sentence_original
              WHERE ($2 AND owner_id = $1) OR t IN (SELECT memory_id FROM selected_memories)
              ORDER BY t, slot FOR UPDATE
         )
         DELETE FROM proxiima_core.decision_sentence_original o
          USING held WHERE o.t = held.t AND o.slot = held.slot",
    )
    .bind(owner.into_inner())
    .bind(scope.reaches(OwnerLevel::SentenceOriginal))
    .execute(&mut **tx)
    .await
    .map_err(map_err)?
    .rows_affected())
}

/// Delete every surface the contract keys on one selection set, tallying
/// each into the counter it declares.
async fn delete_keyed_surfaces(
    tx: &mut Tx<'_>,
    surfaces: &OwnerSurfaces,
    set: KeyedSet,
) -> Result<u64, StorageError> {
    // Keyed sidecars deliberately use the sealed selection alone: the scope
    // fence, sorted handle/t locks, and exact owner/source revalidation above
    // prove that every selected key still belongs to this erase.  Their
    // declarations provide only the key column, so manufacturing a second
    // owner predicate here would either be impossible or silently assume a
    // column the sidecar contract does not promise.
    let mut total = 0;
    for surface in surfaces.surfaces() {
        let EraseLeg::Keyed(key) = surfaces.erase_leg(surface.table) else {
            continue;
        };
        let Some((declared, column)) = keyed_set(key) else {
            continue;
        };
        if declared != set {
            continue;
        }
        let rows =
            delete_fixed_by_selected(tx, surface.table, column, set.table(), set.column()).await?;
        if let Some(counter) = surface.counter.key() {
            record_count(tx, counter, rows).await?;
        }
        total += rows;
    }
    Ok(total)
}

/// Erase surfaces the contract says carry their own owner.
///
/// `Proxiima.Payloads.pinnedInverse`.
///
/// Source-scoped erase still asks the Memory which source a call belongs to,
/// deliberately without an owner predicate on that lookup: the row being
/// erased is already proven to be this owner's, and the Memory is only being
/// consulted for its `source_id`. A retained audit row can name a Memory that
/// has since transferred, so adding the source owner's predicate here would
/// make the row permanently undeletable by the actor who created it.
async fn delete_owned_surfaces(
    tx: &mut Tx<'_>,
    surfaces: &OwnerSurfaces,
    owner: OwnerId,
    scope: SelectionScope<'_>,
) -> Result<u64, StorageError> {
    let owner_id = owner.into_inner();
    let mut total = 0;
    for surface in surfaces.surfaces() {
        let EraseLeg::Owned {
            owner_column,
            source_scoped,
        } = surfaces.erase_leg(surface.table)
        else {
            continue;
        };
        let ident = PgIdent::table(surface.table)?;
        let owner_column = PgIdent::column(owner_column)?;
        let sql = match scope {
            SelectionScope::Owner => {
                let mut sql = SqlText::new("DELETE FROM ");
                sql.push_ident(&ident)
                    .push(" WHERE ")
                    .push_ident(&owner_column)
                    .push(" = $1");
                sql
            }
            SelectionScope::Content => match content_key(surface.key) {
                Some((column, selection)) => {
                    let key = PgIdent::column(column)?;
                    let mut sql = SqlText::new("DELETE FROM ");
                    sql.push_ident(&ident)
                        .push(" a WHERE a.")
                        .push_ident(&owner_column)
                        .push(" = $1 AND a.")
                        .push_ident(&key)
                        .push(" IN (")
                        .push(selection)
                        .push(")");
                    sql
                }
                None => continue,
            },
            SelectionScope::Source(_) => {
                let Some(column) = source_scoped else {
                    continue;
                };
                let key = PgIdent::column(column)?;
                let mut sql = SqlText::new("DELETE FROM ");
                sql.push_ident(&ident)
                    .push(" a\n                      WHERE a.")
                    .push_ident(&owner_column)
                    .push(
                        " = $1\n                        AND EXISTS (SELECT 1 FROM proxiima_core.memory_including_forgotten m\n                                     WHERE m.t = a.",
                    )
                    .push_ident(&key)
                    .push(" AND m.source_id = $2)");
                sql
            }
        };
        let mut query = sqlx::query(sql).bind(owner_id);
        if let SelectionScope::Source(source_id) = scope {
            query = query.bind(source_id.as_str());
        }
        let rows = query
            .execute(&mut **tx)
            .await
            .map_err(map_err)?
            .rows_affected();
        if let Some(counter) = surface.counter.key() {
            record_count(tx, counter, rows).await?;
        }
        total += rows;
    }
    Ok(total)
}

/// `proxiima_core.sketch` is keyed on a memory `t` OR a goal `t` — one
/// column, two home tables, which is also why it carries no foreign key.
/// No generated statement spans two selection sets, so this leg is named.
///
/// One join per selection set, not one `DELETE` with an `OR` of two `EXISTS`:
/// the `OR` cannot become a join, so it reads the whole table of every owner
/// to erase a few rows.
async fn delete_selected_sketches(tx: &mut Tx<'_>) -> Result<u64, StorageError> {
    let memories = delete_fixed_by_selected(
        tx,
        "proxiima_core.sketch",
        "t",
        KeyedSet::Memories.table(),
        KeyedSet::Memories.column(),
    )
    .await?;
    let goals = delete_fixed_by_selected(
        tx,
        "proxiima_core.sketch",
        "t",
        KeyedSet::Goals.table(),
        KeyedSet::Goals.column(),
    )
    .await?;
    Ok(memories.saturating_add(goals))
}

/// Remove the erased person's memberships and the erased group's parent edge.
///
/// Core membership state is outside the spiice surface contract; membership
/// triggers maintain the projection. Their tree and owner-kind locks come after
/// the owner fence, as in every holder of the owner's shared fence that reads
/// its authority or moves it.
async fn delete_membership(tx: &mut Tx<'_>, owner: OwnerId) -> Result<(), StorageError> {
    for delete in [
        "DELETE FROM proxiima_core.group_memberships WHERE member_user_id = $1",
        "DELETE FROM proxiima_core.group_edges WHERE child_group_id = $1",
    ] {
        sqlx::query(delete)
            .bind(owner.into_inner())
            .execute(&mut **tx)
            .await
            .map_err(map_err)?;
    }
    Ok(())
}

/// Erase the selection under the owner fence [`fence_erased_owner`] took,
/// returning its object debt and settled entities.
async fn erase_selected(
    tx: &mut Tx<'_>,
    owner: OwnerId,
    scope: SelectionScope<'_>,
    surfaces: &OwnerSurfaces,
    lifecycle: Option<&crate::RegisteredHostStateLifecycle>,
    heads: &crate::ports::goal_heads::PgGoalHeadRegistration,
    vectors: &crate::vector_index::StoreVectors,
) -> Result<(ColdPurgePlan, Vec<uuid::Uuid>), crate::vector_index::SettleDebtError> {
    if scope.reaches(OwnerLevel::Membership) {
        delete_membership(tx, owner).await?;
    }
    open_erase_bookkeeping(tx, surfaces, owner, scope).await?;
    let heads_before = erased_goal_heads(tx, heads).await?;
    let settled_entities = if matches!(vectors, crate::vector_index::StoreVectors::Remote(_)) {
        let entities = lock_selected_embedding_keys(tx, owner, scope).await?;
        let in_flight = match scope {
            SelectionScope::Owner | SelectionScope::Content => {
                crate::vector_index::find_in_flight_intents_for_owner(tx.as_mut(), owner, &entities)
                    .await?
            }
            SelectionScope::Source(_) => {
                crate::vector_index::find_in_flight_intents_for_entities(tx.as_mut(), &entities)
                    .await?
            }
        };
        if !in_flight.is_empty() {
            return Err(crate::vector_index::SettleDebtError::InFlightIntents(
                in_flight,
            ));
        }
        entities
    } else {
        Vec::new()
    };
    invoke_host_lifecycle_erase(tx, surfaces, owner, scope, lifecycle).await?;
    let (origins_revoked, publications_revoked) =
        revoke_original_publications(tx, owner, scope).await?;
    record_count(tx, "publication_origins", origins_revoked).await?;
    record_count(tx, "publications", publications_revoked).await?;

    let delegated_authority_grants = delete_delegated_authority_grants(tx, owner, scope).await?;
    record_count(tx, "delegated_authority_grants", delegated_authority_grants).await?;

    delete_goal_access_for_subject(tx, owner, scope).await?;

    let source_cursors = delete_source_cursors(tx, owner, scope).await?;
    record_count(tx, "source_cursors", source_cursors).await?;

    let sentences: Vec<uuid::Uuid> = sqlx::query_scalar(
        "SELECT slot FROM proxiima_core.decision_sentence
          WHERE t IN (SELECT memory_id FROM selected_memories)",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(map_err)?;
    let sentence_originals = delete_sentence_originals(tx, owner, scope).await?;
    record_count(tx, "decision_sentence_originals", sentence_originals).await?;
    delete_keyed_surfaces(tx, surfaces, KeyedSet::Memories).await?;
    delete_keyed_surfaces(tx, surfaces, KeyedSet::Goals).await?;
    delete_keyed_surfaces(tx, surfaces, KeyedSet::GoalHandles).await?;

    let sketches = delete_selected_sketches(tx).await?;
    record_count(tx, "sketches", sketches).await?;

    // In the order of a publication, which locks its job before its head.
    let embedding_jobs = delete_embeddings(tx, "proxiima_core.embedding_jobs").await?;
    let embedding_heads = delete_embeddings(tx, "proxiima_core.embedding_heads").await?;
    let embeddings = delete_embeddings(tx, "proxiima_core.embeddings").await?;
    record_count(tx, "embeddings", embeddings.saturating_add(embedding_heads)).await?;

    if let SelectionScope::Content = scope {
        delete_goal_links(tx, surfaces).await?;
    }
    delete_owned_surfaces(tx, surfaces, owner, scope).await?;

    let content_ids = selected_content_ids(tx, owner, scope).await?;
    let memories = delete_selected_memories(tx, owner, scope).await?;
    // An erase by source can leave a decision that lists an erased sentence.
    super::decision_sentences::write_search_text(tx.as_mut(), owner.into_inner(), &sentences)
        .await?;
    // `Proxiima.ErasureExport.contentCollectionOrder`.
    super::content::gc_unreferenced_content_batch(tx, &content_ids).await?;
    // The three deletes above and the Goal delete below repeat the
    // owner/source predicate as a backstop. Under the scope fence that
    // predicate cannot exclude anything the selection holds, so a short count
    // means the backstop fired and rows were left behind. Say so instead of
    // reporting a smaller erase as a complete one — this receipt is what a
    // compliance answer is built from.
    assert_selection_fully_deleted(tx, Selection::Memories, memories).await?;
    record_count(tx, "memories", memories).await?;
    let goals = delete_selected_goals(tx, owner).await?;
    assert_selection_fully_deleted(tx, Selection::Goals, goals).await?;
    record_count(tx, "goals", goals).await?;
    // A reconcile queues a head while it holds the row, so the deletes above
    // waited for it: what it queued stands here, and nothing queues one again.
    let queued_meanwhile = delete_embeddings(tx, "proxiima_core.embedding_jobs").await?;
    record_count(
        tx,
        "embedding_jobs",
        embedding_jobs.saturating_add(queued_meanwhile),
    )
    .await?;
    let blobs = delete_blobs(tx, owner, scope, surfaces).await?;
    record_count(tx, "blob_uploads", blobs.uploads).await?;
    record_count(tx, "blobs", blobs.blobs).await?;
    sync_selected_heads(tx, owner.into_inner()).await?;
    if let Some(before) = heads_before {
        // `Proxiima.Goals.headPortCalled`: the heads the erase moved back
        // or removed, after the repair and before the commit.
        let after =
            crate::ports::goal_heads::GoalHeadSnapshot::read(tx.as_mut(), &before.series()).await?;
        let moves =
            before.moves_to(&after, proxiima_core::storage_ports::GoalHeadCause::Erasure)?;
        heads.record(tx, moves).await?;
    }
    let mut entries = blobs.cold_purge.entries().to_vec();
    entries.sort_unstable_by(|a, b| a.object_key.cmp(&b.object_key));
    entries.dedup_by(|a, b| a.object_key == b.object_key);
    Ok((ColdPurgePlan::from_entries(entries), settled_entities))
}

fn validate_lifecycle_dispatch(
    surfaces: &OwnerSurfaces,
    lifecycle: Option<&crate::RegisteredHostStateLifecycle>,
) -> Result<(), StorageError> {
    use std::collections::BTreeSet;

    let expected = surfaces
        .host_lifecycle_surfaces()
        .iter()
        .map(|policy| policy.table)
        .collect::<BTreeSet<_>>();
    let Some(lifecycle) = lifecycle else {
        return if expected.is_empty() {
            Ok(())
        } else {
            Err(StorageError::Internal(
                "managed host lifecycle surface has no registered callback; refusing erase".into(),
            ))
        };
    };
    let declared = lifecycle
        .descriptor
        .tables()
        .iter()
        .copied()
        .collect::<BTreeSet<_>>();
    if expected.is_empty()
        || lifecycle.descriptor.tables().len() != declared.len()
        || declared != expected
    {
        return Err(StorageError::Internal(
            "registered host lifecycle descriptor does not exactly match the erase surfaces".into(),
        ));
    }
    Ok(())
}

async fn invoke_host_lifecycle_erase(
    tx: &mut Tx<'_>,
    surfaces: &OwnerSurfaces,
    owner: OwnerId,
    scope: SelectionScope<'_>,
    lifecycle: Option<&crate::RegisteredHostStateLifecycle>,
) -> Result<(), StorageError> {
    validate_lifecycle_dispatch(surfaces, lifecycle)?;
    let Some(lifecycle) = lifecycle else {
        return Ok(());
    };
    let selected_fact_ids = sqlx::query_scalar::<_, uuid::Uuid>(
        "SELECT memory_id FROM selected_memories WHERE kind = 'fact' ORDER BY memory_id",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(map_err)?
    .into_iter()
    .map(proxiima_core::MemoryId::new)
    .collect();
    let owner_id = owner.into_inner();
    // A content erase takes the person's Facts, not the person: the host
    // state its exact Facts carry, and no copy another owner holds.
    let original_copies = if scope.reaches(OwnerLevel::CopyProvenanceElsewhere) {
        sqlx::query_as::<_, (uuid::Uuid, uuid::Uuid)>(
            "SELECT origin.original_owner_id, origin.t
               FROM proxiima_core.publication_origin origin
              WHERE EXISTS (
                        SELECT 1 FROM selected_memories sm
                         WHERE sm.kind = 'fact' AND sm.memory_id = origin.t
                    )
                 OR (origin.original_owner_id = $1
                     AND ($2::text IS NULL OR origin.source_id = $2))
              ORDER BY origin.original_owner_id, origin.t",
        )
        .bind(owner_id)
        .bind(scope.source_bind())
        .fetch_all(&mut **tx)
        .await
        .map_err(map_err)?
        .into_iter()
        .map(|(owner_id, t)| HostStateFactCopyLocator {
            original_owner: OwnerId::new(owner_id),
            fact_id: proxiima_core::MemoryId::new(t),
        })
        .collect()
    } else {
        Vec::new()
    };
    let selection = HostStateEraseSelection::new(selected_fact_ids, original_copies);
    let request_scope = match scope {
        SelectionScope::Owner => HostStateEraseScope::WholeOwner,
        SelectionScope::Source(source) => HostStateEraseScope::Source((*source).clone()),
        SelectionScope::Content => HostStateEraseScope::ExactFacts,
    };
    let expected_tables = surfaces
        .host_lifecycle_surfaces()
        .iter()
        .map(|policy| policy.table)
        .collect::<Vec<_>>();
    let request = HostStateEraseRequest::new(
        lifecycle.descriptor.participant_id(),
        owner,
        request_scope.clone(),
        selection.clone(),
        expected_tables,
    );
    let receipt = lifecycle.port.erase(tx, request).await?;
    validate_erase_receipt(
        tx,
        surfaces,
        owner,
        &request_scope,
        &selection,
        lifecycle,
        receipt,
        true,
    )
    .await
}

/// Exact physical Fact inverse used by the already-authorized hard erase.
/// This path carries no original-owner selector and does not aggregate its
/// callback counts into owner-scope bookkeeping.
pub(crate) async fn invoke_host_lifecycle_exact_erase(
    tx: &mut Tx<'_>,
    context: &crate::PgHostStateEraseContext,
    owner: OwnerId,
    physical_facts: &[uuid::Uuid],
) -> Result<(), StorageError> {
    validate_lifecycle_dispatch(&context.surfaces, context.lifecycle.as_ref())?;
    let Some(lifecycle) = context.lifecycle.as_ref() else {
        return Ok(());
    };
    let selection = HostStateEraseSelection::new(
        physical_facts
            .iter()
            .copied()
            .map(proxiima_core::MemoryId::new)
            .collect(),
        Vec::new(),
    );
    let scope = HostStateEraseScope::ExactFacts;
    let expected_tables = context
        .surfaces
        .host_lifecycle_surfaces()
        .iter()
        .map(|policy| policy.table)
        .collect();
    let request = HostStateEraseRequest::new(
        lifecycle.descriptor.participant_id(),
        owner,
        scope.clone(),
        selection.clone(),
        expected_tables,
    );
    let receipt = lifecycle.port.erase(tx, request).await?;
    validate_erase_receipt(
        tx,
        &context.surfaces,
        owner,
        &scope,
        &selection,
        lifecycle,
        receipt,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)] // compare one receipt against its complete frozen transaction context
async fn validate_erase_receipt(
    tx: &mut Tx<'_>,
    surfaces: &OwnerSurfaces,
    owner: OwnerId,
    scope: &HostStateEraseScope,
    selection: &HostStateEraseSelection,
    lifecycle: &crate::RegisteredHostStateLifecycle,
    receipt: HostStateEraseReceipt,
    aggregate_counters: bool,
) -> Result<(), StorageError> {
    use std::collections::{BTreeMap as Map, BTreeSet};

    // The receipt names this participant, owner, scope and selection, lists each
    // table once and reports zero counts for retained tables. Counts fit bigint.
    if receipt.participant != lifecycle.descriptor.participant_id()
        || receipt.owner != owner
        || &receipt.scope != scope
        || HostStateEraseSelection::new(
            receipt.selection.physical_facts().to_vec(),
            receipt.selection.original_copies().to_vec(),
        ) != *selection
    {
        return Err(StorageError::Internal(
            "host lifecycle erase receipt has a foreign participant, owner, or scope".into(),
        ));
    }
    let expected = surfaces
        .host_lifecycle_surfaces()
        .iter()
        .map(|policy| policy.table)
        .collect::<BTreeSet<_>>();
    let mut counts = Map::new();
    for count in receipt.counts {
        if counts.insert(count.table, count).is_some() {
            return Err(StorageError::Internal(
                "host lifecycle erase receipt contains a duplicate table".into(),
            ));
        }
    }
    let actual = counts.keys().copied().collect::<BTreeSet<_>>();
    if actual != expected {
        return Err(StorageError::Internal(
            "host lifecycle erase receipt does not contain the exact declared table set".into(),
        ));
    }
    for policy in surfaces.host_lifecycle_surfaces() {
        let count = counts.get(&policy.table).ok_or_else(|| {
            StorageError::Internal(format!(
                "host lifecycle erase receipt is missing {}",
                policy.table.as_str()
            ))
        })?;
        let disposition = match scope {
            HostStateEraseScope::WholeOwner => policy.whole_owner_erase,
            HostStateEraseScope::Source(_) => policy.source_erase,
            HostStateEraseScope::ExactFacts => policy.exact_fact_erase,
        };
        if disposition == HostStateEraseDisposition::Retain
            && (count.deleted != 0 || count.scrubbed != 0)
        {
            return Err(StorageError::Internal(format!(
                "retained host lifecycle table {} reported deletion or scrubbing",
                policy.table.as_str()
            )));
        }
        let deleted = i64::try_from(count.deleted).map_err(|_| {
            StorageError::Internal("host lifecycle deleted count exceeds PostgreSQL bigint".into())
        })?;
        let scrubbed = i64::try_from(count.scrubbed).map_err(|_| {
            StorageError::Internal("host lifecycle scrubbed count exceeds PostgreSQL bigint".into())
        })?;
        if aggregate_counters && let Some(counter) = policy.counter.key() {
            record_count(tx, counter, count.deleted).await?;
        }
        if !aggregate_counters {
            continue;
        }
        let changed = sqlx::query(
            "UPDATE host_state_erase_counts
                SET deleted = $2, scrubbed = $3
              WHERE table_name = $1",
        )
        .bind(policy.table.as_str())
        .bind(deleted)
        .bind(scrubbed)
        .execute(&mut **tx)
        .await;
        let changed = changed.map_err(map_err)?;
        if changed.rows_affected() != 1 {
            return Err(StorageError::Internal(format!(
                "host lifecycle erase count table is missing {}",
                policy.table.as_str()
            )));
        }
    }
    Ok(())
}

/// The erase's first locks on the Owner: its route revision lock, then its
/// owner fence. Everything else the erase takes on the Owner comes after: the
/// membership and owner-kind locks of [`erase_precondition`] and of the
/// membership deletes, as every holder of the Owner's shared fence takes
/// them, so an erase never holds one of them while it waits for the fence.
/// `Proxiima.SchemaEvolution.eraseFenceOrder`.
async fn fence_erased_owner(
    tx: &mut Tx<'_>,
    owner: OwnerId,
    scope: SelectionScope<'_>,
) -> Result<(), StorageError> {
    // The Owner's route revision lock, shared, comes before the owner fence,
    // as in every other transaction that deletes the Owner's embedding jobs,
    // heads or vectors: a purge batch takes it exclusively before the fence,
    // its job rows and the embedding keys, so the erase waits for a running
    // batch while it holds nothing the batch needs. Without it a source-scoped
    // erase, whose owner fence is only shared, takes embedding keys and then
    // waits on a job row the batch holds while the batch waits on those keys.
    crate::verbs::fact_embeddings::hold_route_revision_tx(tx.as_mut(), &owner).await?;
    // The owner fence protects
    // original-publication provenance against checked host UoWs through
    // commit: a check holds the shared fence of the origin's original owner.
    // The scope fence keeps the core selection exact
    // while preserving different-source concurrency for direct storage
    // admissions that do not carry host lifecycle state, and no other
    // owner's write waits.
    //
    // Selecting first and revalidating afterwards was the earlier shape, and
    // it could not make progress under load. The window between the selection
    // and the fence is a full scan of the owner, so on a busy owner some
    // writer had almost always crossed it; every attempt paid two scans to
    // discover that and handed the caller back a `Retryable` it could only
    // answer by starting over.
    match scope {
        SelectionScope::Owner | SelectionScope::Content => {
            lock_owner_fence_for_erase_tx(tx, &owner).await?;
        }
        SelectionScope::Source(source_id) => {
            lock_owner_fence_shared_for_erase_tx(tx, &owner).await?;
            lock_source_fence_exclusive_tx(tx, &owner, source_id.as_str()).await?;
        }
    }
    Ok(())
}

/// Build the selection sets and open the per-transaction count table the
/// deletions below tally into, seeded with a zero for every counter the
/// frozen contracts declare.
///
/// The seeding is what makes the receipt COMPLETE rather than merely
/// correct: a declared counter whose leg deleted nothing is present at zero,
/// so a host reading the receipt can tell "the erase counted none" from "the
/// erase does not count this". A count nothing declares cannot appear, and a
/// declared counter cannot be missing — a property no fixed struct
/// definition can hold.
///
/// Core keeps no erase journal: the erase is one transaction, a crash rolls
/// it back whole, and what the host owes its users is the host's record to
/// keep.
// `Proxiima.ErasureExport.bulkInverse`.
async fn open_erase_bookkeeping(
    tx: &mut Tx<'_>,
    surfaces: &OwnerSurfaces,
    owner: OwnerId,
    scope: SelectionScope<'_>,
) -> Result<(), StorageError> {
    // After the fence, as a writer takes them, and before anything remote.
    crate::holder_cap::hold_for_erase(tx.as_mut(), &owner).await?;
    create_selected_sets(tx, owner, scope).await?;
    match scope {
        // The exclusive owner fence excludes every holder of a handle, version
        // or origin lock on this owner's rows, and the witness triggers take
        // nothing more on top of it. The origin check of a Fact transferred
        // away holds the original owner's fence, so it is excluded too. Only
        // a check that cannot see this owner's row needs a lock of its own.
        SelectionScope::Owner | SelectionScope::Content => {
            lock_received_published_facts(tx, owner, scope).await?;
        }
        // The owner fence is only shared here, so each selected row is locked.
        SelectionScope::Source(_) => {
            lock_selected_memory_handles(tx).await?;
            lock_selected_lifecycle_targets(tx).await?;
            lock_selected_publication_origins(tx, owner, scope).await?;
        }
    }
    lock_selected_object_keys(tx, owner, scope).await?;
    capture_selected_handles(tx).await?;
    sqlx::query("CREATE TEMP TABLE erase_counts(name text PRIMARY KEY, count bigint NOT NULL) ON COMMIT DROP")
        .execute(&mut **tx)
        .await
        .map_err(map_err)?;
    for counter in surfaces.counters() {
        record_count(tx, counter, 0).await?;
    }
    sqlx::query(
        "CREATE TEMP TABLE host_state_erase_counts(
             table_name text PRIMARY KEY,
             deleted bigint NOT NULL,
             scrubbed bigint NOT NULL
         ) ON COMMIT DROP",
    )
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    for policy in surfaces.host_lifecycle_surfaces() {
        sqlx::query(
            "INSERT INTO host_state_erase_counts(table_name, deleted, scrubbed)
             VALUES ($1, 0, 0)",
        )
        .bind(policy.table.as_str())
        .execute(&mut **tx)
        .await
        .map_err(map_err)?;
    }
    Ok(())
}

/// The `t` of every publication record an erase reaches: the physical Facts
/// it selected, and, when the bound flag says the scope reaches them, the
/// records whose immutable original owner (and source, when narrowed) is the
/// erased one. Bound `$1` = owner, `$2` = source or NULL, the named
/// placeholder = [`OwnerLevel::CopyProvenanceElsewhere`] reached.
///
/// A `t IN (..)` over the union, not an `OR` of two conditions per row: the
/// `OR` cannot become a join and reads the whole outbox of every owner.
// `Proxiima.ErasureExport.scopeCopySelectors`.
macro_rules! selected_origin_ts_sql {
    ($copies:literal) => {
        concat!(
            "SELECT sm.memory_id FROM selected_memories sm WHERE sm.kind = 'fact'
         UNION ALL
         SELECT o.t FROM proxiima_core.publication_origin o
          WHERE ",
            $copies,
            " AND o.original_owner_id = $1 AND ($2::text IS NULL OR o.source_id = $2)"
        )
    };
}

/// Serialize origin revocation with the typed owner/Fact eligibility check.
/// Lock origins selected either by physical Fact `t` or by immutable
/// original owner/source, covering both transferred Facts outside the live
/// scope and copies whose origin and physical selection overlap.
async fn lock_selected_publication_origins(
    tx: &mut Tx<'_>,
    owner: OwnerId,
    scope: SelectionScope<'_>,
) -> Result<(), StorageError> {
    lock_publication_origins(tx, owner, scope, false).await
}

/// Whole-owner erase: the version lock of the selected Facts whose origin was
/// published by another owner and received here by transfer. It excludes an
/// origin check that runs where this owner's row is hidden, so it holds only
/// the original owner's fence. Origins of the erased owner need none, since
/// the check holds that owner's shared fence; the count grows only with
/// published Facts received by transfer.
async fn lock_received_published_facts(
    tx: &mut Tx<'_>,
    owner: OwnerId,
    scope: SelectionScope<'_>,
) -> Result<(), StorageError> {
    lock_publication_origins(tx, owner, scope, true).await
}

async fn lock_publication_origins(
    tx: &mut Tx<'_>,
    owner: OwnerId,
    scope: SelectionScope<'_>,
    received_only: bool,
) -> Result<(), StorageError> {
    let owner_id = owner.into_inner();
    let ids = sqlx::query_scalar::<_, uuid::Uuid>(concat!(
        "SELECT origin.t
           FROM proxiima_core.publication_origin origin
          WHERE origin.t IN (",
        selected_origin_ts_sql!("$4"),
        ")
            AND (NOT $3 OR origin.original_owner_id <> $1)
          ORDER BY origin.t"
    ))
    .bind(owner_id)
    .bind(scope.source_bind())
    .bind(received_only)
    .bind(scope.reaches(OwnerLevel::CopyProvenanceElsewhere))
    .fetch_all(&mut **tx)
    .await
    .map_err(map_err)?;
    super::forget::lock_lifecycle_targets_tx(tx, &ids).await
}

/// Revoke copies selected by either physical Fact identity or immutable
/// original publication owner/source. A destination-owner erase therefore
/// reaches an A-origin copy after A→B transfer, while an original-source
/// erase reaches it when the live Fact is no longer owned by A. The OR
/// predicates operate over unique `t` keys, so a Fact matching both legs is
/// deleted and counted once. Rows without trustworthy origins are still
/// removed when their physical Fact is selected.
// `Proxiima.ErasureExport.publicationCopySelectors`.
async fn revoke_original_publications(
    tx: &mut Tx<'_>,
    owner: OwnerId,
    scope: SelectionScope<'_>,
) -> Result<(u64, u64), StorageError> {
    let owner_id = owner.into_inner();
    let source = scope.source_bind();
    // `Proxiima.Publication.laneLifecycle`.
    let copies = scope.reaches(OwnerLevel::CopyProvenanceElsewhere);
    let publications = sqlx::query(concat!(
        "DELETE FROM proxiima_core.publication_outbox outbox
          WHERE outbox.t IN (",
        selected_origin_ts_sql!("$3"),
        ")"
    ))
    .bind(owner_id)
    .bind(source)
    .bind(copies)
    .execute(&mut **tx)
    .await
    .map_err(map_err)?
    .rows_affected();
    let origins = sqlx::query(concat!(
        "DELETE FROM proxiima_core.publication_origin origin
          WHERE origin.t IN (",
        selected_origin_ts_sql!("$3"),
        ")"
    ))
    .bind(owner_id)
    .bind(source)
    .bind(copies)
    .execute(&mut **tx)
    .await
    .map_err(map_err)?
    .rows_affected();
    Ok((origins, publications))
}

/// Acquire the complete series-handle footprint from the immutable selection
/// snapshot.  The selected `handle` column is part of the snapshot precisely
/// so this step does not consult a mutable memory row after the scope
/// fence has been acquired.
async fn lock_selected_memory_handles(tx: &mut Tx<'_>) -> Result<(), StorageError> {
    let handles: Vec<uuid::Uuid> =
        sqlx::query_scalar("SELECT handle FROM selected_memories ORDER BY handle")
            .fetch_all(&mut **tx)
            .await
            .map_err(map_err)?;
    super::forget::lock_memory_handles_tx(tx, &handles).await
}

/// Lock the complete Memory ∪ Goal erase footprint of a source-scoped erase
/// before any generated surface or core row lock. The witness DELETE triggers
/// re-enter these same locks as a database backstop.
async fn lock_selected_lifecycle_targets(tx: &mut Tx<'_>) -> Result<(), StorageError> {
    let ids: Vec<uuid::Uuid> = sqlx::query_scalar(
        "SELECT memory_id FROM selected_memories
         UNION
         SELECT goal_id FROM selected_goals",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(map_err)?;
    super::forget::lock_lifecycle_targets_tx(tx, &ids).await
}

/// Acquire canonical embedding key locks (level 5) before deletes or head
/// updates write `vector_index_debt` (level 6), and return the entity IDs whose
/// debt settlement must cover regardless of `debt.owner_id`.
///
/// - **Whole-owner erase** already holds `owner`'s exclusive fence, which
///   excludes `insert_embeddings`, `drain_debt`, and `sweep_index::repair` for
///   all of `owner`'s keys with O(1) advisory locks regardless of corpus size.
///   It locks only rare cross-owner debt rows: foreign-owned debt belonging to
///   transferred-in entities, and `owner`-owned debt whose entity was
///   transferred out to another owner (serializing delete-fence allocation
///   against the destination owner's concurrent writes).
/// - **Source-scoped erase** holds `owner`'s fence shared and locks the full
///   Level-2/3-frozen handle footprint (erased memories/goals plus surviving
///   series predecessors whose `memory_head` may promote) so promotion triggers
///   never deadlock with sweep or drain, while returning ONLY the strictly
///   erased entities for destructive debt settlement so a retained
///   predecessor's vector or in-flight overwrite is never deleted.
async fn lock_selected_embedding_keys(
    tx: &mut Tx<'_>,
    owner: OwnerId,
    scope: SelectionScope<'_>,
) -> Result<Vec<uuid::Uuid>, StorageError> {
    let owner_id = owner.into_inner();
    match scope {
        SelectionScope::Owner | SelectionScope::Content => {
            let foreign_debt: Vec<(uuid::Uuid, String, i16)> = sqlx::query_as(
                "SELECT d.entity_id, d.model_id, d.dim
                   FROM proxiima_core.vector_index_debt d
                  WHERE d.owner_id <> $1
                    AND d.entity_id IN (
                        SELECT memory_id FROM selected_memories
                        UNION
                        SELECT goal_id FROM selected_goals
                    )",
            )
            .bind(owner_id)
            .fetch_all(&mut **tx)
            .await
            .map_err(map_err)?;
            let transferred_out_debt: Vec<(uuid::Uuid, String, i16)> = sqlx::query_as(
                "SELECT d.entity_id, d.model_id, d.dim
                   FROM proxiima_core.vector_index_debt d
                  WHERE d.owner_id = $1
                    AND (EXISTS (SELECT 1 FROM proxiima_core.memory_including_forgotten m
                                  WHERE m.t = d.entity_id AND m.owner_id <> $1)
                         OR EXISTS (SELECT 1 FROM proxiima_core.goal g
                                     WHERE g.t = d.entity_id AND g.owner_id <> $1))",
            )
            .bind(owner_id)
            .fetch_all(&mut **tx)
            .await
            .map_err(map_err)?;
            let mut cross_owner_keys =
                Vec::with_capacity(foreign_debt.len() + transferred_out_debt.len());
            cross_owner_keys.extend(foreign_debt.iter().cloned());
            cross_owner_keys.extend(transferred_out_debt);
            super::fact_embeddings::lock_embedding_keys_batch(tx, &cross_owner_keys).await?;
            let mut foreign_entities: Vec<uuid::Uuid> = foreign_debt
                .into_iter()
                .map(|(entity, _, _)| entity)
                .collect();
            foreign_entities.sort_unstable();
            foreign_entities.dedup();
            Ok(foreign_entities)
        }
        SelectionScope::Source(_) => {
            let erased_entities: Vec<uuid::Uuid> = sqlx::query_scalar(
                "SELECT memory_id FROM selected_memories
                 UNION
                 SELECT goal_id FROM selected_goals",
            )
            .fetch_all(&mut **tx)
            .await
            .map_err(map_err)?;
            let lock_entities: Vec<uuid::Uuid> = sqlx::query_scalar(
                "SELECT memory_id FROM selected_memories
                 UNION
                 SELECT goal_id FROM selected_goals
                 UNION
                 SELECT m.t
                   FROM proxiima_core.memory_including_forgotten m
                  WHERE m.owner_id = $1
                    AND m.handle IN (SELECT handle FROM selected_memory_handles)",
            )
            .bind(owner_id)
            .fetch_all(&mut **tx)
            .await
            .map_err(map_err)?;
            let keys: Vec<(uuid::Uuid, String, i16)> = sqlx::query_as(
                "SELECT entity_id, model_id, dim
                   FROM proxiima_core.embedding_heads
                  WHERE entity_id = ANY($1::uuid[])
                 UNION
                 SELECT entity_id, model_id, dim
                   FROM proxiima_core.vector_index_debt
                  WHERE entity_id = ANY($1::uuid[])",
            )
            .bind(&lock_entities)
            .fetch_all(&mut **tx)
            .await
            .map_err(map_err)?;
            super::fact_embeddings::lock_embedding_keys_batch(tx, &keys).await?;
            Ok(erased_entities)
        }
    }
}

/// The upload object keys this scope must fence before it decides what it
/// owes.
///
/// A key only this owner's rows imply needs no lock: every other taker of such
/// a key holds this owner's fence, which an owner erase holds exclusively. The
/// keys that matter are the shared ones, those a `blob_uploads` row of another
/// owner also implies (a mount over this owner's object, or the reverse). Two
/// owners erasing a shared mounted object concurrently each saw the other's
/// row under READ COMMITTED, each withheld, and the object was destroyed zero
/// times; holding the key to commit makes the second wait and then observe the
/// first's deletes. Source scope holds the fence only shared, so it fences
/// every key its blobs imply, a superset narrowed by the retain decision
/// later.
async fn lock_selected_object_keys(
    tx: &mut Tx<'_>,
    owner: OwnerId,
    scope: SelectionScope<'_>,
) -> Result<(), StorageError> {
    let owner_id = owner.into_inner();
    let keys: Vec<String> = match scope {
        SelectionScope::Owner => sqlx::query_scalar(concat!(
            "SELECT DISTINCT k.object_key
               FROM proxiima_core.blob_uploads u ",
            upload_implied_keys_sql!(2, 3),
            "
              WHERE u.owner_id = $1
                AND k.object_key IS NOT NULL
                AND EXISTS (
                        SELECT 1
                          FROM proxiima_core.blob_uploads other
                         WHERE other.owner_id <> $1
                           AND ",
            other_upload_implies_key_sql!(),
            "
                    )
              ORDER BY k.object_key",
        ))
        .bind(owner_id)
        .bind(CANONICAL_PREFIX)
        .bind(TRANSFER_PREFIX)
        .fetch_all(&mut **tx)
        .await
        .map_err(map_err)?,
        SelectionScope::Source(_) | SelectionScope::Content => sqlx::query_scalar(
            "SELECT DISTINCT key FROM (
                 SELECT u.object_key AS key
                   FROM proxiima_core.blob_uploads u
                   JOIN selected_blobs sb ON sb.blob_id = u.blob_id
                 UNION
                 SELECT $1::text || coalesce(u.mounted_from_upload_id, u.upload_id)::text
                   FROM proxiima_core.blob_uploads u
                   JOIN selected_blobs sb ON sb.blob_id = u.blob_id
                 UNION
                 SELECT $1::text || u.upload_id::text
                   FROM proxiima_core.blob_uploads u
                   JOIN selected_blobs sb ON sb.blob_id = u.blob_id
                  WHERE u.reused_here
             ) keys
             ORDER BY key",
        )
        .bind(CANONICAL_PREFIX)
        .fetch_all(&mut **tx)
        .await
        .map_err(map_err)?,
    };
    crate::access::fences::lock_object_keys_tx(tx, &keys).await
}

async fn create_selected_sets(
    tx: &mut Tx<'_>,
    owner: OwnerId,
    scope: SelectionScope<'_>,
) -> Result<(), StorageError> {
    // `owner_id` is NOT NULL on every owned table and `OwnerId` has no
    // id-less kind, so `owner_id` binds non-NULL here and in every erase
    // statement below: plain `=` is exactly `IS NOT DISTINCT FROM` while
    // staying an index condition (`PostgreSQL` has no index strategy for
    // DistinctExpr).
    //
    // Nothing in this function binds the kind. Every selection here reaches
    // its rows by `owner_id` alone, which is unique across kinds because
    // `proxiima_core.owners` refuses a second kind for an id already stored.
    let owner_id = owner.into_inner();

    sqlx::query("CREATE TEMP TABLE selected_memories(memory_id uuid PRIMARY KEY, handle uuid NOT NULL, kind text NOT NULL) ON COMMIT DROP")
        .execute(&mut **tx)
        .await
        .map_err(map_err)?;
    // `Proxiima.ErasureExport.bulkSelectionKey`.
    match scope {
        SelectionScope::Owner | SelectionScope::Content => {
            sqlx::query(concat!(
                "INSERT INTO selected_memories(memory_id, handle, kind)
                 SELECT t, handle, kind::text ",
                own_memories_from_sql!(),
            ))
            .bind(owner_id)
            .execute(&mut **tx)
            .await
            .map_err(map_err)?;
        }
        SelectionScope::Source(source_id) => {
            sqlx::query(
                "INSERT INTO selected_memories(memory_id, handle, kind)
                 SELECT m.t, m.handle, m.kind::text
                   FROM proxiima_core.memory_including_forgotten m
                  WHERE m.owner_id = $1
                    AND m.source_id = $2",
            )
            .bind(owner_id)
            .bind(source_id.as_str())
            .execute(&mut **tx)
            .await
            .map_err(map_err)?;
        }
    }

    sqlx::query("CREATE TEMP TABLE selected_blobs(blob_id uuid PRIMARY KEY) ON COMMIT DROP")
        .execute(&mut **tx)
        .await
        .map_err(map_err)?;
    match scope {
        SelectionScope::Owner => {
            sqlx::query(
                "INSERT INTO selected_blobs(blob_id)
                 SELECT blob_id FROM proxiima_core.blob WHERE owner_id = $1",
            )
            .bind(owner_id)
            .execute(&mut **tx)
            .await
            .map_err(map_err)?;
        }
        SelectionScope::Content => {
            sqlx::query(concat!(
                "INSERT INTO selected_blobs(blob_id) ",
                own_cited_blobs_select_sql!(),
            ))
            .bind(owner_id)
            .execute(&mut **tx)
            .await
            .map_err(map_err)?;
        }
        SelectionScope::Source(_) => {
            sqlx::query(
                "INSERT INTO selected_blobs(blob_id)
                 SELECT DISTINCT m.blob_id
                   FROM proxiima_core.memory_including_forgotten m
                   JOIN selected_memories sm ON sm.memory_id = m.t
                  WHERE m.blob_id IS NOT NULL",
            )
            .execute(&mut **tx)
            .await
            .map_err(map_err)?;
        }
    }

    sqlx::query("CREATE TEMP TABLE selected_goals(goal_id uuid PRIMARY KEY, handle uuid NOT NULL, kind text NOT NULL) ON COMMIT DROP")
        .execute(&mut **tx)
        .await
        .map_err(map_err)?;
    if scope.whole_owner() {
        sqlx::query(concat!(
            "INSERT INTO selected_goals(goal_id, handle, kind)
             SELECT t, handle, 'goal'::text ",
            own_goals_from_sql!(),
        ))
        .bind(owner_id)
        .execute(&mut **tx)
        .await
        .map_err(map_err)?;
    }

    Ok(())
}

async fn capture_selected_handles(tx: &mut Tx<'_>) -> Result<(), StorageError> {
    sqlx::query(
        "CREATE TEMP TABLE selected_memory_handles(handle uuid PRIMARY KEY) ON COMMIT DROP",
    )
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    sqlx::query(
        "INSERT INTO selected_memory_handles(handle)
         SELECT DISTINCT handle FROM selected_memories",
    )
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    sqlx::query("CREATE TEMP TABLE selected_goal_handles(handle uuid PRIMARY KEY) ON COMMIT DROP")
        .execute(&mut **tx)
        .await
        .map_err(map_err)?;
    sqlx::query(
        "INSERT INTO selected_goal_handles(handle)
         SELECT DISTINCT handle FROM selected_goals",
    )
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    Ok(())
}

/// The heads of the Goal series the erase selected, read before it deletes
/// any version; none when no goal-head port is registered.
async fn erased_goal_heads(
    tx: &mut Tx<'_>,
    heads: &crate::ports::goal_heads::PgGoalHeadRegistration,
) -> Result<Option<crate::ports::goal_heads::GoalHeadSnapshot>, StorageError> {
    if !heads.is_registered() {
        return Ok(None);
    }
    let series: Vec<uuid::Uuid> = sqlx::query_scalar("SELECT handle FROM selected_goal_handles")
        .fetch_all(&mut **tx)
        .await
        .map_err(map_err)?;
    Ok(Some(
        crate::ports::goal_heads::GoalHeadSnapshot::read(tx.as_mut(), &series).await?,
    ))
}

async fn sync_selected_heads(tx: &mut Tx<'_>, owner_id: uuid::Uuid) -> Result<(), StorageError> {
    // `Proxiima.ForgetRestore.repairHead`.
    sqlx::query(
        "UPDATE proxiima_core.memory_head h
            SET t = r.t
           FROM (
                SELECT handle, t
                  FROM (
                    SELECT handle, t,
                           row_number() OVER (
                               PARTITION BY handle
                               ORDER BY (forgotten_at IS NULL) DESC, t DESC
                           ) AS n
                      FROM proxiima_core.memory_including_forgotten
                     WHERE owner_id = $1
                       AND handle IN (SELECT handle FROM selected_memory_handles)
                  ) ranked
                 WHERE n = 1
           ) r
          WHERE h.handle = r.handle
            AND h.owner_id = $1",
    )
    .bind(owner_id)
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    sqlx::query(
        "DELETE FROM proxiima_core.memory_head h
          WHERE h.owner_id = $1
            AND h.handle IN (SELECT handle FROM selected_memory_handles)
            AND NOT EXISTS (
                SELECT 1 FROM proxiima_core.memory_including_forgotten m
                 WHERE m.handle = h.handle AND m.owner_id = $1
            )",
    )
    .bind(owner_id)
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    // A series' publication position goes once nothing of the series is
    // left. Forget never deletes it; this is its only delete.
    sqlx::query(
        "DELETE FROM proxiima_core.publication_counter c
          WHERE c.owner_id = $1
            AND c.handle IN (SELECT handle FROM selected_memory_handles)
            AND NOT EXISTS (
                SELECT 1 FROM proxiima_core.memory_including_forgotten m WHERE m.handle = c.handle
            )",
    )
    .bind(owner_id)
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    sqlx::query(
        "UPDATE proxiima_core.goal_head h
            SET t = r.t
           FROM (
                SELECT handle, t
                  FROM (
                    SELECT handle, t,
                           row_number() OVER (PARTITION BY handle ORDER BY t DESC) AS n
                      FROM proxiima_core.goal
                     WHERE owner_id = $1
                       AND handle IN (SELECT handle FROM selected_goal_handles)
                  ) ranked
                 WHERE n = 1
           ) r
          WHERE h.handle = r.handle
            AND h.owner_id = $1",
    )
    .bind(owner_id)
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    sqlx::query(
        "DELETE FROM proxiima_core.goal_head h
          WHERE h.owner_id = $1
            AND h.handle IN (SELECT handle FROM selected_goal_handles)
            AND NOT EXISTS (
                SELECT 1 FROM proxiima_core.goal g
                 WHERE g.handle = h.handle AND g.owner_id = $1
            )",
    )
    .bind(owner_id)
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    Ok(())
}

fn refused(auth: &EraseAuthorization, reason: OwnerEraseRefusal) -> OwnerEraseOutcome {
    OwnerEraseOutcome::Refused {
        operation_id: auth.audit().operation_id(),
        reason,
    }
}

async fn record_count(tx: &mut Tx<'_>, name: &str, count: u64) -> Result<(), StorageError> {
    sqlx::query(
        "INSERT INTO erase_counts(name, count) VALUES ($1, $2)
         ON CONFLICT (name) DO UPDATE SET count = erase_counts.count + EXCLUDED.count",
    )
    .bind(name)
    .bind(i64::try_from(count).unwrap_or(i64::MAX))
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    Ok(())
}

/// The receipt: every counter the transaction tallied, in one read.
///
/// Reading the whole table makes the receipt exactly what the erase counted,
/// including counters a spiice declares that no fixed struct could name.
async fn final_counts(tx: &mut Tx<'_>) -> Result<OwnerEraseCounts, StorageError> {
    let rows: Vec<(String, i64)> =
        sqlx::query_as("SELECT name, count FROM erase_counts ORDER BY name")
            .fetch_all(&mut **tx)
            .await
            .map_err(map_err)?;
    Ok(OwnerEraseCounts::new(
        rows.into_iter()
            .map(|(name, count)| Ok((name.clone(), tallied(&name, count)?)))
            .collect::<Result<_, StorageError>>()?,
    ))
}

/// A tally as the receipt reports it. The counting statements only add, so a
/// negative value is a defect, never a count.
fn tallied(name: &str, count: i64) -> Result<u64, StorageError> {
    u64::try_from(count)
        .map_err(|_| StorageError::Internal(format!("negative erase count for {name}")))
}

async fn final_host_state_counts(
    tx: &mut Tx<'_>,
) -> Result<(BTreeMap<String, u64>, BTreeMap<String, u64>), StorageError> {
    let rows: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT table_name, deleted, scrubbed
           FROM host_state_erase_counts
          ORDER BY table_name",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(map_err)?;
    let mut deleted = BTreeMap::new();
    let mut scrubbed = BTreeMap::new();
    for (table, deleted_count, scrubbed_count) in rows {
        deleted.insert(table.clone(), tallied(&table, deleted_count)?);
        scrubbed.insert(table.clone(), tallied(&table, scrubbed_count)?);
    }
    Ok((deleted, scrubbed))
}

async fn delete_fixed_by_selected(
    tx: &mut Tx<'_>,
    table: &str,
    table_column: &str,
    selected_table: &str,
    selected_column: &str,
) -> Result<u64, StorageError> {
    let table = PgIdent::table(table)?;
    let table_column = PgIdent::column(table_column)?;
    let selected_table = PgIdent::table(selected_table)?;
    let selected_column = PgIdent::column(selected_column)?;
    let mut sql = SqlText::new("DELETE FROM ");
    sql.push_ident(&table)
        .push(" t USING ")
        .push_ident(&selected_table)
        .push(" s WHERE t.")
        .push_ident(&table_column)
        .push(" = s.")
        .push_ident(&selected_column);
    let result = sqlx::query(sql).execute(&mut **tx).await.map_err(map_err)?;
    Ok(result.rows_affected())
}

/// The sealed selections a delete is checked against.
#[derive(Debug, Clone, Copy)]
enum Selection {
    Memories,
    Goals,
}

impl Selection {
    /// A closed pair of literals, not a formatted table name: the selection
    /// tables are fixed by this module, so the count statement never carries a
    /// caller-supplied identifier.
    const fn count_sql(self) -> &'static str {
        match self {
            Self::Memories => "SELECT count(*)::bigint FROM selected_memories",
            Self::Goals => "SELECT count(*)::bigint FROM selected_goals",
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Memories => "selected_memories",
            Self::Goals => "selected_goals",
        }
    }
}

/// Every row the selection sealed must have been deleted.
///
/// For Memory, `deleted` is the memory delete's count: forgotten rows are
/// rows like any other (#488).
async fn assert_selection_fully_deleted(
    tx: &mut Tx<'_>,
    selection: Selection,
    deleted: u64,
) -> Result<(), StorageError> {
    let selected: i64 = sqlx::query_scalar(selection.count_sql())
        .fetch_one(&mut **tx)
        .await
        .map_err(map_err)?;
    let selected = int_to_u64(selected, "selected rows")?;
    if deleted == selected {
        return Ok(());
    }
    Err(StorageError::Internal(format!(
        "bulk erase deleted {deleted} of {selected} rows in {}; \
         the scope fence should have made these equal",
        selection.label()
    )))
}

/// Delete the core hot spine only while it still belongs to the erased
/// owner/scope.  The sealed selection is the primary race barrier; repeating
/// the owner/source predicate here is a defensive backstop against a stale
/// `t` ever being routed to this primitive by a future caller.
async fn delete_selected_memories(
    tx: &mut Tx<'_>,
    owner: OwnerId,
    scope: SelectionScope<'_>,
) -> Result<u64, StorageError> {
    let result = sqlx::query(
        "DELETE FROM proxiima_core.memory m
          USING selected_memories s
          WHERE m.t = s.memory_id
            AND m.owner_id = $1
            AND ($2::text IS NULL OR m.source_id = $2)",
    )
    .bind(owner.into_inner())
    .bind(scope.source_bind())
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    Ok(result.rows_affected())
}

async fn delete_selected_goals(tx: &mut Tx<'_>, owner: OwnerId) -> Result<u64, StorageError> {
    let result = sqlx::query(
        "DELETE FROM proxiima_core.goal g
          USING selected_goals s
          WHERE g.t = s.goal_id
            AND g.owner_id = $1",
    )
    .bind(owner.into_inner())
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    Ok(result.rows_affected())
}

async fn selected_content_ids(
    tx: &mut Tx<'_>,
    owner: OwnerId,
    scope: SelectionScope<'_>,
) -> Result<Vec<uuid::Uuid>, StorageError> {
    sqlx::query_scalar(
        "SELECT DISTINCT m.content_id
           FROM proxiima_core.memory_including_forgotten m
           JOIN selected_memories sm ON sm.memory_id = m.t
          WHERE m.owner_id = $1
            AND ($2::text IS NULL OR m.source_id = $2)
            AND m.content_id IS NOT NULL",
    )
    .bind(owner.into_inner())
    .bind(scope.source_bind())
    .fetch_all(&mut **tx)
    .await
    .map_err(map_err)
}

/// The embedding rows of the selected memories and goals, one join per
/// selection set (see [`delete_selected_sketches`]).
async fn delete_embeddings(tx: &mut Tx<'_>, table: &str) -> Result<u64, StorageError> {
    let memories = delete_fixed_by_selected(
        tx,
        table,
        "entity_id",
        KeyedSet::Memories.table(),
        KeyedSet::Memories.column(),
    )
    .await?;
    let goals = delete_fixed_by_selected(
        tx,
        table,
        "entity_id",
        KeyedSet::Goals.table(),
        KeyedSet::Goals.column(),
    )
    .await?;
    Ok(memories.saturating_add(goals))
}

/// Delegations are owner-level authority, never source-attributable data.
/// Owner erasure removes grants for that exact owner. Dropping a personal
/// owner additionally removes every grant issued under that subject's bearer,
/// including grants targeting a group owner; otherwise the deleted identity
/// would remain durable in another owner's authority table.
// `Proxiima.ErasureExport.grantSelection`.
async fn delete_delegated_authority_grants(
    tx: &mut Tx<'_>,
    owner: OwnerId,
    scope: SelectionScope<'_>,
) -> Result<u64, StorageError> {
    if !scope.reaches(OwnerLevel::Grant) {
        return Ok(0);
    }
    // A user's id is also the subject of the grants it was issued: erasing
    // the owner erases those too. A group's id is never a grant subject.
    let owner_id = owner.into_inner();
    let result = sqlx::query(
        "DELETE FROM proxiima_core.delegated_authority_grants dag
          WHERE dag.owner_id = $1
             OR dag.subject_user_id = $1",
    )
    .bind(owner_id)
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    Ok(result.rows_affected())
}

/// Remove the erased subject's access, a person's or a group's, under the membership pseudoroot held by
/// erase and Goal authority commands. Issuer attribution belongs to the Goal
/// or source owner, like memory authorship: personal erasure cannot revoke
/// another owner's sharing decisions or delete their provenance.
async fn delete_goal_access_for_subject(
    tx: &mut Tx<'_>,
    owner: OwnerId,
    scope: SelectionScope<'_>,
) -> Result<(), StorageError> {
    if !scope.reaches(OwnerLevel::Grant) {
        return Ok(());
    }
    sqlx::query("DELETE FROM proxiima_core.goal_access_grant WHERE subject_id = $1")
        .bind(owner.into_inner())
        .execute(&mut **tx)
        .await
        .map_err(map_err)?;
    Ok(())
}

/// Rows destroyed by [`delete_blobs`], reported separately because the three
/// tables hold different owner data: content hashes, S3 upload metadata, and
/// whatever a spiice's citation payload carries.
struct BlobEraseCounts {
    uploads: u64,
    blobs: u64,
    cold_purge: ColdPurgePlan,
}

/// Destroy the owner's cited-blob rows: the registered citation sidecar rows
/// keyed on `blob_id`, then `blob_uploads`, then `blob` itself. That order is
/// the FK order — `blob_uploads.blob_id` and a spiice sidecar's own
/// `blob_id` reference both point at `blob` — and `memory.blob_id` is why this
/// runs after the memory deletions above.
///
/// `blob` carries `schema_id` and `content_hash`; `blob_uploads` carries
/// `bucket`, `object_key`, `filename`, `mime`, `sha256`, `etag` and
/// `error_message`. All of it is owner data, and nothing else collects it:
/// erase never deletes the `owners` row, so a forgotten statement here
/// leaves the rows behind forever.
///
/// Owner erase takes every blob row of the owner — the memory rows are
/// already gone, so a surviving
/// reference means the erase is wrong and the `NO ACTION` FK aborts it rather
/// than letting the row survive quietly. Source-scope and content candidates
/// are captured from the selected admissions before they are deleted: a
/// content erase takes the files its memories cite, never an upload the owner
/// staged and no memory cites yet. After those deletions, candidates still
/// referenced by a surviving admission are removed from the set.
///
/// `blob_uploads` rows with a NULL `blob_id` are pending or aborted uploads
/// attributable to the owner and to no source or memory, so source-scope and
/// content erase leave them exactly as they leave owner-level
/// delegated-authority grants.
///
/// ROW deletion is unconditional; OBJECT deletion is not. `blob` rows are
/// per-owner by `UNIQUE (owner_id, schema_id, content_hash)`, so deleting
/// this owner's rows can never touch another owner's. The S3 object is
/// shareable, though, so "the row is going" does not imply "the bytes are
/// going" — [`enqueue_blob_object_keys`] is where that question is asked.
// `Proxiima.ErasureExport.eraseBlob`.
async fn delete_blobs(
    tx: &mut Tx<'_>,
    owner: OwnerId,
    scope: SelectionScope<'_>,
    surfaces: &OwnerSurfaces,
) -> Result<BlobEraseCounts, StorageError> {
    let owner_id = owner.into_inner();
    if !matches!(scope, SelectionScope::Owner) {
        sqlx::query(
            "DELETE FROM selected_blobs sb
              WHERE EXISTS (
                    SELECT 1 FROM proxiima_core.memory_including_forgotten m
                     WHERE m.blob_id = sb.blob_id
              )",
        )
        .execute(&mut **tx)
        .await
        .map_err(map_err)?;
    }
    // The blob-keyed sweep tallies itself into whatever counter each
    // surface declares, so nothing is returned here to be re-counted.
    delete_keyed_surfaces(tx, surfaces, KeyedSet::Blobs).await?;
    let cold_purge = enqueue_blob_object_keys(tx, owner_id, scope).await?;
    let uploads = match scope {
        SelectionScope::Owner => {
            sqlx::query("DELETE FROM proxiima_core.blob_uploads WHERE owner_id = $1")
                .bind(owner_id)
                .execute(&mut **tx)
                .await
                .map_err(map_err)?
                .rows_affected()
        }
        SelectionScope::Source(_) | SelectionScope::Content => {
            delete_fixed_by_selected(
                tx,
                "proxiima_core.blob_uploads",
                "blob_id",
                "selected_blobs",
                "blob_id",
            )
            .await?
        }
    };
    let blobs = delete_fixed_by_selected(
        tx,
        "proxiima_core.blob",
        "blob_id",
        "selected_blobs",
        "blob_id",
    )
    .await?;
    Ok(BlobEraseCounts {
        uploads,
        blobs,
        cold_purge: ColdPurgePlan::from_entries(cold_purge),
    })
}

/// Which of the erased scope's objects may actually be destroyed.
///
/// `Proxiima.ObjectMaintenance.purgeOrder`. Mounted rows can share an object.
///
/// The anti-join runs BEFORE the erase deletes this scope's rows, so it has
/// to exclude them explicitly rather than rely on them being gone: the
/// `NOT EXISTS` asks whether any row OUTSIDE the erased scope names the
/// key. Running it after the deletes would be simpler and wrong in the
/// other direction — nothing else in the transaction may observe the rows
/// as deleted before the commit that publishes it.
///
/// A key held back here is not leaked: it stays reachable through the
/// surviving owner's rows, and becomes an ordinary orphan for the bucket
/// sweep only once that owner's rows go too.
async fn enqueue_blob_object_keys(
    tx: &mut Tx<'_>,
    owner_id: uuid::Uuid,
    scope: SelectionScope<'_>,
) -> Result<Vec<ColdPurgeEntry>, StorageError> {
    // `u.object_store` travels with the key: the queue outlives the process
    // that wrote it, and the object store a debt was incurred against is row
    // data here, not deployment convention. `DISTINCT ON` rather than
    // `DISTINCT` because two mounted rows over one key carry the same store
    // but differ in `owner_id`, and the insert needs exactly one row per key.
    let rows: Vec<(String, String)> = match scope {
        SelectionScope::Owner => sqlx::query_as(concat!(
            "INSERT INTO proxiima_core.cold_purge_pending (object_key, owner_id, object_store)
             SELECT DISTINCT ON (u.object_store, k.object_key) k.object_key, u.owner_id, u.object_store
               FROM proxiima_core.blob_uploads u ",
            upload_implied_keys_sql!(2, 3),
            "
              WHERE u.owner_id = $1
                AND k.object_key IS NOT NULL
                AND NOT EXISTS (
                        SELECT 1
                          FROM proxiima_core.blob_uploads other
                         WHERE other.owner_id <> $1
                           AND ",
            other_upload_implies_key_sql!(),
            "
                    )
              ORDER BY u.object_store, k.object_key, u.upload_id
             ON CONFLICT (object_store, object_key) DO UPDATE
                SET enqueued_at = now(), next_attempt_at = now()
             RETURNING object_key, object_store",
        ))
        .bind(owner_id)
        .bind(CANONICAL_PREFIX)
        .bind(TRANSFER_PREFIX)
        .fetch_all(&mut **tx)
        .await
        .map_err(map_err)?,
        SelectionScope::Source(_) | SelectionScope::Content => sqlx::query_as(concat!(
            "INSERT INTO proxiima_core.cold_purge_pending (object_key, owner_id, object_store)
             SELECT DISTINCT ON (u.object_store, k.object_key) k.object_key, u.owner_id, u.object_store
               FROM proxiima_core.blob_uploads u
               JOIN selected_blobs sb ON sb.blob_id = u.blob_id ",
            upload_implied_keys_sql!(1, 2),
            "
              WHERE k.object_key IS NOT NULL
                AND NOT EXISTS (
                        SELECT 1
                          FROM proxiima_core.blob_uploads other
                         WHERE other.upload_id <> u.upload_id
                           AND NOT EXISTS (
                                   SELECT 1
                                     FROM selected_blobs sb2
                                    WHERE sb2.blob_id = other.blob_id
                               )
                           AND ",
            other_upload_implies_key_sql!(),
            "
                    )
              ORDER BY u.object_store, k.object_key, u.upload_id
             ON CONFLICT (object_store, object_key) DO UPDATE
                SET enqueued_at = now(), next_attempt_at = now()
             RETURNING object_key, object_store",
        ))
        .bind(CANONICAL_PREFIX)
        .bind(TRANSFER_PREFIX)
        .fetch_all(&mut **tx)
        .await
        .map_err(map_err)?,
    };
    Ok(rows
        .into_iter()
        .map(|(object_key, object_store)| ColdPurgeEntry {
            object_key,
            object_store,
        })
        .collect())
}

/// Delete persisted projector source cursors for the erased scope inside the
/// erase transaction. Owner erase
/// removes every cursor for the owner; source-scope erase removes only the
/// matching `source`. Cursor bytes stay opaque — this is pure lawful cleanup so
/// a re-provisioned owner/source does not resume from a stale offset. A
/// content erase keeps them: its owner stays, and a source it ingested from
/// does not hand back what the erase took.
async fn delete_source_cursors(
    tx: &mut Tx<'_>,
    owner: OwnerId,
    scope: SelectionScope<'_>,
) -> Result<u64, StorageError> {
    if !scope.reaches(OwnerLevel::OwnerSettings) {
        return Ok(0);
    }
    let result = sqlx::query(
        "DELETE FROM proxiima_core.source_cursors
          WHERE owner_id = $1
            AND ($2::text IS NULL OR source = $2)",
    )
    .bind(owner.into_inner())
    .bind(scope.source_bind())
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    Ok(result.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::{
        KeyedSet, OwnerLevel, SelectionScope, content_verdict, keyed_set, marks_removed, tallied,
    };

    /// The content erase answers what `contentEraseVerdict` decides for each
    /// newest own write and move state.
    #[test]
    fn the_content_verdict_matches_the_ledger() {
        use proxiima_core::OwnerEraseRefusal;

        for vector in ledger_vectors("Proxiima.ErasureExport.contentEraseVerdict") {
            let written_after = match vector["in"][0].as_str().expect("newest label") {
                "nothing" | "beforeCutoff" => false,
                "afterCutoff" => true,
                other => panic!("unknown newest write {other}"),
            };
            let moved = match vector["in"][1].as_str().expect("moves label") {
                "unchanged" => false,
                "changed" => true,
                other => panic!("unknown move state {other}"),
            };
            let expected = match vector["out"].as_str().expect("verdict label") {
                "erase" => None,
                "refuseWrittenAfterCutoff" => Some(OwnerEraseRefusal::WrittenAfterCutoff),
                "refuseSeriesMoved" => Some(OwnerEraseRefusal::SeriesMovedSinceDecision),
                other => panic!("unknown verdict {other}"),
            };
            assert_eq!(content_verdict(written_after, moved), expected, "{vector}");
        }
    }

    fn ledger_vectors(name: &str) -> Vec<serde_json::Value> {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../core/tests/ledger_vectors.json"))
                .expect("ledger vectors parse");
        vectors[name]
            .as_array()
            .unwrap_or_else(|| panic!("{name} has vectors"))
            .clone()
    }

    /// The personal erase each Lean label names, as the storage verb runs it
    /// (`Proxiima.ErasureExport.PersonalErase.scope`).
    fn personal_scope(label: &str) -> SelectionScope<'static> {
        match label {
            "removal" => SelectionScope::Owner,
            "content" => SelectionScope::Content,
            other => panic!("unknown personal erase {other}"),
        }
    }

    /// The owner-level legs reach what `PersonalErase.erases` says each
    /// personal erase deletes. The own-space memories and files are the
    /// selection both scopes share, checked at the transaction boundary by
    /// the owner erase tests.
    #[test]
    fn owner_level_legs_match_the_ledger() {
        for vector in ledger_vectors("Proxiima.ErasureExport.PersonalErase.erases") {
            let scope = personal_scope(vector["in"][0].as_str().expect("erase label"));
            let level = match vector["in"][1].as_str().expect("row label") {
                "membership" => OwnerLevel::Membership,
                "grant" => OwnerLevel::Grant,
                "ownerSettings" => OwnerLevel::OwnerSettings,
                "copyProvenanceElsewhere" => OwnerLevel::CopyProvenanceElsewhere,
                "sentenceOriginal" => OwnerLevel::SentenceOriginal,
                "ownSpaceMemory" | "citedFile" | "uncitedUpload" | "otherSpaceMemory"
                | "registration" => continue,
                other => panic!("unknown person row {other}"),
            };
            assert_eq!(
                scope.reaches(level),
                vector["out"].as_bool().expect("bool"),
                "{vector}"
            );
        }
    }

    /// Only the removal marks the person removed; both take the fence and
    /// erase the rows.
    #[test]
    fn the_removed_mark_matches_the_ledger() {
        use proxiima_core::UserId;
        use proxiima_core::owner_inverse::OwnerEraseTarget;

        let user_id = UserId::new(uuid::Uuid::now_v7());
        for vector in ledger_vectors("Proxiima.ErasureExport.PersonalErase.takes") {
            if vector["in"][1].as_str() != Some("markRemoved") {
                continue;
            }
            let target = match vector["in"][0].as_str().expect("erase label") {
                "removal" => OwnerEraseTarget::PersonalOwner {
                    user_id,
                    drop_event_id: "drop".into(),
                },
                "content" => OwnerEraseTarget::PersonalOwnerContent {
                    user_id,
                    cutoff: time::OffsetDateTime::UNIX_EPOCH,
                    owner_moves: 0,
                },
                other => panic!("unknown personal erase {other}"),
            };
            assert_eq!(
                marks_removed(&target),
                vector["out"].as_bool().expect("bool"),
                "{vector}"
            );
        }
    }

    #[test]
    fn a_negative_tally_is_refused_not_reported_as_zero() {
        assert!(matches!(tallied("memory", 3), Ok(3)));
        let err = tallied("memory", -1).expect_err("negative tally");
        assert!(
            err.to_string().contains("negative erase count for memory"),
            "{err}"
        );
    }

    /// The registry-driven sweep reaches every core sidecar: the
    /// memory-keyed pass for the memory sidecars, the goal-keyed pass for
    /// `task_goal_v1`.
    #[test]
    fn the_registry_pass_reaches_every_core_sidecar() {
        use proxiima_core::spiice::{EraseLeg, KeyShape};

        let registry = proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests();
        let surfaces = proxiima_core::owner_inverse::OwnerSurfaces::for_registry(&registry);

        for table in [
            "proxiima_core.agent_derivation_v1",
            "proxiima_core.agent_note_v1",
            "proxiima_core.utterance_v1",
        ] {
            assert_eq!(
                surfaces.erase_leg(table),
                EraseLeg::Keyed(KeyShape::MemoryT { column: "t" }),
                "{table} is a memory sidecar; the memory-keyed sweep must reach it"
            );
        }
        assert_eq!(
            surfaces.erase_leg("proxiima_core.task_goal_v1"),
            EraseLeg::Keyed(KeyShape::GoalT { column: "t" }),
            "task_goal_v1 is a goal sidecar; the goal sweep must reach it"
        );
    }

    /// The substrate half of the completeness property.
    ///
    /// Which leg owns a surface is decided in core, at freeze, for every
    /// spiice (`SpiiceRegistryError::UndeletableSurface`). What core cannot
    /// know is whether THIS crate can actually execute the answer, and the
    /// two generic loops skip anything they cannot map: a `Keyed` leg whose
    /// key shape has no selection set here would be silently dropped in
    /// exactly the way freeze prevents one spiice-side.
    ///
    /// So: no core surface resolves to `Unreachable`, and every keyed one
    /// maps to a temp table this transaction fills.
    #[test]
    fn every_declared_surface_has_a_leg_this_crate_can_run() {
        use proxiima_core::spiice::EraseLeg;

        let registry = proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests();
        let surfaces = proxiima_core::owner_inverse::OwnerSurfaces::for_registry(&registry);
        assert!(
            surfaces.surfaces().len() > 20,
            "the registry should carry the whole core contract, got {}",
            surfaces.surfaces().len()
        );
        for surface in surfaces.surfaces() {
            match surfaces.erase_leg(surface.table) {
                EraseLeg::Unreachable => panic!(
                    "{} resolves to Unreachable, which freeze should have refused",
                    surface.table
                ),
                EraseLeg::Keyed(key) => assert!(
                    keyed_set(key).is_some(),
                    "{} is keyed on {key:?}, which this crate builds no selection set for",
                    surface.table
                ),
                EraseLeg::Owned { .. }
                | EraseLeg::Bespoke
                | EraseLeg::Cascade
                | EraseLeg::HostState
                | EraseLeg::Never { .. } => {}
            }
        }
    }

    /// The exemption list stays sorted. A list nobody can scan is a list
    /// nobody prunes, and this one is read by two crates.
    #[test]
    fn the_bespoke_leg_list_is_sorted_by_table() {
        let tables = proxiima_core::spiice::SPIICE_0.bespoke_erase_legs;
        let mut sorted = tables.to_vec();
        sorted.sort_unstable();
        assert_eq!(sorted, tables, "keep the exemption list sorted by table");
    }

    /// The selection sets are the whole vocabulary of a keyed leg.
    #[test]
    fn every_homed_key_shape_maps_to_a_selection_set() {
        use proxiima_core::spiice::KeyShape;

        assert_eq!(
            keyed_set(KeyShape::MemoryT { column: "t" }),
            Some((KeyedSet::Memories, "t"))
        );
        assert_eq!(
            keyed_set(KeyShape::GoalT { column: "g" }),
            Some((KeyedSet::Goals, "g"))
        );
        assert_eq!(
            keyed_set(KeyShape::GoalHandle {
                column: "handle",
                trailing: &[],
            }),
            Some((KeyedSet::GoalHandles, "handle"))
        );
        assert_eq!(
            keyed_set(KeyShape::BlobId { column: "b" }),
            Some((KeyedSet::Blobs, "b"))
        );
        assert_eq!(keyed_set(KeyShape::OwnerId), None);
        assert_eq!(keyed_set(KeyShape::Custom(&["a", "b"])), None);
    }

    #[tokio::test]
    async fn bulk_erase_bounds_its_owner_fence_wait_and_fences_no_other_owner() {
        use std::time::Duration;

        use crate::test_fixtures::fresh_pg;
        use proxiima_core::{StorageError, UserId};
        use proxiima_pg_testkit::drop_db;

        const FENCE_WAIT: Duration = Duration::from_millis(200);
        let (pg, database) = fresh_pg("owner_erase_owner_lock_timeout").await;
        let pool = pg.pool_for_tests();
        let platform = pg.platform_scope_for_host();
        let owner = proxiima_core::OwnerId::from(UserId::new(uuid::Uuid::now_v7()));
        let other = proxiima_core::OwnerId::from(UserId::new(uuid::Uuid::now_v7()));
        let mut blocker = pool.begin().await.expect("begin shared-fence blocker");
        crate::access::fences::lock_owner_fence_shared_tx(&mut blocker, &owner)
            .await
            .expect("hold the owner fence shared");

        platform.set_fence_lock_timeout(FENCE_WAIT);
        let mut tx = super::begin_bulk_erase_tx(pool, &platform)
            .await
            .expect("the erase transaction begins without any lock");
        let attempt = tokio::time::timeout(
            Duration::from_secs(8),
            super::fence_erased_owner(&mut tx, owner, super::SelectionScope::Owner),
        )
        .await
        .expect("the owner fence wait is bounded by lock_timeout");
        assert!(
            matches!(attempt, Err(StorageError::Retryable(_))),
            "the waiter returns a retryable lock conflict, got {attempt:?}"
        );
        drop(tx);

        // Another owner's erase is not held up by the first owner's fence.
        let mut tx = super::begin_bulk_erase_tx(pool, &platform)
            .await
            .expect("begin the other owner's erase");
        tokio::time::timeout(
            Duration::from_secs(2),
            super::fence_erased_owner(&mut tx, other, super::SelectionScope::Owner),
        )
        .await
        .expect("another owner's fence is free")
        .expect("the other owner's erase opens");
        tx.rollback().await.expect("release the other erase");

        blocker.rollback().await.expect("release shared fence");
        let mut tx = super::begin_bulk_erase_tx(pool, &platform)
            .await
            .expect("a fresh attempt begins");
        super::fence_erased_owner(&mut tx, owner, super::SelectionScope::Owner)
            .await
            .expect("a fresh attempt acquires the fence after release");
        tx.commit().await.expect("empty retry transaction commits");

        drop(pg);
        drop_db(&database).await.expect("drop task database");
    }

    /// A source-scoped erase on a host index waits for a purge batch at the
    /// Owner's route revision lock instead of meeting it at the embedding
    /// keys. The batch below holds the lock and waits on the retired space's
    /// pending job; the erase arrives while it waits. Taking the shared owner
    /// fence and the head's embedding key first, the erase would wait on that
    /// job while the batch, once it has the job, waits on the key: a deadlock.
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn a_source_erase_waits_for_a_purge_batch_at_the_route_lock() {
        use std::sync::Arc;
        use std::time::Duration;

        use crate::test_fixtures::{
            TestMemory, create_user, enqueue_embedding_job, fresh_pg_host_index,
            wait_for_lock_waiters,
        };
        use proxiima_core::storage_ports::InMemoryVectorIndex;
        use proxiima_core::{OwnerId, SourceId, UserId};

        let index = Arc::new(InMemoryVectorIndex::default());
        let (pg, _guard) = fresh_pg_host_index("source_erase_purge_route", index.clone()).await;
        let pool = pg.pool_for_tests().clone();
        let platform = pg.platform_scope_for_host();
        let owner = OwnerId::from(UserId::new(uuid::Uuid::now_v7()));
        create_user(&pool, owner.as_user()).await.unwrap();
        let memory = TestMemory::fact()
            .source("source-a", "key-a")
            .create(&pg, owner)
            .await
            .unwrap()
            .memory_id
            .into_inner();
        let generation: i64 =
            sqlx::query_scalar("SELECT nextval('proxiima_core.vector_index_generation_seq')")
                .fetch_one(&pool)
                .await
                .unwrap();
        // Raw INSERT on purpose: a head in a space the route retired, which
        // only a host index publication writes.
        sqlx::query(
            "INSERT INTO proxiima_core.embedding_heads
                 (entity_id, model_id, dim, embedding_version, owner_id, vector_generation)
             VALUES ($1, 'retired', 1024, 1, $2, $3)",
        )
        .bind(memory)
        .bind(owner.into_inner())
        .bind(generation)
        .execute(&pool)
        .await
        .unwrap();
        enqueue_embedding_job(&pg, owner, memory, "retired")
            .await
            .unwrap();

        // A publisher settling the job holds its row, so the batch waits on
        // it under the route revision lock it took exclusively.
        let mut publisher = pool.begin().await.unwrap();
        sqlx::query("SELECT 1 FROM proxiima_core.embedding_jobs WHERE entity_id = $1 FOR UPDATE")
            .bind(memory)
            .execute(&mut *publisher)
            .await
            .unwrap();
        let (purge_pool, purge_platform) = (pool.clone(), platform.clone());
        let purge = tokio::spawn(async move {
            crate::verbs::fact_embeddings::purge_embedding_spaces(
                &purge_pool,
                &purge_platform,
                &owner,
                &[],
                100,
                None,
            )
            .await
        });
        wait_for_lock_waiters(&pool, 1).await;

        let (erase_pg, erase_platform) = (pg.clone(), platform.clone());
        let erase = tokio::spawn(async move {
            let source = SourceId::new("source-a");
            let vectors = crate::vector_index::StoreVectors::Remote(index);
            let mut tx = super::begin_bulk_erase_tx(erase_pg.pool_for_tests(), &erase_platform)
                .await
                .map_err(crate::vector_index::SettleDebtError::Storage)?;
            super::fence_erased_owner(&mut tx, owner, super::SelectionScope::Source(&source))
                .await
                .map_err(crate::vector_index::SettleDebtError::Storage)?;
            super::erase_selected(
                &mut tx,
                owner,
                super::SelectionScope::Source(&source),
                erase_pg.surfaces(),
                None,
                &crate::ports::goal_heads::PgGoalHeadRegistration::default(),
                &vectors,
            )
            .await?;
            tx.commit().await.map_err(|err| {
                crate::vector_index::SettleDebtError::Storage(crate::error::map_err(err))
            })
        });
        // The batch waits on the job, the erase on the batch.
        wait_for_lock_waiters(&pool, 2).await;
        publisher.rollback().await.unwrap();

        let purged = tokio::time::timeout(Duration::from_secs(10), purge)
            .await
            .expect("the batch finishes")
            .unwrap()
            .expect("the batch serializes with the erase");
        assert_eq!((purged.heads, purged.jobs), (1, 1));
        tokio::time::timeout(Duration::from_secs(10), erase)
            .await
            .expect("the erase finishes")
            .unwrap()
            .expect("the erase serializes with the batch");
        let left: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM proxiima_core.embedding_heads WHERE entity_id = $1),
                    (SELECT count(*) FROM proxiima_core.embedding_jobs WHERE entity_id = $1),
                    (SELECT count(*) FROM proxiima_core.memory_including_forgotten WHERE t = $1)",
        )
        .bind(memory)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(left, (0, 0, 0));
    }
}
