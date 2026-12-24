//! Engine-wide error envelope per docs/protocol.md

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, serde::Serialize, serde::Deserialize)]
#[error("{code:?}: {message}")]
pub struct ProtocolError {
    pub code: ErrorCode,
    pub message: String,
    pub request_id: Option<String>,
    /// When `code` is [`ErrorCode::IdempotencyConflict`], the handle the
    /// key already names; when it is [`ErrorCode::HeadMoved`], the head of
    /// the series. Skipped when absent so older clients keep working.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub existing: Option<uuid::Uuid>,
    /// The memory a write named that its caller does not read, set only by
    /// [`Self::source_not_found`]. The catalog answers it as
    /// `ToolError::memory_not_found`; the message already names it, so the wire
    /// never carries it twice. Not serialized, so an error that round-trips through serde
    /// compares unequal to the original and converts as a plain `NotFound`.
    #[serde(skip)]
    unreadable_source: Option<crate::MemoryId>,
}

/// Subset of docs/protocol.md's `ErrorCode` exercised so far. Additional
/// variants land with the verbs that raise them.
///
/// Deliberately NOT `#[non_exhaustive]`. Transport adapters map every code
/// onto their own vocabulary — the REST surface's RFC 9457 status table
/// (docs/protocol.md) is the first — and that map is required to be
/// exhaustive with no wildcard arm, so adding a variant here is a compile
/// error until someone chooses its rendering. `#[non_exhaustive]` would
/// force exactly the wildcard that silently buckets a new code as an
/// internal server error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    AuthRequired,
    Forbidden,
    UnknownSchema,
    AlreadyIngested,
    IdempotencyConflict,
    /// A revision required the version it names to be the head of its series,
    /// and it is not (`Proxiima.Memory.revisionAction`).
    HeadMoved,
    NotFound,
    InvalidArgument,
    ToolNotRegistered,
    TriggerConflict,
    DuplicateTriggerInRequest,
    Suppressed,
    CapacityExhausted,
    /// The host's cap on the live memories of a person the write counts
    /// against refused it.
    HolderCapMemories,
    /// The host's cap on the bytes cited by the live memories of a person the
    /// write counts against refused it.
    HolderCapCitedBytes,
    /// The host's cap on the live memories of the space the write adds to
    /// refused it.
    SpaceCapMemories,
    Internal,
}

impl ErrorCode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AuthRequired => "auth_required",
            Self::Forbidden => "forbidden",
            Self::UnknownSchema => "unknown_schema",
            Self::AlreadyIngested => "already_ingested",
            Self::IdempotencyConflict => "idempotency_conflict",
            Self::HeadMoved => "head_moved",
            Self::NotFound => "not_found",
            Self::InvalidArgument => "invalid_argument",
            Self::ToolNotRegistered => "tool_not_registered",
            Self::TriggerConflict => "trigger_conflict",
            Self::DuplicateTriggerInRequest => "duplicate_trigger_in_request",
            Self::Suppressed => "suppressed",
            Self::CapacityExhausted => "capacity_exhausted",
            Self::HolderCapMemories => "holder_cap_memories",
            Self::HolderCapCitedBytes => "holder_cap_cited_bytes",
            Self::SpaceCapMemories => "space_cap_memories",
            Self::Internal => "internal",
        }
    }
}

impl ProtocolError {
    fn with(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            request_id: None,
            existing: None,
            unreadable_source: None,
        }
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::with(ErrorCode::Forbidden, message)
    }

    /// What the caller of a write whose key names other content can do. Every
    /// write that takes a key says this, and not every one takes `supersedes`.
    fn after_a_conflict(version: &str) -> String {
        format!(
            "resend it unchanged to replay, or use a new key for a new write and, where the \
             refused tool or item takes `supersedes`, name {version} there to revise it"
        )
    }

    /// A replay declared something other than the admission its request key
    /// names: the same key with other content, so an idempotency conflict.
    #[must_use]
    pub fn replay_changed(drift: crate::ReplayDrift) -> Self {
        use crate::ReplayDrift as Drift;
        let change = match drift {
            // Only a write without a key meets this one: what it says is its key.
            Drift::DerivedRefs => "this memory is already stored with other references; leave it \
                                   out, or change what it says"
                .to_owned(),
            Drift::FactRefs | Drift::DerivedIndexRows | Drift::DerivedExternalEdges => {
                Self::after_a_conflict("the version")
            }
        };
        Self::with(ErrorCode::IdempotencyConflict, format!("{drift}; {change}"))
    }

    pub fn unknown_schema(schema_id: impl AsRef<str>, version: u32) -> Self {
        Self::with(
            ErrorCode::UnknownSchema,
            format!("schema not registered: {} v{}", schema_id.as_ref(), version),
        )
    }

    pub fn idempotency_conflict(
        key: impl AsRef<str>,
        existing: impl Into<Option<uuid::Uuid>>,
    ) -> Self {
        let key = key.as_ref();
        let existing = existing.into();
        let (named, version) = match existing {
            Some(handle) => (handle.to_string(), handle.to_string()),
            None => ("a write".to_owned(), "the version".to_owned()),
        };
        let message = format!(
            "idempotency_key {key} already names {named} with other content; {}",
            Self::after_a_conflict(&version)
        );
        Self {
            existing,
            ..Self::with(ErrorCode::IdempotencyConflict, message)
        }
    }

    /// A revision required `named` to be the head of its series, and `head` is.
    #[must_use]
    pub fn head_moved(named: crate::MemoryId, head: crate::MemoryId) -> Self {
        let (named, head) = (named.into_inner(), head.into_inner());
        Self {
            existing: Some(head),
            ..Self::with(
                ErrorCode::HeadMoved,
                format!(
                    "version {named} is not the head of its series, {head} is; nothing was written; read {head} before you revise it"
                ),
            )
        }
    }

    /// A write named a spiice-owned lifecycle scope whose registry row is
    /// absent for this owner (docs/build-a-spiice.md). `NotFound`
    /// rather than a code of its own: the caller named a row that is not
    /// there, which is what `NotFound` means, and `ErrorCode` is
    /// deliberately exhaustive at every transport, so a new variant would
    /// cost a rendering decision this refusal does not need.
    pub fn scope_not_registered(kind: impl AsRef<str>, id: uuid::Uuid) -> Self {
        Self::with(
            ErrorCode::NotFound,
            format!("scope not registered: {}:{id}", kind.as_ref()),
        )
    }

    /// A write named `memory` as a source, and its caller does not read it: absent, erased,
    /// forgotten and unreadable alike (`Proxiima.Edges.refusal_discloses_no_existence`).
    #[must_use]
    pub fn source_not_found(memory: crate::MemoryId) -> Self {
        Self {
            unreadable_source: Some(memory),
            ..Self::with(
                ErrorCode::NotFound,
                format!("memory {} not found", memory.into_inner()),
            )
        }
    }

    /// The memory [`Self::source_not_found`] refused.
    #[must_use]
    pub const fn unreadable_source(&self) -> Option<crate::MemoryId> {
        self.unreadable_source
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::with(ErrorCode::NotFound, message)
    }

    /// A legal write refused because a bounded backlog is full: retry
    /// later, not a fault in the request and not an incident.
    pub fn capacity_exhausted(message: impl Into<String>) -> Self {
        Self::with(ErrorCode::CapacityExhausted, message)
    }

    /// A host's cap on a holder or a space the write counts against refused
    /// it: `code` says which cap. The request is legal and the holdings forbid
    /// it, so the holder, the space's members or the host must act before the
    /// same write can succeed.
    #[must_use]
    pub fn cap_reached(code: ErrorCode, message: impl Into<String>) -> Self {
        debug_assert!(matches!(
            code,
            ErrorCode::HolderCapMemories
                | ErrorCode::HolderCapCitedBytes
                | ErrorCode::SpaceCapMemories
        ));
        Self::with(code, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::with(ErrorCode::Internal, message)
    }

    pub fn invalid_argument(field: impl AsRef<str>, reason: impl AsRef<str>) -> Self {
        Self::with(
            ErrorCode::InvalidArgument,
            format!("invalid argument {}: {}", field.as_ref(), reason.as_ref()),
        )
    }

    pub fn tool_not_registered(tool_id: impl AsRef<str>) -> Self {
        Self::with(
            ErrorCode::ToolNotRegistered,
            format!("tool not registered: {}", tool_id.as_ref()),
        )
    }

    pub fn suppressed(message: impl Into<String>) -> Self {
        Self::with(ErrorCode::Suppressed, message)
    }

    pub fn trigger_conflict(trigger_kind: impl AsRef<str>, trigger_id: impl AsRef<str>) -> Self {
        Self::with(
            ErrorCode::TriggerConflict,
            format!(
                "trigger conflict: {} {}",
                trigger_kind.as_ref(),
                trigger_id.as_ref()
            ),
        )
    }

    pub fn duplicate_trigger_in_request(
        trigger_kind: impl AsRef<str>,
        trigger_id: impl AsRef<str>,
    ) -> Self {
        Self::with(
            ErrorCode::DuplicateTriggerInRequest,
            format!(
                "duplicate trigger in request: {} {}",
                trigger_kind.as_ref(),
                trigger_id.as_ref()
            ),
        )
    }
}
