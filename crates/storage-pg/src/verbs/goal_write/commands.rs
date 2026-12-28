use super::authority::{GoalEditWork, begin_goal_edit, revalidate_goal_edit};
use super::{
    AchieveGoalAtomicRequest, CreateGoalAtomicRequest, DecomposeGoalAtomicRequest,
    DecomposeGoalOutcome, DecomposedGoalOutcome, DraftFromPayload, GoalAuthorship, GoalChange,
    GoalId, GoalRequestKey, GoalState, GoalWriteOutcome, JudgedRequest, MemoryId,
    ModifyGoalAtomicRequest, OwnerWritePermit, PgSidecarRegistryFrozen, PostLockGuard,
    PriorVersion, RevisionWrite, RowColumns, SeriesStep, StorageError, StoredGoal, SystemOrigin,
    TransitionGoalAtomicRequest, achieve_replay_declaration, active_head_series, child_draft,
    create_replay_declaration, declared_evidence, draft_from_payload, draft_from_stored,
    edit_request_key, insert_goal, judge_goal_request, judge_goal_requests,
    modify_replay_declaration, persist_goal_insert, prepare_goal_insert,
    transition_replay_declaration, validate_goal_achievement, validate_goal_transition,
};
use crate::PgStorage;
use crate::error::with_bounded_retry;
use crate::ports::goal_heads::PgGoalHeadRegistration;
use crate::verbs::fact_embeddings::admit_route_revision_tx;
use crate::verbs::goal_timeseries::lock_prepared_goal_writes;
use proxiima_core::goal_collaboration::GoalEditPermit;
use proxiima_core::storage_ports::GoalHeadMove;
use proxiima_core::verbs::goal_write::GoalTransitionKind;
use proxiima_core::{GoalPrerequisites, StoredEvidence, WriteSpaces};

// Each goal `*_atomic` verb wraps its `_in_pool` body in `with_bounded_retry`,
// so a transient deadlock or serialization failure re-runs the whole idempotent transaction.

pub(crate) async fn create_goal_atomic(
    storage: &PgStorage,
    req: &CreateGoalAtomicRequest<'_>,
    spaces: &WriteSpaces,
    permit: &OwnerWritePermit,
    store_number: u16,
) -> Result<GoalWriteOutcome, StorageError> {
    with_bounded_retry(move || async move {
        create_goal_atomic_in_pool(storage, req, spaces, permit, store_number).await
    })
    .await
}

pub(crate) async fn transition_goal_atomic(
    storage: &PgStorage,
    req: &TransitionGoalAtomicRequest<'_>,
    spaces: &WriteSpaces,
    permit: &GoalEditPermit<'_>,
    store_number: u16,
) -> Result<GoalWriteOutcome, StorageError> {
    with_bounded_retry(move || async move {
        transition_goal_atomic_in_pool(storage, req, spaces, permit, store_number).await
    })
    .await
}

pub(crate) async fn achieve_goal_atomic(
    storage: &PgStorage,
    req: &AchieveGoalAtomicRequest<'_>,
    spaces: &WriteSpaces,
    permit: &GoalEditPermit<'_>,
    store_number: u16,
) -> Result<GoalWriteOutcome, StorageError> {
    with_bounded_retry(move || async move {
        achieve_goal_atomic_in_pool(storage, req, spaces, permit, store_number).await
    })
    .await
}

pub(crate) async fn modify_goal_atomic(
    storage: &PgStorage,
    req: &ModifyGoalAtomicRequest<'_>,
    spaces: &WriteSpaces,
    permit: &GoalEditPermit<'_>,
    store_number: u16,
) -> Result<GoalWriteOutcome, StorageError> {
    with_bounded_retry(move || async move {
        modify_goal_atomic_in_pool(storage, req, spaces, permit, store_number).await
    })
    .await
}

pub(crate) async fn decompose_goal_atomic(
    storage: &PgStorage,
    req: &DecomposeGoalAtomicRequest<'_>,
    spaces: &WriteSpaces,
    permit: &OwnerWritePermit,
    store_number: u16,
) -> Result<DecomposeGoalOutcome, StorageError> {
    with_bounded_retry(move || async move {
        decompose_goal_atomic_in_pool(storage, req, spaces, permit, store_number).await
    })
    .await
}

pub(crate) async fn create_goal_atomic_in_pool(
    storage: &PgStorage,
    req: &CreateGoalAtomicRequest<'_>,
    spaces: &WriteSpaces,
    permit: &OwnerWritePermit,
    store_number: u16,
) -> Result<GoalWriteOutcome, StorageError> {
    let named = super::authority::GoalWorkSources {
        goals: draft_dependency_ids(&req.draft),
        evidence: req.draft.topology.evidence(),
        memories: draft_motivation_ids(&req.draft)
            .into_iter()
            .chain(req.context.author_self_perspective_id)
            .collect(),
    };
    let (mut tx, route) =
        super::authority::begin_goal_work(storage, permit, &named, spaces).await?;
    let heads = storage.goal_heads();
    let (outcome, head) = create_goal_in_tx(
        &mut tx,
        &storage.sidecars,
        &heads,
        req,
        spaces,
        CreatePermit {
            permit,
            role_read: true,
        },
        store_number,
    )
    .await?;
    if !outcome.idempotent_replay {
        route.persist(tx.as_mut()).await?;
    }
    heads.record(&mut tx, head.into_iter().collect()).await?;
    crate::write_wake::commit(tx).await?;
    Ok(outcome)
}

/// The permit a set is written on, and whether its transaction already read
/// the caller's stored membership under the owner fence
/// ([`super::authority::begin_goal_work`]); a write session that began as a
/// plain owner transaction has not.
#[derive(Clone, Copy)]
pub(crate) struct CreatePermit<'a> {
    pub(crate) permit: &'a OwnerWritePermit,
    pub(crate) role_read: bool,
}

/// Admit what a set declares so that its follow-up target and its
/// prerequisites hold together at one read (`Proxiima.Goals.followDeclarable`,
/// `Proxiima.Goals.prerequisiteDeclarable`): the target first, since nothing
/// takes Achieved back (`Proxiima.Goals.followDeclarable_outlasts_lifecycle`),
/// then the prerequisites in one later statement, where both hold. A close
/// takes no lock the set holds, so the other order could admit a
/// prerequisite read open and a target achieved only once it had closed.
async fn admit_set(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    owner: &proxiima_core::OwnerId,
    topology: &proxiima_core::verbs::goal_write::GoalTopologyWrite,
) -> Result<Option<super::insert::AdmittedFollow>, StorageError> {
    let follows = match topology.follows() {
        Some(followed) => Some(super::insert::admit_follows(tx, owner, followed).await?),
        None => None,
    };
    super::prerequisites::admit_declared(
        tx,
        owner,
        topology.prerequisites(),
        super::prerequisites::Waiter::New,
    )
    .await?;
    Ok(follows)
}

/// Set a Goal in a transaction that admitted the route of `spaces`, which its
/// first version is queued for.
pub(crate) async fn create_goal_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    sidecars: &PgSidecarRegistryFrozen,
    heads: &PgGoalHeadRegistration,
    req: &CreateGoalAtomicRequest<'_>,
    spaces: &WriteSpaces,
    CreatePermit { permit, role_read }: CreatePermit<'_>,
    store_number: u16,
) -> Result<(GoalWriteOutcome, Option<GoalHeadMove>), StorageError> {
    let writer = crate::owner_scope::require_owner_scope(permit.owner_scope())?.writer();
    let owner = req.draft.owner();
    let declaration = create_replay_declaration(req)?;
    let key = GoalRequestKey::Caller(req.draft.request_id.clone());
    // Ahead of the request key, as in a write of its own: two first writes of
    // an owner that take its row and one key in two orders wait for each other.
    if !role_read {
        super::authority::fence_owner(tx, &owner, permit).await?;
    }
    let request = match judge_goal_request(tx, &owner, key, declaration).await? {
        JudgedRequest::Replay(replay) => return Ok((replay, None)),
        JudgedRequest::Fresh(request) => request,
    };
    let evidence = StoredEvidence::declare(
        GoalChange::Set.kind(),
        Some(declared_evidence(req.draft.topology.evidence())?),
    );
    let change = RevisionWrite::set(admit_set(tx, &owner, &req.draft.topology).await?);
    insert_goal(
        tx,
        sidecars,
        heads,
        &req.draft,
        request,
        SeriesStep::Start { parent: None },
        change,
        req.context,
        RowColumns {
            store_number,
            writer,
            text: Some(&req.draft.text),
            write_act_t: req.write_act_t.map(proxiima_core::MemoryId::into_inner),
            evidence: &evidence,
            spaces,
        },
        PostLockGuard::None,
    )
    .await
}

pub(crate) async fn transition_goal_atomic_in_pool(
    storage: &PgStorage,
    req: &TransitionGoalAtomicRequest<'_>,
    spaces: &WriteSpaces,
    permit: &GoalEditPermit<'_>,
    store_number: u16,
) -> Result<GoalWriteOutcome, StorageError> {
    // Constant-time command validation stays ahead of the replay probe: this
    // rejection ran before every prior write, so no stored declaration can
    // ever carry a shape it refuses, and probing for one is pure cost.
    // (`Achieved` is not a `GoalTransitionKind`, so a transition to it is
    // unrepresentable and needs no screen.)
    if req.authorship == GoalAuthorship::System(SystemOrigin::Operator) {
        return Err(StorageError::ConstraintViolation(
            "operator-authored Goal transition is not supported".into(),
        ));
    }
    let scope = crate::owner_scope::require_owner_scope(permit.scope())?;
    let writer = scope.writer();
    let sidecars = &storage.sidecars;
    let GoalEditWork {
        mut tx,
        route,
        fence,
    } = begin_goal_edit(
        storage,
        *permit,
        req.prior_goal_id,
        &[],
        &[],
        req.context.author_self_perspective_id,
        spaces,
    )
    .await?;
    let prior = PriorVersion::read(&mut tx, &req.owner, req.prior_goal_id).await?;
    let series = prior.as_ref().map(PriorVersion::series);
    let key = edit_request_key(permit, req.prior_goal_id, series, &req.request_id)?;
    let declaration = transition_replay_declaration(req);
    let request = match judge_goal_request(&mut tx, &req.owner, key, declaration).await? {
        JudgedRequest::Replay(replay) => {
            revalidate_goal_edit(storage, &mut tx, fence.as_ref()).await?;
            crate::write_wake::commit(tx).await?;
            return Ok(replay);
        }
        JudgedRequest::Fresh(request) => request,
    };
    let prior = prior
        .ok_or(StorageError::NotFound)?
        .into_stored(req.context.registry)?;
    let next_state = validate_goal_transition(prior.state, &req.transition)?;
    let change = RevisionWrite::transition(&req.transition)?;
    let draft = draft_from_stored(
        &req.owner,
        &prior,
        change.change().kind(),
        next_state,
        Some(req.prior_goal_id),
        req.authorship.clone(),
        &req.request_id,
    );
    // A transition carries no evidence list: its row stores none and states
    // nothing, so the evidence in force stays (`Proxiima.Goals.evidenceStatement`).
    let evidence = StoredEvidence::declare(change.change().kind(), None);
    let guard = transition_guard(&req.transition, permit, fence.as_ref());
    let (outcome, head) = insert_goal(
        &mut tx,
        sidecars,
        &storage.goal_heads(),
        &draft,
        request,
        SeriesStep::Revise(&prior),
        change,
        req.context,
        RowColumns {
            store_number,
            writer,
            // `Proxiima.Goals.promptRevision`.
            text: prior.text.as_deref(),
            write_act_t: None,
            evidence: &evidence,
            spaces,
        },
        guard,
    )
    .await?;
    revalidate_goal_edit(storage, &mut tx, fence.as_ref()).await?;
    recheck_prerequisite_reads(&mut tx, &req.owner, &draft, guard).await?;
    route.persist(tx.as_mut()).await?;
    // After the last guard: a refused edit never reaches the host.
    storage
        .goal_heads()
        .record(&mut tx, head.into_iter().collect())
        .await?;
    crate::write_wake::commit(tx).await?;
    Ok(outcome)
}

/// What a transition checks once it holds its lifecycle locks. An edit on
/// the owner's own authority read the caller's stored membership when it
/// began ([`super::authority::begin_goal_work`]).
fn transition_guard(
    transition: &GoalTransitionKind,
    permit: &GoalEditPermit<'_>,
    fence: Option<&super::authority::GoalEditFence<'_>>,
) -> PostLockGuard {
    match transition {
        // Decompose takes the same parent lifecycle lock through the child dependency.
        GoalTransitionKind::Abandon { .. } => PostLockGuard::NoOpenChildren,
        GoalTransitionKind::Start => PostLockGuard::PrerequisitesReady {
            // A Goal audience member reads the owner's Goals through its
            // current role on the owner, as the fence read it under the
            // fences this transaction holds, or each one through its Goal
            // grants: a membership revoked since authentication reads none.
            reader: match permit {
                GoalEditPermit::Owner(_) => None,
                GoalEditPermit::Goal(command) => (!fence
                    .is_some_and(super::authority::GoalEditFence::reads_controller_goals))
                .then(|| command.subject()),
            },
        },
        GoalTransitionKind::Release
        | GoalTransitionKind::Pause { .. }
        | GoalTransitionKind::Resume => PostLockGuard::None,
    }
}

/// A Goal grant can lapse with the clock alone, between the start guard's
/// read and the final check: this reads every prerequisite again as the
/// grants show them now, after the edit's own final authority check. The
/// owner's and a member's reads hold through commit (a prerequisite read as
/// Achieved stays Achieved; the fences hold the membership).
async fn recheck_prerequisite_reads(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    owner: &proxiima_core::OwnerId,
    draft: &proxiima_core::verbs::goal_write::GoalDraft,
    guard: PostLockGuard,
) -> Result<(), StorageError> {
    if let PostLockGuard::PrerequisitesReady {
        reader: reader @ Some(_),
    } = guard
    {
        super::prerequisites::ensure_ready(
            tx.as_mut(),
            owner,
            draft.topology.prerequisites(),
            reader,
        )
        .await?;
    }
    Ok(())
}

pub(crate) async fn achieve_goal_atomic_in_pool(
    storage: &PgStorage,
    req: &AchieveGoalAtomicRequest<'_>,
    spaces: &WriteSpaces,
    permit: &GoalEditPermit<'_>,
    store_number: u16,
) -> Result<GoalWriteOutcome, StorageError> {
    let scope = crate::owner_scope::require_owner_scope(permit.scope())?;
    let writer = scope.writer();
    let sidecars = &storage.sidecars;
    let GoalEditWork {
        mut tx,
        route,
        fence,
    } = begin_goal_edit(
        storage,
        *permit,
        req.prior_goal_id,
        &req.evidence,
        &[],
        req.context.author_self_perspective_id,
        spaces,
    )
    .await?;
    let prior = PriorVersion::read(&mut tx, &req.owner, req.prior_goal_id).await?;
    let series = prior.as_ref().map(PriorVersion::series);
    let key = edit_request_key(permit, req.prior_goal_id, series, &req.request_id)?;
    let declaration = achieve_replay_declaration(req);
    let request = match judge_goal_request(&mut tx, &req.owner, key, declaration).await? {
        JudgedRequest::Replay(replay) => {
            revalidate_goal_edit(storage, &mut tx, fence.as_ref()).await?;
            crate::write_wake::commit(tx).await?;
            return Ok(replay);
        }
        JudgedRequest::Fresh(request) => request,
    };
    let change = RevisionWrite::new(GoalChange::Achieve, req.note.clone())?;
    // Achieve stores only its own completion list, which follows the
    // evidence in force (`Proxiima.Goals.evidenceStatement`); its note is
    // no part of it.
    let evidence = StoredEvidence::declare(
        change.change().kind(),
        Some(declared_evidence(&req.evidence)?),
    );
    let prior = prior
        .ok_or(StorageError::NotFound)?
        .into_stored(req.context.registry)?;
    validate_goal_achievement(prior.state)?;
    let draft = draft_from_stored(
        &req.owner,
        &prior,
        change.change().kind(),
        GoalState::Achieved,
        Some(req.prior_goal_id),
        req.authorship.clone(),
        &req.request_id,
    );
    let (outcome, head) = insert_goal(
        &mut tx,
        sidecars,
        &storage.goal_heads(),
        &draft,
        request,
        SeriesStep::Revise(&prior),
        change,
        req.context,
        RowColumns {
            store_number,
            writer,
            // `Proxiima.Goals.promptRevision`.
            text: prior.text.as_deref(),
            write_act_t: None,
            evidence: &evidence,
            spaces,
        },
        PostLockGuard::NoOpenChildren,
    )
    .await?;
    revalidate_goal_edit(storage, &mut tx, fence.as_ref()).await?;
    route.persist(tx.as_mut()).await?;
    // After the last guard: a refused edit never reaches the host.
    storage
        .goal_heads()
        .record(&mut tx, head.into_iter().collect())
        .await?;
    crate::write_wake::commit(tx).await?;
    Ok(outcome)
}

/// Dependency ids a draft declares, in the shape the topology writer wants.
fn draft_dependency_ids(draft: &proxiima_core::verbs::goal_write::GoalDraft) -> Vec<GoalId> {
    draft
        .topology
        .dependencies()
        .iter()
        .map(|dependency| dependency.goal_id())
        .collect()
}

fn draft_motivation_ids(draft: &proxiima_core::verbs::goal_write::GoalDraft) -> Vec<MemoryId> {
    draft
        .topology
        .motivated_by()
        .iter()
        .map(|motivation| motivation.perspective_id())
        .collect()
}

async fn prepare_modified_goal(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    req: &ModifyGoalAtomicRequest<'_>,
    prior: &StoredGoal,
) -> Result<
    (
        proxiima_core::verbs::goal_write::GoalDraft,
        StoredEvidence<super::EvidenceTarget>,
    ),
    StorageError,
> {
    // A supplied evidence list revises the evidence, `[]` included; an
    // omitted one states nothing, so the row stores none and the evidence in
    // force stays without being read or copied
    // (`Proxiima.Goals.evidenceStatement`). An omitted motivation list
    // carries forward; a supplied one replaces it, even when empty.
    let declared = req.evidence.as_deref().map(declared_evidence).transpose()?;
    let evidence = StoredEvidence::declare(GoalChange::Modify.kind(), declared);
    if !prior.state.is_live() {
        return Err(StorageError::ConstraintViolation(
            "goal_modify requires an Active or InProgress prior head".into(),
        ));
    }
    let motivated_by = req.motivated_by.as_ref().map_or_else(
        || prior.motivated_by.clone(),
        |refs| {
            refs.iter()
                .map(|reference| reference.perspective_id())
                .collect()
        },
    );
    // A supplied list is admitted against current heads, `[]` included; an
    // omitted one keeps the prior's unread (`Proxiima.Goals.prerequisiteRevision`).
    if let Some(declared) = &req.prerequisites {
        super::prerequisites::admit_declared(
            tx,
            &req.owner,
            declared,
            super::prerequisites::Waiter::Series(prior.handle),
        )
        .await?;
    }
    let prerequisites = GoalPrerequisites::revise(
        GoalChange::Modify.kind(),
        req.prerequisites.clone(),
        &prior.prerequisites,
    );
    let draft = draft_from_payload(DraftFromPayload {
        owner: &req.owner,
        payload: &req.replacement,
        state: prior.state,
        motivated_by,
        dependencies: prior.dependencies.clone(),
        prerequisites,
        supersedes: Some(req.prior_goal_id),
        authorship: req.authorship.clone(),
        request_id: &req.request_id,
    });
    Ok((draft, evidence))
}

pub(crate) async fn modify_goal_atomic_in_pool(
    storage: &PgStorage,
    req: &ModifyGoalAtomicRequest<'_>,
    spaces: &WriteSpaces,
    permit: &GoalEditPermit<'_>,
    store_number: u16,
) -> Result<GoalWriteOutcome, StorageError> {
    if matches!(permit, GoalEditPermit::Goal(_)) && req.motivated_by.is_some() {
        return Err(StorageError::ConstraintViolation(
            "changing Goal motivations requires owner authority".into(),
        ));
    }
    // A declaration is admitted against every Goal of the owner, which a Goal
    // audience does not read; an omitted list carries what the owner declared.
    if matches!(permit, GoalEditPermit::Goal(_)) && req.prerequisites.is_some() {
        return Err(StorageError::ConstraintViolation(
            "changing Goal prerequisites requires owner authority".into(),
        ));
    }
    let scope = crate::owner_scope::require_owner_scope(permit.scope())?;
    let writer = scope.writer();
    let sidecars = &storage.sidecars;
    let motivated_by: Vec<_> = req
        .motivated_by
        .iter()
        .flatten()
        .map(|motivation| motivation.perspective_id())
        .collect();
    let GoalEditWork {
        mut tx,
        route,
        fence,
    } = begin_goal_edit(
        storage,
        *permit,
        req.prior_goal_id,
        req.evidence.as_deref().unwrap_or_default(),
        &motivated_by,
        req.context.author_self_perspective_id,
        spaces,
    )
    .await?;
    let prior = PriorVersion::read(&mut tx, &req.owner, req.prior_goal_id).await?;
    let series = prior.as_ref().map(PriorVersion::series);
    let key = edit_request_key(permit, req.prior_goal_id, series, &req.request_id)?;
    let declaration = modify_replay_declaration(req)?;
    let request = match judge_goal_request(&mut tx, &req.owner, key, declaration).await? {
        JudgedRequest::Replay(replay) => {
            revalidate_goal_edit(storage, &mut tx, fence.as_ref()).await?;
            crate::write_wake::commit(tx).await?;
            return Ok(replay);
        }
        JudgedRequest::Fresh(request) => request,
    };
    let prior = prior
        .ok_or(StorageError::NotFound)?
        .into_stored(req.context.registry)?;
    let (draft, evidence) = prepare_modified_goal(&mut tx, req, &prior).await?;
    let (outcome, head) = insert_goal(
        &mut tx,
        sidecars,
        &storage.goal_heads(),
        &draft,
        request,
        SeriesStep::Revise(&prior),
        RevisionWrite::new(GoalChange::Modify, None)?,
        req.context,
        RowColumns {
            store_number,
            writer,
            text: Some(&draft.text),
            write_act_t: None,
            evidence: &evidence,
            spaces,
        },
        PostLockGuard::None,
    )
    .await?;
    revalidate_goal_edit(storage, &mut tx, fence.as_ref()).await?;
    route.persist(tx.as_mut()).await?;
    // After the last guard: a refused edit never reaches the host.
    storage
        .goal_heads()
        .record(&mut tx, head.into_iter().collect())
        .await?;
    crate::write_wake::commit(tx).await?;
    Ok(outcome)
}

pub(crate) async fn decompose_goal_atomic_in_pool(
    storage: &PgStorage,
    req: &DecomposeGoalAtomicRequest<'_>,
    spaces: &WriteSpaces,
    permit: &OwnerWritePermit,
    store_number: u16,
) -> Result<DecomposeGoalOutcome, StorageError> {
    let scope = crate::owner_scope::require_owner_scope(permit.owner_scope())?;
    let writer = scope.writer();
    let mut tx = crate::owner_scope::begin_owner_transaction(&storage.pool, scope).await?;
    let route = admit_route_revision_tx(tx.as_mut(), &req.owner, spaces).await?;
    let requests = match judge_goal_requests(&mut tx, req).await? {
        JudgedRequest::Replay(replay) => {
            crate::write_wake::commit(tx).await?;
            return Ok(replay);
        }
        JudgedRequest::Fresh(requests) => requests,
    };
    super::authority::fence_owner(&mut tx, &req.owner, permit).await?;
    let parent = active_head_series(&mut tx, &req.owner, req.parent_goal_id).await?;
    super::prerequisites::admit_children(&mut tx, req, parent).await?;

    let drafts = req
        .children
        .iter()
        .map(|child| {
            child_draft(
                &req.owner,
                req.parent_goal_id,
                &req.topology,
                &req.authorship,
                child,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut inserts = Vec::with_capacity(drafts.len());
    let mut prepared = Vec::with_capacity(drafts.len());
    for ((child, draft), request) in req.children.iter().zip(&drafts).zip(requests) {
        let change = GoalChange::DecomposeChild {
            parent: req.parent_goal_id,
        };
        let change = RevisionWrite::new(change, None)?;
        let evidence = StoredEvidence::declare(
            change.change().kind(),
            Some(declared_evidence(&child.evidence)?),
        );
        let (insert, write) = prepare_goal_insert(
            draft,
            request,
            SeriesStep::Start {
                parent: Some(parent),
            },
            change,
            req.context,
            RowColumns {
                store_number,
                writer,
                text: Some(&draft.text),
                write_act_t: None,
                evidence: &evidence,
                spaces,
            },
        )?;
        inserts.push(insert);
        prepared.push(write);
    }

    let locked = lock_prepared_goal_writes(&mut tx, prepared).await?;
    // Recheck the parent after locking so an intervening transition aborts before the first child write.
    active_head_series(&mut tx, &req.owner, req.parent_goal_id).await?;

    let heads = storage.goal_heads();
    let mut children = Vec::with_capacity(inserts.len());
    let mut moves = Vec::with_capacity(inserts.len());
    for (insert, locked) in inserts.into_iter().zip(&locked) {
        let (outcome, head) =
            persist_goal_insert(&mut tx, &storage.sidecars, &heads, insert, locked).await?;
        moves.extend(head);
        children.push(DecomposedGoalOutcome { outcome });
    }

    route.persist(tx.as_mut()).await?;
    heads.record(&mut tx, moves).await?;
    crate::write_wake::commit(tx).await?;
    Ok(DecomposeGoalOutcome {
        children,
        idempotent_replay: false,
    })
}

#[cfg(test)]
#[path = "commands_lifecycle_lock_tests.rs"]
mod lifecycle_lock_tests;
