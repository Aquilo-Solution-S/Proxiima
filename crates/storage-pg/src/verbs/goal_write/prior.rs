use super::{
    ChildGoalDraft, GoalAuthorship, GoalDraft, GoalId, GoalPayloadWrite, GoalState, MemoryId,
    OwnerId, Postgres, SchemaId, StorageError, StoredGoal, Transaction, map_err,
};
use crate::verbs::goal_timeseries::not_the_latest;
use proxiima_core::verbs::goal_write::{GoalTransitionKind, IdempotencyKey};
use proxiima_core::verbs::schema::PayloadKind;
use proxiima_core::{GoalChangeKind, GoalPrerequisites};

type PriorRow = (
    uuid::Uuid,
    Option<uuid::Uuid>,
    Option<uuid::Uuid>,
    String,
    String,
    Option<String>,
    GoalState,
    Vec<uuid::Uuid>,
    Vec<uuid::Uuid>,
    Vec<uuid::Uuid>,
    bool,
);

/// A stored version as its row holds it. The row never changes, so an edit
/// reads it once: before its request key's lock for the series the key is
/// scoped to, and after for what it carries.
pub(super) struct PriorVersion {
    goal_id: GoalId,
    row: PriorRow,
}

impl PriorVersion {
    pub(super) async fn read(
        tx: &mut Transaction<'_, Postgres>,
        owner: &OwnerId,
        goal_id: GoalId,
    ) -> Result<Option<Self>, StorageError> {
        let row: Option<PriorRow> = sqlx::query_as(
            "SELECT g.handle, g.parent_handle, g.follows_handle, h.schema_id, g.title, g.text,
                    g.state, g.dependency_t, g.motivated_by, g.prerequisite_handles,
                    h.t = g.t
               FROM proxiima_core.goal g
               JOIN proxiima_core.goal_head h ON h.handle = g.handle
              WHERE g.t = $1 AND g.owner_id = $2 AND g.forgotten_at IS NULL",
        )
        .bind(goal_id.into_inner())
        .bind(owner.into_inner())
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_err)?;
        Ok(row.map(|row| Self { goal_id, row }))
    }

    pub(super) const fn series(&self) -> uuid::Uuid {
        self.row.0
    }

    /// What a new edit is made from, read under the Goal schema `registry` holds
    /// for its series. An older version is refused before anything is said of its
    /// state: that is no longer the Goal's.
    pub(super) fn into_stored(
        self,
        registry: &proxiima_core::SpiiceRegistryFrozen,
    ) -> Result<StoredGoal, StorageError> {
        stored_goal(self.goal_id, self.row, registry)
    }
}

fn stored_goal(
    goal_id: GoalId,
    row: PriorRow,
    registry: &proxiima_core::SpiiceRegistryFrozen,
) -> Result<StoredGoal, StorageError> {
    let (
        handle,
        parent_handle,
        follows_handle,
        schema_id,
        title,
        text,
        state,
        dependency_t,
        motivated_by,
        prerequisites,
        is_head,
    ) = row;
    if !is_head {
        return Err(not_the_latest(handle));
    }
    let schema_id = SchemaId::new(schema_id);
    let mut schemas = registry
        .schemas()
        .iter()
        .filter(|schema| schema.kind == PayloadKind::Goal && schema.schema_id == schema_id);
    let schema = schemas.next().ok_or_else(|| {
        StorageError::ConstraintViolation(format!(
            "stored Goal schema {} is not registered",
            schema_id.as_str()
        ))
    })?;
    if schemas.next().is_some() {
        return Err(StorageError::ConstraintViolation(format!(
            "stored Goal schema {} is registered more than once",
            schema_id.as_str()
        )));
    }
    Ok(StoredGoal {
        goal_id,
        handle,
        parent_handle,
        follows_handle,
        schema_id,
        schema_version: schema.schema_version,
        title,
        text,
        payload: Vec::new(),
        state,
        motivated_by: motivated_by.into_iter().map(MemoryId::new).collect(),
        dependencies: dependency_t.into_iter().map(GoalId::new).collect(),
        prerequisites: super::prerequisites::stored(prerequisites)?,
    })
}

/// The series of `goal_id`, which must be its live current head.
pub(super) async fn active_head_series(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    goal_id: GoalId,
) -> Result<uuid::Uuid, StorageError> {
    let row: Option<(uuid::Uuid, GoalState, bool)> = sqlx::query_as(
        "SELECT g.handle, g.state,
                EXISTS (SELECT 1 FROM proxiima_core.goal_head h
                         WHERE h.handle = g.handle AND h.t = g.t)
           FROM proxiima_core.goal g
          WHERE g.t = $1 AND g.owner_id = $2 AND g.forgotten_at IS NULL",
    )
    .bind(goal_id.into_inner())
    .bind(owner.into_inner())
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_err)?;
    let (series, state, is_head) = row.ok_or(StorageError::NotFound)?;
    if !is_head {
        return Err(not_the_latest(series));
    }
    if !state.is_live() {
        return Err(StorageError::ConstraintViolation(
            "the parent goal must be Active or InProgress".into(),
        ));
    }
    Ok(series)
}

pub(super) fn validate_goal_transition(
    prior: GoalState,
    transition: &GoalTransitionKind,
) -> Result<GoalState, StorageError> {
    transition
        .from_state(prior)
        .ok_or_else(|| refused_transition(prior, transition.next_state()))
}

/// The refusal of a change `prior` does not take, with the way on where it has
/// one.
fn refused_transition(prior: GoalState, next: GoalState) -> StorageError {
    let way_on = match (prior, next) {
        _ if prior == next => "; the Goal is there already",
        (GoalState::InProgress, GoalState::Active) => {
            "; the Goal is in progress, `release` makes it Active"
        }
        (GoalState::Paused, GoalState::Active) => "; `resume` the Goal instead",
        (GoalState::Paused, _) => "; `resume` the Goal first",
        (GoalState::Achieved | GoalState::Abandoned, _) => "; the Goal has ended, `set` a new one",
        // These states take every other change.
        (GoalState::Active | GoalState::InProgress, _) => "",
    };
    StorageError::ConstraintViolation(format!(
        "invalid goal transition: {prior:?} -> {next:?}{way_on}"
    ))
}

/// Validate the head state here. The write checks the children after locking.
pub(super) fn validate_goal_achievement(prior: GoalState) -> Result<(), StorageError> {
    if prior.may_achieve() {
        Ok(())
    } else {
        Err(refused_transition(prior, GoalState::Achieved))
    }
}

/// The draft of a later version that keeps the prior's content: a transition
/// or an achieve (`change`). It names no evidence; the row's evidence columns
/// come from the change's own declaration (`RowColumns::evidence`), never from
/// the prior. Its prerequisites are the prior's
/// (`Proxiima.Goals.prerequisiteRevision`).
pub(super) fn draft_from_stored(
    owner: &OwnerId,
    stored: &StoredGoal,
    change: GoalChangeKind,
    state: GoalState,
    supersedes: Option<GoalId>,
    authorship: GoalAuthorship,
    request_id: &IdempotencyKey,
) -> GoalDraft {
    GoalDraft {
        owner: *owner,
        schema_id: stored.schema_id.clone(),
        schema_version: stored.schema_version,
        title: stored.title.clone(),
        // Not the row's text: a lifecycle write passes the stored text to the
        // insert as its `RowColumns`, and nothing reads this field for it (its
        // replay declaration is built from the request).
        text: String::new(),
        payload: stored.payload.clone(),
        sidecar_payload: None,
        state,
        topology: proxiima_core::GoalTopologyWrite::new(
            stored
                .motivated_by
                .iter()
                .copied()
                .map(proxiima_core::GoalMotivationRef::perspective)
                .collect(),
            stored
                .dependencies
                .iter()
                .copied()
                .map(proxiima_core::GoalDependencyRef::new)
                .collect(),
            Vec::new(),
        )
        .expect("stored topology has unique dependencies")
        .with_prerequisites(GoalPrerequisites::revise(
            change,
            None,
            &stored.prerequisites,
        )),
        supersedes_goal_id: supersedes,
        authorship,
        request_id: request_id.clone(),
    }
}

pub(super) struct DraftFromPayload<'a> {
    pub(super) owner: &'a OwnerId,
    pub(super) payload: &'a GoalPayloadWrite,
    pub(super) state: GoalState,
    pub(super) motivated_by: Vec<MemoryId>,
    pub(super) dependencies: Vec<GoalId>,
    pub(super) prerequisites: GoalPrerequisites,
    pub(super) supersedes: Option<GoalId>,
    pub(super) authorship: GoalAuthorship,
    pub(super) request_id: &'a IdempotencyKey,
}

pub(super) fn draft_from_payload(input: DraftFromPayload<'_>) -> GoalDraft {
    GoalDraft {
        owner: *input.owner,
        schema_id: input.payload.schema_id.clone(),
        schema_version: input.payload.schema_version,
        title: input.payload.title.clone(),
        text: input.payload.text.clone(),
        payload: input.payload.payload.clone(),
        sidecar_payload: input.payload.sidecar_payload.clone(),
        state: input.state,
        topology: proxiima_core::GoalTopologyWrite::new(
            input
                .motivated_by
                .into_iter()
                .map(proxiima_core::GoalMotivationRef::perspective)
                .collect(),
            input
                .dependencies
                .into_iter()
                .map(proxiima_core::GoalDependencyRef::new)
                .collect(),
            Vec::new(),
        )
        .expect("stored topology has unique dependencies")
        .with_prerequisites(input.prerequisites),
        supersedes_goal_id: input.supersedes,
        authorship: input.authorship,
        request_id: input.request_id.clone(),
    }
}

pub(super) fn child_draft(
    owner: &OwnerId,
    parent_goal_id: GoalId,
    topology: &proxiima_core::GoalTopologyWrite,
    authorship: &GoalAuthorship,
    child: &ChildGoalDraft,
) -> Result<GoalDraft, StorageError> {
    let mut dependencies = topology.dependencies().to_vec();
    dependencies.push(proxiima_core::GoalDependencyRef::new(parent_goal_id));
    let child_topology = proxiima_core::GoalTopologyWrite::new(
        topology.motivated_by().to_vec(),
        dependencies,
        child.evidence.clone(),
    )
    .map_err(|err| StorageError::ConstraintViolation(err.message))?
    .with_prerequisites(GoalPrerequisites::revise(
        GoalChangeKind::DecomposeChild,
        Some(child.prerequisites.clone()),
        &GoalPrerequisites::default(),
    ));
    Ok(GoalDraft::active_from_payload_write(
        *owner,
        child.payload.clone(),
        child_topology,
        authorship.clone(),
        child.request_id.clone(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_change_names_the_way_on() {
        use GoalState::{Abandoned, Achieved, Active, InProgress, Paused};
        use GoalTransitionKind::{Release, Resume, Start};
        for (prior, change, way_on) in [
            (Active, Resume, "there already"),
            (InProgress, Start, "there already"),
            (InProgress, Resume, "in progress"),
            (Paused, Start, "`resume` the Goal first"),
            (Paused, Release, "`resume` the Goal instead"),
            (Achieved, Start, "`set` a new one"),
            (Abandoned, Resume, "`set` a new one"),
        ] {
            let refused = validate_goal_transition(prior, &change).expect_err("refused");
            let refused = refused.to_string();
            assert!(refused.contains(way_on), "{refused}");
        }
        let refused = validate_goal_achievement(Paused).expect_err("refused");
        assert!(refused.to_string().contains("`resume` the Goal first"));
    }
}
