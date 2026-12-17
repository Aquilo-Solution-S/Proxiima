//! Upload completion through the optional host-wired blob port.

use super::Engine;
use super::errors::{map_fact_ingest_error, map_write_storage_error};
use crate::authz::EngineAuthority;
use crate::citations::{UPLOADED_BLOB_SCHEMA_ID, UploadedBlobPayload};
use crate::error::ProtocolError;
use crate::storage_ports::{
    CitedBlobService, CitedBlobStaged, CitedBlobUploadCompleted, ReuseProposal,
};
use crate::verbs::fact_ingest::{
    AuthorizedCitation, AuthorizedFactWrite, FactWriteCommand, InlineCitedObjectDraft,
    UploadSettlement,
};
use crate::{
    CitedObjectPayload, FactIngestOutcome, OwnerId, SchemaId, SchemaVersion, SidecarPayload,
    StorageError, StorageRule, UploadV1,
};

/// Provenance of every upload Fact. Constant, not per-call: the source is
/// the upload lane itself, and the identity of the individual file lives in
/// the receipt key (see [`UploadV1::receipt_key`]). A per-call source id
/// would make every completion a distinct receipt and defeat replay.
const UPLOAD_SOURCE_ID: &str = "core/upload";

/// Immutable metadata a caller may use to validate the bytes staged for one
/// upload before core authorizes or persists the upload Fact.
///
/// The fields stay private so the frozen values cannot be mutated after
/// construction. The type carries no storage locator, upload status, or
/// completion claim; it is deliberately not serializable because this is an
/// in-process assertion to compare, not a backend witness or wire argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadCompletionExpectation {
    content_hash: [u8; 32],
    byte_len: u64,
    mime: String,
    filename: String,
}

impl UploadCompletionExpectation {
    /// Freeze the metadata the caller computed before uploading the bytes.
    /// MIME and filename use the same surrounding-whitespace
    /// canonicalization as upload preparation; case and interior whitespace
    /// remain part of the immutable expectation.
    #[must_use]
    pub fn new(
        content_hash: [u8; 32],
        byte_len: u64,
        mime: impl Into<String>,
        filename: impl Into<String>,
    ) -> Self {
        Self {
            content_hash,
            byte_len,
            mime: mime.into().trim().to_owned(),
            filename: filename.into().trim().to_owned(),
        }
    }

    #[must_use]
    pub const fn content_hash(&self) -> &[u8; 32] {
        &self.content_hash
    }

    #[must_use]
    pub const fn byte_len(&self) -> u64 {
        self.byte_len
    }

    #[must_use]
    pub fn mime(&self) -> &str {
        &self.mime
    }

    #[must_use]
    pub fn filename(&self) -> &str {
        &self.filename
    }
}

/// A finished upload: the stored artefact, and the Fact that records it.
/// Both were written together, so neither exists without the other.
#[derive(Debug, Clone)]
pub struct UploadCompleted {
    /// The artefact as the corpus now holds it.
    pub blob: CitedBlobUploadCompleted,
    /// The `core/upload-v1` Fact citing that artefact.
    pub fact: FactIngestOutcome,
}

impl Engine {
    /// Complete a pending upload and record it as a `core/upload-v1` Fact
    /// citing the stored artefact.
    ///
    /// `extensions` are extra typed sidecar rows a spiice wants against
    /// this Fact — extra columns on an event the substrate defines. They
    /// land in the Fact's own transaction or not at all; pass `&[]` for
    /// none. A spiice may only ADD rows against schemas it has registered,
    /// and cannot alter the Fact itself.
    ///
    /// # What is atomic
    ///
    /// The cited object (its `proxiima_core.blob` row), the Fact that cites
    /// it, its receipt, its embedding job, every extension row, and the completed
    /// upload row are one transaction. Nothing a reader can observe
    /// survives a failure partway: an artefact with no recorded arrival is
    /// not a state this verb can leave behind.
    ///
    /// Object-store I/O stays outside the corpus transaction. Staging performs
    /// one bounded object read, records the
    /// transfer's canonical locator and SHA-256 audit digest, carries the
    /// BLAKE3 content address forward, and best-effort retires the redundant
    /// pending copy — no transaction may be held open across that. The corpus
    /// transaction also settles the upload row; pending-key cleanup after
    /// commit is best effort, bounded by the bucket lifecycle.
    ///
    /// # Idempotency
    ///
    /// Safe to call again with the same `upload_id`. Staging derives its
    /// canonical key from that `upload_id`, so a repeat verifies and reads
    /// exactly the same immutable object; the Fact replays on its receipt and
    /// returns the same `memory_id` and cited object even after `expires_at`.
    ///
    /// # Errors
    ///
    /// Returns the blob store's failures mapped like any write (a missing,
    /// expired, aborted, or length-mismatched upload is `InvalidArgument`;
    /// an upload aborted or expired after it was staged is refused in the
    /// Fact transaction as a storage `Conflict`, also `InvalidArgument`, and
    /// nothing is written — an upload has one outcome);
    /// `Forbidden` when `authz` resolves no single writable owner;
    /// `InvalidArgument` when the Fact write is rejected; and `Internal`
    /// when the resolved write owner is not the owner the artefact was
    /// stored under.
    pub async fn complete_upload_as_fact<A>(
        &self,
        blobs: &CitedBlobService,
        authority: &A,
        owner: OwnerId,
        upload_id: &str,
        extensions: &[SidecarPayload],
    ) -> Result<UploadCompleted, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        self.complete_upload_as_fact_inner(blobs, authority, owner, upload_id, extensions, None)
            .await
    }

    /// Complete a pending upload after checking caller-supplied immutable
    /// metadata against the bytes staged by the blob service.
    ///
    /// The expectation-bearing path stages exactly once. A mismatch returns
    /// before citation authorization or persistence; staging records the
    /// canonical locator and SHA-256 audit digest, carries the BLAKE3 content
    /// address forward but writes no corpus rows, and retires
    /// the pending transfer copy. A corrected expectation can retry against
    /// those canonical bytes. Replacing the bytes requires abort plus a new
    /// prepare.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArgument` naming the first mismatched metadata field,
    /// or the same completion errors as [`Self::complete_upload_as_fact`].
    pub async fn complete_upload_as_fact_with_expectation<A>(
        &self,
        blobs: &CitedBlobService,
        authority: &A,
        owner: OwnerId,
        upload_id: &str,
        extensions: &[SidecarPayload],
        expectation: &UploadCompletionExpectation,
    ) -> Result<UploadCompleted, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        self.complete_upload_as_fact_inner(
            blobs,
            authority,
            owner,
            upload_id,
            extensions,
            Some(expectation),
        )
        .await
    }

    async fn complete_upload_as_fact_inner<A>(
        &self,
        blobs: &CitedBlobService,
        authority: &A,
        owner: OwnerId,
        upload_id: &str,
        extensions: &[SidecarPayload],
        expectation: Option<&UploadCompletionExpectation>,
    ) -> Result<UploadCompleted, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        let _operation = self.operation_authority(authority)?;
        // `Proxiima.Citations.uploadPublicationOrder`.
        let staged = blobs
            .stage_upload(authority, owner, upload_id)
            .await
            .map_err(|err| map_write_storage_error(err, "upload_id", "upload not found"))?;

        if let Some(expectation) = expectation {
            validate_staged_payload(expectation, &staged.payload)?;
        }

        self.persist_staged_upload_as_fact(blobs, authority, owner, upload_id, extensions, staged)
            .await
    }

    /// Persist the cited object, upload Fact, and completed upload row in one
    /// corpus transaction. Only best-effort pending-key cleanup follows commit.
    async fn persist_staged_upload_as_fact<A>(
        &self,
        blobs: &CitedBlobService,
        authority: &A,
        owner: OwnerId,
        upload_id: &str,
        extensions: &[SidecarPayload],
        staged: CitedBlobStaged,
    ) -> Result<UploadCompleted, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        let content_hash = hex::encode(staged.payload.content_hash);
        let payload = UploadV1 {
            filename: staged.payload.filename.clone(),
            mime: staged.payload.mime.clone(),
            byte_len: staged.payload.byte_len,
            content_hash: content_hash.clone(),
        };
        let draft = FactWriteCommand::from_payload(UPLOAD_SOURCE_ID, &payload)
            .with_lexical_language(Some(UploadV1::LEXICAL_LANGUAGE.to_owned()));
        let sidecars: Vec<SidecarPayload> = std::iter::once(SidecarPayload::fact(payload))
            .chain(extensions.iter().cloned())
            .collect();

        let cited_object = InlineCitedObjectDraft {
            schema_id: SchemaId::new(UPLOADED_BLOB_SCHEMA_ID.to_string()),
            schema_version: SchemaVersion::new(UploadedBlobPayload::SCHEMA_VERSION),
            payload_bytes: serde_json::to_vec(&staged.payload).map_err(|err| {
                ProtocolError::internal(format!("serialize staged blob payload: {err}"))
            })?,
        };
        let (core, object) = self
            .authorize_inline_cited_fact(authority, draft, cited_object, &sidecars)
            .await?;

        let resolved = *core.permit().owner();
        if resolved != owner {
            return Err(ProtocolError::internal(format!(
                "upload was staged under {owner:?} but the Fact write resolved to {resolved:?}; \
                 refusing to record an upload against an owner that does not hold the artefact",
            )));
        }

        let upload_id = uuid::Uuid::parse_str(upload_id).map_err(|err| {
            ProtocolError::invalid_argument("upload_id", format!("invalid upload id: {err}"))
        })?;
        let mut authorized = AuthorizedFactWrite::new(
            core,
            AuthorizedCitation::Inline {
                object: Box::new(object),
                upload_completion: Some(UploadSettlement::new(upload_id, staged.reuse.clone())),
            },
        );
        let fact = self
            .ingest_settling_upload(blobs, authority, owner, upload_id, &mut authorized)
            .await?;

        // Present on every citation-bearing write, including a replay,
        // where it is read back from the Fact that already exists.
        let cited_object_id = fact.cited_object_id.ok_or_else(|| {
            ProtocolError::internal(
                "upload Fact was written with a citation but storage reported no cited object",
            )
        })?;

        // Retry pending-key cleanup after the corpus commit.
        if let Err(error) = blobs
            .finish_upload(authority, owner, &upload_id.to_string(), cited_object_id)
            .await
        {
            tracing::warn!(%upload_id, %error, "leaving upload cleanup to the bucket lifecycle");
        }

        let blob = CitedBlobUploadCompleted {
            cited_object_id: cited_object_id.to_string(),
            schema: UPLOADED_BLOB_SCHEMA_ID.to_string(),
            content_hash,
            sha256: hex::encode(staged.payload.sha256),
            byte_len: staged.payload.byte_len,
            mime: staged.payload.mime,
            filename: staged.payload.filename,
            // "You added nothing new." True when this owner's upload of
            // these bytes was already recorded, and when the upload id
            // itself had already been completed.
            idempotent_replay: fact.idempotent_replay || staged.already_completed.is_some(),
        };
        Ok(UploadCompleted { blob, fact })
    }
}

impl Engine {
    /// Write the upload Fact, completing its upload in the same transaction.
    /// When the completion finds the reuse proposal stale under its locks, it
    /// wrote nothing; the object store proposes again from the rows and the
    /// same command is retried, a bounded number of times
    /// (`Proxiima.Citations.settleProposal`,
    /// `Proxiima.Citations.reuseRefreshMax`). After the last refresh the
    /// completion keeps its own object, which settles
    /// (`Proxiima.Citations.keeping_the_own_object_never_refreshes`): an
    /// extra copy of the bytes, never a failed upload.
    async fn ingest_settling_upload<A>(
        &self,
        blobs: &CitedBlobService,
        authority: &A,
        owner: OwnerId,
        upload_id: uuid::Uuid,
        authorized: &mut AuthorizedFactWrite,
    ) -> Result<FactIngestOutcome, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        let mut refreshes = 0;
        loop {
            match self.ingest_authorized_fact_in_storage(authorized).await? {
                Ok(fact) => return Ok(fact),
                Err(StorageError::Refused {
                    rule: StorageRule::ReuseProposalStale,
                    detail,
                }) => {
                    let reuse = match refreshes.cmp(&REUSE_REFRESH_MAX) {
                        std::cmp::Ordering::Less => blobs
                            .propose_reuse(authority, owner, &upload_id.to_string())
                            .await
                            .map_err(|err| {
                                map_write_storage_error(err, "upload_id", "upload not found")
                            })?,
                        std::cmp::Ordering::Equal => ReuseProposal::KeepOwn,
                        // A kept own object settles; the ledger proves it.
                        std::cmp::Ordering::Greater => {
                            return Err(map_fact_ingest_error(StorageError::Internal(format!(
                                "a completion that kept its own object was refused: {detail}"
                            ))));
                        }
                    };
                    refreshes += 1;
                    authorized.refresh_upload_proposal(reuse);
                }
                Err(other) => return Err(map_fact_ingest_error(other)),
            }
        }
    }
}

/// How many times one completion proposes again after finding its proposal
/// stale.
const REUSE_REFRESH_MAX: u32 = crate::ledger!(Proxiima.Citations.reuseRefreshMax);

fn validate_staged_payload(
    expectation: &UploadCompletionExpectation,
    staged: &crate::citations::UploadedBlobPayload,
) -> Result<(), ProtocolError> {
    // `Proxiima.Citations.expectationOrder`.
    if staged.content_hash != *expectation.content_hash() {
        return Err(ProtocolError::invalid_argument(
            "content_hash",
            "staged upload does not match expected BLAKE3 content hash",
        ));
    }
    if staged.byte_len != expectation.byte_len() {
        return Err(ProtocolError::invalid_argument(
            "byte_len",
            "staged upload does not match expected byte length",
        ));
    }
    if staged.mime != expectation.mime() {
        return Err(ProtocolError::invalid_argument(
            "mime",
            "staged upload does not match expected MIME",
        ));
    }
    if staged.filename != expectation.filename() {
        return Err(ProtocolError::invalid_argument(
            "filename",
            "staged upload does not match expected filename",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use async_trait::async_trait;

    use super::*;
    use crate::storage::StorageError;
    use crate::storage_ports::{
        CitedBlobHeld, CitedBlobPort, CitedBlobUploadAborted, CitedBlobUploadPrepared,
    };
    use crate::{AuthPath, AuthzContext, SpiiceRegistry, UserId};

    fn staged_payload() -> crate::citations::UploadedBlobPayload {
        crate::citations::UploadedBlobPayload {
            content_hash: [0x11; 32],
            bucket: "private-bucket".to_owned(),
            object_key: "objects/upload-id".to_owned(),
            sha256: [0x22; 32],
            byte_len: 7,
            mime: "application/pdf".to_owned(),
            filename: "book.pdf".to_owned(),
            etag: Some("etag".to_owned()),
            uploaded_at: time::OffsetDateTime::UNIX_EPOCH,
        }
    }

    #[test]
    fn expectation_trims_only_surrounding_text_whitespace() {
        let expectation = UploadCompletionExpectation::new(
            [0x11; 32],
            7,
            "  Application/PDF ; charset=utf-8  ",
            "  my  book.pdf  ",
        );

        assert_eq!(expectation.mime(), "Application/PDF ; charset=utf-8");
        assert_eq!(expectation.filename(), "my  book.pdf");
    }

    #[derive(Debug)]
    struct CountingStagePort {
        staged: CitedBlobStaged,
        stage_calls: Arc<AtomicUsize>,
        finish_calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl CitedBlobPort for CountingStagePort {
        async fn prepare_upload(
            &self,
            _authz: &crate::AuthzContext,
            _owner: crate::OwnerId,
            _filename: &str,
            _mime: &str,
            _byte_len: u64,
        ) -> Result<CitedBlobUploadPrepared, StorageError> {
            Err(StorageError::Internal("test port: unused".to_owned()))
        }

        async fn stage_upload(
            &self,
            _authz: &crate::AuthzContext,
            _owner: crate::OwnerId,
            _upload_id: &str,
        ) -> Result<CitedBlobStaged, StorageError> {
            self.stage_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.staged.clone())
        }

        async fn finish_upload(
            &self,
            _authz: &crate::AuthzContext,
            _owner: crate::OwnerId,
            _upload_id: &str,
            _cited_object_id: uuid::Uuid,
        ) -> Result<(), StorageError> {
            self.finish_calls.fetch_add(1, Ordering::SeqCst);
            Err(StorageError::Internal("test port: unused".to_owned()))
        }

        async fn propose_reuse(
            &self,
            authz: &crate::AuthzContext,
            owner: crate::OwnerId,
            upload_id: &str,
        ) -> Result<crate::storage_ports::ReuseProposal, StorageError> {
            let _ = (authz, owner, upload_id);
            Err(StorageError::Internal("test port: unused".to_owned()))
        }

        async fn abort_upload(
            &self,
            _authz: &crate::AuthzContext,
            _owner: crate::OwnerId,
            _upload_id: &str,
        ) -> Result<CitedBlobUploadAborted, StorageError> {
            Err(StorageError::Internal("test port: unused".to_owned()))
        }

        async fn find_held_blobs(
            &self,
            _authz: &crate::AuthzContext,
            _owner: crate::OwnerId,
            _content_hashes: &[[u8; 32]],
        ) -> Result<Vec<CitedBlobHeld>, StorageError> {
            Err(StorageError::Internal("test port: unused".to_owned()))
        }
    }

    async fn assert_engine_rejects_mismatch(
        expectation: UploadCompletionExpectation,
        expected_message: &str,
    ) {
        let stage_calls = Arc::new(AtomicUsize::new(0));
        let finish_calls = Arc::new(AtomicUsize::new(0));
        let service = CitedBlobService::new(Arc::new(CountingStagePort {
            staged: CitedBlobStaged {
                payload: staged_payload(),
                already_completed: None,
                reuse: crate::storage_ports::ReuseProposal::own_object(),
            },
            stage_calls: Arc::clone(&stage_calls),
            finish_calls: Arc::clone(&finish_calls),
        }));
        let owner = OwnerId::from(UserId::new(uuid::Uuid::nil()));
        let authority = AuthzContext::single_owner(&owner, AuthPath::HostBearer);
        let engine = Engine::new_or_panic_for_tests(
            SpiiceRegistry::new().freeze_or_panic_for_tests(),
            crate::StoragePorts::rejecting_for_tests(),
        );

        let error = engine
            .complete_upload_as_fact_with_expectation(
                &service,
                &authority,
                owner,
                "upload-id",
                &[],
                &expectation,
            )
            .await
            .expect_err("metadata mismatch must stop before the rejecting storage port");

        assert_eq!(error.code, crate::ErrorCode::InvalidArgument);
        assert_eq!(error.message, expected_message);
        assert_eq!(stage_calls.load(Ordering::SeqCst), 1);
        assert_eq!(finish_calls.load(Ordering::SeqCst), 0);
        assert!(!error.message.contains("private-bucket"));
        assert!(!error.message.contains("objects/upload-id"));
    }

    #[tokio::test]
    async fn engine_rejects_content_hash_mismatch_before_authorization() {
        assert_engine_rejects_mismatch(
            UploadCompletionExpectation::new([0x33; 32], 7, "application/pdf", "book.pdf"),
            "invalid argument content_hash: staged upload does not match expected BLAKE3 content hash",
        )
        .await;
    }

    #[tokio::test]
    async fn engine_rejects_byte_len_mismatch_before_authorization() {
        assert_engine_rejects_mismatch(
            UploadCompletionExpectation::new([0x11; 32], 8, "application/pdf", "book.pdf"),
            "invalid argument byte_len: staged upload does not match expected byte length",
        )
        .await;
    }

    #[tokio::test]
    async fn engine_rejects_mime_mismatch_before_authorization() {
        assert_engine_rejects_mismatch(
            UploadCompletionExpectation::new([0x11; 32], 7, "text/plain", "book.pdf"),
            "invalid argument mime: staged upload does not match expected MIME",
        )
        .await;
    }

    #[tokio::test]
    async fn engine_rejects_filename_mismatch_before_authorization() {
        assert_engine_rejects_mismatch(
            UploadCompletionExpectation::new([0x11; 32], 7, "application/pdf", "other.pdf"),
            "invalid argument filename: staged upload does not match expected filename",
        )
        .await;
    }

    #[tokio::test]
    async fn engine_reports_hash_before_length() {
        assert_engine_rejects_mismatch(
            UploadCompletionExpectation::new([0x33; 32], 8, "application/pdf", "book.pdf"),
            "invalid argument content_hash: staged upload does not match expected BLAKE3 content hash",
        )
        .await;
    }

    #[tokio::test]
    async fn engine_reports_length_before_mime() {
        assert_engine_rejects_mismatch(
            UploadCompletionExpectation::new([0x11; 32], 8, "text/plain", "book.pdf"),
            "invalid argument byte_len: staged upload does not match expected byte length",
        )
        .await;
    }

    #[tokio::test]
    async fn engine_reports_mime_before_filename() {
        assert_engine_rejects_mismatch(
            UploadCompletionExpectation::new([0x11; 32], 7, "text/plain", "other.pdf"),
            "invalid argument mime: staged upload does not match expected MIME",
        )
        .await;
    }
}
