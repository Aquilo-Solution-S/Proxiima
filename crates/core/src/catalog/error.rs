use std::borrow::Cow;

use crate::ToolError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolErrorKind {
    InvalidInput,
    /// Well-formed reference to a missing (or invisible) entity.
    NotFound,
    InvalidRequest,
    /// Declared backpressure: the request was well-formed and legal, the
    /// deployment is momentarily unable to accept it, and the caller should
    /// slow down and retry. Its own kind so a client's retry and alerting
    /// policy can tell "the outbox is full" from "the substrate is broken";
    /// [`Self::Internal`] would page an operator for a queue depth.
    ///
    /// NOT the class of [`ToolError::Unavailable`], which is a
    /// PERMANENT missing-capability precondition (no embedding client is
    /// configured) that retrying will never resolve — that stays
    /// [`Self::InvalidRequest`].
    CapacityExhausted,
    /// Another store did not answer. Retryable, like
    /// [`Self::CapacityExhausted`], and never "not found": the memory may
    /// well exist. NOT the class of [`ToolError::Unavailable`], which is
    /// permanent.
    StoreUnavailable,
    Internal,
}

impl From<crate::error::ProtocolError> for ToolError {
    /// The one conversion of an engine refusal: a source the engine refused is answered as every
    /// memory the caller does not read is, local or of another store
    /// (`Proxiima.Edges.refusal_discloses_no_existence`).
    fn from(err: crate::error::ProtocolError) -> Self {
        match err.unreadable_source() {
            Some(memory) => Self::memory_not_found(memory.into_inner()),
            None => Self::Protocol(err),
        }
    }
}

impl ToolError {
    /// The one answer for a memory the caller does not read: a memory that does not exist and one
    /// the caller may not see are indistinguishable.
    #[must_use]
    pub fn memory_not_found(memory: impl std::fmt::Display) -> Self {
        Self::NotFound(format!("memory {memory} not found"))
    }

    #[must_use]
    pub fn kind(&self) -> ToolErrorKind {
        match self {
            Self::InvalidInput(_) | Self::InputNotAdmitted => ToolErrorKind::InvalidInput,
            Self::NotFound(_) => ToolErrorKind::NotFound,
            Self::NotAuthorized(_)
            | Self::LayeringViolation(_)
            | Self::Unavailable(_)
            | Self::SpacesUnsearched { .. }
            | Self::Failure(_) => ToolErrorKind::InvalidRequest,
            Self::Protocol(e) => match e.code {
                crate::error::ErrorCode::InvalidArgument => ToolErrorKind::InvalidInput,
                crate::error::ErrorCode::NotFound => ToolErrorKind::NotFound,
                crate::error::ErrorCode::Internal => ToolErrorKind::Internal,
                crate::error::ErrorCode::CapacityExhausted => ToolErrorKind::CapacityExhausted,
                crate::error::ErrorCode::AuthRequired
                | crate::error::ErrorCode::Forbidden
                | crate::error::ErrorCode::UnknownSchema
                | crate::error::ErrorCode::AlreadyIngested
                | crate::error::ErrorCode::IdempotencyConflict
                | crate::error::ErrorCode::HeadMoved
                | crate::error::ErrorCode::ToolNotRegistered
                | crate::error::ErrorCode::TriggerConflict
                | crate::error::ErrorCode::DuplicateTriggerInRequest
                | crate::error::ErrorCode::HolderCapMemories
                | crate::error::ErrorCode::HolderCapCitedBytes
                | crate::error::ErrorCode::SpaceCapMemories
                | crate::error::ErrorCode::Suppressed => ToolErrorKind::InvalidRequest,
            },
            Self::Storage(storage) => match storage {
                crate::StorageError::ConstraintViolation(_)
                | crate::StorageError::BlobTooLarge { .. }
                | crate::StorageError::GoalChildrenOpen { .. }
                | crate::StorageError::GoalNotForgettable(_)
                | crate::StorageError::ReplayStoredByEarlierRelease { .. } => {
                    ToolErrorKind::InvalidInput
                }
                crate::StorageError::Refused { rule, .. } => match rule.class() {
                    crate::RuleClass::Invalid => ToolErrorKind::InvalidInput,
                    crate::RuleClass::Conflict | crate::RuleClass::Forbidden => {
                        ToolErrorKind::InvalidRequest
                    }
                    crate::RuleClass::Deployment => ToolErrorKind::Internal,
                },
                crate::StorageError::NotFound | crate::StorageError::ScopeMissing { .. } => {
                    ToolErrorKind::NotFound
                }
                crate::StorageError::Forbidden(_)
                | crate::StorageError::UnreadableRead { .. }
                | crate::StorageError::Conflict(_)
                | crate::StorageError::Suppressed(_)
                | crate::StorageError::IdempotencyConflict { .. }
                | crate::StorageError::HeadMoved { .. }
                | crate::StorageError::ReplayChanged(_) => ToolErrorKind::InvalidRequest,
                // A refused publication capture keeps the split the write
                // path already draws: an oversized or unexportable payload
                // and a listenable write on the receipt-only route are the
                // caller's (or the spiice author's) to fix; an unbound
                // source and an exhausted outbox are the deployment's.
                crate::StorageError::PublicationRefused(publication) => match publication {
                    crate::publication::PublicationError::PayloadTooLarge { .. }
                    | crate::publication::PublicationError::ExportFailed(_)
                    | crate::publication::PublicationError::UntypedListenableWrite { .. } => {
                        ToolErrorKind::InvalidInput
                    }
                    crate::publication::PublicationError::SourceUnbound { .. } => {
                        ToolErrorKind::Internal
                    }
                    // Backpressure, not a fault: the write was legal and the
                    // publisher is behind. A caller told "internal server
                    // error" learns nothing and retries immediately.
                    crate::publication::PublicationError::CapacityExhausted { .. } => {
                        ToolErrorKind::CapacityExhausted
                    }
                },
                crate::StorageError::Retryable(_)
                | crate::StorageError::Unavailable(_)
                | crate::StorageError::RouteRevisionStale(_)
                | crate::StorageError::Internal(_)
                | crate::StorageError::InvalidStoredInterpretation { .. }
                | crate::StorageError::MemoryIdCollision
                | crate::StorageError::SchemaResetRequired { .. }
                | crate::StorageError::MigrationRequired { .. } => ToolErrorKind::Internal,
            },
            Self::StoreUnavailable { .. } => ToolErrorKind::StoreUnavailable,
            Self::Other(_) => ToolErrorKind::Internal,
        }
    }

    /// The conflict with another version this error is, `idempotency_conflict`
    /// or `head_moved`, in the engine's words. A tool that passes the
    /// storage's own error on raises the same conflict as one that goes
    /// through the engine.
    #[must_use]
    pub fn version_conflict(&self) -> Option<Cow<'_, crate::error::ProtocolError>> {
        use crate::StorageError;
        use crate::error::{ErrorCode, ProtocolError};
        match self {
            Self::Protocol(err)
                if matches!(
                    err.code,
                    ErrorCode::IdempotencyConflict | ErrorCode::HeadMoved
                ) =>
            {
                Some(Cow::Borrowed(err))
            }
            Self::Storage(StorageError::IdempotencyConflict {
                request_id,
                existing,
            }) => Some(Cow::Owned(ProtocolError::idempotency_conflict(
                request_id, *existing,
            ))),
            Self::Storage(StorageError::HeadMoved { named, head }) => {
                Some(Cow::Owned(ProtocolError::head_moved(*named, *head)))
            }
            Self::Storage(StorageError::ReplayChanged(drift)) => {
                Some(Cow::Owned(ProtocolError::replay_changed(*drift)))
            }
            _ => None,
        }
    }

    /// All that a caller hears of a fault of the server; its log has the rest.
    /// Most are over by the next call, as a database connection that was just
    /// lost is, and a small model gives its whole task up unless it is told to
    /// call again. A write may have been stored before its answer was lost, and
    /// only its `idempotency_key` keeps a repeat from storing it twice.
    pub const INTERNAL_FAULT: &str = "internal server error. Make the same call once more; \
         for a write without an `idempotency_key`, first look whether it was stored.";

    #[must_use]
    pub fn client_message(&self) -> String {
        if let Self::NotAuthorized(name) = self {
            return format!("tool {name} not authorized for this MCP token");
        }
        match self.kind() {
            ToolErrorKind::InvalidInput
            | ToolErrorKind::NotFound
            | ToolErrorKind::InvalidRequest
            // Verbatim: the message carries the backlog depth and the
            // configured bound, which is exactly what a caller needs to
            // decide how long to wait.
            | ToolErrorKind::CapacityExhausted
            // Verbatim: names the store number and nothing from the port.
            | ToolErrorKind::StoreUnavailable => self.to_string(),
            ToolErrorKind::Internal => Self::INTERNAL_FAULT.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ToolError, ToolErrorKind};

    /// The engine's refused source reaches the client as every unreadable memory does: the
    /// conversion, not the engine's own rendering, decides the text.
    #[test]
    fn a_refused_source_converts_to_memory_not_found() {
        let memory = crate::MemoryId::new(uuid::Uuid::from_u128(0x0828));
        let converted = ToolError::from(crate::error::ProtocolError::source_not_found(memory));
        let answer = ToolError::memory_not_found(memory.into_inner());
        assert_eq!(converted.kind(), ToolErrorKind::NotFound);
        assert_eq!(converted.kind(), answer.kind());
        assert_eq!(converted.client_message(), answer.client_message());
        assert_eq!(
            converted.client_message(),
            "memory 00000000-0000-0000-0000-000000000828 not found"
        );
    }

    #[test]
    fn unavailable_message_reaches_caller_verbatim() {
        let err = ToolError::Unavailable(
            "semantic search unavailable: no embedding client is configured for this host".into(),
        );
        // Precondition faults classify as a well-formed-but-illegal request,
        // NOT an internal fault (which would redact the message).
        assert_eq!(err.kind(), ToolErrorKind::InvalidRequest);
        assert_eq!(
            err.client_message(),
            "semantic search unavailable: no embedding client is configured for this host"
        );
        assert_ne!(err.client_message(), ToolError::INTERNAL_FAULT);
    }

    /// The other four refusals keep the classes they already had, so the
    /// new kind is one condition rather than a bucket.
    #[test]
    fn the_other_publication_refusals_keep_their_classes() {
        use crate::publication::PublicationError;

        for (refusal, expected) in [
            (
                PublicationError::PayloadTooLarge { bytes: 9, max: 8 },
                ToolErrorKind::InvalidInput,
            ),
            (
                PublicationError::ExportFailed("nope".into()),
                ToolErrorKind::InvalidInput,
            ),
            (
                PublicationError::UntypedListenableWrite {
                    schema_id: "x/y-v1".into(),
                },
                ToolErrorKind::InvalidInput,
            ),
            (
                PublicationError::SourceUnbound {
                    schema_id: "x/y-v1".into(),
                },
                ToolErrorKind::Internal,
            ),
        ] {
            let err = ToolError::Storage(crate::StorageError::PublicationRefused(refusal));
            assert_eq!(err.kind(), expected, "for {err}");
        }
    }

    /// Another store that did not answer is its own retryable kind,
    /// distinct from `NotFound` (an answer) and `Unavailable` (permanent).
    #[test]
    fn an_unanswered_store_is_store_unavailable_and_verbatim() {
        let err = ToolError::StoreUnavailable { store: 7 };
        assert_eq!(err.kind(), ToolErrorKind::StoreUnavailable);
        assert_eq!(err.client_message(), "store 7 unavailable");
    }

    #[test]
    fn not_found_and_unavailable_reach_the_caller_verbatim() {
        let not_found = ToolError::NotFound("repo not found".into());
        assert_eq!(not_found.kind(), ToolErrorKind::NotFound);
        assert_eq!(not_found.client_message(), "repo not found");

        let unavailable = ToolError::Unavailable("semantic search unavailable".into());
        assert_eq!(unavailable.kind(), ToolErrorKind::InvalidRequest);
        assert_eq!(unavailable.client_message(), "semantic search unavailable");
        assert_ne!(unavailable.client_message(), ToolError::INTERNAL_FAULT);
    }
}
