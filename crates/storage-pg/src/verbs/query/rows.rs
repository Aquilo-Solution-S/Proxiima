use crate::pg_enums::PgMemoryKind;
use proxiima_core::verbs::goal_write::GoalState;
use proxiima_core::verbs::query::{GoalRow, MemoryRow};
use proxiima_core::{
    GoalId, MemoryId, OwnerId, SchemaId, SchemaVersion, SidecarPayload, StorageError,
};

pub(super) fn memory_row_from_db(
    r: MemoryRowDb,
    payload: Option<SidecarPayload>,
    schema_version: SchemaVersion,
) -> Result<MemoryRow, StorageError> {
    let schema_id = SchemaId::new(r.schema_id);

    Ok(MemoryRow {
        handle: r.handle,
        id: MemoryId::new(r.memory_id),
        kind: r.kind.into(),
        schema_id,
        schema_version,
        owner: owner_from_parts(r.owner_id)?,
        writer: proxiima_core::WriterAttribution {
            by: r.by,
            via: r.via,
        },
        origins: r.origins.into_iter().map(MemoryId::new).collect(),
        refs: r.refs.into_iter().map(MemoryId::new).collect(),
        goal_refs: r.goal_refs.into_iter().map(GoalId::new).collect(),
        guided_by: r.guided_by.into_iter().map(GoalId::new).collect(),
        reads: r.reads.into_iter().map(MemoryId::new).collect(),
        occurred_at: r.occurred_at,
        payload,
    })
}

pub(super) fn goal_row_from_db(r: GoalRowDb) -> Result<GoalRow, StorageError> {
    if r.evidence.len() != r.evidence_declared_by.len() {
        return Err(StorageError::Internal(
            "replayed goal evidence and its declaring versions differ in length".into(),
        ));
    }
    if r.prerequisites.len() != r.prerequisite_states.len() {
        return Err(StorageError::Internal(
            "goal prerequisites and their head states differ in length".into(),
        ));
    }
    // A prerequisite the row policy hides reads as blocked and is not named.
    let readiness = proxiima_core::GoalReadiness::of_heads(r.prerequisite_states.iter().copied());
    let prerequisites = r
        .prerequisites
        .into_iter()
        .zip(r.prerequisite_states)
        .filter_map(|(handle, state)| state.map(|_| proxiima_core::GoalHandle::new(handle)))
        .collect();
    let evidence = r
        .evidence
        .into_iter()
        .zip(r.evidence_declared_by)
        .map(|(memory, declared_by)| proxiima_core::DeclaredEvidence {
            memory: MemoryId::new(memory),
            declared_by: GoalId::new(declared_by),
        })
        .collect();
    // `Proxiima.Goals.changeRecord`: a stored change that no change can be
    // built from is a defect, refused here.
    let change = proxiima_core::GoalRevisionChange::from_columns(
        r.change_kind,
        r.change_pending,
        r.change_reason,
        r.change_note,
    )
    .map_err(|error| StorageError::Internal(format!("goal {}: {error}", r.goal_id)))?;
    Ok(GoalRow {
        handle: r.handle,
        id: GoalId::new(r.goal_id),
        schema_id: SchemaId::new(r.schema_id),
        owner: owner_from_parts(r.owner_id)?,
        writer: proxiima_core::WriterAttribution {
            by: r.by,
            via: r.via,
        },
        title: r.title,
        text: r.text,
        state: r.state,
        dependency_goal_ids: r.dependency_goal_ids.into_iter().map(GoalId::new).collect(),
        historical_assignment: r.assignment.map(MemoryId::new),
        motivated_by: r.motivated_by.into_iter().map(MemoryId::new).collect(),
        evidence,
        parent_handle: r.parent_handle,
        prerequisites,
        readiness,
        follows: r.follows.map(proxiima_core::GoalHandle::new),
        change,
        completion: proxiima_core::GoalCompletion::read(r.closable, r.grant_works),
        set_at: r.set_at,
        changed_at: r.created_at,
    })
}

fn owner_from_parts(owner_id: Option<uuid::Uuid>) -> Result<OwnerId, StorageError> {
    owner_id
        .map(OwnerId::new)
        .ok_or_else(|| StorageError::Internal("owner_id missing".into()))
}

#[derive(Debug, sqlx::FromRow)]
pub(super) struct GoalRowDb {
    pub(super) handle: uuid::Uuid,
    pub(super) goal_id: uuid::Uuid,
    /// This version's time: the keyset position, and the row's `changed_at`.
    pub(super) created_at: time::OffsetDateTime,
    /// The time of the series' first version.
    set_at: time::OffsetDateTime,
    schema_id: String,
    owner_id: Option<uuid::Uuid>,
    by: uuid::Uuid,
    via: Option<uuid::Uuid>,
    title: String,
    text: Option<String>,
    state: GoalState,
    dependency_goal_ids: Vec<uuid::Uuid>,
    assignment: Option<uuid::Uuid>,
    motivated_by: Vec<uuid::Uuid>,
    /// The evidence in force at this version (`goal_evidence_in_force`), in
    /// replay order, and beside it the version that declared each handle.
    evidence: Vec<uuid::Uuid>,
    evidence_declared_by: Vec<uuid::Uuid>,
    parent_handle: Option<uuid::Uuid>,
    /// This version's prerequisites, and beside each its current head's
    /// state, `None` where the row policy shows none.
    prerequisites: Vec<uuid::Uuid>,
    prerequisite_states: Vec<Option<GoalState>>,
    change_kind: Option<proxiima_core::GoalChangeKind>,
    change_pending: Option<proxiima_core::PendingWork>,
    change_reason: Option<String>,
    change_note: Option<String>,
    /// The followed series, NULL unless the row policy shows its head.
    follows: Option<uuid::Uuid>,
    closable: bool,
    grant_works: bool,
}

#[derive(Debug, sqlx::FromRow)]
pub(super) struct MemoryRowDb {
    pub(super) memory_id: uuid::Uuid,
    pub(super) handle: uuid::Uuid,
    pub(super) created_at: time::OffsetDateTime,
    owner_id: Option<uuid::Uuid>,
    by: uuid::Uuid,
    via: Option<uuid::Uuid>,
    pub(super) schema_id: String,
    pub(super) sidecar_tables: Vec<String>,
    pub(super) kind: PgMemoryKind,
    pub(super) origins: Vec<uuid::Uuid>,
    pub(super) refs: Vec<uuid::Uuid>,
    pub(super) goal_refs: Vec<uuid::Uuid>,
    pub(super) guided_by: Vec<uuid::Uuid>,
    pub(super) reads: Vec<uuid::Uuid>,
    occurred_at: Option<time::OffsetDateTime>,
}
