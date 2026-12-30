use crate::goal_collaboration::GoalEditPermit;
use crate::read_models::ActiveGoalSummary;
use crate::storage::StorageError;
use crate::storage_ports::OwnerWritePermit;
use crate::verbs::goal_write::{
    AchieveGoalAtomicRequest, CreateGoalAtomicRequest, DecomposeGoalAtomicRequest,
    DecomposeGoalOutcome, GoalReplayOutcome, GoalReplayRequest, GoalWriteOutcome, IdempotencyKey,
    ModifyGoalAtomicRequest, TransitionGoalAtomicRequest,
};
use crate::{GoalHandle, GoalId, OwnerId, OwnerScope, SchemaId, WriteSpaces};

/// What a Goal version, live or forgotten, says of itself, for the worker of
/// its owner's Goals who forgets it, restores it or repeats a request about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredGoal {
    pub owner: OwnerId,
    pub series: GoalHandle,
    /// The version read: the one named, or the head of the series named.
    pub version: GoalId,
    pub schema_id: SchemaId,
    pub title: String,
    pub text: Option<String>,
}

/// The stored request that an edit of a Goal may repeat, by the key it is
/// stored under (`Proxiima.Goals.requestReplay`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepeatedGoalEdit<'a> {
    /// The caller's own key.
    Edit(&'a IdempotencyKey),
    /// The key of the first child of a decomposition.
    Decompose(&'a IdempotencyKey),
}

/// The Goal writes. Each queues every version it writes for the
/// [`WriteSpaces`] of the Goals' owner, in the transaction that writes it, as
/// [`crate::storage_ports::FactIngestPort`] does a Fact's.
#[async_trait::async_trait]
pub trait GoalWritePort: Send + Sync {
    /// Resolve an exact stored command before callers renew admission of its
    /// mutable assignment, evidence, or prior-head targets.
    ///
    /// Owner write authority is still mandatory. `None` means the request id
    /// is fresh; a reused id with a changed declaration is an error rather
    /// than `None`.
    async fn resolve_goal_replay(
        &self,
        req: GoalReplayRequest<'_, '_>,
        permit: GoalEditPermit<'_>,
    ) -> Result<Option<GoalReplayOutcome>, StorageError>;

    async fn create_goal_atomic(
        &self,
        req: &CreateGoalAtomicRequest<'_>,
        spaces: &WriteSpaces,
        permit: &OwnerWritePermit,
    ) -> Result<GoalWriteOutcome, StorageError>;

    async fn transition_goal_atomic(
        &self,
        req: &TransitionGoalAtomicRequest<'_>,
        spaces: &WriteSpaces,
        permit: GoalEditPermit<'_>,
    ) -> Result<GoalWriteOutcome, StorageError>;

    async fn achieve_goal_atomic(
        &self,
        req: &AchieveGoalAtomicRequest<'_>,
        spaces: &WriteSpaces,
        permit: GoalEditPermit<'_>,
    ) -> Result<GoalWriteOutcome, StorageError>;

    async fn modify_goal_atomic(
        &self,
        req: &ModifyGoalAtomicRequest<'_>,
        spaces: &WriteSpaces,
        permit: GoalEditPermit<'_>,
    ) -> Result<GoalWriteOutcome, StorageError>;

    async fn decompose_goal_atomic(
        &self,
        req: &DecomposeGoalAtomicRequest<'_>,
        spaces: &WriteSpaces,
        permit: &OwnerWritePermit,
    ) -> Result<DecomposeGoalOutcome, StorageError>;

    /// The Goal version `named`, or the head of the series it names, among
    /// those `owner_scope` reads. A forgotten one counts only for a scope that
    /// reads its owner's Goals: a Goal grant shows none.
    async fn goal_in_either_state(
        &self,
        owner_scope: Option<&OwnerScope>,
        named: GoalId,
    ) -> Result<Option<StoredGoal>, StorageError>;

    /// The version an edit of the series `goal` is made from: the one that
    /// the stored request it `repeats` was, else the current head
    /// (`Proxiima.Goals.editedVersion`). `None` where `owner_scope` reads no
    /// such series, live or, among its owners' Goals, forgotten.
    async fn edited_goal_version(
        &self,
        owner_scope: Option<&OwnerScope>,
        goal: GoalHandle,
        repeats: Option<RepeatedGoalEdit<'_>>,
    ) -> Result<Option<GoalId>, StorageError>;

    /// Forget every version of a closed series
    /// (`Proxiima.ForgetRestore.goalForgetAdmission`). A series that is absent
    /// or forgotten already is not found.
    async fn forget_goal(
        &self,
        goal: GoalHandle,
        permit: &OwnerWritePermit,
    ) -> Result<(), StorageError>;

    /// Bring a forgotten series back. Answers whether it was forgotten.
    async fn restore_goal(
        &self,
        goal: GoalHandle,
        spaces: &WriteSpaces,
        permit: &OwnerWritePermit,
    ) -> Result<bool, StorageError>;
}

#[async_trait::async_trait]
pub trait GoalReadPort: Send + Sync {
    async fn list_active_goals(
        &self,
        owner_scope: Option<&OwnerScope>,
        read_owners: &[OwnerId],
        self_perspective_memory_id: crate::MemoryId,
        limit: usize,
    ) -> Result<Vec<ActiveGoalSummary>, StorageError>;
}
