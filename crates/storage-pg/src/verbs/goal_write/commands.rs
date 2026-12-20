use super::authority::{begin_goal_edit, revalidate_goal_edit};
use super::{
    AchieveGoalAtomicRequest, CreateGoalAtomicRequest, DecomposeGoalAtomicRequest,
    DecomposeGoalOutcome, DecomposedGoalOutcome, DraftFromPayload, GoalAuthorship, GoalChange,
    GoalId, GoalRequestKey, GoalState, GoalWriteOutcome, LifecycleWrite, MemoryId,
    ModifyGoalAtomicRequest, OwnerWritePermit, PgPool, PgSidecarRegistryFrozen, PostLockGuard,
    PreparedGoalInsert, ReplayDeclaration, RevisionWrite, RowColumns, StorageError, SystemOrigin,
    TransitionGoalAtomicRequest, achieve_replay_declaration, child_draft,
    create_replay_declaration, decompose_replay_declarations, draft_from_payload,
    draft_from_stored, edit_request_key, insert_or_replay_goal, internal, lifecycle_outcome,
    load_prior_goal, lock_prepared_goal_writes, modify_replay_declaration,
    persist_prepared_goal_insert, prepare_goal_insert, record_goal_replay_declaration,
    require_goal_replay, resolve_decompose_replay_set, resolve_goal_replay,
    transition_replay_declaration, validate_active_head, validate_evidence_in_owner,
    validate_goal_achievement, validate_goal_transition,
};
use crate::PgStorage;
use crate::error::with_bounded_retry;
use crate::ports::goal_heads::PgGoalHeadRegistration;
use proxiima_core::goal_collaboration::GoalEditPermit;
use proxiima_core::storage_ports::GoalHeadMove;
use proxiima_core::verbs::goal_write::GoalTransitionKind;
use proxiima_core::{GoalPrerequisites, StoredEvidence};

// Each goal `*_atomic` verb wraps its `_in_pool` body in `with_bounded_retry`,
// so a transient deadlock or serialization failure re-runs the whole idempotent transaction.

pub(crate) async fn create_goal_atomic(
    storage: &PgStorage,
    req: &CreateGoalAtomicRequest<'_>,
    permit: &OwnerWritePermit,
    store_number: u16,
) -> Result<GoalWriteOutcome, StorageError> {
    with_bounded_retry(move || async move {
        create_goal_atomic_in_pool(storage, req, permit, store_number).await
    })
    .await
}

pub(crate) async fn transition_goal_atomic(
    storage: &PgStorage,
    req: &TransitionGoalAtomicRequest<'_>,
    permit: &GoalEditPermit<'_>,
    store_number: u16,
) -> Result<GoalWriteOutcome, StorageError> {
    with_bounded_retry(move || async move {
        transition_goal_atomic_in_pool(storage, req, permit, store_number).await
    })
    .await
}

pub(crate) async fn achieve_goal_atomic(
    storage: &PgStorage,
    req: &AchieveGoalAtomicRequest<'_>,
    permit: &GoalEditPermit<'_>,
    store_number: u16,
) -> Result<GoalWriteOutcome, StorageError> {
    with_bounded_retry(move || async move {
        achieve_goal_atomic_in_pool(storage, req, permit, store_number).await
    })
    .await
}

pub(crate) async fn modify_goal_atomic(
    storage: &PgStorage,
    req: &ModifyGoalAtomicRequest<'_>,
    permit: &GoalEditPermit<'_>,
    store_number: u16,
) -> Result<GoalWriteOutcome, StorageError> {
    with_bounded_retry(move || async move {
        modify_goal_atomic_in_pool(storage, req, permit, store_number).await
    })
    .await
}

pub(crate) async fn decompose_goal_atomic(
    pool: &PgPool,
    sidecars: &PgSidecarRegistryFrozen,
    heads: &PgGoalHeadRegistration,
    req: &DecomposeGoalAtomicRequest<'_>,
    permit: &OwnerWritePermit,
    store_number: u16,
) -> Result<DecomposeGoalOutcome, StorageError> {
    with_bounded_retry(move || async move {
        decompose_goal_atomic_in_pool(pool, sidecars, heads, req, permit, store_number).await
    })
    .await
}

pub(crate) async fn create_goal_atomic_in_pool(
    storage: &PgStorage,
    req: &CreateGoalAtomicRequest<'_>,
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
    let mut tx = super::authority::begin_goal_work(storage, permit, &named).await?;
    let heads = storage.goal_heads();
    let (outcome, head) = create_goal_in_tx(
        &mut tx,
        &storage.sidecars,
        &heads,
        req,
        CreatePermit {
            permit,
            role_read: true,
        },
        store_number,
    )
    .await?;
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

pub(crate) async fn create_goal_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    sidecars: &PgSidecarRegistryFrozen,
    heads: &PgGoalHeadRegistration,
    req: &CreateGoalAtomicRequest<'_>,
    CreatePermit { permit, role_read }: CreatePermit<'_>,
    store_number: u16,
) -> Result<(GoalWriteOutcome, Option<GoalHeadMove>), StorageError> {
    let writer = crate::owner_scope::require_owner_scope(permit.owner_scope())?.writer();
    let owner = req.draft.owner();
    let declaration = create_replay_declaration(req)?;
    let key = GoalRequestKey::Caller(req.draft.request_id.clone());
    super::insert::lock_goal_requests(tx, &owner, [&key]).await?;
    if let Some(replay) = resolve_goal_replay(tx.as_mut(), &owner, &key, &declaration).await? {
        return Ok((replay, None));
    }
    super::authority::fence_owner(tx, &owner, (!role_read).then_some(permit)).await?;
    let evidence = StoredEvidence::declare(
        GoalChange::Set.kind(),
        Some(validate_evidence_in_owner(tx, &owner, req.draft.topology.evidence()).await?),
    );
    let change = RevisionWrite::set(admit_set(tx, &owner, &req.draft.topology).await?);
    let inserted = insert_or_replay_goal(
        tx,
        sidecars,
        heads,
        &req.draft,
        &key,
        None,
        change,
        req.context,
        RowColumns {
            store_number,
            writer,
            text: Some(&req.draft.text),
            write_act_t: req.write_act_t.map(proxiima_core::MemoryId::into_inner),
            evidence: &evidence,
        },
        PostLockGuard::None,
    )
    .await?;
    if inserted.idempotent_replay {
        return Ok((
            require_goal_replay(tx.as_mut(), &owner, &key, &declaration).await?,
            None,
        ));
    }
    let dependencies = draft_dependency_ids(&req.draft);
    let motivated_by = draft_motivation_ids(&req.draft);
    let head = inserted.head;
    let outcome = lifecycle_outcome(
        tx,
        LifecycleWrite {
            owner: &owner,
            inserted,
            motivated_by: &motivated_by,
            dependencies: &dependencies,
            evidence: evidence.list(),
        },
    )
    .await?;
    record_goal_replay_declaration(tx.as_mut(), &key, &declaration, &outcome).await?;
    Ok((outcome, head))
}

pub(crate) async fn transition_goal_atomic_in_pool(
    storage: &PgStorage,
    req: &TransitionGoalAtomicRequest<'_>,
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
    let (mut tx, fence) = begin_goal_edit(
        storage,
        *permit,
        req.prior_goal_id,
        &[],
        &[],
        req.context.author_self_perspective_id,
    )
    .await?;
    let key = edit_request_key(tx.as_mut(), permit, req.prior_goal_id, &req.request_id).await?;
    let declaration = transition_replay_declaration(req);
    if let Some(replay) = resolve_goal_replay(tx.as_mut(), &req.owner, &key, &declaration).await? {
        revalidate_goal_edit(storage, &mut tx, fence.as_ref()).await?;
        crate::write_wake::commit(tx).await?;
        return Ok(replay);
    }
    let prior =
        load_prior_goal(&mut tx, &req.owner, req.prior_goal_id, req.context.registry).await?;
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
    let inserted = insert_or_replay_goal(
        &mut tx,
        sidecars,
        &storage.goal_heads(),
        &draft,
        &key,
        Some(req.prior_goal_id),
        change,
        req.context,
        RowColumns {
            store_number,
            writer,
            // `Proxiima.Goals.promptRevision`.
            text: prior.text.as_deref(),
            write_act_t: None,
            evidence: &evidence,
        },
        guard,
    )
    .await?;
    if inserted.idempotent_replay {
        let replay = require_goal_replay(tx.as_mut(), &req.owner, &key, &declaration).await?;
        revalidate_goal_edit(storage, &mut tx, fence.as_ref()).await?;
        crate::write_wake::commit(tx).await?;
        return Ok(replay);
    }
    let head = inserted.head;
    let outcome = lifecycle_outcome(
        &mut tx,
        LifecycleWrite {
            owner: &req.owner,
            inserted,
            motivated_by: &prior.motivated_by,
            dependencies: &prior.dependencies,
            evidence: evidence.list(),
        },
    )
    .await?;
    record_goal_replay_declaration(tx.as_mut(), &key, &declaration, &outcome).await?;
    revalidate_goal_edit(storage, &mut tx, fence.as_ref()).await?;
    recheck_prerequisite_reads(&mut tx, &req.owner, &draft, guard).await?;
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
    permit: &GoalEditPermit<'_>,
    store_number: u16,
) -> Result<GoalWriteOutcome, StorageError> {
    let scope = crate::owner_scope::require_owner_scope(permit.scope())?;
    let writer = scope.writer();
    let sidecars = &storage.sidecars;
    let (mut tx, fence) = begin_goal_edit(
        storage,
        *permit,
        req.prior_goal_id,
        &req.evidence,
        &[],
        req.context.author_self_perspective_id,
    )
    .await?;
    let key = edit_request_key(tx.as_mut(), permit, req.prior_goal_id, &req.request_id).await?;
    let declaration = achieve_replay_declaration(req);
    if let Some(replay) = resolve_goal_replay(tx.as_mut(), &req.owner, &key, &declaration).await? {
        revalidate_goal_edit(storage, &mut tx, fence.as_ref()).await?;
        crate::write_wake::commit(tx).await?;
        return Ok(replay);
    }
    let change = RevisionWrite::new(GoalChange::Achieve, req.note.clone())?;
    // Achieve stores only its own completion list, which follows the
    // evidence in force (`Proxiima.Goals.evidenceStatement`); its note is
    // no part of it.
    let evidence = StoredEvidence::declare(
        change.change().kind(),
        Some(validate_evidence_in_owner(&mut tx, &req.owner, &req.evidence).await?),
    );
    let prior =
        load_prior_goal(&mut tx, &req.owner, req.prior_goal_id, req.context.registry).await?;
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
    let inserted = insert_or_replay_goal(
        &mut tx,
        sidecars,
        &storage.goal_heads(),
        &draft,
        &key,
        Some(req.prior_goal_id),
        change,
        req.context,
        RowColumns {
            store_number,
            writer,
            // `Proxiima.Goals.promptRevision`.
            text: prior.text.as_deref(),
            write_act_t: None,
            evidence: &evidence,
        },
        PostLockGuard::NoOpenChildren,
    )
    .await?;
    if inserted.idempotent_replay {
        let replay = require_goal_replay(tx.as_mut(), &req.owner, &key, &declaration).await?;
        revalidate_goal_edit(storage, &mut tx, fence.as_ref()).await?;
        crate::write_wake::commit(tx).await?;
        return Ok(replay);
    }
    let head = inserted.head;
    let outcome = lifecycle_outcome(
        &mut tx,
        LifecycleWrite {
            owner: &req.owner,
            inserted,
            motivated_by: &prior.motivated_by,
            dependencies: &prior.dependencies,
            evidence: evidence.list(),
        },
    )
    .await?;
    record_goal_replay_declaration(tx.as_mut(), &key, &declaration, &outcome).await?;
    revalidate_goal_edit(storage, &mut tx, fence.as_ref()).await?;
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
    let declared = match &req.evidence {
        Some(evidence) => Some(validate_evidence_in_owner(tx, &req.owner, evidence).await?),
        None => None,
    };
    let evidence = StoredEvidence::declare(GoalChange::Modify.kind(), declared);
    let prior = load_prior_goal(tx, &req.owner, req.prior_goal_id, req.context.registry).await?;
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
        dependencies: prior.dependencies,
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
    let (mut tx, fence) = begin_goal_edit(
        storage,
        *permit,
        req.prior_goal_id,
        req.evidence.as_deref().unwrap_or_default(),
        &motivated_by,
        req.context.author_self_perspective_id,
    )
    .await?;
    let key = edit_request_key(tx.as_mut(), permit, req.prior_goal_id, &req.request_id).await?;
    super::insert::lock_goal_requests(&mut tx, &req.owner, [&key]).await?;
    let declaration = modify_replay_declaration(req)?;
    if let Some(replay) = resolve_goal_replay(tx.as_mut(), &req.owner, &key, &declaration).await? {
        revalidate_goal_edit(storage, &mut tx, fence.as_ref()).await?;
        crate::write_wake::commit(tx).await?;
        return Ok(replay);
    }
    // `begin_goal_edit` read the caller's membership under this fence.
    super::authority::fence_owner(&mut tx, &req.owner, None).await?;
    let (draft, evidence) = prepare_modified_goal(&mut tx, req).await?;
    let inserted = insert_or_replay_goal(
        &mut tx,
        sidecars,
        &storage.goal_heads(),
        &draft,
        &key,
        Some(req.prior_goal_id),
        RevisionWrite::new(GoalChange::Modify, None)?,
        req.context,
        RowColumns {
            store_number,
            writer,
            text: Some(&draft.text),
            write_act_t: None,
            evidence: &evidence,
        },
        PostLockGuard::None,
    )
    .await?;
    if inserted.idempotent_replay {
        let replay = require_goal_replay(tx.as_mut(), &req.owner, &key, &declaration).await?;
        revalidate_goal_edit(storage, &mut tx, fence.as_ref()).await?;
        crate::write_wake::commit(tx).await?;
        return Ok(replay);
    }
    let dependencies = draft_dependency_ids(&draft);
    let motivated_by = draft_motivation_ids(&draft);
    let head = inserted.head;
    let outcome = lifecycle_outcome(
        &mut tx,
        LifecycleWrite {
            owner: &req.owner,
            inserted,
            motivated_by: &motivated_by,
            dependencies: &dependencies,
            evidence: evidence.list(),
        },
    )
    .await?;
    record_goal_replay_declaration(tx.as_mut(), &key, &declaration, &outcome).await?;
    revalidate_goal_edit(storage, &mut tx, fence.as_ref()).await?;
    // After the last guard: a refused edit never reaches the host.
    storage
        .goal_heads()
        .record(&mut tx, head.into_iter().collect())
        .await?;
    crate::write_wake::commit(tx).await?;
    Ok(outcome)
}

pub(crate) async fn decompose_goal_atomic_in_pool(
    pool: &PgPool,
    sidecars: &PgSidecarRegistryFrozen,
    heads: &PgGoalHeadRegistration,
    req: &DecomposeGoalAtomicRequest<'_>,
    permit: &OwnerWritePermit,
    store_number: u16,
) -> Result<DecomposeGoalOutcome, StorageError> {
    let scope = crate::owner_scope::require_owner_scope(permit.owner_scope())?;
    let writer = scope.writer();
    let mut tx = crate::owner_scope::begin_owner_transaction(pool, scope).await?;
    let declarations = decompose_replay_declarations(req)?;
    let keys = req
        .children
        .iter()
        .map(|child| GoalRequestKey::Caller(child.request_id.clone()));
    super::insert::lock_goal_requests(&mut tx, &req.owner, &keys.collect::<Vec<_>>()).await?;
    if let Some(replay) = resolve_decompose_replay_set(tx.as_mut(), req, &declarations).await? {
        crate::write_wake::commit(tx).await?;
        return Ok(replay);
    }
    super::authority::fence_owner(&mut tx, &req.owner, Some(permit)).await?;
    validate_active_head(&mut tx, &req.owner, req.parent_goal_id).await?;
    super::prerequisites::admit_children(&mut tx, req).await?;

    let mut prepared_children: Vec<(
        PreparedGoalInsert<'_>,
        StoredEvidence<super::EvidenceTarget>,
        &ReplayDeclaration,
        GoalRequestKey,
    )> = Vec::with_capacity(req.children.len());
    let parent = req.parent_goal_id;
    for (child, declaration) in req.children.iter().zip(&declarations) {
        let change = RevisionWrite::new(GoalChange::DecomposeChild { parent }, None)?;
        let evidence = StoredEvidence::declare(
            change.change().kind(),
            Some(validate_evidence_in_owner(&mut tx, &req.owner, &child.evidence).await?),
        );
        let draft = child_draft(
            &req.owner,
            req.parent_goal_id,
            &req.topology,
            &req.authorship,
            child,
        )?;
        let key = GoalRequestKey::Caller(child.request_id.clone());
        let prepared = prepare_goal_insert(
            &mut tx,
            &draft,
            &key,
            None,
            change,
            req.context,
            RowColumns {
                store_number,
                writer,
                text: Some(&draft.text),
                write_act_t: None,
                evidence: &evidence,
            },
        )
        .await?;
        prepared_children.push((prepared, evidence, declaration, key));
    }

    if prepared_children.iter().any(|(prepared, _, _, _)| {
        matches!(
            &prepared.preparation,
            super::GoalWritePreparation::Replay(_)
        )
    }) {
        let replay = resolve_decompose_replay_set(tx.as_mut(), req, &declarations)
            .await?
            .ok_or_else(|| internal("prepared Goal replay disappeared before declaration proof"))?;
        crate::write_wake::commit(tx).await?;
        return Ok(replay);
    }

    // One union lock makes crossed child target sets wait in the same sorted order.
    let lock_items: Vec<&super::GoalWritePreparation> = prepared_children
        .iter()
        .map(|(child, _, _, _)| &child.preparation)
        .collect();
    lock_prepared_goal_writes(&mut tx, &lock_items).await?;
    // Recheck the parent after locking so an intervening transition aborts before the first child write.
    validate_active_head(&mut tx, &req.owner, req.parent_goal_id).await?;

    let mut children = Vec::with_capacity(prepared_children.len());
    let mut moves = Vec::with_capacity(prepared_children.len());
    for (prepared, evidence, declaration, key) in prepared_children {
        // A replayed child was already returned above; `lifecycle_outcome`
        // holds the single guard for the state that cannot happen here.
        let inserted = persist_prepared_goal_insert(&mut tx, sidecars, heads, &prepared).await?;
        moves.extend(inserted.head);
        let outcome = lifecycle_outcome(
            &mut tx,
            LifecycleWrite {
                owner: &req.owner,
                inserted,
                motivated_by: &draft_motivation_ids(&prepared.draft),
                dependencies: &draft_dependency_ids(&prepared.draft),
                evidence: evidence.list(),
            },
        )
        .await?;
        record_goal_replay_declaration(tx.as_mut(), &key, declaration, &outcome).await?;
        children.push(DecomposedGoalOutcome { outcome });
    }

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
