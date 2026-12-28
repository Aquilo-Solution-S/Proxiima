use super::{GoalId, GoalState, MemoryId, SchemaId, SchemaVersion};

#[derive(Debug, Clone)]
pub(super) struct StoredGoal {
    pub(super) goal_id: GoalId,
    /// The series this version belongs to.
    pub(super) handle: uuid::Uuid,
    /// The series it was decomposed from.
    pub(super) parent_handle: Option<uuid::Uuid>,
    /// The series it follows up.
    pub(super) follows_handle: Option<uuid::Uuid>,
    pub(super) schema_id: SchemaId,
    pub(super) schema_version: SchemaVersion,
    pub(super) title: String,
    /// `goal.text` as stored: `None` is unknown.
    pub(super) text: Option<String>,
    pub(super) payload: Vec<u8>,
    pub(super) state: GoalState,
    pub(super) motivated_by: Vec<MemoryId>,
    pub(super) dependencies: Vec<GoalId>,
    /// The prerequisites in force at this version.
    pub(super) prerequisites: proxiima_core::GoalPrerequisites,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct EvidenceTarget {
    pub(super) memory_id: MemoryId,
    /// Whether another store holds it and answered the caller's read of it,
    /// so this store has no row to check.
    pub(super) read_elsewhere: bool,
}

/// What a version is written with outside its draft: its other row columns
/// and its embedding spaces. Lifecycle writes pass the prior
/// version’s text as stored, including an unknown prompt.
/// Historical rows can lack a stored prompt.
#[derive(Clone, Copy)]
pub(super) struct RowColumns<'a, 's> {
    /// The configured number encoded into this row's minted identity.
    pub(super) store_number: u16,
    pub(super) writer: proxiima_core::WriterAttribution,
    pub(super) text: Option<&'a str>,
    pub(super) write_act_t: Option<uuid::Uuid>,
    /// The row's evidence columns, as the change's request declared them
    /// (`proxiima_core::StoredEvidence::declare`): the only source of
    /// `evidence_t` and `evidence_cleared`.
    pub(super) evidence: &'a proxiima_core::StoredEvidence<EvidenceTarget>,
    /// The spaces the version is queued for, whose route the write's
    /// transaction admitted when it began.
    pub(super) spaces: &'s proxiima_core::WriteSpaces,
}
