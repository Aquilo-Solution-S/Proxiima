use super::prerequisites::prerequisite_head_state;
use super::replay::FreshGoalRequest;
use super::{
    GoalAtomicContext, GoalDraft, GoalId, GoalState, GoalWriteOutcome, PayloadKind, PgSidecarKey,
    PgSidecarRegistryFrozen, Postgres, RowColumns, StorageError, StoredGoal, Transaction,
};
use crate::ports::goal_heads::PgGoalHeadRegistration;
use crate::verbs::goal_timeseries::{
    GoalChangeFact, GoalWriteCommand, LockedGoalWrite, PreparedGoalWrite, lock_prepared_goal_write,
    persist_goal_change_fact, persist_locked_goal_write, prepare_goal_write, reserve_fact_identity,
};
use proxiima_core::goal_collaboration::GoalHandle;
use proxiima_core::publication::PublicationStamp;
use proxiima_core::storage_ports::{GoalHeadCause, GoalHeadChange, GoalHeadMove, GoalHeadVersion};
use proxiima_core::verbs::goal_write::GoalTransitionKind;
use proxiima_core::{
    FactPayload, GoalChange, GoalChangeV1, GoalNote, GoalRevisionChange, SchemaVersion,
};

/// What a Goal write says about itself beside its draft: the change its
/// Fact publishes, the change its version records
/// (`Proxiima.Goals.changeRecord`), and for a set the series it follows up.
#[derive(Debug, Clone)]
pub(super) struct RevisionWrite {
    change: GoalChange,
    record: GoalRevisionChange,
    follows: Option<AdmittedFollow>,
}

/// A series a set may follow up, as [`admit_follows`] read it: the only way
/// to name a follow-up in a write.
#[derive(Debug, Clone, Copy)]
pub(super) struct AdmittedFollow(uuid::Uuid);

impl RevisionWrite {
    /// A write that does `change`, with the note its request carried.
    ///
    /// # Errors
    ///
    /// `ConstraintViolation` for a note on a change that carries none
    /// (`Proxiima.Goals.mayCarryNote`) or a pause without its reason.
    pub(super) fn new(change: GoalChange, note: Option<GoalNote>) -> Result<Self, StorageError> {
        let record = GoalRevisionChange::of_write(&change, note)
            .map_err(|error| StorageError::ConstraintViolation(error.to_string()))?;
        Ok(Self {
            change,
            record,
            follows: None,
        })
    }

    /// A lifecycle transition, with the note an abandon carries.
    ///
    /// # Errors
    ///
    /// As [`Self::new`].
    pub(super) fn transition(transition: &GoalTransitionKind) -> Result<Self, StorageError> {
        let note = match transition {
            GoalTransitionKind::Abandon { note } => note.clone(),
            GoalTransitionKind::Start
            | GoalTransitionKind::Release
            | GoalTransitionKind::Pause { .. }
            | GoalTransitionKind::Resume => None,
        };
        Self::new(GoalChange::from(transition.clone()), note)
    }

    /// A set, following up `follows` when it names a series.
    pub(super) const fn set(follows: Option<AdmittedFollow>) -> Self {
        Self {
            change: GoalChange::Set,
            record: GoalRevisionChange::Set,
            follows,
        }
    }

    pub(super) const fn change(&self) -> &GoalChange {
        &self.change
    }
}

/// The series a version joins (`Proxiima.Goals.parentRevision`,
/// `Proxiima.Goals.followRevision`).
#[derive(Debug, Clone, Copy)]
pub(super) enum SeriesStep<'a> {
    /// It starts one, which `parent` was decomposed into.
    Start { parent: Option<uuid::Uuid> },
    /// It replaces this version, and carries its parent and follow-up.
    Revise(&'a StoredGoal),
}

/// A fresh Goal version beside its row: its request, its payload, the version
/// it revises, the spaces it is queued for and the change Fact it publishes.
pub(super) struct GoalInsert<'a> {
    draft: &'a GoalDraft,
    context: GoalAtomicContext<'a>,
    request: FreshGoalRequest,
    revises: Option<&'a StoredGoal>,
    spaces: &'a proxiima_core::WriteSpaces,
    /// The change Fact, when the registry makes it listenable.
    change_fact: Option<GoalChangeFact<'a>>,
}

/// A check that must see the database as it is once the write holds its
/// lifecycle locks, and before anything is persisted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PostLockGuard {
    None,
    /// Both closing actions recheck the children under the parent lifecycle lock.
    NoOpenChildren,
    /// A start reads its prerequisites' current heads once it holds its own
    /// series, whose head names the list (`Proxiima.Goals.startAdmitted`).
    /// `reader`, a Goal audience member whose current role does not read the owner's
    /// Goals, counts only the prerequisites its Goal grants read, as the row
    /// policy admits them to its reads; any other reads as not achieved.
    PrerequisitesReady {
        reader: Option<proxiima_core::UserId>,
    },
}

/// Write one fresh Goal version, and answer its request with it.
#[allow(clippy::too_many_arguments)]
pub(super) async fn insert_goal(
    tx: &mut Transaction<'_, Postgres>,
    sidecars: &PgSidecarRegistryFrozen,
    heads: &PgGoalHeadRegistration,
    draft: &GoalDraft,
    request: FreshGoalRequest,
    series: SeriesStep<'_>,
    change: RevisionWrite,
    context: GoalAtomicContext<'_>,
    columns: RowColumns<'_, '_>,
    guard: PostLockGuard,
) -> Result<(GoalWriteOutcome, Option<GoalHeadMove>), StorageError> {
    let (insert, prepared) = prepare_goal_insert(draft, request, series, change, context, columns)?;
    let locked = lock_prepared_goal_write(tx, prepared).await?;
    match guard {
        PostLockGuard::None => {}
        PostLockGuard::NoOpenChildren => {
            super::ensure_goal_children_closed(tx, &draft.owner(), locked.handle()).await?;
        }
        PostLockGuard::PrerequisitesReady { reader } => {
            super::prerequisites::ensure_ready(
                tx,
                &draft.owner(),
                draft.topology.prerequisites(),
                reader,
            )
            .await?;
        }
    }
    persist_goal_insert(tx, sidecars, heads, insert, &locked).await
}

/// Admit the series a set follows up against `owner`'s current heads, under
/// the owner fence the write holds: it must be the owner's own and Achieved
/// (`Proxiima.Goals.followDeclarable`). The set admits it before its
/// prerequisites: Achieved is terminal, so it still holds when they are
/// read, and both hold at that one read. An owner erase waits on the fence,
/// and a schema evolution, which can retire the series, on the owner's
/// relation lock this takes first. The refusal does not say whether such a
/// series exists.
pub(super) async fn admit_follows(
    tx: &mut Transaction<'_, Postgres>,
    owner: &proxiima_core::OwnerId,
    followed: GoalHandle,
) -> Result<AdmittedFollow, StorageError> {
    super::prerequisites::lock_owner_relations(
        tx.as_mut(),
        owner,
        super::prerequisites::RelationHold::Naming,
    )
    .await?;
    let head: Option<GoalState> = sqlx::query_scalar(concat!(
        "SELECT ",
        prerequisite_head_state!(live, "$2", "$1")
    ))
    .bind(followed.into_inner())
    .bind(owner.into_inner())
    .fetch_one(&mut **tx)
    .await
    .map_err(crate::error::map_err)?;
    if proxiima_core::verbs::goal_write::follow_declarable(head) {
        Ok(AdmittedFollow(followed.into_inner()))
    } else {
        Err(StorageError::ConstraintViolation(
            proxiima_core::verbs::goal_write::FOLLOWS_NOT_DECLARABLE.into(),
        ))
    }
}

/// Whether every follow-up among the current heads of `owners` still names
/// an Achieved series of its owner, for a write that stores `follows_handle`
/// without declaring it: an owner import and a schema evolution. Each head
/// is read and judged as [`admit_follows`] judges a set's, forgotten or not
/// (`Proxiima.Goals.followDeclarable`); a series keeps its follow-up on
/// every version, so its head stands for its history.
pub(crate) async fn owner_follows_refusal(
    conn: &mut sqlx::PgConnection,
    owners: &[uuid::Uuid],
) -> Result<Option<&'static str>, StorageError> {
    let followed: Vec<Option<GoalState>> = sqlx::query_scalar(concat!(
        "SELECT ",
        prerequisite_head_state!(stored, "g.owner_id", "g.follows_handle"),
        " FROM proxiima_core.goal_head h JOIN proxiima_core.goal g ON g.t = h.t \
          WHERE h.owner_id = ANY($1::uuid[]) AND g.follows_handle IS NOT NULL"
    ))
    .bind(owners)
    .fetch_all(&mut *conn)
    .await
    .map_err(crate::error::map_err)?;
    Ok(followed
        .into_iter()
        .any(|head| !proxiima_core::verbs::goal_write::follow_declarable(head))
        .then_some(proxiima_core::verbs::goal_write::FOLLOWS_NOT_DECLARABLE))
}

/// Prepare a version for a transaction that holds the owner's fence and row.
pub(super) fn prepare_goal_insert<'a>(
    draft: &'a GoalDraft,
    request: FreshGoalRequest,
    series: SeriesStep<'a>,
    change: RevisionWrite,
    context: GoalAtomicContext<'a>,
    columns: RowColumns<'_, 'a>,
) -> Result<(GoalInsert<'a>, PreparedGoalWrite), StorageError> {
    validate_goal_schema(context, draft)?;
    let RevisionWrite {
        change,
        record,
        follows,
    } = change;
    let (revises, parent_handle, follows_handle) = match series {
        SeriesStep::Start { parent } => {
            (None, parent, follows.map(|AdmittedFollow(series)| series))
        }
        SeriesStep::Revise(prior) => (Some(prior), prior.parent_handle, prior.follows_handle),
    };
    let topology = &draft.topology;
    let command = GoalWriteCommand {
        handle: revises.map(|prior| prior.handle),
        schema_id: draft.schema_id.as_str().to_string(),
        title: draft.title.clone(),
        text: columns.text.map(str::to_owned),
        state: draft.state,
        request_id: request.key().clone(),
        close_fact_t: None,
        motivated_by: topology
            .motivated_by()
            .iter()
            .map(|target| target.perspective_id().into_inner())
            .collect(),
        dependency_t: topology
            .dependencies()
            .iter()
            .map(|dependency| dependency.goal_id().into_inner())
            .collect(),
        evidence_t: columns
            .evidence
            .list()
            .iter()
            .map(|target| target.memory_id.into_inner())
            .collect(),
        evidence_cleared: columns.evidence.cleared(),
        mint_write_act: false,
        write_act_t: columns.write_act_t,
        parent_handle,
        prerequisite_handles: topology
            .prerequisites()
            .handles()
            .iter()
            .map(|handle| handle.into_inner())
            .collect(),
    };
    let read_elsewhere = columns
        .evidence
        .list()
        .iter()
        .filter(|target| target.read_elsewhere)
        .map(|target| target.memory_id.into_inner())
        .collect();
    let prepared = prepare_goal_write(
        &draft.owner(),
        columns.writer,
        command,
        revises.map(|prior| prior.goal_id.into_inner()),
        read_elsewhere,
        columns.store_number,
    )?
    .recording(record, follows_handle);
    let change_fact = goal_change_stamp(context)?.map(|stamp| {
        GoalChangeFact::new(reserve_fact_identity(columns.store_number), change, stamp)
    });
    let insert = GoalInsert {
        draft,
        context,
        request,
        revises,
        spaces: columns.spaces,
        change_fact,
    };
    Ok((insert, prepared))
}

// `Proxiima.Goals.publishChangeFact`.
fn goal_change_stamp(
    context: GoalAtomicContext<'_>,
) -> Result<Option<PublicationStamp<'_>>, StorageError> {
    let listenable = context
        .registry
        .lookup_payload(
            &GoalChangeV1::schema_id(),
            SchemaVersion::new(GoalChangeV1::SCHEMA_VERSION),
            PayloadKind::Fact,
        )
        .is_some_and(|schema| schema.listenable);
    match (listenable, context.publication) {
        (false, _) => Ok(None),
        (true, Some(stamp)) => Ok(Some(stamp)),
        (true, None) => Err(StorageError::ConstraintViolation(format!(
            "{} is listenable but the goal context carries no publication stamp",
            GoalChangeV1::SCHEMA_ID
        ))),
    }
}

/// Write a locked version with its payload and its change Fact, answer its
/// request, and tell the head move it made, if a goal-head port is registered.
/// The command reports the move once its last guard passed, right before its
/// commit.
pub(super) async fn persist_goal_insert(
    tx: &mut Transaction<'_, Postgres>,
    sidecars: &PgSidecarRegistryFrozen,
    heads: &PgGoalHeadRegistration,
    insert: GoalInsert<'_>,
    locked: &LockedGoalWrite,
) -> Result<(GoalWriteOutcome, Option<GoalHeadMove>), StorageError> {
    persist_locked_goal_write(tx, locked, insert.spaces).await?;
    insert_goal_sidecar(tx, sidecars, &insert, GoalId::new(locked.t())).await?;
    // Append the change Fact after the Goal in the same transaction.
    if let Some(fact) = &insert.change_fact {
        persist_goal_change_fact(tx, sidecars, locked, fact).await?;
    }
    let head = heads
        .is_registered()
        .then(|| head_move(&insert, locked))
        .transpose()?;
    let outcome = GoalWriteOutcome {
        goal_id: GoalId::new(locked.t()),
        goal_handle: GoalHandle::new(locked.handle()),
        edge_count: locked.pin_count(),
        idempotent_replay: false,
        forgotten: false,
    };
    insert.request.answer(tx, &outcome).await?;
    Ok((outcome, head))
}

/// The move this fresh write made. The prior is the head the write locked and
/// compared, so the move chains.
fn head_move(
    insert: &GoalInsert<'_>,
    locked: &LockedGoalWrite,
) -> Result<GoalHeadMove, StorageError> {
    GoalHeadMove::new(
        insert.draft.owner(),
        GoalHandle::new(locked.handle()),
        insert.revises.map(|prior| GoalHeadVersion {
            goal: prior.goal_id,
            state: prior.state,
        }),
        Some(GoalHeadVersion {
            goal: GoalId::new(locked.t()),
            state: insert.draft.state,
        }),
        GoalHeadCause::Write(
            GoalHeadChange::from_recorded(locked.record())
                .ok_or_else(|| StorageError::Internal("a Goal write records no change".into()))?,
        ),
    )
    .map_err(|error| StorageError::Internal(error.to_string()))
}

fn validate_goal_schema(
    context: GoalAtomicContext<'_>,
    draft: &GoalDraft,
) -> Result<(), StorageError> {
    context
        .registry
        .lookup_payload(&draft.schema_id, draft.schema_version, PayloadKind::Goal)
        .ok_or_else(|| {
            StorageError::ConstraintViolation(format!(
                "unregistered GoalPayload schema {} v{}",
                draft.schema_id.as_str(),
                draft.schema_version.into_inner(),
            ))
        })?;
    Ok(())
}

async fn insert_goal_sidecar(
    tx: &mut Transaction<'_, Postgres>,
    sidecars: &PgSidecarRegistryFrozen,
    GoalInsert {
        draft,
        context,
        revises,
        ..
    }: &GoalInsert<'_>,
    goal_id: GoalId,
) -> Result<(), StorageError> {
    let Some(sidecar_table) = context
        .registry
        .lookup_payload(&draft.schema_id, draft.schema_version, PayloadKind::Goal)
        .and_then(|schema| schema.sidecar_table.as_deref())
    else {
        return Ok(());
    };
    if let Some(payload) = &draft.sidecar_payload {
        if payload.kind != PayloadKind::Goal
            || payload.schema_id != draft.schema_id
            || payload.schema_version != draft.schema_version
        {
            return Err(StorageError::ConstraintViolation(format!(
                "Goal sidecar payload drift for {} v{} table {sidecar_table}",
                draft.schema_id.as_str(),
                draft.schema_version.into_inner(),
            )));
        }
        sidecars.insert_goal_sidecar(tx, goal_id, payload).await?;
        return Ok(());
    }

    if let Some(prior) = revises {
        let key = PgSidecarKey::new(
            PayloadKind::Goal,
            draft.schema_id.clone(),
            draft.schema_version,
        );
        sidecars
            .copy_goal_sidecar(tx, key, goal_id, prior.goal_id)
            .await?;
        return Ok(());
    }

    Err(StorageError::ConstraintViolation(format!(
        "missing typed Goal sidecar payload for {} v{} table {sidecar_table}",
        draft.schema_id.as_str(),
        draft.schema_version.into_inner(),
    )))
}
