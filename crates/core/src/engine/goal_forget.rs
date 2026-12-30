//! Forget and restore of a closed Goal, for the people who work the Goals of
//! its owner and write in its space.

use crate::error::ProtocolError;
use crate::storage_ports::{RepeatedGoalEdit, StoredGoal};
use crate::{AuthzContext, GoalHandle, GoalId, OwnerId};

use super::Engine;
use super::memory_authoring::NOT_FOUND;
use super::pipeline::WritePermit;

/// A Goal, live or forgotten, that the caller may forget and restore. Only
/// [`Engine::forgettable_goal`] makes one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgettableGoal(StoredGoal);

impl ForgettableGoal {
    #[must_use]
    pub const fn owner(&self) -> OwnerId {
        self.0.owner
    }

    #[must_use]
    pub const fn series(&self) -> GoalHandle {
        self.0.series
    }
}

impl Engine {
    /// The Goal version `named`, or the head of the series it names, when
    /// `authz` may forget the Goals of its owner
    /// ([`crate::Role::forgets_goals`]). A Goal it reaches through a grant
    /// alone, one of a space it only reads, one it may not reach and an id of
    /// no Goal all answer `None`.
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` for a context that may name no committed state, and
    /// `Internal` for storage failures.
    pub async fn forgettable_goal(
        &self,
        authz: &AuthzContext,
        named: GoalId,
    ) -> Result<Option<ForgettableGoal>, ProtocolError> {
        let goal = self.goal_in_either_state(authz, named).await?;
        Ok(goal
            .filter(|goal| authz.may_forget_goals(&goal.owner))
            .map(ForgettableGoal))
    }

    /// What the version `named` says, live or forgotten, when `authz` works
    /// the Goals of its owner, to compare a repeated request with. It is not
    /// for an answer: the Goal may be forgotten.
    pub(crate) async fn goal_to_repeat(
        &self,
        authz: &AuthzContext,
        named: GoalId,
    ) -> Result<Option<StoredGoal>, ProtocolError> {
        let goal = self.goal_in_either_state(authz, named).await?;
        Ok(goal.filter(|goal| authz.may_work_goals(&goal.owner) && goal.version == named))
    }

    async fn goal_in_either_state(
        &self,
        authz: &AuthzContext,
        named: GoalId,
    ) -> Result<Option<StoredGoal>, ProtocolError> {
        self.admit_committed_lookup(authz)?;
        self.storage()
            .goal_command
            .goal_write
            .goal_in_either_state(authz.owner_scope(), named)
            .await
            .map_err(|err| super::errors::internal_storage_error("goal_in_either_state", &err))
    }

    /// The version an edit of the series `goal` is made from
    /// (`Proxiima.Goals.editedVersion`), or `None` when `goal` is no series
    /// `authz` reads. It admits nothing: the edit reads that version next.
    pub(crate) async fn edited_goal_version(
        &self,
        authz: &AuthzContext,
        goal: GoalHandle,
        repeats: Option<RepeatedGoalEdit<'_>>,
    ) -> Result<Option<GoalId>, ProtocolError> {
        self.admit_committed_lookup(authz)?;
        self.storage()
            .goal_command
            .goal_write
            .edited_goal_version(authz.owner_scope(), goal, repeats)
            .await
            .map_err(|err| super::errors::internal_storage_error("edited_goal_version", &err))
    }

    /// Forget every version of the closed `goal`, its words, its vectors, and
    /// the change Facts that tell of it. No read shows any of them until
    /// [`Self::restore_goal`]; erase removes them.
    ///
    /// # Errors
    ///
    /// Returns `NotFound` when the series is forgotten already, or the host or
    /// the role stored by now refuses `authz` the write; `InvalidArgument` (field `memory`) when it is
    /// open or an open Goal waits on it, naming the next step
    /// ([`crate::GoalForgetRefusal`]); `Internal` for storage failures.
    pub async fn forget_goal(
        &self,
        authz: &AuthzContext,
        goal: &ForgettableGoal,
    ) -> Result<(), ProtocolError> {
        let permit = self.goal_lifecycle_permit(authz, goal).await?;
        self.storage()
            .goal_command
            .goal_write
            .forget_goal(goal.series(), permit.owner_write_permit())
            .await
            .map_err(map_lifecycle_error)
    }

    /// Bring a forgotten `goal` back with what was forgotten with it, and
    /// queue its versions for the spaces of its owner's route. Answers whether
    /// it was forgotten.
    ///
    /// # Errors
    ///
    /// Returns `NotFound` when the series was erased meanwhile, or the host or
    /// the role stored by now refuses `authz` the write; a route error as any other Goal write does;
    /// `Internal` for storage failures.
    pub async fn restore_goal(
        &self,
        authz: &AuthzContext,
        goal: &ForgettableGoal,
    ) -> Result<bool, ProtocolError> {
        let permit = self.goal_lifecycle_permit(authz, goal).await?;
        let (goals, permit) = (
            &self.storage().goal_command.goal_write,
            permit.owner_write_permit(),
        );
        self.in_goal_write_spaces(&goal.owner(), |spaces| async move {
            goals.restore_goal(goal.series(), &spaces, permit).await
        })
        .await?
        .map_err(map_lifecycle_error)
    }

    /// Any refusal answers as an absent id does, as for a memory whose space
    /// the caller did not name.
    async fn goal_lifecycle_permit(
        &self,
        authz: &AuthzContext,
        goal: &ForgettableGoal,
    ) -> Result<WritePermit, ProtocolError> {
        self.authorize_goal_forget(authz, &goal.owner())
            .await
            .map_err(|_| ProtocolError::not_found(NOT_FOUND))
    }
}

/// An absent Goal answers as an absent memory does: the id named neither. So
/// does one of a space whose stored role no longer admits the write.
fn map_lifecycle_error(err: crate::StorageError) -> ProtocolError {
    match err {
        crate::StorageError::Forbidden(_) => ProtocolError::not_found(NOT_FOUND),
        err => super::errors::map_write_storage_error(err, "memory", NOT_FOUND),
    }
}
