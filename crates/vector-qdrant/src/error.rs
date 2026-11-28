use proxiima_core::StorageError;
use qdrant_client::QdrantError;

/// A Qdrant index configuration that cannot be used. Its text is fixed per
/// rule broken and never holds the API key or the endpoint URL.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct QdrantConfigError(pub(crate) String);

/// A failed Qdrant call as the store sees it: unavailable, naming the
/// operation and the gRPC code or the kind of client failure.
///
/// No text from the server or the client travels in it: a status message
/// or a transport error may echo request headers, the API key or the
/// endpoint URL.
pub(crate) fn unavailable(operation: &str, error: &QdrantError) -> StorageError {
    let detail = match error {
        QdrantError::ResponseError { status }
        | QdrantError::ResourceExhaustedError { status, .. } => {
            return StorageError::Unavailable(format!(
                "qdrant {operation}: gRPC {:?}",
                status.code()
            ));
        }
        QdrantError::ConversionError(_) => "conversion failed",
        QdrantError::InvalidUri(_) => "invalid endpoint",
        QdrantError::NoSnapshotFound(_) => "no snapshot",
        QdrantError::Io(_) => "I/O failed",
        // Variants behind client features this crate does not enable.
        #[allow(unreachable_patterns)]
        _ => "client failed",
    };
    StorageError::Unavailable(format!("qdrant {operation}: {detail}"))
}

/// Whether Qdrant answered that the collection is not there.
pub(crate) fn is_not_found(error: &QdrantError) -> bool {
    matches!(error, QdrantError::ResponseError { status } if status.code() == tonic::Code::NotFound)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MARKER: &str = "synthetic-secret-marker";

    fn text(error: &StorageError) -> String {
        match error {
            StorageError::Unavailable(text) => text.clone(),
            other => panic!("a Qdrant failure is unavailability, got {other:?}"),
        }
    }

    #[test]
    fn a_response_error_names_the_code_only() {
        let mut status = tonic::Status::new(tonic::Code::NotFound, format!("echo {MARKER}"));
        status
            .metadata_mut()
            .insert("api-key", MARKER.parse().unwrap());
        let error = QdrantError::ResponseError { status };
        assert!(is_not_found(&error));
        let shown = unavailable("nearest", &error);
        assert_eq!(text(&shown), "qdrant nearest: gRPC NotFound");
        assert!(!format!("{shown:?}").contains(MARKER));
    }

    #[test]
    fn no_client_error_text_reaches_the_store() {
        let exhausted = QdrantError::ResourceExhaustedError {
            status: tonic::Status::new(tonic::Code::ResourceExhausted, MARKER),
            retry_after_seconds: 1,
        };
        let io = QdrantError::Io(std::io::Error::other(format!("connect {MARKER}")));
        let conversion = QdrantError::ConversionError(MARKER.into());
        let snapshot = QdrantError::NoSnapshotFound(MARKER.into());
        for (error, expected) in [
            (exhausted, "qdrant put: gRPC ResourceExhausted"),
            (io, "qdrant put: I/O failed"),
            (conversion, "qdrant put: conversion failed"),
            (snapshot, "qdrant put: no snapshot"),
        ] {
            let shown = unavailable("put", &error);
            assert_eq!(text(&shown), expected);
            assert!(!format!("{shown:?}").contains(MARKER));
        }
    }

    #[test]
    fn only_a_not_found_status_means_a_missing_collection() {
        let error = QdrantError::ResponseError {
            status: tonic::Status::new(tonic::Code::Unavailable, "down"),
        };
        assert!(!is_not_found(&error));
        assert!(!is_not_found(&QdrantError::ConversionError("x".into())));
    }
}
