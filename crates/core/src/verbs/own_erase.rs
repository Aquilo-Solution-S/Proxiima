//! Spiice-scoped erase — typed surface only.
//!
//! [`crate::UnitOfWork::erase_own_series`] hard-erases whole series of ONE
//! spiice's own memory schemas, and
//! [`crate::UnitOfWork::erase_conversation_turns`] core's conversation turns
//! for the host, each under ONE owner (docs/data-and-erasure.md erase). The
//! storage body lives in `proxiima-storage-pg`.

use crate::error::ProtocolError;
use crate::verbs::query::SidecarAtom;
use crate::{FactPayload as _, MemoryId, OwnerId, SchemaId};

/// Series one call selects: the most seeds a paged selection takes, and the
/// most series an `Ids` list may close over. The series that reference a
/// seed are not counted; [`MAX_ERASE_VERSIONS_PER_CALL`] bounds them.
pub const MAX_ERASE_SERIES_PER_CALL: usize = crate::ledger!(Proxiima.ErasureExport.maxEraseSeries);

/// Versions one call may erase: a page.
///
/// The bound that protects the database: the lifecycle lock and the
/// erase-witness trigger each take one lock per erased row, so an unbounded
/// set can exhaust the shared lock table. A selection other than
/// [`SeriesSelection::Ids`] whose reference closure is larger is erased
/// across calls, referrers first. An indivisible unit over the cap is refused
/// before deleting any of that unit. Re-erasing an erased series is a no-op.
pub const MAX_ERASE_VERSIONS_PER_CALL: usize =
    crate::ledger!(Proxiima.ErasureExport.maxEraseVersions);

/// The most shared decisions one page of [`crate::Engine::given_words_of`]
/// names, and the most sentences one call of
/// [`crate::Engine::take_back_given_words`] starts from.
pub const GIVEN_WORDS_PAGE: usize = crate::ledger!(Proxiima.Decisions.givenWordsPage);

/// What becomes of the words another space was given when the person who said
/// them deletes the conversation.
// `Proxiima.ErasureExport.GivenWords`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GivenWords {
    /// The space keeps what it was given.
    Leave,
    /// The host took them back first. A page refuses with
    /// [`SeriesEraseRefusalKind::GivenWordsRemain`] while another space still
    /// holds words that go with it.
    TakeBack,
}

/// Why the host erases conversation turns, which decides what becomes of the
/// sentences decisions keep from them. The host says it with every erase, and
/// nothing is guessed from the selection.
// `Proxiima.ErasureExport.EraseCause`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EraseCause {
    /// The time the person set for the turns ran out. Decisions keep their
    /// sentences (`Proxiima.Decisions.ageing_out_keeps_every_sentence`).
    Aged,
    /// The person deleted what was said. Its sentences go out of the person's
    /// decisions (`Proxiima.Decisions.a_deleted_conversation_leaves_no_word`).
    PersonDeleted { given: GivenWords },
}

/// The memory-id bound and database-clock timestamp recorded when a person
/// deletes a conversation (`Proxiima.Erased.idOfTheYes`,
/// `Proxiima.Erased.beforeTheYesIsJudgedBy`,
/// `Proxiima.Erased.a_message_after_the_yes_is_not_refused_by_a_fast_id`).
///
/// Returned by [`crate::Engine::begin_conversation_erase`] and carried whole
/// in [`SeriesSelection::ConversationTurnsUntil`] so a host never passes one
/// half and a repeat after a restore puts both columns back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConversationErasure {
    /// Memory id strictly above every id the store held at the yes: the
    /// bound for what goes (`t < until`) and the floor for later writes in
    /// this conversation. Its time never says which message came before the yes.
    pub until: MemoryId,
    /// Database `clock_timestamp()` read in the same transaction after the
    /// exclusive fence: a new message in this conversation said before this
    /// time (`said_at < said_until`) answers `erased`.
    pub said_until: time::OffsetDateTime,
}

/// The conversation a selection names, and how far.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NamedConversation<'a> {
    pub conversation_id: &'a str,
    /// The id the selection stops at, itself left out. `None` names all of
    /// the conversation.
    pub until: Option<MemoryId>,
}

/// What one [`crate::UnitOfWork::erase_own_series`] or
/// [`crate::UnitOfWork::erase_conversation_turns`] call selects.
///
/// Every selected admission is expanded to its WHOLE series, live and forgotten:
/// the erase never prunes a series' history. Every variant but `Ids` means
/// one schema, selects only `owner`'s series of it, and pages: a call
/// erases the next page of the selection, oldest series first, and sets
/// [`SeriesEraseReceipt::more_remaining`] while any of it waits.
///
/// A page is the next [`MAX_ERASE_VERSIONS_PER_CALL`] versions of the
/// selection's reference closure, referrers first: a series whose rows
/// reference another goes before it, and a selected series goes after every
/// series that references it. Each page is one commit, and none leaves a row
/// referencing an erased version. The next call selects the same oldest
/// series again, with a closure smaller by what was erased.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeriesSelection {
    /// Explicit memory ids, any version of a series. An id of no admission
    /// (already erased, or never admitted) selects nothing. The ids and
    /// their whole closure are one page: over either cap
    /// ([`MAX_ERASE_SERIES_PER_CALL`] series, [`MAX_ERASE_VERSIONS_PER_CALL`]
    /// versions) the call is refused before any delete.
    Ids(Vec<MemoryId>),
    /// Every series of `schema` whose NEWEST version was admitted before
    /// `cutoff`, oldest first, in pages. Admission time is the version's
    /// `UUIDv8` `t` at millisecond precision: the substrate stamps it, so a
    /// payload can neither back-date nor future-date it.
    AdmittedBefore {
        schema: SchemaId,
        cutoff: time::OffsetDateTime,
    },
    /// Every series of `schema` with a version whose row in the
    /// schema's sidecar matches every `(column, value)` pair, oldest match
    /// first, in pages. The predicates are `AND`-joined equality over
    /// the sidecar's own columns — the
    /// [`crate::storage_ports::SidecarSessionRead`] shape — at least one.
    /// Any matching version selects its series: the unit is the series, not
    /// the version. A forgotten version keeps its sidecar row (#488), so it
    /// matches like a live one.
    ///
    /// For deleting a conversation under [`EraseCause::PersonDeleted`], call
    /// [`crate::Engine::begin_conversation_erase`] and pass
    /// [`Self::ConversationTurnsUntil`] instead: `SidecarEquals` keeps erased
    /// request keys but records no `erased_conversation` row, so older turns
    /// sent later would not be refused by the conversation row. `SidecarEquals`
    /// remains for [`EraseCause::Aged`] and spiice erases.
    SidecarEquals {
        schema: SchemaId,
        predicates: Vec<(String, SidecarAtom)>,
    },
    /// Every series of `schema` whose NEWEST version's `column` — a
    /// `timestamptz` column of the schema's sidecar — is older than
    /// `cutoff`, oldest value first, in pages. The clock is the one the
    /// payload declares, so a backfilled event ages by when it happened; a
    /// series whose newest version carries a later value keeps every
    /// version. A newest version that holds `NULL` there has no value to
    /// compare and keeps its series; a forgotten one is compared like a live
    /// one, since it keeps its sidecar row (#488).
    DeclaredBefore {
        schema: SchemaId,
        column: String,
        cutoff: time::OffsetDateTime,
    },
    /// Every series of `schema` whose NEWEST version is older than `cutoff`
    /// by the memory's own clock: its `occurred_at` for a Fact, else its
    /// admission time (as [`Self::AdmittedBefore`] reads it). Oldest first,
    /// in pages. A backfilled Fact ages by when it happened, and an
    /// Abstraction or Perspective by when it was admitted. This is the
    /// clock an owner's `retention` row ages a schema by.
    OccurredBefore {
        schema: SchemaId,
        cutoff: time::OffsetDateTime,
    },
    /// Core's conversation turns ([`crate::UtteranceV1`]) said before
    /// `cutoff`, by the clock of [`Self::OccurredBefore`], forgotten ones
    /// included. Oldest first, in pages. A turn with any version in one of
    /// `kept_conversations` stays whole; an empty list keeps none. Only the
    /// host selects this way, and it is the one selection by age that
    /// reaches turns (`Proxiima.ErasureExport.admitTurnErase`).
    ConversationTurnsBefore {
        cutoff: time::OffsetDateTime,
        /// The `conversation_id`s to keep, such as those the host records
        /// for its own use.
        kept_conversations: Vec<String>,
    },
    /// Core's conversation turns ([`crate::UtteranceV1`]) of one conversation
    /// with version id below `erasure.until` (`t < erasure.until`), forgotten
    /// ones included. Oldest first, in pages. Only the host selects this way,
    /// using the [`ConversationErasure`] returned by
    /// [`crate::Engine::begin_conversation_erase`]
    /// (`Proxiima.ErasureExport.admitTurnErase`, `Proxiima.Erased.idOfTheYes`,
    /// `Proxiima.Erased.beforeTheYesIsJudgedBy`,
    /// `Proxiima.Erased.earlierAgainstBound`).
    ConversationTurnsUntil {
        conversation_id: String,
        erasure: ConversationErasure,
    },
}

impl SeriesSelection {
    /// The schema the selection means; `None` for `Ids`.
    #[must_use]
    pub fn schema(&self) -> Option<&str> {
        match self {
            Self::Ids(_) => None,
            Self::AdmittedBefore { schema, .. }
            | Self::SidecarEquals { schema, .. }
            | Self::DeclaredBefore { schema, .. }
            | Self::OccurredBefore { schema, .. } => Some(schema.as_str()),
            Self::ConversationTurnsBefore { .. } | Self::ConversationTurnsUntil { .. } => {
                Some(crate::UtteranceV1::SCHEMA_ID)
            }
        }
    }

    /// The one conversation the selection names, or `None` where it names
    /// turns, an age, or only some turns of a conversation. The noted
    /// sentences of a decision, which stand in no turn, go with it
    /// (`Proxiima.Decisions.ConversationNamed`).
    #[must_use]
    pub fn conversation(&self) -> Option<NamedConversation<'_>> {
        match self {
            Self::SidecarEquals { schema, predicates }
                if schema.as_str() == crate::UtteranceV1::SCHEMA_ID =>
            {
                match predicates.as_slice() {
                    [(column, SidecarAtom::Text(conversation_id))]
                        if column == "conversation_id" =>
                    {
                        Some(NamedConversation {
                            conversation_id,
                            until: None,
                        })
                    }
                    _ => None,
                }
            }
            Self::ConversationTurnsUntil {
                conversation_id,
                erasure,
            } => Some(NamedConversation {
                conversation_id: conversation_id.trim(),
                until: Some(erasure.until),
            }),
            Self::Ids(_)
            | Self::SidecarEquals { .. }
            | Self::AdmittedBefore { .. }
            | Self::DeclaredBefore { .. }
            | Self::OccurredBefore { .. }
            | Self::ConversationTurnsBefore { .. } => None,
        }
    }

    /// Whether a host may erase core series this way: conversation turns,
    /// and only when it names them, their conversation, or what it keeps. An
    /// id says its schema only in the store, which refuses any but a turn's.
    /// `Proxiima.ErasureExport.admitTurnErase`.
    pub(crate) fn names_conversation_turns(&self) -> bool {
        match self {
            Self::Ids(_)
            | Self::ConversationTurnsBefore { .. }
            | Self::ConversationTurnsUntil { .. } => true,
            Self::SidecarEquals { schema, predicates } => {
                schema.as_str() == crate::UtteranceV1::SCHEMA_ID
                    && predicates
                        .iter()
                        .any(|(column, _)| column == "conversation_id")
            }
            Self::AdmittedBefore { .. }
            | Self::DeclaredBefore { .. }
            | Self::OccurredBefore { .. } => false,
        }
    }
}

/// Whether the erase commits or reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EraseMode {
    Erase,
    /// The same path, rolled back: the receipt reports what `Erase` would
    /// destroy and the database is unchanged.
    DryRun,
}

/// What one spiice-scoped erase destroyed, or under [`EraseMode::DryRun`]
/// would destroy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeriesEraseReceipt {
    pub spiice_id: &'static str,
    pub owner: OwnerId,
    pub mode: EraseMode,
    /// Every version erased, ascending by `t`.
    pub versions: Vec<MemoryId>,
    /// Every series erased, ascending by handle: what a host keys its own
    /// rows about a series by, so it can delete them on this unit's
    /// transaction before it commits ([`crate::UnitOfWork::apply_host_state`]).
    pub series: Vec<crate::SeriesHandle>,
    pub series_erased: u64,
    pub versions_erased: u64,
    /// Of `series_erased`, the series that joined because one of their rows
    /// references the selection through a foreign key (a reference to erased
    /// data is erased with it).
    pub referencing_series: u64,
    /// Cited blobs no remaining admission cites.
    pub blobs_removed: u64,
    /// Objects enqueued in `cold_purge_pending`; destroyed after commit.
    pub cold_objects_pending: u64,
    /// Memories outside the erase whose `origins[]` or `refs[]` name an
    /// erased `t`. The graph is diminished, not refused.
    pub dangling_pins: u64,
    /// A selection other than [`SeriesSelection::Ids`] erased one page and
    /// has more left, in this closure or in a later series: call again.
    pub more_remaining: bool,
}

/// Why a selection was refused. Nothing was deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeriesEraseRefusalKind {
    /// A version is not of a schema this erase may reach: a core schema
    /// other than the conversation turns the host names, or another spiice's.
    ForeignSchema,
    /// A selected id, a version of a selected series, or a row referencing
    /// the erase set belongs to another owner.
    CrossOwner,
    /// A row of a table that is not a registered memory sidecar references
    /// the erase set, so its erase has no series to join.
    UnerasableReference,
    /// An [`SeriesSelection::Ids`] list closes over more series or versions
    /// than one call may erase ([`MAX_ERASE_SERIES_PER_CALL`],
    /// [`MAX_ERASE_VERSIONS_PER_CALL`]), or any selection reaches one
    /// indivisible unit over either cap: a single series, or a ring of
    /// series that reference one another. A paged selection is otherwise
    /// never refused for its size, and is refused before the first page.
    OverCap,
    /// Another space still holds words that go with this page, and the
    /// person chose [`GivenWords::TakeBack`]. `offending` names the
    /// decisions. Take the words back and repeat the page.
    /// `Proxiima.Decisions.a_page_refuses_while_given_words_remain`.
    GivenWordsRemain,
}

impl SeriesEraseRefusalKind {
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::ForeignSchema => "selection reaches a schema outside this erase",
            Self::CrossOwner => "selection reaches rows of another owner",
            Self::UnerasableReference => {
                "selection is referenced from a table that is not a memory sidecar"
            }
            Self::OverCap => "selection exceeds the per-call erase cap",
            Self::GivenWordsRemain => {
                "given_words_remain: another space still holds sentences of the deleted conversation"
            }
        }
    }
}

/// A refused selection and what refused it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeriesEraseRefusal {
    pub kind: SeriesEraseRefusalKind,
    /// One entry per offender: `t=<id>`, `t=<id> schema=<schema>`,
    /// `<table>.<column> t=<id>`, or the counts over the cap.
    pub offending: Vec<String>,
}

impl std::fmt::Display for SeriesEraseRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind.message(), self.offending.join(", "))
    }
}

/// [`crate::UnitOfWork::erase_own_series`] failed.
#[derive(Debug, Clone)]
pub enum SeriesEraseError {
    /// The selection is outside the spiice's scope or the cap.
    Refused(SeriesEraseRefusal),
    /// A transient conflict (deadlock, lock wait timeout, a series replaced
    /// mid-erase). Nothing was deleted; run the whole unit again.
    Retryable(String),
    /// Authorization, declaration, or storage failure.
    Protocol(ProtocolError),
}

impl std::fmt::Display for SeriesEraseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(refusal) => refusal.fmt(f),
            Self::Retryable(message) => write!(f, "retryable erase conflict: {message}"),
            Self::Protocol(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for SeriesEraseError {}

impl From<ProtocolError> for SeriesEraseError {
    fn from(err: ProtocolError) -> Self {
        Self::Protocol(err)
    }
}

impl From<SeriesEraseError> for ProtocolError {
    fn from(err: SeriesEraseError) -> Self {
        match err {
            SeriesEraseError::Refused(refusal) => match refusal.kind {
                SeriesEraseRefusalKind::CrossOwner => Self::forbidden(refusal.to_string()),
                SeriesEraseRefusalKind::ForeignSchema
                | SeriesEraseRefusalKind::UnerasableReference
                | SeriesEraseRefusalKind::OverCap
                | SeriesEraseRefusalKind::GivenWordsRemain => {
                    Self::invalid_argument("selection", refusal.to_string())
                }
            },
            // `Proxiima.HostState.unitRetriedWhole`.
            SeriesEraseError::Retryable(message) => Self::capacity_exhausted(format!(
                "the erase conflicted with another writer; run it again: {message}"
            )),
            SeriesEraseError::Protocol(err) => err,
        }
    }
}

/// Selection resolved by the engine for the physical series inverse.
#[derive(Debug, Clone, Copy)]
pub enum SeriesEraseSelection<'a> {
    Own(&'a SeriesSelection),
    /// Core's conversation turns, which are erased for a stated cause.
    ConversationTurns(&'a SeriesSelection, EraseCause),
    /// All series of a frozen retired Fact, with no clock or retention row.
    RetiredSchema(&'a SchemaId),
}

impl SeriesEraseSelection<'_> {
    /// Whether it is an id list without an id, which erases nothing.
    pub(crate) fn is_empty(&self) -> bool {
        match self {
            Self::Own(SeriesSelection::Ids(ids))
            | Self::ConversationTurns(SeriesSelection::Ids(ids), _) => ids.is_empty(),
            Self::Own(_) | Self::ConversationTurns(..) | Self::RetiredSchema(_) => false,
        }
    }
}

/// A selection of conversation turns the engine admitted
/// (`Proxiima.ErasureExport.admitTurnErase`).
#[derive(Debug, Clone, Copy)]
pub struct TurnSelection<'a> {
    pub selection: &'a SeriesSelection,
    /// Set for [`SeriesSelection::SidecarEquals`], as in
    /// [`SeriesEraseRequest`].
    pub sidecar_table: Option<&'a str>,
}

/// One decision another space holds with words of the conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedDecision {
    pub series: crate::SeriesHandle,
    /// The newest version the person wrote a sentence of the conversation
    /// into. A later version of somebody else is not named here.
    pub handle: MemoryId,
    /// The statement of that version.
    pub statement: String,
    /// The space that holds the decision. The store keeps no names of spaces.
    pub held_by: OwnerId,
    /// How many sentences of the conversation it was given.
    pub sentences: u64,
}

/// One page of [`crate::Engine::given_words_of`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GivenWordsPage {
    /// By series, ascending.
    pub decisions: Vec<SharedDecision>,
    /// What to pass as `after` for the next page, or `None` on the last one.
    pub next: Option<crate::SeriesHandle>,
}

/// What one call of [`crate::Engine::take_back_given_words`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GivenWordsTaken {
    /// How many sentences other spaces no longer hold through this call.
    pub sentences: usize,
    /// Whether more were given: call again with the same selection.
    pub more_remaining: bool,
}

/// The backend half of one erase: what the engine resolved and authorized.
#[derive(Debug, Clone, Copy)]
pub struct SeriesEraseRequest<'a> {
    /// The schema ids the named spiice and the unit's authority open to this
    /// erase. Every erased version's series must carry one of them.
    pub own_schemas: &'a [String],
    pub selection: SeriesEraseSelection<'a>,
    /// The selection schema's sidecar table, off the spiice contract. Set
    /// for [`SeriesSelection::SidecarEquals`] and
    /// [`SeriesSelection::DeclaredBefore`], the selections that read it.
    pub sidecar_table: Option<&'a str>,
    pub max_series: usize,
    pub max_versions: usize,
    /// Whether this call will commit (`Erase`) or roll back (`DryRun`), so the
    /// backend never invalidates committed write-ahead state on a dry run.
    pub mode: EraseMode,
}

/// What the backend erased, before commit.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SeriesEraseReport {
    pub versions: Vec<MemoryId>,
    /// Ascending by handle.
    pub series: Vec<crate::SeriesHandle>,
    pub referencing_series: u64,
    pub blobs_removed: u64,
    pub cold_objects_pending: u64,
    pub dangling_pins: u64,
    pub more_remaining: bool,
}

/// The backend's answer: erased (uncommitted), or refused with nothing
/// deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeriesEraseOutcome {
    Erased(SeriesEraseReport),
    Refused(SeriesEraseRefusal),
}

#[cfg(test)]
mod tests {
    use super::{SeriesEraseError, SeriesEraseRefusal, SeriesEraseRefusalKind, SeriesSelection};
    use crate::error::{ErrorCode, ProtocolError};

    #[test]
    fn a_refusal_names_every_offender_and_maps_to_a_protocol_code() {
        let refusal = SeriesEraseRefusal {
            kind: SeriesEraseRefusalKind::CrossOwner,
            offending: vec!["t=a".into(), "proxiima_x.y.z t=b".into()],
        };
        assert_eq!(
            refusal.to_string(),
            "selection reaches rows of another owner: t=a, proxiima_x.y.z t=b"
        );
        let err: ProtocolError = SeriesEraseError::Refused(refusal).into();
        assert_eq!(err.code, ErrorCode::Forbidden);

        let over: ProtocolError = SeriesEraseError::Refused(SeriesEraseRefusal {
            kind: SeriesEraseRefusalKind::OverCap,
            offending: vec!["series=300 > 256".into()],
        })
        .into();
        assert_eq!(over.code, ErrorCode::InvalidArgument);
    }

    /// Only a selection of the whole conversation names it. One that narrows
    /// the conversation, or reads the column of another schema, does not.
    #[test]
    fn erase_cause_only_a_whole_conversation_is_named() {
        use crate::FactPayload as _;
        use crate::verbs::query::SidecarAtom;
        let equals = |schema: &str, columns: &[(&str, &str)]| SeriesSelection::SidecarEquals {
            schema: crate::SchemaId::new(schema.to_owned()),
            predicates: columns
                .iter()
                .map(|(column, value)| ((*column).into(), SidecarAtom::Text((*value).into())))
                .collect(),
        };
        let turn = crate::UtteranceV1::SCHEMA_ID;
        let harbour = ("conversation_id", "harbour");
        let whole = equals(turn, &[harbour]);
        let named = whole.conversation().expect("the conversation");
        assert_eq!((named.conversation_id, named.until), ("harbour", None));
        for other in [
            equals(turn, &[harbour, ("speaker", "user")]),
            equals(turn, &[harbour, ("conversation_id", "mill")]),
            equals("example/turn-v1", &[harbour]),
            SeriesSelection::Ids(Vec::new()),
            SeriesSelection::ConversationTurnsBefore {
                cutoff: time::OffsetDateTime::now_utc(),
                kept_conversations: Vec::new(),
            },
        ] {
            assert_eq!(other.conversation(), None, "{other:?}");
        }
    }
}
