use super::Engine;
use super::naming::Naming;
use crate::authz::hooks::GoalCollaborationChange;
use crate::authz::{AuthzContext, AuthzInput, AuthzOperation, AuthzOutcome};
use crate::error::ProtocolError;
use crate::{
    EntityId, GoalAudienceGrantInput, GoalCommandPermit, GoalHandle, GoalPublicationInput,
    GoalWorkBindingInput, MemoryId, OwnerId,
};

impl Engine {
    /// Start an independent A/P series from one exact readable version.
    /// Cross-owner use also needs explicit source-owner fork consent.
    ///
    /// # Errors
    /// Refuses immutable Facts, restricted authentication, missing source-use
    /// or destination authority, unsupported copy schemas and stale consent.
    pub async fn fork_memory(
        &self,
        authz: &AuthzContext,
        request: &crate::ForkMemoryRequest,
    ) -> Result<crate::ForkMemoryOutcome, ProtocolError> {
        self.operation_authority(authz)?;
        let scope = authz
            .owner_scope()
            .filter(|scope| scope.goal_principal().is_some())
            .ok_or_else(|| {
                ProtocolError::forbidden("direct authenticated fork authority required")
            })?;
        let source = self
            .authorize_source_reads(authz, &[request.source])
            .await?
            .remove(0);
        let kind = match source.kind() {
            crate::EntityKind::Abstraction => crate::MemoryKind::Abstraction,
            crate::EntityKind::Perspective => crate::MemoryKind::Perspective,
            crate::EntityKind::Fact | crate::EntityKind::Goal => {
                return Err(ProtocolError::invalid_argument(
                    "source",
                    "only A/P versions can be forked",
                ));
            }
        };
        // The anchor is a source the caller names: live as well as readable. A caller who reads
        // it only through a Goal's publication cannot see its owner's rows; storage's live anchor
        // read refuses a forgotten one for it, without the handle.
        if authz.may_read(source.owner(), kind) {
            self.load_required_memory_kind(Some(scope), source.owner(), request.source)
                .await?;
        }
        let destination = match request.destination {
            crate::MemoryDestination::Owner(owner) => crate::ForkDestinationPermit::Owner(
                self.authorize_write(authz, &owner, kind, Naming::Committed)
                    .await?
                    .into_owner_write(),
            ),
            crate::MemoryDestination::WorkingGoal(goal) => {
                crate::ForkDestinationPermit::WorkingGoal(
                    self.goal_command_permit(authz, goal, GoalCollaborationChange::Fork)
                        .await?,
                )
            }
        };
        let owner = match &destination {
            crate::ForkDestinationPermit::Owner(write) => *write.owner(),
            crate::ForkDestinationPermit::WorkingGoal(command) => command.controller(),
        };
        let schema = source.schema_id().ok_or_else(|| {
            ProtocolError::invalid_argument("source", "source schema metadata is unavailable")
        })?;
        let (queued_spaces, _write_guard) = self
            .embedding_spaces_for_write(&owner, schema.as_str())
            .await?;
        let other_store_pins = request
            .other_store_pins
            .iter()
            .map(|origin| origin.pin_target("source"))
            .collect::<Result<Vec<_>, _>>()?;
        let permit = crate::ForkCommandPermit::new(
            scope.clone(),
            request.source,
            *source.owner(),
            destination,
            queued_spaces,
            authz.bound_reads(),
            other_store_pins,
        );
        self.storage()
            .goal_command
            .goal_collaboration
            .fork_memory(request, &permit)
            .await
            .map_err(super::goal_write::map_goal_storage_error)
    }

    pub(super) async fn goal_command_permit(
        &self,
        authz: &AuthzContext,
        goal: GoalHandle,
        change: GoalCollaborationChange,
    ) -> Result<GoalCommandPermit, ProtocolError> {
        self.operation_authority(authz)?;
        let scope = authz
            .owner_scope()
            .filter(|scope| scope.goal_principal().is_some())
            .ok_or_else(|| {
                ProtocolError::forbidden("direct authenticated Goal authority required")
            })?;
        let controller = self
            .storage()
            .goal_command
            .goal_collaboration
            .controller_owner(scope, goal)
            .await
            .map_err(super::goal_write::map_goal_storage_error)?;
        let Some(controller) = controller else {
            return Err(self.goal_not_found(scope, goal, change).await?);
        };
        let shown = authz.shown();
        let input = AuthzInput {
            authz: &shown,
            requested: &controller,
            resolved: &controller,
            operation: AuthzOperation::GoalCollaboration { goal, change },
        };
        if let Err(error) = self.registry.run_authorization_vetoes(&input) {
            self.registry
                .run_authorization_observers(&input, AuthzOutcome::DeniedVeto);
            return Err(error);
        }
        self.registry
            .run_authorization_observers(&input, AuthzOutcome::Allowed);
        Ok(GoalCommandPermit::new(scope.clone(), goal, controller))
    }

    /// Whether the Goal route of an achievement would admit `authz` to edit
    /// the Goal `goal` of `controller`, without observing a decision: a
    /// direct Goal principal whom the host vetoes admit to read the Goal, as
    /// the write's entry read asks them on its home owner
    /// ([`Self::authorize_entry_read`]), and then to run the Goal command
    /// ([`Self::goal_command_permit`]). Its grant is storage's to read.
    pub(in crate::engine) fn goal_edit_route_admitted(
        &self,
        authz: &AuthzContext,
        goal: GoalHandle,
        controller: OwnerId,
    ) -> bool {
        if self.operation_authority(authz).is_err()
            || authz
                .owner_scope()
                .is_none_or(|scope| scope.goal_principal().is_none())
        {
            return false;
        }
        let shown = authz.shown();
        [
            AuthzOperation::GoalRead,
            AuthzOperation::GoalCollaboration {
                goal,
                change: GoalCollaborationChange::Edit,
            },
        ]
        .into_iter()
        .all(|operation| {
            self.registry
                .run_authorization_vetoes(&AuthzInput {
                    authz: &shown,
                    requested: &controller,
                    resolved: &controller,
                    operation,
                })
                .is_ok()
        })
    }

    /// The refusal for a handle that names no Goal head: when it is a Goal
    /// revision the caller can read, the answer names the field that carries
    /// the Goal's own handle.
    async fn goal_not_found(
        &self,
        scope: &crate::OwnerScope,
        goal: GoalHandle,
        change: GoalCollaborationChange,
    ) -> Result<ProtocolError, ProtocolError> {
        let revision = self
            .storage()
            .goal_command
            .goal_collaboration
            .goal_handle_for_version(scope, crate::GoalId::new(goal.into_inner()))
            .await
            .map_err(super::goal_write::map_goal_storage_error)?;
        Ok(match revision {
            Some(_) => ProtocolError::invalid_argument(
                change.goal_field(),
                "this is a Goal revision's handle (`handle`); pass the Goal's own `goal_handle`",
            ),
            None => ProtocolError::not_found("Goal not found"),
        })
    }

    /// Grant a person or a group bounded access to one Goal's publications and work.
    ///
    /// # Errors
    /// Refuses restricted authentication, host vetoes, stale authority, and
    /// grants exceeding the caller's current authority at commit.
    pub async fn grant_goal_access(
        &self,
        authz: &AuthzContext,
        input: &GoalAudienceGrantInput,
    ) -> Result<(), ProtocolError> {
        let permit = self
            .goal_command_permit(authz, input.goal, GoalCollaborationChange::GrantAccess)
            .await?;
        self.storage()
            .goal_command
            .goal_collaboration
            .grant_access(input, &permit)
            .await
            .map_err(super::goal_write::map_goal_storage_error)
    }

    /// Remove one subject's Goal route; independent routes remain effective.
    ///
    /// # Errors
    /// Refuses absent Goals, host vetoes, and callers without fresh Goal
    /// audience-management authority.
    pub async fn revoke_goal_access(
        &self,
        authz: &AuthzContext,
        goal: GoalHandle,
        subject: OwnerId,
    ) -> Result<(), ProtocolError> {
        let permit = self
            .goal_command_permit(authz, goal, GoalCollaborationChange::RevokeAccess)
            .await?;
        self.storage()
            .goal_command
            .goal_collaboration
            .revoke_access(goal, subject, &permit)
            .await
            .map_err(super::goal_write::map_goal_storage_error)
    }

    /// Publish an exact admission with the source owner's explicit consent.
    /// Consent covers the Goal's current and future managed audience.
    ///
    /// # Errors
    /// Refuses unreadable sources, missing source administration, host
    /// vetoes, and stale source or Goal authority.
    pub async fn publish_to_goal(
        &self,
        authz: &AuthzContext,
        input: &GoalPublicationInput,
    ) -> Result<(), ProtocolError> {
        let source_entry = self
            .authorize_entry_read(authz, EntityId::Memory(input.memory))
            .await?;
        let source = self
            .authorize_goal_source(authz, *source_entry.owner())
            .await?;
        let permit = self
            .goal_command_permit(authz, input.goal, GoalCollaborationChange::Publish)
            .await?;
        self.storage()
            .goal_command
            .goal_collaboration
            .publish(input, &permit, &source)
            .await
            .map_err(super::goal_write::map_goal_storage_error)
    }

    /// Withdraw one exact publication without deleting the owner's memory.
    ///
    /// # Errors
    /// Refuses host vetoes and callers lacking current Goal-management or
    /// source-owner authority.
    pub async fn unpublish_from_goal(
        &self,
        authz: &AuthzContext,
        goal: GoalHandle,
        memory: MemoryId,
    ) -> Result<(), ProtocolError> {
        let permit = self
            .goal_command_permit(authz, goal, GoalCollaborationChange::Unpublish)
            .await?;
        self.storage()
            .goal_command
            .goal_collaboration
            .unpublish(goal, memory, &permit)
            .await
            .map_err(super::goal_write::map_goal_storage_error)
    }

    /// Delegate editing of one series through a same-owner working Goal.
    ///
    /// # Errors
    /// Refuses missing source administration, host vetoes, cross-owner
    /// bindings, and stale source or Goal authority.
    pub async fn bind_goal_work(
        &self,
        authz: &AuthzContext,
        input: &GoalWorkBindingInput,
    ) -> Result<(), ProtocolError> {
        let permit = self
            .goal_command_permit(authz, input.goal, GoalCollaborationChange::BindWork)
            .await?;
        let source = self
            .authorize_goal_source(authz, permit.controller())
            .await?;
        self.storage()
            .goal_command
            .goal_collaboration
            .bind_work(input, &permit, &source)
            .await
            .map_err(super::goal_write::map_goal_storage_error)
    }

    /// Remove a work binding; this does not erase its independent series.
    ///
    /// # Errors
    /// Refuses host vetoes and callers without fresh Goal-management or
    /// source-owner authority.
    pub async fn unbind_goal_work(
        &self,
        authz: &AuthzContext,
        input: &GoalWorkBindingInput,
    ) -> Result<(), ProtocolError> {
        let permit = self
            .goal_command_permit(authz, input.goal, GoalCollaborationChange::UnbindWork)
            .await?;
        self.storage()
            .goal_command
            .goal_collaboration
            .unbind_work(input, &permit)
            .await
            .map_err(super::goal_write::map_goal_storage_error)
    }

    async fn authorize_goal_source(
        &self,
        authz: &AuthzContext,
        owner: OwnerId,
    ) -> Result<crate::storage_ports::OwnerWritePermit, ProtocolError> {
        let permit = self.authorize_owner_admin(authz, &owner).await?;
        if *permit.owner() != owner
            || !(OwnerId::from(authz.subject()) == owner || authz.may_manage(&owner))
        {
            return Err(ProtocolError::forbidden(
                "source-owner sharing authority required",
            ));
        }
        Ok(permit.into_owner_write())
    }
}
