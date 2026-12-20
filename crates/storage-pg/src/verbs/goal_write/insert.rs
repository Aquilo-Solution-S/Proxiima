use super::prerequisites::prerequisite_head_state;
use super::{
    GoalAtomicContext, GoalDraft, GoalId, GoalRequestKey, GoalState, GoalWritePreparation,
    InsertedGoal, PayloadKind, PgSidecarKey, PgSidecarRegistryFrozen, Postgres, RowColumns,
    StorageError, Transaction, lock_prepared_goal_write, persist_prepared_goal_write,
    prepare_goal_write,
};
use crate::ports::goal_heads::PgGoalHeadRegistration;
use crate::verbs::goal_timeseries::{
    GoalChangeFact, GoalWriteCommand, attach_goal_change_fact_reservation,
    attach_goal_close_fact_reservation, attach_goal_revision_record, load_goal_by_request_id,
    persist_goal_change_fact, reserve_fact_identity,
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
use sqlx::Acquire;

pub(super) struct PreparedGoalInsert<'a> {
    pub(super) draft: GoalDraft,
    pub(super) context: GoalAtomicContext<'a>,
    pub(super) expected_prior: Option<GoalId>,
    pub(super) preparation: GoalWritePreparation,
    /// The change Fact for a fresh write whose registry makes it listenable.
    pub(super) change_fact: Option<GoalChangeFact<'a>>,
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

#[allow(clippy::too_many_arguments)]
pub(super) async fn insert_or_replay_goal(
    tx: &mut Transaction<'_, Postgres>,
    sidecars: &PgSidecarRegistryFrozen,
    heads: &PgGoalHeadRegistration,
    draft: &GoalDraft,
    key: &GoalRequestKey,
    expected_prior: Option<GoalId>,
    change: RevisionWrite,
    context: GoalAtomicContext<'_>,
    columns: RowColumns<'_>,
    guard: PostLockGuard,
) -> Result<InsertedGoal, StorageError> {
    let mut attempt = tx.begin().await.map_err(crate::error::map_err)?;
    let prepared = prepare_goal_insert(
        &mut attempt,
        draft,
        key,
        expected_prior,
        change,
        context,
        columns,
    )
    .await?;
    if let GoalWritePreparation::New(prepared_write) = &prepared.preparation {
        lock_prepared_goal_write(&mut attempt, prepared_write).await?;
        // A replay bypasses the guard on the current children.
        match guard {
            PostLockGuard::None => {}
            PostLockGuard::NoOpenChildren => {
                super::ensure_goal_children_closed(
                    &mut attempt,
                    &draft.owner(),
                    prepared_write.handle(),
                )
                .await?;
            }
            PostLockGuard::PrerequisitesReady { reader } => {
                super::prerequisites::ensure_ready(
                    &mut attempt,
                    &draft.owner(),
                    draft.topology.prerequisites(),
                    reader,
                )
                .await?;
            }
        }
    }
    let outcome = persist_prepared_goal_insert(&mut attempt, sidecars, heads, &prepared).await?;
    attempt.commit().await.map_err(crate::error::map_err)?;
    Ok(outcome)
}

/// Serialize on the request keys of a write before its first replay probe,
/// so a retry that overlaps its first write waits for it and replays what it
/// committed; nothing a commit in between changes (a prerequisite's head, an
/// evidence target) can refuse it first. Keys are taken in one order, so two
/// decompositions that share children wait rather than deadlock.
pub(super) async fn lock_goal_requests<'k>(
    tx: &mut Transaction<'_, Postgres>,
    owner: &proxiima_core::OwnerId,
    keys: impl IntoIterator<Item = &'k GoalRequestKey>,
) -> Result<(), StorageError> {
    let mut keys = keys.into_iter().collect::<Vec<_>>();
    keys.sort_by(|left, right| {
        (
            left.edit_request(),
            left.series(),
            left.caller_key().as_str(),
        )
            .cmp(&(
                right.edit_request(),
                right.series(),
                right.caller_key().as_str(),
            ))
    });
    keys.dedup();
    for key in keys {
        lock_goal_request(tx, owner, key).await?;
    }
    Ok(())
}

/// Serialize goal writes that carry the same owner and request key for the
/// rest of the transaction. The `proxiima-goal-request:` prefix keeps the key
/// apart from the owner fence, series handles and lifecycle keys; the key is
/// hashed in the server and neither id is logged.
async fn lock_goal_request(
    tx: &mut Transaction<'_, Postgres>,
    owner: &proxiima_core::OwnerId,
    request_id: &GoalRequestKey,
) -> Result<(), StorageError> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended(
                    'proxiima-goal-request:' || $1::text || ':' || $2::text || ':'
                    || COALESCE($3::text, '') || ':' || $4, 0))",
    )
    .bind(owner.into_inner())
    .bind(request_id.edit_request())
    .bind(request_id.series())
    .bind(request_id.caller_key().as_str())
    .execute(&mut **tx)
    .await
    .map_err(crate::error::map_err)?;
    Ok(())
}

/// Where a version stands among Goal series: its own series (none for a new
/// one), the series it was decomposed from and the series it follows up.
struct SeriesEdge {
    handle: Option<uuid::Uuid>,
    parent_handle: Option<uuid::Uuid>,
    follows_handle: Option<uuid::Uuid>,
}

// `Proxiima.Goals.parentRevision` and `Proxiima.Goals.followRevision`: a
// later version carries both from its predecessor; a set names what it
// follows up and a decomposed child follows up none.
async fn resolve_series_edge(
    tx: &mut Transaction<'_, Postgres>,
    owner: &proxiima_core::OwnerId,
    expected_prior: Option<GoalId>,
    change: &RevisionWrite,
) -> Result<SeriesEdge, StorageError> {
    if let Some(prior) = expected_prior {
        let row: Option<(uuid::Uuid, Option<uuid::Uuid>, Option<uuid::Uuid>)> = sqlx::query_as(
            "SELECT handle, parent_handle, follows_handle FROM proxiima_core.goal
              WHERE t = $1 AND owner_id = $2",
        )
        .bind(prior.into_inner())
        .bind(owner.into_inner())
        .fetch_optional(&mut **tx)
        .await
        .map_err(crate::error::map_err)?;
        let (handle, parent_handle, follows_handle) = row.ok_or(StorageError::NotFound)?;
        Ok(SeriesEdge {
            handle: Some(handle),
            parent_handle,
            follows_handle,
        })
    } else if let GoalChange::DecomposeChild { parent } = change.change {
        let parent_handle: Option<uuid::Uuid> = sqlx::query_scalar(
            "SELECT handle FROM proxiima_core.goal WHERE t = $1 AND owner_id = $2",
        )
        .bind(parent.into_inner())
        .bind(owner.into_inner())
        .fetch_optional(&mut **tx)
        .await
        .map_err(crate::error::map_err)?;
        Ok(SeriesEdge {
            handle: None,
            parent_handle: Some(parent_handle.ok_or(StorageError::NotFound)?),
            follows_handle: None,
        })
    } else {
        Ok(SeriesEdge {
            handle: None,
            parent_handle: None,
            follows_handle: change.follows.map(|AdmittedFollow(followed)| followed),
        })
    }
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
    let head: Option<GoalState> =
        sqlx::query_scalar(concat!("SELECT ", prerequisite_head_state!("$2", "$1")))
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
/// is read and judged as [`admit_follows`] judges a set's
/// (`Proxiima.Goals.followDeclarable`); a series keeps its follow-up on
/// every version, so its head stands for its history.
pub(crate) async fn owner_follows_refusal(
    conn: &mut sqlx::PgConnection,
    owners: &[uuid::Uuid],
) -> Result<Option<&'static str>, StorageError> {
    let followed: Vec<Option<GoalState>> = sqlx::query_scalar(concat!(
        "SELECT ",
        prerequisite_head_state!("g.owner_id", "g.follows_handle"),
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

pub(super) async fn prepare_goal_insert<'a>(
    tx: &mut Transaction<'_, Postgres>,
    draft: &GoalDraft,
    key: &GoalRequestKey,
    expected_prior: Option<GoalId>,
    change: RevisionWrite,
    context: GoalAtomicContext<'a>,
    columns: RowColumns<'_>,
) -> Result<PreparedGoalInsert<'a>, StorageError> {
    let store_number = columns.store_number;
    let owner = draft.owner();

    // Serialize on the request key so a concurrent retry sees the first write's
    // replay record before it looks up mutable targets.
    lock_goal_request(tx, &owner, key).await?;
    if let Some(existing) = load_goal_by_request_id(tx, &owner, key).await? {
        return Ok(PreparedGoalInsert {
            draft: draft.clone(),
            context,
            expected_prior,
            preparation: GoalWritePreparation::Replay(
                crate::verbs::goal_timeseries::GoalWriteOutcome {
                    handle: existing.handle,
                    t: existing.t,
                    write_act_t: existing.write_act_t,
                    replay: true,
                },
            ),
            change_fact: None,
        });
    }
    // Fence the owner immediately after replay detection.  The lower-level
    // preparation repeats this re-entrantly, which keeps this decomposition
    // entry point safe when its prior/head preparation spans a bulk
    // owner erase.
    crate::access::fences::lock_owner_fence_shared_tx(tx, &owner).await?;
    crate::access::owner_registry::ensure_owner_row(tx.as_mut(), &owner).await?;
    validate_goal_schema(context, draft)?;

    let edge = resolve_series_edge(tx, &owner, expected_prior, &change).await?;

    let command = GoalWriteCommand {
        handle: edge.handle,
        schema_id: draft.schema_id.as_str().to_string(),
        title: draft.title.clone(),
        text: columns.text.map(str::to_owned),
        state: draft.state,
        request_id: key.clone(),
        close_fact_t: None,

        motivated_by: draft
            .topology
            .motivated_by()
            .iter()
            .map(|target| target.perspective_id().into_inner())
            .collect(),
        dependency_t: draft
            .topology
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
        parent_handle: edge.parent_handle,
        prerequisite_handles: draft
            .topology
            .prerequisites()
            .handles()
            .iter()
            .map(|handle| handle.into_inner())
            .collect(),
    };
    let preparation = prepare_goal_write(
        tx,
        &owner,
        columns.writer,
        &command,
        expected_prior.map(GoalId::into_inner),
        store_number,
    )
    .await?;
    // `Proxiima.Goals.GoalState.terminal`.
    let close_fact = match &preparation {
        GoalWritePreparation::New(_)
            if matches!(draft.state, GoalState::Achieved | GoalState::Abandoned) =>
        {
            Some(reserve_fact_identity(store_number))
        }
        GoalWritePreparation::Replay(_) | GoalWritePreparation::New(_) => None,
    };
    let preparation = attach_goal_close_fact_reservation(preparation, close_fact);
    let RevisionWrite { change, record, .. } = change;
    let preparation = attach_goal_revision_record(preparation, record, edge.follows_handle);
    let change_fact = match (&preparation, goal_change_stamp(context)?) {
        (GoalWritePreparation::New(_), Some(stamp)) => Some(GoalChangeFact::new(
            reserve_fact_identity(store_number),
            change,
            stamp,
        )),
        (GoalWritePreparation::Replay(_) | GoalWritePreparation::New(_), _) => None,
    };
    let preparation = attach_goal_change_fact_reservation(preparation, change_fact.as_ref());
    Ok(PreparedGoalInsert {
        draft: draft.clone(),
        context,
        expected_prior,
        preparation,
        change_fact,
    })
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

pub(super) async fn persist_prepared_goal_insert(
    tx: &mut Transaction<'_, Postgres>,
    sidecars: &PgSidecarRegistryFrozen,
    heads: &PgGoalHeadRegistration,
    prepared: &PreparedGoalInsert<'_>,
) -> Result<InsertedGoal, StorageError> {
    let out = match &prepared.preparation {
        GoalWritePreparation::Replay(outcome) => outcome.clone(),
        GoalWritePreparation::New(prepared) => persist_prepared_goal_write(tx, prepared).await?,
    };
    if !out.replay {
        insert_goal_sidecar(
            tx,
            sidecars,
            prepared.context,
            &prepared.draft,
            GoalId::new(out.t),
            prepared.expected_prior,
        )
        .await?;
        // Append the change Fact after the Goal in the same transaction.
        if let (GoalWritePreparation::New(write), Some(fact)) =
            (&prepared.preparation, &prepared.change_fact)
        {
            persist_goal_change_fact(tx, sidecars, write, fact).await?;
        }
    }
    let head = match &prepared.preparation {
        GoalWritePreparation::New(write) if !out.replay => {
            head_move(tx, heads, prepared, write).await?
        }
        GoalWritePreparation::New(_) | GoalWritePreparation::Replay(_) => None,
    };

    Ok(InsertedGoal {
        goal_id: GoalId::new(out.t),
        handle: out.handle,
        idempotent_replay: out.replay,
        head,
    })
}

/// The move this fresh write made, once its head, version and change Fact
/// are written; none when no goal-head port is registered. The prior is the
/// head the write locked and compared, so the move chains.
async fn head_move(
    tx: &mut Transaction<'_, Postgres>,
    heads: &PgGoalHeadRegistration,
    prepared: &PreparedGoalInsert<'_>,
    write: &crate::verbs::goal_timeseries::PreparedGoalWrite,
) -> Result<Option<GoalHeadMove>, StorageError> {
    if !heads.is_registered() {
        return Ok(None);
    }
    let prior = match write.expected_head_t() {
        Some(prior_t) => {
            let state: GoalState =
                sqlx::query_scalar("SELECT state FROM proxiima_core.goal WHERE t = $1")
                    .bind(prior_t)
                    .fetch_one(&mut **tx)
                    .await
                    .map_err(crate::error::map_err)?;
            Some(GoalHeadVersion {
                goal: GoalId::new(prior_t),
                state,
            })
        }
        None => None,
    };
    let head = GoalHeadMove::new(
        prepared.draft.owner(),
        GoalHandle::new(write.handle()),
        prior,
        Some(GoalHeadVersion {
            goal: GoalId::new(write.t()),
            state: prepared.draft.state,
        }),
        GoalHeadCause::Write(
            GoalHeadChange::from_recorded(write.record())
                .ok_or_else(|| StorageError::Internal("a Goal write records no change".into()))?,
        ),
    )
    .map_err(|error| StorageError::Internal(error.to_string()))?;
    Ok(Some(head))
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
    context: GoalAtomicContext<'_>,
    draft: &GoalDraft,
    goal_id: GoalId,
    source_goal_id: Option<GoalId>,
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

    if let Some(source_goal_id) = source_goal_id {
        let key = PgSidecarKey::new(
            PayloadKind::Goal,
            draft.schema_id.clone(),
            draft.schema_version,
        );
        sidecars
            .copy_goal_sidecar(tx, key, goal_id, source_goal_id)
            .await?;
        return Ok(());
    }

    Err(StorageError::ConstraintViolation(format!(
        "missing typed Goal sidecar payload for {} v{} table {sidecar_table}",
        draft.schema_id.as_str(),
        draft.schema_version.into_inner(),
    )))
}
