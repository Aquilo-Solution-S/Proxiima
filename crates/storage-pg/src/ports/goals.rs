use proxiima_core::goal_collaboration::GoalEditPermit;
use proxiima_core::read_models::ActiveGoalSummary;
use proxiima_core::storage_ports::{
    GoalReadPort, GoalWritePort, OwnerWritePermit, RepeatedGoalEdit, StoredGoal,
};
use proxiima_core::verbs::goal_write::{
    AchieveGoalAtomicRequest, CreateGoalAtomicRequest, DecomposeGoalAtomicRequest,
    DecomposeGoalOutcome, GoalReplayOutcome, GoalReplayRequest, GoalWriteOutcome,
    ModifyGoalAtomicRequest, TransitionGoalAtomicRequest,
};
use proxiima_core::{GoalHandle, GoalId, MemoryId, OwnerId, OwnerScope, StorageError, WriteSpaces};

use super::validate_permit_owner;
use crate::error::with_bounded_retry;
use crate::{PgStorage, verbs};

fn validate_edit_permit(permit: &GoalEditPermit<'_>, owner: &OwnerId) -> Result<(), StorageError> {
    if permit.owner() != *owner {
        return Err(StorageError::ConstraintViolation(
            "Goal edit permit owner does not match request".into(),
        ));
    }
    if let Some(owner_permit) = permit.owner_write() {
        super::validate_permit_owner(owner_permit, owner)?;
    }
    Ok(())
}

async fn resolve_edit_replay(
    storage: &PgStorage,
    request: GoalReplayRequest<'_, '_>,
    permit: GoalEditPermit<'_>,
    prior: proxiima_core::GoalId,
) -> Result<Option<GoalReplayOutcome>, StorageError> {
    use crate::verbs::goal_write::authority::{
        GoalEditWork, begin_goal_edit, revalidate_goal_edit,
    };
    // A probe writes no version, so it queues none and admits no route.
    let spaces = WriteSpaces::declined();
    let GoalEditWork { mut tx, fence, .. } =
        begin_goal_edit(storage, permit, prior, &[], &[], None, &spaces).await?;
    let result =
        verbs::goal_write::resolve_goal_command_replay_on(&mut tx, request, &permit).await?;
    revalidate_goal_edit(storage, &mut tx, fence.as_ref()).await?;
    crate::owner_scope::finish_transaction(tx, Ok(result)).await
}

#[async_trait::async_trait]
impl GoalWritePort for PgStorage {
    async fn resolve_goal_replay(
        &self,
        req: GoalReplayRequest<'_, '_>,
        permit: GoalEditPermit<'_>,
    ) -> Result<Option<GoalReplayOutcome>, StorageError> {
        validate_edit_permit(&permit, &req.owner())?;
        match permit {
            GoalEditPermit::Owner(owner) => {
                let mut tx = crate::owner_scope::begin_owner_transaction(
                    &self.pool,
                    crate::owner_scope::require_owner_scope(owner.owner_scope())?,
                )
                .await?;
                let result =
                    verbs::goal_write::resolve_goal_command_replay_on(&mut tx, req, &permit).await;
                crate::owner_scope::finish_transaction(tx, result).await
            }
            GoalEditPermit::Goal(_) => {
                let prior = match req {
                    GoalReplayRequest::Transition(request) => request.prior_goal_id,
                    GoalReplayRequest::Achieve(request) => request.prior_goal_id,
                    GoalReplayRequest::Modify(request) => request.prior_goal_id,
                    GoalReplayRequest::Create(_) | GoalReplayRequest::Decompose(_) => {
                        return Err(StorageError::NotFound);
                    }
                };
                resolve_edit_replay(self, req, permit, prior).await
            }
        }
    }

    async fn create_goal_atomic(
        &self,
        req: &CreateGoalAtomicRequest<'_>,
        spaces: &WriteSpaces,
        permit: &OwnerWritePermit,
    ) -> Result<GoalWriteOutcome, StorageError> {
        validate_permit_owner(permit, &req.draft.owner())?;
        verbs::goal_write::create_goal_atomic(self, req, spaces, permit, self.store_number).await
    }

    async fn transition_goal_atomic(
        &self,
        req: &TransitionGoalAtomicRequest<'_>,
        spaces: &WriteSpaces,
        permit: GoalEditPermit<'_>,
    ) -> Result<GoalWriteOutcome, StorageError> {
        validate_edit_permit(&permit, &req.owner)?;
        verbs::goal_write::transition_goal_atomic(self, req, spaces, &permit, self.store_number)
            .await
    }

    async fn achieve_goal_atomic(
        &self,
        req: &AchieveGoalAtomicRequest<'_>,
        spaces: &WriteSpaces,
        permit: GoalEditPermit<'_>,
    ) -> Result<GoalWriteOutcome, StorageError> {
        validate_edit_permit(&permit, &req.owner)?;
        verbs::goal_write::achieve_goal_atomic(self, req, spaces, &permit, self.store_number).await
    }

    async fn modify_goal_atomic(
        &self,
        req: &ModifyGoalAtomicRequest<'_>,
        spaces: &WriteSpaces,
        permit: GoalEditPermit<'_>,
    ) -> Result<GoalWriteOutcome, StorageError> {
        validate_edit_permit(&permit, &req.owner)?;
        verbs::goal_write::modify_goal_atomic(self, req, spaces, &permit, self.store_number).await
    }

    async fn decompose_goal_atomic(
        &self,
        req: &DecomposeGoalAtomicRequest<'_>,
        spaces: &WriteSpaces,
        permit: &OwnerWritePermit,
    ) -> Result<DecomposeGoalOutcome, StorageError> {
        validate_permit_owner(permit, &req.owner)?;
        verbs::goal_write::decompose_goal_atomic(self, req, spaces, permit, self.store_number).await
    }

    async fn goal_in_either_state(
        &self,
        owner_scope: Option<&OwnerScope>,
        named: GoalId,
    ) -> Result<Option<StoredGoal>, StorageError> {
        verbs::goal_forget::goal_in_either_state(&self.pool, owner_scope, named).await
    }

    async fn edited_goal_version(
        &self,
        owner_scope: Option<&OwnerScope>,
        goal: GoalHandle,
        repeats: Option<RepeatedGoalEdit<'_>>,
    ) -> Result<Option<GoalId>, StorageError> {
        verbs::goal_write::edited_goal_version(&self.pool, owner_scope, goal, repeats).await
    }

    async fn forget_goal(
        &self,
        goal: GoalHandle,
        permit: &OwnerWritePermit,
    ) -> Result<(), StorageError> {
        with_bounded_retry(|| verbs::goal_forget::forget_goal(self, goal, permit)).await
    }

    async fn restore_goal(
        &self,
        goal: GoalHandle,
        spaces: &WriteSpaces,
        permit: &OwnerWritePermit,
    ) -> Result<bool, StorageError> {
        with_bounded_retry(|| verbs::goal_forget::restore_goal(self, goal, spaces, permit)).await
    }
}

#[async_trait::async_trait]
impl GoalReadPort for PgStorage {
    async fn list_active_goals(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        read_owners: &[OwnerId],
        self_perspective_memory_id: MemoryId,
        limit: usize,
    ) -> Result<Vec<ActiveGoalSummary>, StorageError> {
        let mut read = crate::owner_scope::begin_owner_read(&self.pool, owner_scope).await?;
        verbs::active_goals::list_active_goals_on_connection(
            &mut read,
            read_owners,
            self_perspective_memory_id,
            limit,
        )
        .await
    }
}
