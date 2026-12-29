//! The goal-change Fact: what a goal write did, as an ordinary core Fact.
//!
//! A goal write is an action, and an action is a Fact (docs/host-integration.md). While the
//! runtime has an outbox consumer, every write that inserts a goal row also
//! writes one `core/goal-change-v1` Fact in the same transaction, and the
//! schema is listenable, so the consumers see goal writes on the same feed as
//! every other Fact (docs/host-integration.md). `GoalChangeV1::LISTENABLE` is
//! `false` because listenability is a runtime fact here, not a type one:
//! `SpiiceRegistry::publish_goal_changes` turns it on before freeze.
//!
//! Storage composes the payload inside the goal transaction, because the new
//! version's `t` and the series handle are minted there.

use crate::text_bounds::{TrimmedLenViolation, check_trimmed_len};
use crate::verbs::goal_write::GoalState;
use crate::{
    DurablePayloadBuilder, FactPayload, GoalId, KeyField, PayloadDisplay, PayloadKeyBuilder,
    PayloadProjection,
};
use serde::{Deserialize, Serialize};

/// The largest trimmed Goal pause reason in characters (`Proxiima.Goals.pauseReasonMax`).
pub const MAX_GOAL_PAUSE_REASON_CHARS: usize = crate::ledger!(Proxiima.Goals.pauseReasonMax);

/// Person-facing label shown when a pre-migration pause row carries no stored reason.
pub const UNRECORDED_PAUSE_REASON: &str = "not recorded";

/// Why a [`PauseReason`] could not be built (`Proxiima.Goals.displayAdmitted`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{}", .0.reason("reason"))]
pub struct InvalidPauseReason(pub TrimmedLenViolation);

/// Why a goal is paused: trimmed, non-blank, and at most [`MAX_GOAL_PAUSE_REASON_CHARS`] chars.
///
/// The only way to build one is [`PauseReason::new`] (or deserializing a string through it):
///
/// ```
/// use proxiima_core::PauseReason;
///
/// let reason = PauseReason::new("  waiting on an external decision  ").unwrap();
/// assert_eq!(reason.as_str(), "waiting on an external decision");
/// ```
///
/// ```compile_fail
/// let _ = proxiima_core::PauseReason(String::from(""));
/// ```
///
/// ```compile_fail
/// let _: proxiima_core::PauseReason = Default::default();
/// ```
///
/// ```compile_fail
/// let _ = proxiima_core::PauseReason::from(String::from(""));
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct PauseReason(String);

impl PauseReason {
    /// Maximum trimmed character count (`Proxiima.Goals.pauseReasonMax`).
    pub const MAX_CHARS: usize = MAX_GOAL_PAUSE_REASON_CHARS;

    /// Trim and validate a pause reason (`Proxiima.Goals.displayAdmitted`).
    ///
    /// # Errors
    ///
    /// Returns [`InvalidPauseReason`] when `raw` is blank after trimming or
    /// exceeds [`Self::MAX_CHARS`] characters.
    pub fn new(raw: impl Into<String>) -> Result<Self, InvalidPauseReason> {
        let raw = raw.into();
        let trimmed = check_trimmed_len(&raw, Self::MAX_CHARS).map_err(InvalidPauseReason)?;
        Ok(Self(trimmed.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn into_string(self) -> String {
        self.0
    }
}

impl TryFrom<String> for PauseReason {
    type Error = InvalidPauseReason;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::new(raw)
    }
}

impl AsRef<str> for PauseReason {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl std::fmt::Display for PauseReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a pause does with the work a scheduler already queued for the goal.
///
/// Proxiima records the decision and does not interpret it. Running work
/// finishes either way.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
    sqlx::Type,
)]
#[serde(rename_all = "snake_case")]
#[sqlx(
    type_name = "proxiima_core.goal_pending_work",
    rename_all = "snake_case"
)]
pub enum PendingWork {
    // Keep: the scheduler holds the queued work and runs it after a resume.
    Keep,
    // Discard: the scheduler drops the queued work, ready or waiting to retry.
    Discard,
}

impl PendingWork {
    /// The wire spelling, as `core_goal` takes it and the payload carries it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Keep => "keep",
            Self::Discard => "discard",
        }
    }
}

/// What a goal write did. Closed: `pending` and `reason` exist only on
/// [`Self::Pause`] and `parent` only on [`Self::DecomposeChild`], so the other
/// variants cannot carry them.
///
/// Serialized as `{"kind": "...", ...}`. A non-pause change says nothing
/// about pending work or a pause reason: on abandon or achieve the goal is
/// terminal, and a scheduler drops what it queued.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
// `Proxiima.Goals.changeFields`.
pub enum GoalChange {
    /// A new goal series.
    Set,
    /// A replacement of an Active or `InProgress` goal's content.
    Modify,
    /// A child created by a decompose. The child starts its own series.
    DecomposeChild {
        parent: GoalId,
    },
    Start,
    Release,
    Pause {
        pending: PendingWork,
        /// Why the goal was paused. `Some` on every pause written after migration
        /// `0094_goal_pause_reason.sql`; `None` is the explicit typed unknown for
        /// pre-migration pause rows (displayed via [`GoalChange::pause_reason_display`]).
        reason: Option<PauseReason>,
    },
    Resume,
    Abandon,
    Achieve,
}

/// The discriminant of [`GoalChange`], as the sidecar's `change_kind`
/// column stores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(
    type_name = "proxiima_core.goal_change_kind",
    rename_all = "snake_case"
)]
pub enum GoalChangeKind {
    Set,
    Modify,
    DecomposeChild,
    Start,
    Release,
    Pause,
    Resume,
    Abandon,
    Achieve,
}

/// A stored change row that no [`GoalChange`] can be built from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum GoalChangeColumnsError {
    #[error("a {kind:?} change row needs `parent_t`")]
    MissingParent { kind: GoalChangeKind },
    #[error("a {kind:?} change row needs `pending`")]
    MissingPending { kind: GoalChangeKind },
    #[error("a {kind:?} change row has invalid `reason`: {error}")]
    InvalidReason {
        kind: GoalChangeKind,
        error: InvalidPauseReason,
    },
    #[error("a {kind:?} change row must not carry `parent_t`")]
    UnexpectedParent { kind: GoalChangeKind },
    #[error("a {kind:?} change row must not carry `pending`")]
    UnexpectedPending { kind: GoalChangeKind },
    #[error("a {kind:?} change row must not carry `reason`")]
    UnexpectedReason { kind: GoalChangeKind },
}

impl GoalChange {
    #[must_use]
    pub const fn kind(&self) -> GoalChangeKind {
        match self {
            Self::Set => GoalChangeKind::Set,
            Self::Modify => GoalChangeKind::Modify,
            Self::DecomposeChild { .. } => GoalChangeKind::DecomposeChild,
            Self::Start => GoalChangeKind::Start,
            Self::Release => GoalChangeKind::Release,
            Self::Pause { .. } => GoalChangeKind::Pause,
            Self::Resume => GoalChangeKind::Resume,
            Self::Abandon => GoalChangeKind::Abandon,
            Self::Achieve => GoalChangeKind::Achieve,
        }
    }

    /// The parent of a decomposed child.
    #[must_use]
    pub const fn parent(&self) -> Option<GoalId> {
        match *self {
            Self::DecomposeChild { parent } => Some(parent),
            Self::Set
            | Self::Modify
            | Self::Start
            | Self::Release
            | Self::Pause { .. }
            | Self::Resume
            | Self::Abandon
            | Self::Achieve => None,
        }
    }

    /// What a pause does with queued work.
    #[must_use]
    pub const fn pending(&self) -> Option<PendingWork> {
        match *self {
            Self::Pause { pending, .. } => Some(pending),
            Self::Set
            | Self::Modify
            | Self::DecomposeChild { .. }
            | Self::Start
            | Self::Release
            | Self::Resume
            | Self::Abandon
            | Self::Achieve => None,
        }
    }

    /// Why a pause held the goal, when recorded. Returns `None` for non-pause
    /// changes and for pre-migration pause rows whose reason was not recorded.
    #[must_use]
    pub fn reason(&self) -> Option<&PauseReason> {
        match self {
            Self::Pause { reason, .. } => reason.as_ref(),
            Self::Set
            | Self::Modify
            | Self::DecomposeChild { .. }
            | Self::Start
            | Self::Release
            | Self::Resume
            | Self::Abandon
            | Self::Achieve => None,
        }
    }

    /// Person-facing pause reason text: the recorded reason for a pause,
    /// [`UNRECORDED_PAUSE_REASON`] for a pre-migration pause whose reason is
    /// `None`, and `None` for non-pause changes.
    #[must_use]
    pub fn pause_reason_display(&self) -> Option<&str> {
        match self {
            Self::Pause { reason, .. } => Some(
                reason
                    .as_ref()
                    .map_or(UNRECORDED_PAUSE_REASON, PauseReason::as_str),
            ),
            Self::Set
            | Self::Modify
            | Self::DecomposeChild { .. }
            | Self::Start
            | Self::Release
            | Self::Resume
            | Self::Abandon
            | Self::Achieve => None,
        }
    }

    /// Rebuild a change from the sidecar's four columns: the one place a
    /// stored row becomes a [`GoalChange`]. The table's CHECKs refuse new rows
    /// this refuses; a pre-migration pause row with `reason = NULL` reads back
    /// as `GoalChange::Pause { pending, reason: None }`.
    ///
    /// # Errors
    ///
    /// [`GoalChangeColumnsError`] when `parent`, `pending` or `reason` is
    /// present on a kind that cannot carry it, `parent` or `pending` is missing
    /// on the kind that needs it, or `reason` fails [`PauseReason::new`].
    pub fn from_columns(
        kind: GoalChangeKind,
        parent: Option<GoalId>,
        pending: Option<PendingWork>,
        reason: Option<String>,
    ) -> Result<Self, GoalChangeColumnsError> {
        match kind {
            GoalChangeKind::DecomposeChild => match (parent, pending, reason) {
                (Some(parent), None, None) => Ok(Self::DecomposeChild { parent }),
                (None, _, _) => Err(GoalChangeColumnsError::MissingParent { kind }),
                (Some(_), Some(_), _) => Err(GoalChangeColumnsError::UnexpectedPending { kind }),
                (Some(_), None, Some(_)) => Err(GoalChangeColumnsError::UnexpectedReason { kind }),
            },
            GoalChangeKind::Pause => match (parent, pending, reason) {
                (None, Some(pending), Some(raw_reason)) => {
                    let reason = PauseReason::new(raw_reason)
                        .map_err(|error| GoalChangeColumnsError::InvalidReason { kind, error })?;
                    Ok(Self::Pause {
                        pending,
                        reason: Some(reason),
                    })
                }
                (None, Some(pending), None) => Ok(Self::Pause {
                    pending,
                    reason: None,
                }),
                (_, None, _) => Err(GoalChangeColumnsError::MissingPending { kind }),
                (Some(_), Some(_), _) => Err(GoalChangeColumnsError::UnexpectedParent { kind }),
            },
            GoalChangeKind::Set => Self::bare(kind, Self::Set, parent, pending, reason),
            GoalChangeKind::Modify => Self::bare(kind, Self::Modify, parent, pending, reason),
            GoalChangeKind::Start => Self::bare(kind, Self::Start, parent, pending, reason),
            GoalChangeKind::Release => Self::bare(kind, Self::Release, parent, pending, reason),
            GoalChangeKind::Resume => Self::bare(kind, Self::Resume, parent, pending, reason),
            GoalChangeKind::Abandon => Self::bare(kind, Self::Abandon, parent, pending, reason),
            GoalChangeKind::Achieve => Self::bare(kind, Self::Achieve, parent, pending, reason),
        }
    }

    /// A kind that carries none of `parent`, `pending`, or `reason`.
    fn bare(
        kind: GoalChangeKind,
        change: Self,
        parent: Option<GoalId>,
        pending: Option<PendingWork>,
        reason: Option<String>,
    ) -> Result<Self, GoalChangeColumnsError> {
        match (parent, pending, reason) {
            (None, None, None) => Ok(change),
            (Some(_), _, _) => Err(GoalChangeColumnsError::UnexpectedParent { kind }),
            (None, Some(_), _) => Err(GoalChangeColumnsError::UnexpectedPending { kind }),
            (None, None, Some(_)) => Err(GoalChangeColumnsError::UnexpectedReason { kind }),
        }
    }
}

/// The largest trimmed note on a Goal's closing change in characters
/// (`Proxiima.Goals.changeNoteMax`).
pub const MAX_GOAL_NOTE_CHARS: usize = crate::ledger!(Proxiima.Goals.changeNoteMax);

/// Why a [`GoalNote`] could not be built (`Proxiima.Goals.displayAdmitted`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{}", .0.reason("reason"))]
pub struct InvalidGoalNote(pub TrimmedLenViolation);

/// What the person closing a Goal said about it: trimmed, non-blank and at
/// most [`MAX_GOAL_NOTE_CHARS`] chars. A note belongs to the achieve or
/// abandon that carries it; it names nothing and is never evidence.
///
/// ```
/// use proxiima_core::GoalNote;
///
/// let note = GoalNote::new("  shipped with the second review  ").unwrap();
/// assert_eq!(note.as_str(), "shipped with the second review");
/// assert!(GoalNote::new("   ").is_err());
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct GoalNote(String);

impl GoalNote {
    /// Maximum trimmed character count (`Proxiima.Goals.changeNoteMax`).
    pub const MAX_CHARS: usize = MAX_GOAL_NOTE_CHARS;

    /// Trim and validate a note (`Proxiima.Goals.displayAdmitted`).
    ///
    /// # Errors
    ///
    /// Returns [`InvalidGoalNote`] when `raw` is blank after trimming or
    /// exceeds [`Self::MAX_CHARS`] characters.
    pub fn new(raw: impl Into<String>) -> Result<Self, InvalidGoalNote> {
        let raw = raw.into();
        let trimmed = check_trimmed_len(&raw, Self::MAX_CHARS).map_err(InvalidGoalNote)?;
        Ok(Self(trimmed.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for GoalNote {
    type Error = InvalidGoalNote;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::new(raw)
    }
}

impl std::fmt::Display for GoalNote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What the write that made one Goal version did, as that version stores it
/// in the transaction that writes it (`Proxiima.Goals.changeRecord`),
/// whether or not a change Fact was published for it. Closed: a pause alone
/// carries its pending work and reason, and only an achieve or an abandon
/// carries a note (`Proxiima.Goals.mayCarryNote`), so a noted change closes
/// the Goal (`Proxiima.Goals.noted_changes_are_terminal`).
///
/// A decomposed child's parent is the version's `parent_handle`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GoalRevisionChange {
    /// The version was written before versions stored their change, or
    /// imported from such a release: what it did is not known.
    Unrecorded,
    Set,
    Modify,
    DecomposeChild,
    Start,
    Release,
    Pause {
        pending: PendingWork,
        #[schemars(with = "String")]
        reason: PauseReason,
    },
    Resume,
    Abandon {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(with = "Option<String>")]
        note: Option<GoalNote>,
    },
    Achieve {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(with = "Option<String>")]
        note: Option<GoalNote>,
    },
}

/// A stored version's change columns that no [`GoalRevisionChange`] can be
/// built from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum GoalRevisionColumnsError {
    #[error("an unrecorded change row carries change details")]
    UnrecordedDetail,
    #[error("a pause change row needs `pending` and `reason`")]
    MissingPause,
    #[error("a {kind:?} change row must not carry pause details")]
    UnexpectedPause { kind: GoalChangeKind },
    #[error("a {kind:?} change row must not carry a note")]
    UnexpectedNote { kind: GoalChangeKind },
    #[error("a change row has an invalid reason: {0}")]
    InvalidReason(InvalidPauseReason),
    #[error("a change row has an invalid note: {0}")]
    InvalidNote(InvalidGoalNote),
}

impl GoalRevisionChange {
    /// The change a fresh write records, from what it did and the note its
    /// request carried. A note on any change but an achieve or an abandon
    /// is refused (`Proxiima.Goals.mayCarryNote`); a decomposed child
    /// records its kind, its parent being the row's `parent_handle`.
    ///
    /// # Errors
    ///
    /// [`GoalRevisionColumnsError::UnexpectedNote`] for a note on another
    /// change, and [`GoalRevisionColumnsError::MissingPause`] for a pause
    /// without its reason, which no new write may store.
    pub fn of_write(
        change: &GoalChange,
        note: Option<GoalNote>,
    ) -> Result<Self, GoalRevisionColumnsError> {
        let kind = change.kind();
        let no_note = |recorded: Self| match note.clone() {
            None => Ok(recorded),
            Some(_) => Err(GoalRevisionColumnsError::UnexpectedNote { kind }),
        };
        match change {
            GoalChange::Set => no_note(Self::Set),
            GoalChange::Modify => no_note(Self::Modify),
            GoalChange::DecomposeChild { .. } => no_note(Self::DecomposeChild),
            GoalChange::Start => no_note(Self::Start),
            GoalChange::Release => no_note(Self::Release),
            GoalChange::Pause { pending, reason } => match reason {
                Some(reason) => no_note(Self::Pause {
                    pending: *pending,
                    reason: reason.clone(),
                }),
                None => Err(GoalRevisionColumnsError::MissingPause),
            },
            GoalChange::Resume => no_note(Self::Resume),
            GoalChange::Abandon => Ok(Self::Abandon { note }),
            GoalChange::Achieve => Ok(Self::Achieve { note }),
        }
    }

    /// The kind column, `None` for [`Self::Unrecorded`].
    #[must_use]
    pub const fn kind(&self) -> Option<GoalChangeKind> {
        Some(match self {
            Self::Unrecorded => return None,
            Self::Set => GoalChangeKind::Set,
            Self::Modify => GoalChangeKind::Modify,
            Self::DecomposeChild => GoalChangeKind::DecomposeChild,
            Self::Start => GoalChangeKind::Start,
            Self::Release => GoalChangeKind::Release,
            Self::Pause { .. } => GoalChangeKind::Pause,
            Self::Resume => GoalChangeKind::Resume,
            Self::Abandon { .. } => GoalChangeKind::Abandon,
            Self::Achieve { .. } => GoalChangeKind::Achieve,
        })
    }

    /// The pause's pending work and reason, as their columns store them.
    #[must_use]
    pub fn pause(&self) -> Option<(PendingWork, &PauseReason)> {
        match self {
            Self::Pause { pending, reason } => Some((*pending, reason)),
            Self::Unrecorded
            | Self::Set
            | Self::Modify
            | Self::DecomposeChild
            | Self::Start
            | Self::Release
            | Self::Resume
            | Self::Abandon { .. }
            | Self::Achieve { .. } => None,
        }
    }

    /// The closing note, as its column stores it.
    #[must_use]
    pub fn note(&self) -> Option<&GoalNote> {
        match self {
            Self::Abandon { note } | Self::Achieve { note } => note.as_ref(),
            Self::Unrecorded
            | Self::Set
            | Self::Modify
            | Self::DecomposeChild
            | Self::Start
            | Self::Release
            | Self::Pause { .. }
            | Self::Resume => None,
        }
    }

    /// Rebuild a stored version's change from its four columns: the one
    /// place a stored row becomes a [`GoalRevisionChange`]. No kind is
    /// [`Self::Unrecorded`], and then nothing else may be stored.
    ///
    /// # Errors
    ///
    /// [`GoalRevisionColumnsError`] when a column is present on a kind that
    /// cannot carry it, a pause lacks one, or a text fails its admission.
    pub fn from_columns(
        kind: Option<GoalChangeKind>,
        pending: Option<PendingWork>,
        reason: Option<String>,
        note: Option<String>,
    ) -> Result<Self, GoalRevisionColumnsError> {
        let Some(kind) = kind else {
            return match (pending, reason, note) {
                (None, None, None) => Ok(Self::Unrecorded),
                _ => Err(GoalRevisionColumnsError::UnrecordedDetail),
            };
        };
        let note = note
            .map(GoalNote::new)
            .transpose()
            .map_err(GoalRevisionColumnsError::InvalidNote)?;
        let plain = |recorded: Self| match (pending, &reason, &note) {
            (None, None, None) => Ok(recorded),
            (Some(_), _, _) | (None, Some(_), _) => {
                Err(GoalRevisionColumnsError::UnexpectedPause { kind })
            }
            (None, None, Some(_)) => Err(GoalRevisionColumnsError::UnexpectedNote { kind }),
        };
        let closing = |recorded: fn(Option<GoalNote>) -> Self| match (pending, &reason) {
            (None, None) => Ok(recorded(note.clone())),
            _ => Err(GoalRevisionColumnsError::UnexpectedPause { kind }),
        };
        match kind {
            GoalChangeKind::Set => plain(Self::Set),
            GoalChangeKind::Modify => plain(Self::Modify),
            GoalChangeKind::DecomposeChild => plain(Self::DecomposeChild),
            GoalChangeKind::Start => plain(Self::Start),
            GoalChangeKind::Release => plain(Self::Release),
            GoalChangeKind::Resume => plain(Self::Resume),
            GoalChangeKind::Pause => match (pending, reason.clone(), &note) {
                (Some(pending), Some(reason), None) => Ok(Self::Pause {
                    pending,
                    reason: PauseReason::new(reason)
                        .map_err(GoalRevisionColumnsError::InvalidReason)?,
                }),
                (_, _, Some(_)) => Err(GoalRevisionColumnsError::UnexpectedNote { kind }),
                (None, _, None) | (Some(_), None, None) => {
                    Err(GoalRevisionColumnsError::MissingPause)
                }
            },
            GoalChangeKind::Abandon => closing(|note| Self::Abandon { note }),
            GoalChangeKind::Achieve => closing(|note| Self::Achieve { note }),
        }
    }
}

/// `core/goal-change-v1`: one goal write, as the event's `data`.
///
/// `series` is the goal's series handle, the same on every version and
/// opaque. `goal` is the version this write created and
/// `prior` the one it replaced, `None` when the write starts a series (set,
/// a decomposed child). `state` is the state after the write.
///
/// `revision` is the version's position in its series: 1 for a set and for a
/// decomposed child, one more for each later version.
///
/// Ordering is the consumer's: a failed delivery is retried after later
/// records, so a resume can arrive before the pause it follows. Key by
/// `series` and apply an event only if its `revision` is greater than the
/// last one applied for that series; the envelope carries the same pair as
/// `subject` and `sequence` (docs/host-integration.md). `goal` versions are
/// identifiers, not an order: a version's `t` is an admission identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalChangeV1 {
    pub series: uuid::Uuid,
    pub goal: GoalId,
    pub prior: Option<GoalId>,
    pub revision: u32,
    pub state: GoalState,
    pub change: GoalChange,
}

impl FactPayload for GoalChangeV1 {
    const SCHEMA_ID: &'static str = "core/goal-change-v1";
    const SCHEMA_VERSION: u32 = 1;
    /// `false` as a type constant, listenable at runtime: core always
    /// registers the schema, so a stored Fact is readable, and a runtime with
    /// at least one outbox consumer turns it on before freeze
    /// (`SpiiceRegistry::publish_goal_changes`). With no consumer there is
    /// nobody to tell, and a goal write stays as it was.
    const LISTENABLE: bool = false;

    fn receipt_key(&self) -> Vec<u8> {
        let mut key = PayloadKeyBuilder::new(Self::SCHEMA_ID, Self::SCHEMA_VERSION);
        key.field_uuid("goal", self.goal.into_inner());
        key.finish()
    }

    fn render(&self) -> String {
        format!(
            "goal-change {} {}",
            self.change.kind().as_str(),
            self.goal.into_inner()
        )
    }

    fn sidecar_table() -> Option<&'static str> {
        Some("proxiima_core.goal_change_v1")
    }

    /// The payload schema, including the closed change variants and bare UUIDs.
    fn json_schema() -> Option<serde_json::Value> {
        let handle = serde_json::json!({
            "type": "string",
            "format": "uuid"
        });
        let kind_only = |kind: &str| {
            serde_json::json!({
                "type": "object",
                "required": ["kind"],
                "properties": { "kind": { "const": kind } },
                "additionalProperties": false
            })
        };
        Some(serde_json::json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "title": "GoalChangeV1",
            "type": "object",
            "required": ["series", "goal", "prior", "revision", "state", "change"],
            "properties": {
                "series": { "type": "string", "format": "uuid" },
                "goal": handle,
                "prior": { "oneOf": [handle, { "type": "null" }] },
                "revision": { "type": "integer", "minimum": 1 },
                "state": { "enum": ["Active", "InProgress", "Paused", "Achieved", "Abandoned"] },
                "change": {
                    "oneOf": [
                        kind_only("set"),
                        kind_only("modify"),
                        {
                            "type": "object",
                            "required": ["kind", "parent"],
                            "properties": {
                                "kind": { "const": "decompose_child" },
                                "parent": handle
                            },
                            "additionalProperties": false
                        },
                        kind_only("start"),
                        kind_only("release"),
                        {
                            "type": "object",
                            "required": ["kind", "pending", "reason"],
                            "properties": {
                                "kind": { "const": "pause" },
                                "pending": { "enum": ["keep", "discard"] },
                                "reason": {
                                    "oneOf": [
                                        {
                                            "type": "string",
                                            "minLength": 1,
                                            "maxLength": MAX_GOAL_PAUSE_REASON_CHARS
                                        },
                                        { "type": "null" }
                                    ]
                                }
                            },
                            "additionalProperties": false
                        },
                        kind_only("resume"),
                        kind_only("abandon"),
                        kind_only("achieve")
                    ]
                }
            },
            "additionalProperties": false
        }))
    }
}

impl PayloadProjection for GoalChangeV1 {
    const KEY_FIELDS: &'static [KeyField<Self>] = &[];
    fn display(&self) -> PayloadDisplay {
        PayloadDisplay {
            body: Some(self.render()),
            sketch: Some(self.render()),
            ..PayloadDisplay::default()
        }
    }
    fn durable(&self) -> Result<crate::DurablePayload, String> {
        let mut fields = DurablePayloadBuilder::new();
        let change = match &self.change {
            GoalChange::Set => DurableGoalChange::Set,
            GoalChange::Modify => DurableGoalChange::Modify,
            GoalChange::DecomposeChild { parent } => DurableGoalChange::DecomposeChild {
                parent: parent.into_inner(),
            },
            GoalChange::Start => DurableGoalChange::Start,
            GoalChange::Release => DurableGoalChange::Release,
            GoalChange::Pause { pending, reason } => DurableGoalChange::Pause {
                pending: match pending {
                    PendingWork::Keep => "keep",
                    PendingWork::Discard => "discard",
                },
                reason: reason.as_ref().map(PauseReason::as_str),
            },
            GoalChange::Resume => DurableGoalChange::Resume,
            GoalChange::Abandon => DurableGoalChange::Abandon,
            GoalChange::Achieve => DurableGoalChange::Achieve,
        };
        let state = match self.state {
            GoalState::Active => "Active",
            GoalState::InProgress => "InProgress",
            GoalState::Paused => "Paused",
            GoalState::Achieved => "Achieved",
            GoalState::Abandoned => "Abandoned",
        };
        fields
            .field("series", &self.series)?
            .field("goal", &self.goal.into_inner())?
            .field("prior", &self.prior.map(GoalId::into_inner))?
            .field("revision", &self.revision)?
            .field("state", &state)?
            .field("change", &change)?;
        Ok(fields.finish())
    }
}

// Persisted v1 names are independent of the protocol enum's serde attributes.
#[derive(Serialize)]
#[serde(tag = "kind")]
enum DurableGoalChange<'a> {
    #[serde(rename = "set")]
    Set,
    #[serde(rename = "modify")]
    Modify,
    #[serde(rename = "decompose_child")]
    DecomposeChild { parent: uuid::Uuid },
    #[serde(rename = "start")]
    Start,
    #[serde(rename = "release")]
    Release,
    #[serde(rename = "pause")]
    Pause {
        pending: &'static str,
        reason: Option<&'a str>,
    },
    #[serde(rename = "resume")]
    Resume,
    #[serde(rename = "abandon")]
    Abandon,
    #[serde(rename = "achieve")]
    Achieve,
}

#[cfg(test)]
mod projection_tests {
    use super::*;

    #[test]
    fn durable_change_variants_match_the_v1_wire_shape() {
        let goal = GoalId::new(uuid::Uuid::nil());
        let parent = GoalId::new(uuid::Uuid::from_u128(1));
        let reason = PauseReason::new("waiting on upstream").expect("valid reason");
        let changes = [
            GoalChange::Set,
            GoalChange::Modify,
            GoalChange::DecomposeChild { parent },
            GoalChange::Start,
            GoalChange::Release,
            GoalChange::Pause {
                pending: PendingWork::Keep,
                reason: Some(reason.clone()),
            },
            GoalChange::Pause {
                pending: PendingWork::Discard,
                reason: Some(reason),
            },
            GoalChange::Pause {
                pending: PendingWork::Keep,
                reason: None,
            },
            GoalChange::Resume,
            GoalChange::Abandon,
            GoalChange::Achieve,
        ];
        for change in changes {
            let payload = GoalChangeV1 {
                series: uuid::Uuid::nil(),
                goal,
                prior: None,
                revision: 1,
                state: GoalState::Active,
                change,
            };
            let durable = payload.durable().expect("durable").canonical_bytes();
            let wire = serde_json::to_value(&payload).expect("wire");
            assert_eq!(durable, crate::canonical_json_bytes(&wire));
        }
    }
}

impl GoalChangeKind {
    /// The `kind` the payload carries.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Set => "set",
            Self::Modify => "modify",
            Self::DecomposeChild => "decompose_child",
            Self::Start => "start",
            Self::Release => "release",
            Self::Pause => "pause",
            Self::Resume => "resume",
            Self::Abandon => "abandon",
            Self::Achieve => "achieve",
        }
    }

    /// `Proxiima.Goals.lifecycle`: the state of the version this change
    /// writes after a version in `prior` of the same series, or `None` when
    /// `prior` refuses it. A set and a decomposed child begin their series
    /// and follow no version of it: a set is refused on every head, and a
    /// decomposition's lifecycle step is its parent's.
    #[must_use]
    pub const fn after(self, prior: GoalState) -> Option<GoalState> {
        use GoalState::{Abandoned, Achieved, Active, InProgress, Paused};
        match (self, prior) {
            (Self::Modify, Active | InProgress) => Some(prior),
            (Self::Start, Active) => Some(InProgress),
            (Self::Release, InProgress) | (Self::Resume, Paused) => Some(Active),
            (Self::Pause, Active | InProgress) => Some(Paused),
            (Self::Achieve, Active | InProgress) => Some(Achieved),
            (Self::Abandon, Active | InProgress | Paused) => Some(Abandoned),
            (Self::Set | Self::DecomposeChild, _)
            | (Self::Modify | Self::Pause | Self::Achieve, Paused | Achieved | Abandoned)
            | (Self::Start, InProgress | Paused | Achieved | Abandoned)
            | (Self::Release, Active | Paused | Achieved | Abandoned)
            | (Self::Resume, Active | InProgress | Achieved | Abandoned)
            | (Self::Abandon, Achieved | Abandoned) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{GoalChange as C, GoalChangeKind as K};
    use super::{
        GoalChangeColumnsError, GoalChangeV1, GoalId, GoalState, InvalidPauseReason,
        MAX_GOAL_PAUSE_REASON_CHARS, PauseReason, PendingWork, UNRECORDED_PAUSE_REASON,
    };
    use crate::text_bounds::TrimmedLenViolation;
    use serde_json::json;

    fn id(n: u128) -> GoalId {
        GoalId::new(uuid::Uuid::from_u128(n))
    }

    #[test]
    fn the_payload_is_the_documented_json() {
        let parent = "00000000-0000-0000-0000-000000000009";
        let pending = PendingWork::Discard;
        let reason = PauseReason::new("waiting on owner confirmation").expect("valid reason");
        let changes = [
            (C::Set, json!({ "kind": "set" })),
            (C::Modify, json!({ "kind": "modify" })),
            (
                C::DecomposeChild { parent: id(9) },
                json!({ "kind": "decompose_child", "parent": parent }),
            ),
            (C::Start, json!({ "kind": "start" })),
            (C::Release, json!({ "kind": "release" })),
            (
                C::Pause {
                    pending,
                    reason: Some(reason),
                },
                json!({
                    "kind": "pause",
                    "pending": "discard",
                    "reason": "waiting on owner confirmation"
                }),
            ),
            (
                C::Pause {
                    pending: PendingWork::Keep,
                    reason: None,
                },
                json!({
                    "kind": "pause",
                    "pending": "keep",
                    "reason": null
                }),
            ),
            (C::Resume, json!({ "kind": "resume" })),
            (C::Abandon, json!({ "kind": "abandon" })),
            (C::Achieve, json!({ "kind": "achieve" })),
        ];
        for (change, wire) in changes {
            let payload = GoalChangeV1 {
                series: uuid::Uuid::from_u128(1),
                goal: id(3),
                prior: Some(id(2)),
                revision: 2,
                state: GoalState::Paused,
                change,
            };
            let value = json!({
                "series": "00000000-0000-0000-0000-000000000001", "revision": 2, "state": "Paused",
                "goal": "00000000-0000-0000-0000-000000000003",
                "prior": "00000000-0000-0000-0000-000000000002", "change": wire,
            });
            assert_eq!(serde_json::to_value(&payload).expect("serializes"), value);
            let parsed: GoalChangeV1 = serde_json::from_value(value).expect("parses");
            assert_eq!(parsed, payload);
        }
    }

    #[test]
    fn pause_reason_refuses_blank_and_oversized_on_parse_and_deserialization() {
        assert_eq!(
            PauseReason::new("   "),
            Err(InvalidPauseReason(TrimmedLenViolation::Blank))
        );
        let over = "é".repeat(MAX_GOAL_PAUSE_REASON_CHARS + 1);
        assert_eq!(
            PauseReason::new(&over),
            Err(InvalidPauseReason(TrimmedLenViolation::TooLong {
                max: MAX_GOAL_PAUSE_REASON_CHARS,
                got: MAX_GOAL_PAUSE_REASON_CHARS + 1,
            }))
        );
        let at_cap = "é".repeat(MAX_GOAL_PAUSE_REASON_CHARS);
        let trimmed = PauseReason::new(format!("  {at_cap}  ")).expect("trimmed fits");
        assert_eq!(trimmed.as_str(), at_cap);

        for bad in [json!(""), json!("   "), json!(over)] {
            assert!(
                serde_json::from_value::<PauseReason>(bad.clone()).is_err(),
                "wire spring must refuse {bad}"
            );
        }
        let blank_reason = json!({
            "kind": "pause",
            "pending": "keep",
            "reason": "   ",
        });
        assert!(serde_json::from_value::<C>(blank_reason).is_err());

        // A pre-migration pause (`reason: None`) stays distinct from an explicit
        // caller string `"not recorded"` while displaying as `"not recorded"`.
        let unrecorded = C::Pause {
            pending: PendingWork::Keep,
            reason: None,
        };
        let literal = C::Pause {
            pending: PendingWork::Keep,
            reason: Some(PauseReason::new(UNRECORDED_PAUSE_REASON).expect("valid literal")),
        };
        assert_ne!(unrecorded, literal);
        assert_eq!(unrecorded.reason(), None);
        assert_eq!(
            unrecorded.pause_reason_display(),
            Some(UNRECORDED_PAUSE_REASON)
        );
        assert_eq!(
            literal.pause_reason_display(),
            Some(UNRECORDED_PAUSE_REASON)
        );
        assert_eq!(C::Set.pause_reason_display(), None);
    }

    #[test]
    fn prefixed_goal_references_are_refused_at_deserialization() {
        let payload = GoalChangeV1 {
            series: uuid::Uuid::from_u128(1),
            goal: id(3),
            prior: Some(id(2)),
            revision: 2,
            state: GoalState::Paused,
            change: C::DecomposeChild { parent: id(9) },
        };
        let valid = serde_json::to_value(payload).expect("serializes");
        for field in ["goal", "prior", "parent"] {
            for prefix in ["F", "A", "P", "G"] {
                let mut value = valid.clone();
                let reference = if field == "parent" {
                    &mut value["change"][field]
                } else {
                    &mut value[field]
                };
                *reference = json!(format!("{prefix}:{}", id(3).into_inner()));
                assert!(
                    serde_json::from_value::<GoalChangeV1>(value).is_err(),
                    "{field}: {prefix}"
                );
            }
        }
    }

    #[test]
    fn columns_rebuild_exactly_the_change_they_were_cut_from() {
        let pause = C::Pause {
            pending: PendingWork::Discard,
            reason: Some(PauseReason::new("blocked on review").expect("valid reason")),
        };
        let legacy_pause = C::Pause {
            pending: PendingWork::Keep,
            reason: None,
        };
        for change in [
            C::Set,
            C::Start,
            C::Release,
            C::DecomposeChild { parent: id(9) },
            pause,
            legacy_pause,
        ] {
            let (kind, parent, pending, reason) = (
                change.kind(),
                change.parent(),
                change.pending(),
                change.reason().map(|r| r.as_str().to_owned()),
            );
            assert_eq!(C::from_columns(kind, parent, pending, reason), Ok(change));
        }
        let keep = Some(PendingWork::Keep);
        let some_reason = || Some("blocked".to_owned());
        let bad = [
            (K::Start, None, keep, None),
            (K::Release, Some(id(1)), None, None),
            (K::Resume, None, keep, None),
            (K::Resume, None, None, some_reason()),
            (K::Set, Some(id(1)), None, None),
            (K::Pause, None, None, some_reason()),
            (K::Pause, Some(id(1)), keep, None),
            (K::Pause, None, keep, Some("   ".to_owned())),
            (K::DecomposeChild, None, None, None),
            (K::DecomposeChild, Some(id(1)), None, some_reason()),
        ];
        for (kind, parent, pending, reason) in bad {
            assert!(
                C::from_columns(kind, parent, pending, reason).is_err(),
                "{kind:?}"
            );
        }
        assert_eq!(
            C::from_columns(K::Pause, None, keep, None),
            Ok(C::Pause {
                pending: PendingWork::Keep,
                reason: None,
            })
        );
        assert_eq!(
            C::from_columns(K::Pause, None, keep, Some("  ".to_owned())),
            Err(GoalChangeColumnsError::InvalidReason {
                kind: K::Pause,
                error: InvalidPauseReason(TrimmedLenViolation::Blank),
            })
        );
    }

    /// `Proxiima.Goals.changeRecord`: every change a write records comes
    /// back whole from its four columns, and each combination no write
    /// stores is refused, never read as another change.
    #[test]
    fn a_revision_record_rebuilds_from_its_columns() {
        use super::{GoalNote, GoalRevisionChange as R, GoalRevisionColumnsError as E};
        let reason = PauseReason::new("waiting").unwrap();
        let note = GoalNote::new("shipped").unwrap();
        let writes = [
            (C::Set, None),
            (C::Modify, None),
            (C::DecomposeChild { parent: id(1) }, None),
            (C::Start, None),
            (C::Release, None),
            (
                C::Pause {
                    pending: PendingWork::Keep,
                    reason: Some(reason.clone()),
                },
                None,
            ),
            (C::Resume, None),
            (C::Abandon, None),
            (C::Abandon, Some(note.clone())),
            (C::Achieve, None),
            (C::Achieve, Some(note.clone())),
        ];
        for (change, note) in writes {
            let recorded = R::of_write(&change, note).unwrap();
            let columns = (
                recorded.kind(),
                recorded.pause().map(|(pending, _)| pending),
                recorded
                    .pause()
                    .map(|(_, reason)| reason.as_str().to_owned()),
                recorded.note().map(|note| note.as_str().to_owned()),
            );
            assert_eq!(recorded.kind(), Some(change.kind()));
            assert_eq!(
                R::from_columns(columns.0, columns.1, columns.2, columns.3),
                Ok(recorded)
            );
        }
        assert_eq!(R::from_columns(None, None, None, None), Ok(R::Unrecorded));
        assert_eq!(
            R::of_write(
                &C::Pause {
                    pending: PendingWork::Keep,
                    reason: None
                },
                None
            ),
            Err(E::MissingPause)
        );
        assert_eq!(
            R::of_write(&C::Modify, Some(note)),
            Err(E::UnexpectedNote { kind: K::Modify })
        );
        let text = |raw: &str| Some(raw.to_owned());
        let keep = Some(PendingWork::Keep);
        for (columns, refusal) in [
            ((None, None, text("waiting"), None), E::UnrecordedDetail),
            ((None, None, None, text("noted")), E::UnrecordedDetail),
            ((Some(K::Pause), keep, None, None), E::MissingPause),
            (
                (Some(K::Pause), None, text("waiting"), None),
                E::MissingPause,
            ),
            (
                (Some(K::Pause), keep, text("waiting"), text("noted")),
                E::UnexpectedNote { kind: K::Pause },
            ),
            (
                (Some(K::Resume), None, None, text("noted")),
                E::UnexpectedNote { kind: K::Resume },
            ),
            (
                (Some(K::Achieve), keep, None, None),
                E::UnexpectedPause { kind: K::Achieve },
            ),
            (
                (Some(K::Modify), None, text("waiting"), None),
                E::UnexpectedPause { kind: K::Modify },
            ),
        ] {
            assert_eq!(
                R::from_columns(columns.0, columns.1, columns.2, columns.3),
                Err(refusal)
            );
        }
        assert!(matches!(
            R::from_columns(Some(K::Abandon), None, None, text("  ")),
            Err(E::InvalidNote(_))
        ));
        assert!(matches!(
            R::from_columns(Some(K::Pause), keep, text(""), None),
            Err(E::InvalidReason(_))
        ));
    }
}
