//! Storage DTOs and backend-neutral errors.
//!
//! Port traits live in [`crate::storage_ports`]. See docs/concepts.md and
//! AGENTS.md invariants 2, 3, 5.

use std::any::{Any, TypeId};
use std::sync::Arc;

use uuid::Uuid;

use crate::edge::EdgeEndpoint;
use crate::scope::ScopeRef;
use crate::{
    AbstractionPayload, CitedObjectPayload, FactPayload, GoalPayload, PayloadReference,
    PerspectivePayload,
};
use crate::{EntityKind, MemoryId, OwnerId, SchemaId, SchemaVersion};

/// Deliberately NOT `#[non_exhaustive]`, like [`crate::ErrorCode`]: the
/// three maps onto a caller's vocabulary (the engine's protocol error, the
/// MCP error kind and REST's status table) match it with no wildcard arm, so
/// a new variant is a compile error until someone chooses its rendering.
#[derive(Debug, Clone, thiserror::Error)]
pub enum StorageError {
    #[error("storage backend unavailable: {0}")]
    Unavailable(String),
    /// An embedding route revision is below its Owner's durable minimum
    /// route revision, checked under the Owner's route revision lock in the
    /// refusing transaction: a model move fenced or purged a space after the
    /// caller routed. Nothing was written or read; the same work routed again
    /// at the minimum may succeed. Retryable like [`Self::Unavailable`], and
    /// never a store that is down.
    #[error("embedding route revision stale: {0}")]
    RouteRevisionStale(String),
    #[error("constraint violation: {0}")]
    ConstraintViolation(String),
    /// A blob's declared length is over the store's cap on one blob. The cap
    /// travels typed, so a client shows it without reading the message.
    #[error("byte_len exceeds max blob size {max_bytes}")]
    BlobTooLarge { max_bytes: u64 },
    #[error("conflict: {0}")]
    Conflict(String),
    /// A newly minted memory or Goal UUID hit an existing admission primary key.
    /// Storage may mint again once and retry the complete write.
    #[error("memory UUID collision")]
    MemoryIdCollision,
    /// Transient failure (deadlock / serialization) that is safe to retry
    /// after re-running the whole transaction. Classified from SQLSTATE
    /// `40P01`/`40001`; the `*_atomic` pool wrappers retry a bounded number
    /// of times before surfacing this.
    #[error("retryable storage error: {0}")]
    Retryable(String),
    /// A core storage rule refused the write or read. `detail` is the
    /// database's own sentence; `rule` says which rule and who has to act.
    #[error("{detail}")]
    Refused { rule: StorageRule, detail: String },
    #[error("authorization refused: {0}")]
    Forbidden(String),
    /// A same `(owner, request_id)` idempotency key already exists with a
    /// different body. Carries the offending request id so the engine can
    /// surface a typed `IdempotencyConflict` without message parsing, and
    /// the existing handle when known so a client can `supersedes` it.
    ///
    /// NOTE: the `Display` form is deliberately `idempotency_conflict:{id}`
    /// so storage-level callers that match on the message keep working.
    #[error("idempotency_conflict:{request_id}")]
    IdempotencyConflict {
        request_id: String,
        existing: Option<uuid::Uuid>,
    },
    /// A revision required the version it names to be the head of its series,
    /// and `head` is. Nothing was written, and running the same write again
    /// does not help.
    #[error("version {} is not the head of its series, {} is", named.into_inner(), head.into_inner())]
    HeadMoved { named: MemoryId, head: MemoryId },
    #[error(
        "database schema does not match this release lane; export/reset is required: {details}"
    )]
    SchemaResetRequired { details: String },
    /// The database is behind this binary: a migration is not applied or
    /// the store number was never initialized. The host's migrate step
    /// brings it current; serving and maintenance only validate.
    #[error("database is not migrated for this release: {details}")]
    MigrationRequired { details: String },
    #[error("not found")]
    NotFound,
    /// A write named a spiice-owned lifecycle scope whose registry row is
    /// not there for this owner, asked WHILE HOLDING that scope's fence.
    /// Under the fence the answer is settled for the life of the
    /// transaction — an erase that committed first is visible and one that
    /// has not is waiting — so this is a refusal, never a race.
    #[error("scope not registered: {kind}:{id}")]
    ScopeMissing { kind: String, id: Uuid },
    #[error("suppressed: {0}")]
    Suppressed(String),
    /// A listenable Fact's publication capture was refused (docs/host-integration.md). The
    /// whole write is rolled back; the typed cause travels rather than a
    /// message, so the engine maps it without parsing a string.
    #[error("publication refused: {0}")]
    PublicationRefused(#[from] crate::publication::PublicationError),
    /// Abandon or achieve met open children. `open` carries their current version
    /// IDs in child series handle order.
    #[error("goal has open children: {}", join_goal_ids(open))]
    GoalChildrenOpen { open: Vec<crate::GoalId> },
    /// The Goal series cannot be forgotten as it stands. Nothing was written.
    #[error("{0}")]
    GoalNotForgettable(GoalForgetRefusal),
    /// A write replayed an admission its request key already names, but
    /// declared something other than what that admission stored. The same
    /// key with a different declaration is an idempotency conflict, and the
    /// engine answers it as one; the cause travels typed, so no caller reads
    /// the message to learn which declaration drifted.
    #[error("{0}")]
    ReplayChanged(ReplayDrift),
    /// A request key names an admission whose replay declaration an earlier
    /// release stored in another shape. Its retry cannot be compared, so it
    /// is refused: neither replayed nor answered as a conflict.
    #[error(
        "request {request_id} was stored by an earlier release and cannot be replayed; send it again with a new key"
    )]
    ReplayStoredByEarlierRelease { request_id: String },
    /// The host's read set (#677) named a memory the caller cannot read in
    /// the named space, or no such memory, checked inside the write's own
    /// transaction. The whole write is rolled back. One variant for
    /// "unreadable" and "nonexistent", so the refusal discloses neither.
    #[error("read memory {} is not readable in the named space", memory.into_inner())]
    UnreadableRead { memory: MemoryId },
    /// A stored interpretation cannot be decoded as this release's payload.
    #[error("cannot decode stored interpretation {}: {reason}", memory.into_inner())]
    InvalidStoredInterpretation {
        memory: MemoryId,
        #[source]
        reason: StoredInterpretationError,
    },
    #[error("internal storage error: {0}")]
    Internal(String),
}

/// Why a stored interpretation could not be decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum StoredInterpretationError {
    /// A stored confidence lies outside the admitted score scale.
    #[error("confidence {value} out of range")]
    Confidence { value: i16 },
    /// The stored subject IDs and kinds cannot be paired.
    #[error(transparent)]
    Subjects(#[from] crate::MisalignedInterpretationSubjects),
}

/// The core storage rules a caller can run into at runtime. SQL raises each
/// with SQLSTATE `PX001` and the rule's name as the CONSTRAINT; the storage
/// backend parses that name here once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageRule {
    /// The schema's evolution already completed, so it takes no more writes.
    SchemaEvolutionCompleted,
    /// A sidecar table is stamped that no spiice declares.
    SidecarNotDeclared,
    /// The statement is reserved for the validated migration lane.
    MigrationLaneRequired,
    /// Schema evolution authority permits were not cleared first.
    EvolutionPermitsNotCleared,
    /// An authority read named a subject that is not a person.
    AuthoritySubjectNotPerson,
    /// The write or authority read needs a READ COMMITTED transaction.
    ReadCommittedRequired,
    /// A group edge named the same group as parent and member.
    GroupContainsItself,
    /// The group edge would create a cycle in the tree.
    GroupCycle,
    /// A person-membership write named an owner that is a group.
    MemberIsGroup,
    /// An owner with person memberships cannot become a group.
    OwnerHasPersonMemberships,
    /// A Goal's motivation names a Perspective of another owner.
    GoalMotivationOwnerDiffers,
    /// A derived memory pinned no memory.
    DerivedMemoryPinsNothing,
    /// An origin pin names a Memory that does not exist.
    OriginPinMissing,
    /// A reference pin names a Memory that does not exist.
    ReferencePinMissing,
    /// A goal reference pin names a Goal that does not exist.
    GoalReferencePinMissing,
    /// A `guided_by` pin names a Goal that does not exist.
    GuidedByPinMissing,
    /// A new pin targets a handle that is closed.
    ClosedHandle,
    /// Search ran without an authenticated owner scope.
    SearchScopeNotAuthorized,
    /// The operation runs in platform scope only.
    PlatformScopeRequired,
    /// The write would leave a holder of the memories it counts holding more
    /// live memories than the host's cap for that person allows
    /// (`Proxiima.HolderCaps.holderCapRefuses`).
    HolderCapMemories,
    /// The write would leave a holder's live memories citing more bytes than
    /// the host's cap for that person allows.
    HolderCapCitedBytes,
    /// The write would leave a space holding more live memories than the
    /// host's cap for that space allows, whoever wrote them
    /// (`Proxiima.HolderCaps.holderCapRefuses`).
    SpaceCapMemories,
    /// A group's account is one of its direct admins: naming another person,
    /// or ending or lowering the account's admin row while it is named
    /// (`Proxiima.HolderCaps.adminRowWriteAdmitted`).
    GroupAccountAdmin,
    /// The write names a person the store's erase removed
    /// (`Proxiima.ErasureExport.removedOwnerOrder`).
    OwnerRemoved,
    /// The write declares a pin to a goal-change Fact, which is no pin
    /// target (`Proxiima.Goals.changeFactRead`).
    GoalChangePinned,
    /// A Goal's motivation names a version that is not a Perspective.
    GoalMotivationNotPerspective,
    /// A memory other than a Perspective declares `guided_by`.
    GuidedByNotPerspective,
    /// A new memory or Goal version takes an id a Memory, a Goal or an erased
    /// target already holds.
    VersionTaken,
    /// A read pin names a Memory that does not exist.
    ReadPinMissing,
    /// A Goal version follows its series' Achieved or Abandoned version.
    TerminalGoalLater,
    /// A version changes its series' kind, owner, schema or parent.
    SeriesIdentityFixed,
    /// A memory's origin is of a kind its own kind does not take.
    OriginKindNotAdmitted,
    /// A sidecar row names a memory that does not stamp its table.
    SidecarRowUnstamped,
    /// A memory stamps a sidecar table that holds no row for it.
    SidecarStampWithoutRow,
    /// A row written under a schema names a blank schema id.
    SchemaIdBlank,
    /// An upload's completion found what its reuse proposal rested on
    /// changed under its locks: a payload of the file completed since, or the
    /// payload it would mount is gone (`Proxiima.Citations.settleProposal`).
    /// Nothing was written; the caller proposes again and retries. Raised by
    /// the storage backend, not by SQL.
    ReuseProposalStale,
    /// The host's goal-head port refused a step that moved a Goal head
    /// (`Proxiima.Goals.headRefusalAnswer`). Nothing was written. Raised by
    /// the storage backend, not by SQL.
    GoalHeadRefused,
    /// An utterance write matched an erased turn's key or an erased
    /// conversation's pre-yes cutoff (`Proxiima.Erased.answers`,
    /// `Proxiima.Erased.what_was_said_before_the_yes_stays_away`). Nothing was
    /// written; the utterance tools answer `{"erased": true}` without a
    /// handle. Raised by the storage backend, not by SQL.
    UtteranceErased,
    /// A rule name this release does not know, kept as raised.
    Unknown(String),
}

/// Who has to act on a [`StorageRule`] refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleClass {
    /// The request is wrong as written.
    Invalid,
    /// The request met state that changed or forbids it.
    Conflict,
    /// The caller's transaction or subject lacks the standing.
    Forbidden,
    /// The server cannot serve this until an operator acts.
    Deployment,
}

impl StorageRule {
    /// Every rule SQL raises; [`StorageRule::Unknown`],
    /// [`StorageRule::ReuseProposalStale`] and
    /// [`StorageRule::GoalHeadRefused`], which the backend raises, are not
    /// among them.
    pub const ALL: [Self; 35] = [
        Self::SchemaEvolutionCompleted,
        Self::SidecarNotDeclared,
        Self::MigrationLaneRequired,
        Self::EvolutionPermitsNotCleared,
        Self::AuthoritySubjectNotPerson,
        Self::ReadCommittedRequired,
        Self::GroupContainsItself,
        Self::GroupCycle,
        Self::MemberIsGroup,
        Self::OwnerHasPersonMemberships,
        Self::GoalMotivationOwnerDiffers,
        Self::DerivedMemoryPinsNothing,
        Self::OriginPinMissing,
        Self::ReferencePinMissing,
        Self::GoalReferencePinMissing,
        Self::GuidedByPinMissing,
        Self::ClosedHandle,
        Self::SearchScopeNotAuthorized,
        Self::PlatformScopeRequired,
        Self::HolderCapMemories,
        Self::HolderCapCitedBytes,
        Self::SpaceCapMemories,
        Self::GroupAccountAdmin,
        Self::OwnerRemoved,
        Self::GoalChangePinned,
        Self::GoalMotivationNotPerspective,
        Self::GuidedByNotPerspective,
        Self::VersionTaken,
        Self::ReadPinMissing,
        Self::TerminalGoalLater,
        Self::SeriesIdentityFixed,
        Self::OriginKindNotAdmitted,
        Self::SidecarRowUnstamped,
        Self::SidecarStampWithoutRow,
        Self::SchemaIdBlank,
    ];

    /// The CONSTRAINT name SQL raises; for `Unknown`, the name as raised.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::SchemaEvolutionCompleted => "schema_evolution_completed",
            Self::SidecarNotDeclared => "sidecar_not_declared",
            Self::MigrationLaneRequired => "migration_lane_required",
            Self::EvolutionPermitsNotCleared => "evolution_permits_not_cleared",
            Self::AuthoritySubjectNotPerson => "authority_subject_not_person",
            Self::ReadCommittedRequired => "read_committed_required",
            Self::GroupContainsItself => "group_contains_itself",
            Self::GroupCycle => "group_cycle",
            Self::MemberIsGroup => "member_is_group",
            Self::OwnerHasPersonMemberships => "owner_has_person_memberships",
            Self::GoalMotivationOwnerDiffers => "goal_motivation_owner_differs",
            Self::DerivedMemoryPinsNothing => "derived_memory_pins_nothing",
            Self::OriginPinMissing => "origin_pin_missing",
            Self::ReferencePinMissing => "reference_pin_missing",
            Self::GoalReferencePinMissing => "goal_reference_pin_missing",
            Self::GuidedByPinMissing => "guided_by_pin_missing",
            Self::ClosedHandle => "closed_handle",
            Self::SearchScopeNotAuthorized => "search_scope_not_authorized",
            Self::PlatformScopeRequired => "platform_scope_required",
            Self::HolderCapMemories => "holder_cap_memories",
            Self::HolderCapCitedBytes => "holder_cap_cited_bytes",
            Self::SpaceCapMemories => "space_cap_memories",
            Self::GroupAccountAdmin => "group_account_admin",
            Self::OwnerRemoved => "owner_removed",
            Self::GoalChangePinned => "goal_change_pinned",
            Self::GoalMotivationNotPerspective => "goal_motivation_not_perspective",
            Self::GuidedByNotPerspective => "guided_by_not_perspective",
            Self::VersionTaken => "version_taken",
            Self::ReadPinMissing => "read_pin_missing",
            Self::TerminalGoalLater => "terminal_goal_later",
            Self::SeriesIdentityFixed => "series_identity_fixed",
            Self::OriginKindNotAdmitted => "origin_kind_not_admitted",
            Self::SidecarRowUnstamped => "sidecar_row_unstamped",
            Self::SidecarStampWithoutRow => "sidecar_stamp_without_row",
            Self::SchemaIdBlank => "schema_id_blank",
            Self::ReuseProposalStale => "reuse_proposal_stale",
            Self::GoalHeadRefused => "goal_head_refused",
            Self::UtteranceErased => "utterance_erased",
            Self::Unknown(name) => name,
        }
    }

    /// The rule SQL named, or `Unknown` carrying the name.
    #[must_use]
    pub fn parse(name: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|rule| rule.name() == name)
            .unwrap_or_else(|| Self::Unknown(name.to_owned()))
    }

    #[must_use]
    pub fn class(&self) -> RuleClass {
        match self {
            Self::EvolutionPermitsNotCleared
            | Self::ReadCommittedRequired
            | Self::GroupContainsItself
            | Self::MemberIsGroup
            | Self::DerivedMemoryPinsNothing
            | Self::GoalChangePinned
            | Self::GoalMotivationNotPerspective
            | Self::GuidedByNotPerspective
            | Self::SeriesIdentityFixed
            | Self::OriginKindNotAdmitted
            | Self::SidecarRowUnstamped
            | Self::SidecarStampWithoutRow
            | Self::SchemaIdBlank => RuleClass::Invalid,
            Self::GroupCycle
            | Self::OwnerHasPersonMemberships
            | Self::GoalMotivationOwnerDiffers
            | Self::OriginPinMissing
            | Self::ReferencePinMissing
            | Self::GoalReferencePinMissing
            | Self::GuidedByPinMissing
            | Self::ClosedHandle
            | Self::HolderCapMemories
            | Self::HolderCapCitedBytes
            | Self::SpaceCapMemories
            | Self::GroupAccountAdmin
            | Self::OwnerRemoved
            | Self::VersionTaken
            | Self::ReadPinMissing
            | Self::TerminalGoalLater
            | Self::ReuseProposalStale
            | Self::GoalHeadRefused
            | Self::UtteranceErased => RuleClass::Conflict,
            Self::MigrationLaneRequired
            | Self::AuthoritySubjectNotPerson
            | Self::SearchScopeNotAuthorized
            | Self::PlatformScopeRequired => RuleClass::Forbidden,
            Self::SchemaEvolutionCompleted | Self::SidecarNotDeclared | Self::Unknown(_) => {
                RuleClass::Deployment
            }
        }
    }
}

/// What a replay declared differently from the admission it replays. The
/// `Display` form is the sentence clients have always read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ReplayDrift {
    /// A fact replay named other references.
    #[error("fact replay changed declared refs")]
    FactRefs,
    /// A derivation replay named other origins or references.
    #[error("derived replay changed declared refs")]
    DerivedRefs,
    /// A derivation replay's stored pin rows differ from its declaration.
    #[error("derived replay changed declared index rows")]
    DerivedIndexRows,
    /// A derivation replay named other edges to another store's memories,
    /// kind included.
    #[error("derived replay changed declared external edges")]
    DerivedExternalEdges,
}

/// Why a Goal series is not forgotten, and what to do first
/// (`Proxiima.ForgetRestore.goalForgetAdmission`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GoalForgetRefusal {
    /// It still takes versions, which would arrive while it is hidden.
    #[error("the Goal is open: abandon it or mark it achieved, then forget it")]
    Open,
    /// An open Goal waits on it. `waiting` carries the current version IDs of
    /// those Goals in series handle order. Only a Goal of the same owner can
    /// wait on it, so whoever may forget it reads them all.
    #[error(
        "open Goals wait on it: {}; modify what they wait on, then forget it",
        join_goal_ids(waiting)
    )]
    Awaited { waiting: Vec<crate::GoalId> },
}

fn join_goal_ids(ids: &[crate::GoalId]) -> String {
    ids.iter()
        .map(|id| id.into_inner().hyphenated().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryGraphPayloadRow {
    pub memory_id: MemoryId,
    pub tags: Option<Vec<String>>,
    /// Display title of the loaded sidecar. `None` when that payload has no title.
    pub title: Option<String>,
    pub body: Option<String>,
    /// The words of a conversation turn, from the payload's display.
    pub turn: Option<crate::TurnWords>,
    /// The first line of the turn after this one, when the read asked for it.
    pub next_turn: Option<crate::NextTurn>,
    /// The first line of the person's next turn, where `next_turn` is the
    /// agent's.
    pub person_reply: Option<String>,
    /// On an agent's turn, the first line of the person's last turn before it,
    /// when the read asked for the next one.
    pub replies_to: Option<String>,
    /// The turns whose lines the three fields above hold.
    pub turns_around: Vec<MemoryId>,
    /// The object a Fact cites.
    pub citation: Option<crate::verbs::query::FactCitationReadback>,
}

/// Identity already admitted by a prior owner-scoped read (`t`, owner, kind,
/// schema). Sidecar hydrate takes this instead of re-joining `memory ⋈
/// memory_head`. A memory that has left `owner` since then has no row, as a
/// forgotten one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryGraphIdentity {
    pub memory_id: MemoryId,
    pub owner: OwnerId,
    pub kind: EntityKind,
    pub schema_id: SchemaId,
}

#[derive(Clone)]
pub struct SidecarPayload {
    pub kind: crate::verbs::schema::PayloadKind,
    pub schema_id: SchemaId,
    pub schema_version: SchemaVersion,
    type_id: TypeId,
    value: Arc<dyn Any + Send + Sync>,
    protocol_json: Reader<Result<serde_json::Value, String>>,
    natural_key: Reader<Option<crate::NaturalKeySnapshot>>,
    display: Reader<crate::PayloadDisplay>,
    durable: Reader<Result<crate::DurablePayload, String>>,
    /// Schema-declared reference fields. Ingest needs them without knowing
    /// the concrete payload type, so the constructor captures the typed
    /// value in a reader and the declaration survives the erasure without
    /// a downcast.
    references: Reader<Vec<PayloadReference>>,
    scope: Option<ScopeRef>,
}

/// A read of one typed payload, closed over the value it reads.
type Reader<R> = Arc<dyn Fn() -> R + Send + Sync>;

fn reader<T, R>(value: &Arc<T>, read: fn(&T) -> R) -> Reader<R>
where
    T: Send + Sync + 'static,
    R: 'static,
{
    let value = Arc::clone(value);
    Arc::new(move || read(&value))
}

impl PartialEq for SidecarPayload {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.schema_id == other.schema_id
            && self.schema_version == other.schema_version
            && self.type_id == other.type_id
    }
}

impl Eq for SidecarPayload {}

impl std::fmt::Debug for SidecarPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SidecarPayload")
            .field("kind", &self.kind)
            .field("schema_id", &self.schema_id)
            .field("schema_version", &self.schema_version)
            .field("type_id", &self.type_id)
            .finish_non_exhaustive()
    }
}

impl SidecarPayload {
    fn new<T>(
        kind: crate::verbs::schema::PayloadKind,
        schema_id: SchemaId,
        schema_version: SchemaVersion,
        value: T,
        references: fn(&T) -> Vec<PayloadReference>,
        scope_kind: Option<crate::ScopeKind>,
        scope_id: fn(&T) -> Option<uuid::Uuid>,
    ) -> Self
    where
        T: crate::PayloadProjection + serde::Serialize + Send + Sync + 'static,
    {
        // `Proxiima.Payloads.scopeSelection`.
        let scope = scope_kind.and_then(|kind| scope_id(&value).map(|id| ScopeRef::new(kind, id)));
        // Capture protocol JSON, natural key, display, durable fields, references and scope from the typed value.
        let value = Arc::new(value);
        Self {
            kind,
            schema_id,
            schema_version,
            type_id: TypeId::of::<T>(),
            protocol_json: reader(&value, |typed| {
                serde_json::to_value(typed).map_err(|err| err.to_string())
            }),
            natural_key: reader(&value, crate::NaturalKeySnapshot::capture::<T>),
            display: reader(&value, T::display),
            durable: reader(&value, T::durable),
            references: reader(&value, references),
            scope,
            value,
        }
    }

    /// Capture the schema-owned typed natural key, independently of wire encoding.
    #[must_use]
    pub fn natural_key(&self) -> Option<crate::NaturalKeySnapshot> {
        (self.natural_key)()
    }

    /// The schema's explicit typed display projection.
    #[must_use]
    pub fn display(&self) -> crate::PayloadDisplay {
        (self.display)()
    }

    /// Encode the stable durable representation independently of protocol aliases.
    ///
    /// # Errors
    /// Returns an error when a declared durable field cannot be encoded.
    pub fn durable(&self) -> Result<crate::DurablePayload, String> {
        (self.durable)()
    }

    #[must_use]
    pub fn fact<T>(value: T) -> Self
    where
        T: FactPayload + Send + Sync,
    {
        Self::new(
            crate::verbs::schema::PayloadKind::Fact,
            T::schema_id(),
            SchemaVersion::new(T::SCHEMA_VERSION),
            value,
            T::references,
            T::SCOPE_KIND,
            T::scope_id,
        )
    }

    #[must_use]
    pub fn abstraction<T>(value: T) -> Self
    where
        T: AbstractionPayload + Send + Sync,
    {
        Self::new(
            crate::verbs::schema::PayloadKind::Abstraction,
            T::schema_id(),
            SchemaVersion::new(T::SCHEMA_VERSION),
            value,
            T::references,
            T::SCOPE_KIND,
            T::scope_id,
        )
    }

    #[must_use]
    pub fn perspective<T>(value: T) -> Self
    where
        T: PerspectivePayload + Send + Sync,
    {
        Self::new(
            crate::verbs::schema::PayloadKind::Perspective,
            T::schema_id(),
            SchemaVersion::new(T::SCHEMA_VERSION),
            value,
            T::references,
            T::SCOPE_KIND,
            T::scope_id,
        )
    }

    #[must_use]
    pub fn goal<T>(value: T) -> Self
    where
        T: GoalPayload + Send + Sync,
    {
        Self::new(
            crate::verbs::schema::PayloadKind::Goal,
            T::schema_id(),
            SchemaVersion::new(T::SCHEMA_VERSION),
            value,
            T::references,
            None,
            |_| None,
        )
    }

    #[must_use]
    pub fn cited_object<T>(value: T) -> Self
    where
        T: CitedObjectPayload,
    {
        Self::new(
            crate::verbs::schema::PayloadKind::CitedObject,
            T::schema_id(),
            SchemaVersion::new(T::SCHEMA_VERSION),
            value,
            |_| Vec::new(),
            None,
            |_| None,
        )
    }

    #[must_use]
    pub fn downcast_ref<T>(&self) -> Option<&T>
    where
        T: Send + Sync + 'static,
    {
        self.value.downcast_ref::<T>()
    }

    /// Node references this payload declares (docs/concepts.md).
    /// Empty for payload kinds that cannot reference nodes.
    #[must_use]
    pub fn references(&self) -> Vec<PayloadReference> {
        (self.references)()
    }

    /// The spiice-owned lifecycle scope this payload declares
    /// (docs/build-a-spiice.md), or `None` when it declares none.
    ///
    /// The admission path reads THIS: it is the only thing between a typed
    /// payload and the fence its scope's erase holds, and it answers for
    /// every caller — protocol ingress, a spiice's own write, a host
    /// writing the payload straight through `Engine` — because the
    /// declaration travels with the value rather than with the caller.
    #[must_use]
    pub fn scope(&self) -> Option<ScopeRef> {
        self.scope
    }

    /// Render this typed payload as JSON for protocol output.
    ///
    /// # Errors
    ///
    /// Returns an error when the typed serializer fails.
    pub fn to_protocol_json(&self) -> Result<serde_json::Value, String> {
        (self.protocol_json)()
    }
}

#[derive(Debug)]
pub struct AuthorDerivedRequest<'a> {
    /// `PostgreSQL` uses this UUID as the series handle when `supersedes` is
    /// absent; with `supersedes`, it retains the prior version's handle.
    /// It allocates the actual admission `t` separately. Use the returned
    /// [`AuthorDerivedOutcome::memory_id`] to address the memory.
    pub memory_id: MemoryId,
    pub owner: OwnerId,
    pub kind: EntityKind,
    pub text: String,
    pub schema_id: SchemaId,
    pub schema_version: SchemaVersion,
    pub sidecar_payload: SidecarPayload,
    /// Prior `t` of the series this write revises. Supersession is a
    /// later `t` on the same `handle`, not a column: storage resolves the
    /// prior row's `handle` and appends this write to that series, so
    /// there is no lineage pointer and no edge. With `None`, storage
    /// selects the provided series handle.
    pub supersedes: Option<crate::RevisedVersion>,
    /// Resolved text-search configuration name to stamp on the row;
    /// `None` applies the database default. Storage verifies the name
    /// against the catalog inside the write transaction.
    pub lexical_language: Option<&'a str>,
    /// Every space selected by the schema and owner write route (current
    /// and next). Jobs are queued in the same transaction as the memory;
    /// an empty slice requests no embedding work.
    pub queued_spaces: &'a crate::WriteSpaces,
    /// What this memory was made from. Storage stores the entries in the
    /// row's own `origins` pin column, in the same transaction as the
    /// row — the [`crate::EdgeKind::Origin`] reading is a consequence of
    /// which column they land in, never a parameter.
    pub origins: &'a [EdgeEndpoint],
    /// Nodes this memory's payload points at, read off its
    /// schema-declared reference fields by the engine. Storage stores
    /// them in the row's own `refs` pin column, in the same transaction
    /// as the row, which is what makes them
    /// [`crate::EdgeKind::Reference`] pins.
    pub references: &'a [EdgeEndpoint],
    /// Pins retained from the exact forked prior. These declarations are
    /// trusted witnesses; all newly introduced pins remain normally read and
    /// kind validated by storage.
    pub retained_pins: Option<&'a crate::RetainedPins>,
    /// Memories of other stores this memory was also made from. Storage
    /// records them beside the row, in the same transaction, without any
    /// constraint on the remote side, as `origin` rows; a replay records
    /// nothing and must declare the same rows.
    pub external_origins: &'a [uuid::Uuid],
    /// Memories of other stores this memory refers to (an interpretation's
    /// remote subjects), recorded like `external_origins` but as
    /// `reference` rows (#480). A memory id is never in both lists.
    pub external_references: &'a [uuid::Uuid],
    /// Exact Goal versions that guided this Perspective version.
    pub guided_by: &'a [crate::GoalId],
    /// Tool `idempotency_key` ledger entry when the caller supplied one.
    pub request: Option<crate::verbs::idempotency::RequestKey>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorDerivedOutcome {
    pub memory_id: MemoryId,
    pub idempotent_replay: bool,
    /// The replay matched a memory that has been forgotten: the write was
    /// not repeated and the memory stays forgotten. Always false for a new
    /// admission.
    pub forgotten: bool,
    /// The version this write displaced as its series head; `None` for a
    /// replay and for the first version of a series.
    pub displaced: Option<MemoryId>,
    /// Pins this write declared (`origins` + `refs`). A count, not a
    /// list: pins live in the row's own columns, so replaying the write
    /// re-asserts the same values and there is no pin id to hand back.
    pub edge_count: usize,
    /// This newly admitted row queued embedding work in its memory
    /// transaction. Nonembeddable schemas, routes with no clients, and
    /// idempotent replays report false; vectors become available after a drain.
    pub embedding_deferred: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingJobClaim {
    pub job_id: Uuid,
    pub owner: OwnerId,
    /// The memory or Goal version whose text the job embeds.
    pub entity: crate::EmbeddableEntityRef,
    pub space: crate::EmbeddingSpace,
    pub claim_token: Uuid,
    /// An earlier drain sent this job and the provider failed it, so the
    /// drain sends it alone: it cannot fail a batch of other jobs again.
    pub deferred: bool,
}
