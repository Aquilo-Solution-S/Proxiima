//! Shared storage-error → protocol-error mapping for engine verbs.
//!
//! Write verbs funnel storage failures through [`map_write_storage_error`]
//! so one taxonomy decides which failures are caller-fixable.

use crate::error::{ErrorCode, ProtocolError};
use crate::publication::PublicationError;
use crate::{RuleClass, StorageError, StorageRule};

/// Map a refused publication capture onto the public protocol surface.
///
/// `Proxiima.Publication.captureRefusal`.
#[must_use]
pub(crate) fn map_publication_error(err: &PublicationError) -> ProtocolError {
    match err {
        PublicationError::PayloadTooLarge { .. }
        | PublicationError::ExportFailed(_)
        | PublicationError::UntypedListenableWrite { .. } => {
            ProtocolError::invalid_argument("publication", err.to_string())
        }
        PublicationError::CapacityExhausted { .. } => {
            ProtocolError::capacity_exhausted(err.to_string())
        }
        PublicationError::SourceUnbound { .. } => ProtocolError::internal(err.to_string()),
    }
}

#[cfg(test)]
#[test]
fn capture_refusal_matches_ledger_vectors() {
    use crate::error::ErrorCode;
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../tests/ledger_vectors.json"))
            .expect("ledger vectors");
    let rows = vectors["Proxiima.Publication.captureRefusal"]
        .as_array()
        .expect("capture refusal table");
    assert_eq!(rows.len(), 5);
    for row in rows {
        let error = match row["in"][0].as_str().expect("capture failure") {
            "payloadTooLarge" => PublicationError::PayloadTooLarge { bytes: 2, max: 1 },
            "capacity" => PublicationError::CapacityExhausted { pending: 1, max: 1 },
            "exportFailed" => PublicationError::ExportFailed("test payload".into()),
            "sourceUnbound" => PublicationError::SourceUnbound {
                schema_id: "test".into(),
            },
            "untypedWrite" => PublicationError::UntypedListenableWrite {
                schema_id: "test".into(),
            },
            other => panic!("unknown capture failure {other}"),
        };
        let expected = match row["out"].as_str().expect("capture refusal") {
            "invalidArgument" => ErrorCode::InvalidArgument,
            "backpressure" => ErrorCode::CapacityExhausted,
            "internal" => ErrorCode::Internal,
            other => panic!("unknown capture refusal {other}"),
        };
        assert_eq!(map_publication_error(&error).code, expected);
    }
}

/// Map a write-verb storage failure onto the public protocol surface.
/// `field` labels the caller-fixable `ConstraintViolation`/`Conflict`
/// messages (`invalid_argument`); `not_found_message` names the missing
/// row without echoing storage internals.
/// [`map_write_storage_error`] for a Fact ingest: the field and the not-found message every Fact
/// write path answers with.
pub(in crate::engine) fn map_fact_ingest_error(err: StorageError) -> ProtocolError {
    map_write_storage_error(err, "fact", "fact ingest referenced row not found")
}

/// The typed refusal of a host's holder or space cap, when `err` is one. Every
/// path that commits a write answers it through here, so no commit path
/// flattens a cap into `Internal`.
pub(crate) fn cap_refusal(err: &StorageError) -> Option<ProtocolError> {
    let StorageError::Refused { rule, detail } = err else {
        return None;
    };
    let code = match rule {
        StorageRule::HolderCapMemories => ErrorCode::HolderCapMemories,
        StorageRule::HolderCapCitedBytes => ErrorCode::HolderCapCitedBytes,
        StorageRule::SpaceCapMemories => ErrorCode::SpaceCapMemories,
        _ => return None,
    };
    Some(ProtocolError::cap_reached(code, detail.clone()))
}

/// The refusal of a host's goal-head port, when `err` is one
/// (`Proxiima.Goals.headRefusalAnswer`). Paths that would otherwise flatten a
/// storage error to `Internal` answer through here.
pub(crate) fn goal_head_refusal(err: &StorageError) -> Option<ProtocolError> {
    let StorageError::Refused {
        rule: StorageRule::GoalHeadRefused,
        detail,
    } = err
    else {
        return None;
    };
    Some(ProtocolError::invalid_argument("goal", detail))
}

pub(crate) fn map_write_storage_error(
    err: StorageError,
    field: &str,
    not_found_message: &str,
) -> ProtocolError {
    match err {
        StorageError::NotFound => ProtocolError::not_found(not_found_message),
        StorageError::ScopeMissing { kind, id } => ProtocolError::scope_not_registered(&kind, id),
        StorageError::IdempotencyConflict {
            request_id,
            existing,
        } => ProtocolError::idempotency_conflict(request_id, existing),
        StorageError::HeadMoved { named, head } => ProtocolError::head_moved(named, head),
        StorageError::ReplayChanged(drift) => ProtocolError::replay_changed(drift),
        StorageError::ReplayStoredByEarlierRelease { .. } => {
            ProtocolError::invalid_argument("idempotency_key", err.to_string())
        }
        StorageError::ConstraintViolation(message) | StorageError::Conflict(message) => {
            ProtocolError::invalid_argument(field, message)
        }
        StorageError::GoalChildrenOpen { .. }
        | StorageError::GoalNotForgettable(_)
        | StorageError::BlobTooLarge { .. } => {
            ProtocolError::invalid_argument(field, err.to_string())
        }
        StorageError::Refused {
            rule:
                StorageRule::HolderCapMemories
                | StorageRule::HolderCapCitedBytes
                | StorageRule::SpaceCapMemories,
            ..
        } => cap_refusal(&err).expect("a cap rule maps to its code"),
        StorageError::Refused { rule, detail } => match rule.class() {
            RuleClass::Invalid | RuleClass::Conflict => {
                let field = if rule == StorageRule::ReadCommittedRequired {
                    "transaction_isolation"
                } else {
                    field
                };
                ProtocolError::invalid_argument(field, detail)
            }
            RuleClass::Forbidden => ProtocolError::forbidden(detail),
            RuleClass::Deployment => ProtocolError::internal(detail),
        },
        StorageError::Forbidden(message) => ProtocolError::forbidden(message),
        StorageError::UnreadableRead { memory } => ProtocolError::source_not_found(memory),
        StorageError::Suppressed(message) => ProtocolError::suppressed(message),
        StorageError::PublicationRefused(ref publication) => map_publication_error(publication),
        // A transient deadlock/serialization failure that outlived the
        // bounded storage retry surfaces as an internal (retry-later)
        // fault.
        StorageError::Retryable(message)
        | StorageError::Unavailable(message)
        | StorageError::RouteRevisionStale(message)
        | StorageError::Internal(message) => ProtocolError::internal(message),
        StorageError::SchemaResetRequired { details }
        | StorageError::MigrationRequired { details } => ProtocolError::internal(details),
        StorageError::InvalidStoredInterpretation { .. } => {
            ProtocolError::internal(err.to_string())
        }
        StorageError::MemoryIdCollision => ProtocolError::internal("memory UUID collision"),
    }
}

/// Read-path collapse: reads surface every storage failure as `Internal`
/// with the verb name as context (a read has no caller-fixable storage
/// failure class to distinguish).
pub(in crate::engine) fn internal_storage_error(
    context: &str,
    err: &StorageError,
) -> ProtocolError {
    ProtocolError::internal(format!("{context}: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;

    #[test]
    fn storage_errors_match_ledger_vectors() {
        #[derive(serde::Deserialize)]
        struct Vector {
            #[serde(rename = "in")]
            input: [String; 2],
            out: String,
        }

        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/ledger_vectors.json"))
                .expect("ledger vectors are valid JSON");
        let rows: Vec<Vector> = serde_json::from_value(
            vectors["Proxiima.DatabaseAuthority.storageErrorCategory"].clone(),
        )
        .expect("the ledger emits the storage error decision");

        assert_eq!(rows.len(), 4);
        for Vector {
            input: [verb, outcome],
            out,
        } in rows
        {
            let errors = match outcome.as_str() {
                "conflictOrConstraint" => vec![
                    StorageError::Conflict("conflict".into()),
                    StorageError::ConstraintViolation("constraint".into()),
                ],
                "exhaustedTransient" => vec![StorageError::Retryable("transient".into())],
                _ => panic!("unknown storage outcome {outcome}"),
            };
            let expected = match out.as_str() {
                "invalidArgument" => ErrorCode::InvalidArgument,
                "internal" => ErrorCode::Internal,
                _ => panic!("unknown protocol failure {out}"),
            };
            for error in errors {
                let actual = match verb.as_str() {
                    "read" => internal_storage_error("read", &error),
                    "write" => map_write_storage_error(error, "write", "missing"),
                    _ => panic!("unknown storage verb {verb}"),
                };
                assert_eq!(actual.code, expected, "{verb} {outcome}");
            }
        }
    }

    /// A host's `RequestBehavior` tells the caps apart from the `ToolError` a
    /// write returns, and none is an `Internal` fault.
    #[test]
    fn each_cap_reaches_the_tool_caller_as_its_own_code() {
        use crate::{ToolError, ToolErrorKind};
        for (rule, code) in [
            (StorageRule::HolderCapMemories, ErrorCode::HolderCapMemories),
            (
                StorageRule::HolderCapCitedBytes,
                ErrorCode::HolderCapCitedBytes,
            ),
            (StorageRule::SpaceCapMemories, ErrorCode::SpaceCapMemories),
        ] {
            let detail = "holder holds 3 live memories, over its cap of 2";
            let error = map_write_storage_error(
                StorageError::Refused {
                    rule,
                    detail: detail.into(),
                },
                "fact",
                "missing",
            );
            assert_eq!(error.code, code);
            assert_eq!(error.message, detail);
            let tool = ToolError::Protocol(error);
            assert_eq!(tool.kind(), ToolErrorKind::InvalidRequest);
            assert_eq!(tool.client_message(), tool.to_string());
        }
    }

    /// `Proxiima.Goals.no_head_refusal_is_internal`: a Goal write answers a
    /// port's refusal with the host's sentence on `goal`, through the write
    /// mapping and through the paths that would otherwise answer Internal.
    #[test]
    fn a_goal_head_refusal_is_never_an_internal_answer() {
        let reason = "the host keeps this series closed";
        let refusal = StorageError::Refused {
            rule: StorageRule::GoalHeadRefused,
            detail: reason.into(),
        };
        let expected = ProtocolError::invalid_argument("goal", reason);
        let written = map_write_storage_error(refusal.clone(), "goal", "missing");
        assert_eq!(
            (written.code, written.message.as_str()),
            (expected.code, expected.message.as_str())
        );
        let lifted = goal_head_refusal(&refusal).expect("the rule is a goal-head refusal");
        assert_eq!(
            (lifted.code, lifted.message.as_str()),
            (expected.code, expected.message.as_str())
        );
        assert_eq!(
            goal_head_refusal(&StorageError::Refused {
                rule: StorageRule::OwnerRemoved,
                detail: reason.into(),
            }),
            None
        );
        assert_eq!(
            goal_head_refusal(&StorageError::Internal(reason.into())),
            None
        );
    }
}
