use super::{Engine, pipeline::WritePermit};
use crate::MemoryKind;
use crate::access::EntityId;
use crate::authz::{AuthzContext, EngineAuthority};
use crate::error::ProtocolError;
use crate::goal_collaboration::GoalEditPermit;
use crate::publication::PublicationStamp;
use crate::storage::StorageError;
use crate::storage_ports::GoalCommandStoragePorts;
use crate::storage_ports::OwnerWritePermit;
use crate::verbs::goal_write::{
    AchieveGoalAtomicRequest, ChildGoalDraft, ChildGoalDrafts, CreateGoalAtomicRequest,
    DecomposeGoalAtomicRequest, DecomposeGoalOutcome, GoalAtomicContext, GoalAuthorship,
    GoalCreateRequest, GoalDraft, GoalEvidenceRef, GoalPayloadWrite, GoalReplayOutcome,
    GoalReplayRequest, GoalTopologyWrite, GoalTransitionKind, GoalWriteBuildError,
    GoalWriteOutcome, IdempotencyKey, ModifyGoalAtomicRequest, TransitionGoalAtomicRequest,
};
use crate::verbs::schema::PayloadKind;
use crate::{EntityKind, FactPayload, GoalChangeV1, GoalPayload, MemoryId, SchemaVersion};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalCreatePayloadWriteRequest {
    pub owner: crate::OwnerId,
    pub topology: GoalTopologyWrite,
    pub payload: GoalPayloadWrite,
    pub request_id: IdempotencyKey,
    pub authorship: GoalAuthorship,
    pub author_self_perspective_id: Option<MemoryId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalTransitionRequest {
    pub owner: crate::OwnerId,
    pub prior_goal_id: crate::GoalId,
    pub transition: GoalTransitionKind,
    pub authorship: GoalAuthorship,
    pub request_id: IdempotencyKey,
    pub author_self_perspective_id: Option<MemoryId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalMarkAchievedRequest {
    pub owner: crate::OwnerId,
    pub prior_goal_id: crate::GoalId,
    pub authorship: GoalAuthorship,
    pub request_id: IdempotencyKey,
    pub evidence: Vec<crate::verbs::goal_write::GoalEvidenceRef>,
    pub author_self_perspective_id: Option<MemoryId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalModifyRequest {
    pub owner: crate::OwnerId,
    pub prior_goal_id: crate::GoalId,
    pub replacement: GoalPayloadWrite,
    pub authorship: GoalAuthorship,
    pub request_id: IdempotencyKey,
    pub evidence: Option<Vec<crate::verbs::goal_write::GoalEvidenceRef>>,
    pub motivated_by: Option<Vec<crate::verbs::goal_write::GoalMotivationRef>>,
    pub author_self_perspective_id: Option<MemoryId>,
}

#[derive(Debug)]
pub struct GoalDecomposeRequest {
    pub owner: crate::OwnerId,
    pub parent_goal_id: crate::GoalId,
    pub authorship: GoalAuthorship,
    pub topology: GoalTopologyWrite,
    pub children: ChildGoalDrafts,
    pub author_self_perspective_id: Option<MemoryId>,
}

enum GoalEditAuthority {
    Owner(WritePermit),
    Goal(crate::GoalCommandPermit),
}

impl GoalEditAuthority {
    fn permit(&self) -> GoalEditPermit<'_> {
        match self {
            Self::Owner(permit) => GoalEditPermit::Owner(permit.owner_write_permit()),
            Self::Goal(permit) => GoalEditPermit::Goal(permit),
        }
    }
}

/// Which owner rule admits an edit to an existing Goal.
#[derive(Clone, Copy)]
enum GoalEdit {
    /// Modify and transition: Goal work ([`crate::Role::works_goals`]).
    Work,
    /// Achieve: owner administration ([`crate::Role::administers`]).
    Achieve,
}

impl Engine {
    async fn authorize_goal_edit(
        &self,
        authz: &AuthzContext,
        owner: crate::OwnerId,
        prior: crate::GoalId,
        edit: GoalEdit,
    ) -> Result<GoalEditAuthority, ProtocolError> {
        // `Causa.goal_edit_admitted` and `Causa.goal_achieve_admitted`.
        let owner_route = match edit {
            GoalEdit::Work => authz.may_work_goals(&owner),
            GoalEdit::Achieve => authz.may_administer(&owner),
        };
        if owner_route {
            let permit = match edit {
                GoalEdit::Work => self.authorize_goal_work(authz, &owner).await,
                GoalEdit::Achieve => self.authorize_owner_admin(authz, &owner).await,
            };
            return permit.map(GoalEditAuthority::Owner);
        }
        let entry = self
            .authorize_entry_read(authz, EntityId::Goal(prior))
            .await?;
        if entry.owner() != &owner {
            return Err(ProtocolError::forbidden(
                super::pipeline::ENTRY_NOT_FOUND_MESSAGE,
            ));
        }
        let scope = authz
            .owner_scope()
            .filter(|scope| scope.goal_principal().is_some())
            .ok_or_else(|| {
                ProtocolError::forbidden("direct authenticated Goal authority required")
            })?;
        let goal = self
            .storage()
            .goal_command
            .goal_collaboration
            .goal_handle_for_version(scope, prior)
            .await
            .map_err(map_goal_storage_error)?
            .ok_or_else(|| ProtocolError::not_found("Goal not found"))?;
        self.goal_command_permit(
            authz,
            goal,
            crate::authz::hooks::GoalCollaborationChange::Edit,
        )
        .await
        .map(GoalEditAuthority::Goal)
    }

    pub(in crate::engine) fn normalize_goal_request<P: GoalPayload>(
        &self,
        request: GoalCreateRequest<P>,
    ) -> Result<GoalCreatePayloadWriteRequest, ProtocolError> {
        let payload = GoalPayloadWrite::from_payload(request.title, request.text, request.payload)
            .map_err(map_goal_build_error)?;
        Ok(GoalCreatePayloadWriteRequest {
            owner: request.owner,
            topology: request.topology,
            payload: self.normalize_payload_write(payload)?,
            request_id: request.request_id,
            authorship: request.authorship,
            author_self_perspective_id: request.author_self_perspective_id,
        })
    }

    /// Create an Active Goal from a typed payload. An unassigned Goal belongs to its Owner alone.
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` when `authz` cannot access the request Owner or
    /// cannot work the owner's Goals ([`crate::Role::works_goals`]);
    /// `UnknownSchema` when the typed [`GoalPayload`] schema is not registered
    /// as a Goal; `InvalidArgument` for malformed title/text/evidence/parent
    /// references; or `Internal` for storage failures.
    pub async fn create_goal<P>(
        &self,
        authz: &AuthzContext,
        request: GoalCreateRequest<P>,
    ) -> Result<GoalWriteOutcome, ProtocolError>
    where
        P: GoalPayload,
    {
        let permit = self.authorize_goal_work(authz, &request.owner).await?;
        let request = self.normalize_goal_request(request)?;
        self.create_goal_payload_authorized(authz, &permit, &request)
            .await
    }

    /// Create an Active Goal from a dynamic protocol payload.
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` when `authz` cannot access the request Owner or
    /// cannot work the owner's Goals ([`crate::Role::works_goals`]);
    /// `UnknownSchema` when the payload schema is not registered as a Goal;
    /// `InvalidArgument` for malformed target/evidence/parent references; or
    /// `Internal` for storage failures.
    pub async fn create_goal_from_payload_write(
        &self,
        authz: &AuthzContext,
        req: &GoalCreatePayloadWriteRequest,
    ) -> Result<GoalWriteOutcome, ProtocolError> {
        let permit = self.authorize_goal_work(authz, &req.owner).await?;
        let req = GoalCreatePayloadWriteRequest {
            payload: self.normalize_payload_write(req.payload.clone())?,
            ..req.clone()
        };
        self.create_goal_payload_authorized(authz, &permit, &req)
            .await
    }

    /// The stored answer of an exact retry of a committed
    /// [`Self::create_goal_from_payload_write`], or `None` when the request has
    /// not committed. It reads no other store, so a caller looks it up before
    /// reading what a fresh write would need (`Proxiima.Goals.requestReplay`).
    ///
    /// # Errors
    ///
    /// As [`Self::create_goal_from_payload_write`] for authorization, the
    /// payload and a changed replay.
    pub async fn goal_create_replay(
        &self,
        authz: &AuthzContext,
        req: &GoalCreatePayloadWriteRequest,
    ) -> Result<Option<GoalWriteOutcome>, ProtocolError> {
        let permit = self.authorize_goal_work(authz, &req.owner).await?;
        let req = GoalCreatePayloadWriteRequest {
            payload: self.normalize_payload_write(req.payload.clone())?,
            ..req.clone()
        };
        let atomic = self.create_goal_atomic(authz, &permit, &req)?;
        resolve_single_goal_replay(
            &self.storage().goal_command,
            GoalReplayRequest::Create(&atomic),
            GoalEditPermit::Owner(permit.owner_write_permit()),
        )
        .await
    }

    fn create_goal_atomic<'a>(
        &'a self,
        authz: &'a AuthzContext,
        permit: &WritePermit,
        req: &GoalCreatePayloadWriteRequest,
    ) -> Result<CreateGoalAtomicRequest<'a>, ProtocolError> {
        let draft = GoalDraft::active_from_payload_write(
            *permit.owner(),
            req.payload.clone(),
            req.topology.clone(),
            req.authorship.clone(),
            req.request_id.clone(),
        );
        let context = self.goal_atomic_context(authz, req.author_self_perspective_id)?;
        Ok(CreateGoalAtomicRequest {
            draft,
            context,
            write_act_t: None,
        })
    }

    async fn create_goal_payload_authorized(
        &self,
        authz: &AuthzContext,
        permit: &WritePermit,
        req: &GoalCreatePayloadWriteRequest,
    ) -> Result<GoalWriteOutcome, ProtocolError> {
        let atomic = self.create_goal_atomic(authz, permit, req)?;
        if let Some(replay) = resolve_single_goal_replay(
            &self.storage().goal_command,
            GoalReplayRequest::Create(&atomic),
            GoalEditPermit::Owner(permit.owner_write_permit()),
        )
        .await?
        {
            return Ok(replay);
        }
        self.validate_goal_topology_authorized(authz, permit.owner(), &req.topology)
            .await?;
        self.author_self_perspective_authorized(authz, req.author_self_perspective_id)
            .await?;
        self.storage()
            .goal_command
            .goal_write
            .create_goal_atomic(&atomic, permit.owner_write_permit())
            .await
            .map_err(map_goal_storage_error)
    }

    /// Start, release, pause, resume, or abandon a Goal. Abandon applies to
    /// this series alone. Non-closing transitions do not check children;
    /// achievement goes through `mark_goal_achieved`.
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` when `authz` cannot access the request Owner or
    /// cannot work its Goals; `InvalidArgument` (field `goal`) when abandon meets an
    /// open child (`goal has open children: <handle>, ...`, naming each open
    /// child's current head); `InvalidArgument`
    /// or `NotFound` for rejected goal references; or `Internal` for storage
    /// failures.
    pub async fn transition_goal(
        &self,
        authz: &AuthzContext,
        req: &GoalTransitionRequest,
    ) -> Result<GoalWriteOutcome, ProtocolError> {
        self.transition_goal_carrying(authz, req, &[]).await
    }

    /// The stored answer of an exact retry of a committed
    /// [`Self::transition_goal`], or `None` when the request has not
    /// committed. It reads no other store, so a caller looks it up before
    /// reading the prior evidence of other stores (`Proxiima.Goals.requestReplay`).
    ///
    /// # Errors
    ///
    /// As [`Self::transition_goal`] for authorization and a changed replay.
    pub async fn goal_transition_replay(
        &self,
        authz: &AuthzContext,
        req: &GoalTransitionRequest,
    ) -> Result<Option<GoalWriteOutcome>, ProtocolError> {
        let (permit, atomic) = self.prepare_transition(authz, req, &[]).await?;
        resolve_single_goal_replay(
            &self.storage().goal_command,
            GoalReplayRequest::Transition(&atomic),
            permit.permit(),
        )
        .await
    }

    async fn prepare_transition<'a>(
        &'a self,
        authz: &'a AuthzContext,
        req: &GoalTransitionRequest,
        carried_remote_evidence: &[crate::storage_ports::other_stores::ReadOrigin],
    ) -> Result<(GoalEditAuthority, TransitionGoalAtomicRequest<'a>), ProtocolError> {
        let permit = self
            .authorize_goal_edit(authz, req.owner, req.prior_goal_id, GoalEdit::Work)
            .await?;
        let context = self.goal_atomic_context(authz, req.author_self_perspective_id)?;
        let atomic = TransitionGoalAtomicRequest {
            owner: req.owner,
            prior_goal_id: req.prior_goal_id,
            transition: req.transition,
            authorship: req.authorship.clone(),
            request_id: req.request_id.clone(),
            context,
            carried_remote_evidence: carried_remote_evidence.to_vec(),
        };
        Ok((permit, atomic))
    }

    /// [`Self::transition_goal`] for a Goal whose prior version names
    /// evidence of another store: a lifecycle change carries the prior
    /// evidence (`Proxiima.Goals.evidenceRevision`), and
    /// `carried_remote_evidence` holds the caller's reads of it at its source.
    ///
    /// # Errors
    ///
    /// As [`Self::transition_goal`]; `InvalidArgument` when carried evidence
    /// of another store has no read here or is a goal-change Fact.
    pub async fn transition_goal_carrying(
        &self,
        authz: &AuthzContext,
        req: &GoalTransitionRequest,
        carried_remote_evidence: &[crate::storage_ports::other_stores::ReadOrigin],
    ) -> Result<GoalWriteOutcome, ProtocolError> {
        let (permit, atomic) = self
            .prepare_transition(authz, req, carried_remote_evidence)
            .await?;
        if let Some(replay) = resolve_single_goal_replay(
            &self.storage().goal_command,
            GoalReplayRequest::Transition(&atomic),
            permit.permit(),
        )
        .await?
        {
            return Ok(replay);
        }
        self.author_self_perspective_authorized(authz, req.author_self_perspective_id)
            .await?;
        transition_goal_authorized(&self.storage().goal_command, &atomic, permit.permit()).await
    }

    /// Mark an Active or `InProgress` Goal achieved with optional evidence.
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` when `authz` neither administers the request
    /// Owner nor holds a grant on this Goal that works it;
    /// `InvalidArgument` (field `goal`) when a child is
    /// still open (`goal has open children: <handle>, ...`, naming each open
    /// child's current head); `InvalidArgument`
    /// or `NotFound` for rejected references; or `Internal` for storage
    /// failures.
    pub async fn mark_goal_achieved(
        &self,
        authz: &AuthzContext,
        req: &GoalMarkAchievedRequest,
    ) -> Result<GoalWriteOutcome, ProtocolError> {
        self.mark_goal_achieved_carrying(authz, req, &[]).await
    }

    /// [`Self::mark_goal_achieved`] for a Goal whose prior version names
    /// evidence of another store: achieve writes its evidence after the
    /// carried prior evidence (`Proxiima.Goals.evidenceRevision`), and
    /// `carried_remote_evidence` holds the caller's reads of the carried
    /// evidence of other stores.
    ///
    /// # Errors
    ///
    /// As [`Self::mark_goal_achieved`]; `InvalidArgument` when carried
    /// evidence of another store has no read here or is a goal-change Fact.
    pub async fn mark_goal_achieved_carrying(
        &self,
        authz: &AuthzContext,
        req: &GoalMarkAchievedRequest,
        carried_remote_evidence: &[crate::storage_ports::other_stores::ReadOrigin],
    ) -> Result<GoalWriteOutcome, ProtocolError> {
        let (permit, atomic) = self
            .prepare_mark_achieved(authz, req, carried_remote_evidence)
            .await?;
        if let Some(replay) = resolve_single_goal_replay(
            &self.storage().goal_command,
            GoalReplayRequest::Achieve(&atomic),
            permit.permit(),
        )
        .await?
        {
            return Ok(replay);
        }
        self.author_self_perspective_authorized(authz, req.author_self_perspective_id)
            .await?;
        self.validate_goal_evidence_authorized(authz, &req.evidence)
            .await?;
        self.storage()
            .goal_command
            .goal_write
            .achieve_goal_atomic(&atomic, permit.permit())
            .await
            .map_err(|err| map_goal_edit_storage_error(permit.permit(), err))
    }

    /// The stored answer of an exact retry of a committed
    /// [`Self::mark_goal_achieved`], or `None` when the request has not
    /// committed. It reads no other store, so a caller looks it up before
    /// reading what a fresh write would need (`Proxiima.Goals.requestReplay`).
    ///
    /// # Errors
    ///
    /// As [`Self::mark_goal_achieved`] for authorization and a changed replay.
    pub async fn goal_mark_achieved_replay(
        &self,
        authz: &AuthzContext,
        req: &GoalMarkAchievedRequest,
    ) -> Result<Option<GoalWriteOutcome>, ProtocolError> {
        let (permit, atomic) = self.prepare_mark_achieved(authz, req, &[]).await?;
        resolve_single_goal_replay(
            &self.storage().goal_command,
            GoalReplayRequest::Achieve(&atomic),
            permit.permit(),
        )
        .await
    }

    async fn prepare_mark_achieved<'a>(
        &'a self,
        authz: &'a AuthzContext,
        req: &GoalMarkAchievedRequest,
        carried_remote_evidence: &[crate::storage_ports::other_stores::ReadOrigin],
    ) -> Result<(GoalEditAuthority, AchieveGoalAtomicRequest<'a>), ProtocolError> {
        let permit = self
            .authorize_goal_edit(authz, req.owner, req.prior_goal_id, GoalEdit::Achieve)
            .await?;
        let context = self.goal_atomic_context(authz, req.author_self_perspective_id)?;
        let atomic = AchieveGoalAtomicRequest {
            owner: req.owner,
            prior_goal_id: req.prior_goal_id,
            authorship: req.authorship.clone(),
            request_id: req.request_id.clone(),
            context,
            evidence: req.evidence.clone(),
            carried_remote_evidence: carried_remote_evidence.to_vec(),
        };
        Ok((permit, atomic))
    }

    /// Replace the content of an Active or `InProgress` Goal.
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` when `authz` cannot access the request Owner or
    /// cannot work its Goals; `UnknownSchema`
    /// when the replacement payload schema is not registered as a Goal;
    /// `InvalidArgument` or `NotFound` for rejected references; or `Internal`
    /// for storage failures.
    pub async fn modify_goal(
        &self,
        authz: &AuthzContext,
        req: &GoalModifyRequest,
    ) -> Result<GoalWriteOutcome, ProtocolError> {
        self.modify_goal_carrying(authz, req, &[]).await
    }

    /// The stored answer of an exact retry of a committed [`Self::modify_goal`],
    /// or `None` when the request has not committed. It reads no other store,
    /// so a caller looks it up before reading what a fresh write would need
    /// (`Proxiima.Goals.requestReplay`).
    ///
    /// # Errors
    ///
    /// As [`Self::modify_goal`] for authorization, the payload and a changed
    /// replay.
    pub async fn goal_modify_replay(
        &self,
        authz: &AuthzContext,
        req: &GoalModifyRequest,
    ) -> Result<Option<GoalWriteOutcome>, ProtocolError> {
        let (permit, atomic) = self.prepare_goal_modify(authz, req, &[]).await?;
        resolve_single_goal_replay(
            &self.storage().goal_command,
            GoalReplayRequest::Modify(&atomic),
            permit.permit(),
        )
        .await
    }

    async fn prepare_goal_modify<'a>(
        &'a self,
        authz: &'a AuthzContext,
        req: &GoalModifyRequest,
        carried_remote_evidence: &[crate::storage_ports::other_stores::ReadOrigin],
    ) -> Result<(GoalEditAuthority, ModifyGoalAtomicRequest<'a>), ProtocolError> {
        let permit = self
            .authorize_goal_edit(authz, req.owner, req.prior_goal_id, GoalEdit::Work)
            .await?;
        if matches!(permit, GoalEditAuthority::Goal(_)) && req.motivated_by.is_some() {
            return Err(ProtocolError::forbidden(
                "changing Goal motivations requires owner authority",
            ));
        }
        let replacement = self.normalize_payload_write(req.replacement.clone())?;
        let context = self.goal_atomic_context(authz, req.author_self_perspective_id)?;
        let atomic = ModifyGoalAtomicRequest {
            owner: req.owner,
            prior_goal_id: req.prior_goal_id,
            replacement,
            authorship: req.authorship.clone(),
            request_id: req.request_id.clone(),
            context,
            evidence: req.evidence.clone(),
            carried_remote_evidence: carried_remote_evidence.to_vec(),
            motivated_by: req.motivated_by.clone(),
        };
        Ok((permit, atomic))
    }

    /// [`Self::modify_goal`] for a revision that omits `evidence` while the
    /// prior version names evidence of another store: `carried_remote_evidence`
    /// holds the caller's reads of it at its source, and the store carries
    /// another store's id only with such a read (`Proxiima.Goals.changeFactRead`).
    /// The replay declaration stays the omitted list.
    ///
    /// # Errors
    ///
    /// As [`Self::modify_goal`]; `InvalidArgument` when carried evidence of
    /// another store has no read here or is a goal-change Fact.
    pub async fn modify_goal_carrying(
        &self,
        authz: &AuthzContext,
        req: &GoalModifyRequest,
        carried_remote_evidence: &[crate::storage_ports::other_stores::ReadOrigin],
    ) -> Result<GoalWriteOutcome, ProtocolError> {
        let (permit, atomic) = self
            .prepare_goal_modify(authz, req, carried_remote_evidence)
            .await?;
        if let Some(replay) = resolve_single_goal_replay(
            &self.storage().goal_command,
            GoalReplayRequest::Modify(&atomic),
            permit.permit(),
        )
        .await?
        {
            return Ok(replay);
        }
        self.author_self_perspective_authorized(authz, req.author_self_perspective_id)
            .await?;
        if let Some(evidence) = &req.evidence {
            self.validate_goal_evidence_authorized(authz, evidence)
                .await?;
        } else if let GoalEditAuthority::Owner(owner_permit) = &permit {
            let carried = self
                .storage()
                .read_verb
                .goal_read
                .load_goal_evidence(owner_permit.owner_scope(), &req.owner, req.prior_goal_id)
                .await
                .map_err(|err| super::errors::internal_storage_error("load_goal_evidence", &err))?;
            if let Some(ids) = carried {
                // A carried id of another store is admitted by storage against
                // the caller's read of it (`carried_remote_evidence`).
                let evidence: Vec<_> = ids
                    .into_iter()
                    .filter(|id| crate::memory_store_number(id.into_inner()) == self.store_number())
                    .map(GoalEvidenceRef::new)
                    .collect();
                self.validate_goal_evidence_authorized(authz, &evidence)
                    .await?;
            }
        }
        if let Some(motivated_by) = &req.motivated_by {
            let topology = GoalTopologyWrite::new(motivated_by.clone(), Vec::new(), Vec::new())
                .map_err(|err| ProtocolError::invalid_argument("motivated_by", err.to_string()))?;
            self.validate_goal_topology_authorized(authz, &req.owner, &topology)
                .await?;
        }
        self.storage()
            .goal_command
            .goal_write
            .modify_goal_atomic(&atomic, permit.permit())
            .await
            .map_err(|err| map_goal_edit_storage_error(permit.permit(), err))
    }

    /// Create Active child Goals under the named parent.
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` when `authz` cannot access the request Owner or
    /// does not administer it; `UnknownSchema`
    /// when any child payload schema is not registered as a Goal;
    /// `InvalidArgument` or `NotFound` for rejected references; or `Internal`
    /// for storage failures.
    pub async fn decompose_goal(
        &self,
        authz: &AuthzContext,
        req: &GoalDecomposeRequest,
    ) -> Result<DecomposeGoalOutcome, ProtocolError> {
        let (permit, atomic) = self.prepare_decompose(authz, req).await?;
        if let Some(replay) = resolve_decompose_goal_replay(
            &self.storage().goal_command,
            GoalReplayRequest::Decompose(&atomic),
            permit.owner_write_permit(),
        )
        .await?
        {
            return Ok(replay);
        }
        self.validate_goal_topology_authorized(authz, permit.owner(), &req.topology)
            .await?;
        self.validate_goal_evidence_authorized(
            authz,
            atomic.children.iter().flat_map(|child| &child.evidence),
        )
        .await?;
        self.author_self_perspective_authorized(authz, req.author_self_perspective_id)
            .await?;
        self.storage()
            .goal_command
            .goal_write
            .decompose_goal_atomic(&atomic, permit.owner_write_permit())
            .await
            .map_err(map_goal_storage_error)
    }

    /// The stored answer of an exact retry of a committed
    /// [`Self::decompose_goal`], or `None` when the request has not committed.
    /// It reads no other store, so a caller looks it up before reading what a
    /// fresh write would need (`Proxiima.Goals.requestReplay`).
    ///
    /// # Errors
    ///
    /// As [`Self::decompose_goal`] for authorization, the payloads and a
    /// changed replay.
    pub async fn goal_decompose_replay(
        &self,
        authz: &AuthzContext,
        req: &GoalDecomposeRequest,
    ) -> Result<Option<DecomposeGoalOutcome>, ProtocolError> {
        let (permit, atomic) = self.prepare_decompose(authz, req).await?;
        resolve_decompose_goal_replay(
            &self.storage().goal_command,
            GoalReplayRequest::Decompose(&atomic),
            permit.owner_write_permit(),
        )
        .await
    }

    async fn prepare_decompose<'a>(
        &'a self,
        authz: &'a AuthzContext,
        req: &GoalDecomposeRequest,
    ) -> Result<(WritePermit, DecomposeGoalAtomicRequest<'a>), ProtocolError> {
        let permit = self.authorize_owner_admin(authz, &req.owner).await?;
        let children = req
            .children
            .try_map(|child| self.normalize_child_goal_draft(child))?;
        let context = self.goal_atomic_context(authz, req.author_self_perspective_id)?;
        let atomic = DecomposeGoalAtomicRequest {
            owner: *permit.owner(),
            parent_goal_id: req.parent_goal_id,
            authorship: req.authorship.clone(),
            context,
            topology: req.topology.clone(),
            children,
        };
        Ok((permit, atomic))
    }

    /// Prepare a publication stamp for a listenable Goal change.
    ///
    /// The stamp binds what [`Self::resolve_publication`] binds for any other
    /// listenable Fact: the configured source, the token-certified model id
    /// (never the caller's label) and the host's extension attributes, under
    /// this engine's limits. Storage composes the payload itself, because the
    /// version's `t` and the series handle are minted inside its transaction.
    pub(in crate::engine) fn goal_atomic_context<'a, A>(
        &'a self,
        authority: &'a A,
        author_self_perspective_id: Option<MemoryId>,
    ) -> Result<GoalAtomicContext<'a>, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        let listenable = self
            .registry()
            .lookup_payload(
                &GoalChangeV1::schema_id(),
                SchemaVersion::new(GoalChangeV1::SCHEMA_VERSION),
                PayloadKind::Fact,
            )
            .is_some_and(|schema| schema.listenable);
        let publication = if listenable {
            let source = self
                .publication
                .source
                .as_ref()
                .expect("engine composition binds a source for every listenable schema");
            let authz = self.operation_authority(authority)?.authz();
            Some(PublicationStamp::new(
                source,
                authz.trusted_model_id(),
                authz.publication_extensions(),
                self.publication.limits,
            ))
        } else {
            None
        };
        Ok(GoalAtomicContext {
            registry: self.registry(),
            author_self_perspective_id,
            publication,
        })
    }

    pub(in crate::engine) fn normalize_payload_write(
        &self,
        mut payload_write: GoalPayloadWrite,
    ) -> Result<GoalPayloadWrite, ProtocolError> {
        let schema = self
            .registry()
            .lookup_payload(
                &payload_write.schema_id,
                payload_write.schema_version,
                PayloadKind::Goal,
            )
            .ok_or_else(|| {
                ProtocolError::unknown_schema(
                    payload_write.schema_id.as_str(),
                    payload_write.schema_version.into_inner(),
                )
            })?;
        if schema.sidecar_table.is_none() {
            payload_write.sidecar_payload = None;
        }
        Ok(payload_write)
    }

    async fn validate_goal_topology_authorized(
        &self,
        authz: &AuthzContext,
        goal_owner: &crate::OwnerId,
        topology: &GoalTopologyWrite,
    ) -> Result<(), ProtocolError> {
        self.validate_goal_topology_authorized_visible(authz, goal_owner, topology, &[])
            .await
    }

    pub(in crate::engine) async fn validate_goal_topology_authorized_visible(
        &self,
        authz: &AuthzContext,
        goal_owner: &crate::OwnerId,
        topology: &GoalTopologyWrite,
        written: &[MemoryId],
    ) -> Result<(), ProtocolError> {
        for motivation in topology.motivated_by() {
            let perspective = motivation.perspective_id();
            if !written.contains(&perspective) {
                self.motivated_by_authorized(authz, goal_owner, perspective)
                    .await?;
            }
        }
        let mut held: Vec<EntityId> = Vec::new();
        for item in topology.evidence() {
            match item.remote_origin() {
                Some(origin) => {
                    origin.pin_target("evidence")?;
                }
                None if !written.contains(&item.memory_id()) => {
                    held.push(EntityId::Memory(item.memory_id()));
                }
                None => {}
            }
        }
        self.authorize_entry_reads(authz, &held).await?;
        Ok(())
    }

    fn normalize_child_goal_draft(
        &self,
        child: &ChildGoalDraft,
    ) -> Result<ChildGoalDraft, ProtocolError> {
        Ok(ChildGoalDraft {
            payload: self.normalize_payload_write(child.payload.clone())?,
            evidence: child.evidence.clone(),
            request_id: child.request_id.clone(),
        })
    }

    // `Causa.goal_motivations_valid`.
    async fn motivated_by_authorized(
        &self,
        authz: &AuthzContext,
        goal_owner: &crate::OwnerId,
        memory_id: MemoryId,
    ) -> Result<MemoryId, ProtocolError> {
        let home_owner = self
            .storage()
            .goal_command
            .owner_access_read
            .home_owner(authz.owner_scope(), EntityId::Memory(memory_id))
            .await
            .map_err(|err| ProtocolError::internal(format!("home_owner: {err}")))?
            .ok_or_else(|| ProtocolError::forbidden("entry not found"))?;
        if &home_owner != goal_owner {
            return Err(ProtocolError::forbidden("entry not found"));
        }
        self.authorize_owner_read(authz, &home_owner, MemoryKind::Perspective)
            .await?;
        self.require_perspective_kind(authz, &home_owner, memory_id, "motivated_by")
            .await?;
        Ok(memory_id)
    }

    pub(in crate::engine) async fn author_self_perspective_authorized(
        &self,
        authz: &AuthzContext,
        memory_id: Option<MemoryId>,
    ) -> Result<(), ProtocolError> {
        // Callers build `GoalAtomicContext` from the raw request value before
        // the replay probe, so this admits rather than normalizes. Returning
        // `()` keeps a future normalization from being silently discarded.
        let Some(memory_id) = memory_id else {
            return Ok(());
        };
        let home_owner = self
            .storage()
            .goal_command
            .owner_access_read
            .home_owner(authz.owner_scope(), EntityId::Memory(memory_id))
            .await
            .map_err(|err| ProtocolError::internal(format!("home_owner: {err}")))?
            .ok_or_else(|| ProtocolError::forbidden("entry not found"))?;
        self.authorize_owner_read(authz, &home_owner, MemoryKind::Perspective)
            .await?;
        self.require_perspective_kind(authz, &home_owner, memory_id, "author_self_perspective_id")
            .await?;
        Ok(())
    }

    /// Local evidence needs caller read authority. Storage rechecks its live kind in the transaction.
    async fn validate_goal_evidence_authorized<'a>(
        &self,
        authz: &AuthzContext,
        evidence: impl IntoIterator<Item = &'a GoalEvidenceRef>,
    ) -> Result<(), ProtocolError> {
        let mut held: Vec<EntityId> = Vec::new();
        for item in evidence {
            match item.remote_origin() {
                Some(origin) => {
                    origin.pin_target("evidence")?;
                }
                None => held.push(EntityId::Memory(item.memory_id())),
            }
        }
        self.authorize_entry_reads(authz, &held).await?;
        Ok(())
    }

    async fn require_perspective_kind(
        &self,
        authz: &AuthzContext,
        owner: &crate::OwnerId,
        memory_id: MemoryId,
        field: &'static str,
    ) -> Result<(), ProtocolError> {
        let kind = self
            .load_required_memory_kind(authz.owner_scope(), owner, memory_id)
            .await?;
        if kind != EntityKind::Perspective {
            return Err(ProtocolError::invalid_argument(
                field,
                "target must be a Perspective",
            ));
        }
        Ok(())
    }
}

fn map_goal_build_error(err: GoalWriteBuildError) -> ProtocolError {
    match err {
        GoalWriteBuildError::InvalidTitle(_) => {
            ProtocolError::invalid_argument("title", err.to_string())
        }
        GoalWriteBuildError::InvalidText(_) => {
            ProtocolError::invalid_argument("text", err.to_string())
        }
    }
}

async fn resolve_single_goal_replay(
    ports: &GoalCommandStoragePorts,
    req: GoalReplayRequest<'_, '_>,
    permit: GoalEditPermit<'_>,
) -> Result<Option<GoalWriteOutcome>, ProtocolError> {
    resolve_goal_replay_shaped(ports, req, permit, GoalReplayOutcome::into_goal).await
}

async fn resolve_decompose_goal_replay(
    ports: &GoalCommandStoragePorts,
    req: GoalReplayRequest<'_, '_>,
    permit: &OwnerWritePermit,
) -> Result<Option<DecomposeGoalOutcome>, ProtocolError> {
    resolve_goal_replay_shaped(
        ports,
        req,
        GoalEditPermit::Owner(permit),
        GoalReplayOutcome::into_decompose,
    )
    .await
}

async fn resolve_goal_replay_shaped<T>(
    ports: &GoalCommandStoragePorts,
    req: GoalReplayRequest<'_, '_>,
    permit: GoalEditPermit<'_>,
    shape: fn(GoalReplayOutcome) -> Result<T, &'static str>,
) -> Result<Option<T>, ProtocolError> {
    let Some(outcome) = ports
        .goal_write
        .resolve_goal_replay(req, permit)
        .await
        .map_err(|err| map_goal_edit_storage_error(permit, err))?
    else {
        return Ok(None);
    };
    shape(outcome).map(Some).map_err(ProtocolError::internal)
}

pub(in crate::engine) async fn transition_goal_authorized(
    ports: &GoalCommandStoragePorts,
    req: &TransitionGoalAtomicRequest<'_>,
    permit: GoalEditPermit<'_>,
) -> Result<GoalWriteOutcome, ProtocolError> {
    ports
        .goal_write
        .transition_goal_atomic(req, permit)
        .await
        .map_err(|err| map_goal_edit_storage_error(permit, err))
}

fn map_goal_edit_storage_error(permit: GoalEditPermit<'_>, error: StorageError) -> ProtocolError {
    match (permit, error) {
        (GoalEditPermit::Goal(_), StorageError::GoalChildrenOpen { .. }) => {
            ProtocolError::invalid_argument(
                "goal",
                "Goal completion requirements are not satisfied",
            )
        }
        (_, error) => map_goal_storage_error(error),
    }
}

/// Goal storage errors for the standalone and unit-of-work paths alike.
pub(in crate::engine) fn map_goal_storage_error(err: StorageError) -> ProtocolError {
    // Evidence passed the entry gate, which resolves a home in either state
    // (or, in a unit of work, named a slot that replayed a forgotten memory);
    // a row the owner transaction cannot see is forgotten (or went away), and
    // the caller gets the gate's answer for an unknown id.
    if let StorageError::ConstraintViolation(message) = &err
        && message == crate::verbs::goal_write::EVIDENCE_DOES_NOT_EXIST
    {
        return ProtocolError::forbidden(super::pipeline::ENTRY_NOT_FOUND_MESSAGE);
    }
    super::errors::map_write_storage_error(err, "goal", "goal write referenced row not found")
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::error::ErrorCode;
    use crate::verbs::goal_write::{
        GoalEvidenceRef, GoalMotivationRef, GoalTopologyWrite, SystemOrigin,
    };
    use crate::{Engine, GoalId, OwnerId, SchemaId, SchemaVersion, SpiiceRegistry};

    fn engine() -> Engine {
        Engine::new_or_panic_for_tests(
            SpiiceRegistry::new().freeze_or_panic_for_tests(),
            crate::StoragePorts::rejecting_for_tests(),
        )
    }

    #[test]
    fn goal_tree_refusals_map_to_invalid_argument() {
        let a = GoalId::new(uuid::Uuid::from_u128(0x0001));
        let b = GoalId::new(uuid::Uuid::from_u128(0x0002));
        let err = map_goal_storage_error(StorageError::GoalChildrenOpen { open: vec![a, b] });
        assert_eq!(err.code, ErrorCode::InvalidArgument);
        assert_eq!(
            err.message,
            "invalid argument goal: goal has open children: \
             00000000-0000-0000-0000-000000000001, 00000000-0000-0000-0000-000000000002"
        );
    }

    fn owner() -> crate::OwnerId {
        OwnerId::from(crate::UserId::new(uuid::Uuid::now_v7()))
    }

    fn goal_id() -> GoalId {
        GoalId::new(uuid::Uuid::now_v7())
    }

    fn memory_id() -> MemoryId {
        MemoryId::new(crate::new_memory_uuid(0))
    }

    fn request_id(label: &str) -> IdempotencyKey {
        IdempotencyKey::new(label).expect("valid idempotency key")
    }

    fn payload_write() -> GoalPayloadWrite {
        GoalPayloadWrite {
            schema_id: SchemaId::new("test/goal".to_string()),
            schema_version: SchemaVersion::new(1),
            title: "Test".into(),
            text: "Test goal".into(),
            payload: Vec::new(),
            sidecar_payload: None,
        }
    }

    fn topology(target: MemoryId) -> GoalTopologyWrite {
        GoalTopologyWrite::new(
            vec![GoalMotivationRef::perspective(target)],
            Vec::new(),
            Vec::new(),
        )
        .expect("test topology")
    }

    fn tool_authorship() -> GoalAuthorship {
        GoalAuthorship::System(SystemOrigin::Tool)
    }

    fn assert_forbidden(err: &ProtocolError) {
        assert_eq!(err.code, ErrorCode::Forbidden);
    }

    #[tokio::test]
    async fn create_goal_from_payload_write_denies_a_context_without_access() {
        let owner = owner();
        let req = GoalCreatePayloadWriteRequest {
            owner,
            topology: topology(memory_id()),
            payload: payload_write(),
            request_id: request_id("create"),
            authorship: tool_authorship(),
            author_self_perspective_id: None,
        };
        let err = engine()
            .create_goal_from_payload_write(&crate::test_fixtures::no_access_context(), &req)
            .await
            .expect_err("a context without access must fail before schema or storage");
        assert_forbidden(&err);
    }

    #[tokio::test]
    async fn transition_goal_denies_a_context_without_access() {
        let owner = owner();
        let req = GoalTransitionRequest {
            owner,
            prior_goal_id: goal_id(),
            transition: GoalTransitionKind::Pause {
                pending: crate::PendingWork::Keep,
            },
            authorship: GoalAuthorship::User,
            request_id: request_id("transition"),
            author_self_perspective_id: None,
        };
        let err = engine()
            .transition_goal(&crate::test_fixtures::no_access_context(), &req)
            .await
            .expect_err("a context without access must fail before storage");
        assert_forbidden(&err);
    }

    #[tokio::test]
    async fn modify_goal_denies_a_context_without_access() {
        let owner = owner();
        let req = GoalModifyRequest {
            owner,
            prior_goal_id: goal_id(),
            replacement: payload_write(),
            authorship: GoalAuthorship::User,
            request_id: request_id("modify"),
            evidence: None,
            motivated_by: None,
            author_self_perspective_id: None,
        };
        let err = engine()
            .modify_goal(&crate::test_fixtures::no_access_context(), &req)
            .await
            .expect_err("a context without access must fail before schema or storage");
        assert_forbidden(&err);
    }

    #[tokio::test]
    async fn mark_goal_achieved_denies_a_context_without_access() {
        let owner = owner();
        let req = GoalMarkAchievedRequest {
            owner,
            prior_goal_id: goal_id(),
            authorship: tool_authorship(),
            request_id: request_id("achieved"),
            evidence: vec![GoalEvidenceRef::new(memory_id())],
            author_self_perspective_id: None,
        };
        let err = engine()
            .mark_goal_achieved(&crate::test_fixtures::no_access_context(), &req)
            .await
            .expect_err("a context without access must fail before storage");
        assert_forbidden(&err);
    }

    #[tokio::test]
    async fn decompose_goal_denies_a_context_without_access() {
        let owner = owner();
        let req = GoalDecomposeRequest {
            owner,
            parent_goal_id: goal_id(),
            authorship: tool_authorship(),
            topology: topology(memory_id()),
            children: proxiima_core::verbs::goal_write::ChildGoalDrafts::new(vec![
                ChildGoalDraft {
                    payload: payload_write(),
                    evidence: Vec::new(),
                    request_id: request_id("decompose-child"),
                },
            ])
            .expect("admitted children"),
            author_self_perspective_id: None,
        };
        let err = engine()
            .decompose_goal(&crate::test_fixtures::no_access_context(), &req)
            .await
            .expect_err("a context without access must fail before target lookup or storage");
        assert_forbidden(&err);
    }
}
