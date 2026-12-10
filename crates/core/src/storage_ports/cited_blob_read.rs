//! Verified, in-process cited-blob byte reads.
//!
//! This capability is separate from [`super::CitedBlobPort`]. Host delivery
//! authorization and verified in-process reads share the same owner/Goal
//! boundary, while only verified reads collect bytes.

use std::num::NonZeroU64;
use std::pin::Pin;
use std::sync::Arc;

use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt};
use uuid::Uuid;

use super::cited_blob_delivery::{
    AdmittedCitedBlobDelivery, CitedBlobDeliveryPermit, CitedBlobDeliveryRequest,
    CitedBlobDeliveryTarget,
};
use crate::OwnerId;
use crate::authz::DelegationRuntimeBinding;
use crate::authz::{
    AuthzContext, DelegationRuntimeAuthority, EngineAuthority, context_for_engine_operation,
};
use crate::{CompletedBlobDigests, GoalHandle, count_u64};

/// Which immutable property of a completed cited blob did not match its bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CitedBlobIntegrityMismatch {
    ByteLength,
    ContentHash,
    Sha256,
}

/// Typed failure taxonomy for a verified cited-blob read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CitedBlobReadError {
    #[error("access denied")]
    AccessDenied,
    #[error("cited blob not found")]
    NotFound,
    #[error("cited blob is {byte_len} bytes; caller ceiling is {max_bytes}")]
    TooLarge { byte_len: u64, max_bytes: u64 },
    #[error("cited blob backend unavailable: {0}")]
    Unavailable(String),
    #[error("cited blob integrity mismatch: {0:?}")]
    IntegrityMismatch(CitedBlobIntegrityMismatch),
    /// The receipt stands but its bytes never reached this store: the owner
    /// archive it was imported from declared the file not carried, for
    /// `reason`.
    #[error("cited blob unavailable: the archive it was imported from did not carry it ({reason})")]
    NotCarried { reason: crate::NotCarriedReason },
}

/// Completed cited-blob metadata plus bytes verified against it.
///
/// No storage coordinate or presigned locator crosses this boundary. The byte
/// vector is bounded by the non-zero ceiling the read was opened with.
#[derive(Debug, PartialEq, Eq)]
pub struct VerifiedCitedBlob {
    pub cited_object_id: Uuid,
    pub content_hash: [u8; 32],
    pub sha256: [u8; 32],
    pub byte_len: u64,
    pub mime: String,
    pub filename: String,
    pub bytes: Vec<u8>,
}

/// How much one [`VerifiedBlobStream::next_chunk`] answers at most.
const CHUNK_BYTES: usize = 64 * 1024;

/// A read of a completed blob whose recorded length is within the caller's
/// ceiling: the only way to a [`VerifiedBlobRead`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmittedBlobRead {
    expected: CompletedBlobDigests,
}

impl AdmittedBlobRead {
    /// Admit a read of a blob recorded as `expected` when its length is within
    /// `max_bytes`, before any byte of it is fetched.
    ///
    /// # Errors
    ///
    /// [`CitedBlobReadError::TooLarge`] when the recorded length is over
    /// `max_bytes`.
    pub fn admit(
        expected: CompletedBlobDigests,
        max_bytes: NonZeroU64,
    ) -> Result<Self, CitedBlobReadError> {
        if expected.byte_len > max_bytes.get() {
            return Err(CitedBlobReadError::TooLarge {
                byte_len: expected.byte_len,
                max_bytes: max_bytes.get(),
            });
        }
        Ok(Self { expected })
    }

    /// Read `body`, the stored object, against the admitted length and
    /// digests.
    #[must_use]
    pub fn read(self, body: impl AsyncRead + Send + 'static) -> VerifiedBlobRead {
        VerifiedBlobRead {
            expected: self.expected,
            body: Box::pin(body),
        }
    }
}

/// A fresh, admitted read of a completed blob.
pub struct VerifiedBlobRead {
    expected: CompletedBlobDigests,
    body: Pin<Box<dyn AsyncRead + Send>>,
}

impl std::fmt::Debug for VerifiedBlobRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifiedBlobRead")
            .field("expected", &self.expected)
            .finish_non_exhaustive()
    }
}

impl VerifiedBlobRead {
    /// The length and digests the bytes are checked against.
    #[must_use]
    pub const fn expected(&self) -> &CompletedBlobDigests {
        &self.expected
    }

    /// Consume the fresh read to stream its chunks.
    ///
    /// ```compile_fail
    /// # use proxiima_core::storage_ports::{CitedBlobReadError, VerifiedBlobRead};
    /// # async fn read_blob(read: VerifiedBlobRead) -> Result<Vec<u8>, CitedBlobReadError> {
    /// let mut stream = read.into_stream();
    /// let _chunk = stream.next_chunk().await?;
    /// stream.collect().await
    /// # }
    /// ```
    #[must_use]
    pub fn into_stream(self) -> VerifiedBlobStream {
        VerifiedBlobStream {
            expected: self.expected,
            body: self.body,
            blake3: blake3::Hasher::new(),
            sha256: Sha256::new(),
            byte_len: 0,
            chunk: vec![0; CHUNK_BYTES].into_boxed_slice(),
            verdict: None,
        }
    }

    /// Read the whole body into memory, answering it only once its verdict
    /// passed.
    ///
    /// # Errors
    ///
    /// As [`VerifiedBlobStream::next_chunk`], and [`CitedBlobReadError::Unavailable`] when
    /// the buffer for the recorded length cannot be reserved.
    pub async fn collect(self) -> Result<Vec<u8>, CitedBlobReadError> {
        let capacity = usize::try_from(self.expected.byte_len).map_err(|err| {
            CitedBlobReadError::Unavailable(format!("reserve read buffer: {err}"))
        })?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(capacity).map_err(|err| {
            CitedBlobReadError::Unavailable(format!("reserve read buffer: {err}"))
        })?;
        let mut stream = self.into_stream();
        while let Some(chunk) = stream.next_chunk().await? {
            bytes.extend_from_slice(chunk);
        }
        Ok(bytes)
    }
}

/// A blob's bytes streamed out of its store and checked as they pass against
/// its recorded length, BLAKE3 content hash and SHA-256
/// (`Proxiima.Citations.verifiedReadOrder`). No byte past the recorded length
/// is answered, and the stream ends only with its verdict: a chunk is
/// unverified until [`Self::next_chunk`] answers `Ok(None)`.
pub struct VerifiedBlobStream {
    expected: CompletedBlobDigests,
    body: Pin<Box<dyn AsyncRead + Send>>,
    blake3: blake3::Hasher,
    sha256: Sha256,
    byte_len: u64,
    chunk: Box<[u8]>,
    verdict: Option<Result<(), CitedBlobReadError>>,
}

impl std::fmt::Debug for VerifiedBlobStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifiedBlobStream")
            .field("expected", &self.expected)
            .field("byte_len", &self.byte_len)
            .field("verdict", &self.verdict)
            .finish_non_exhaustive()
    }
}

impl VerifiedBlobStream {
    /// The next chunk of at most 64 KiB, or `None` once the whole body was
    /// read and its length and both digests matched. Once it answered `None`
    /// or an error, it answers that again.
    ///
    /// # Errors
    ///
    /// [`CitedBlobReadError::IntegrityMismatch`] for a body longer than its
    /// recorded length as soon as the first extra byte arrives, and for a
    /// shorter one or a digest that does not match at the end;
    /// [`CitedBlobReadError::Unavailable`] when the store's stream fails.
    pub async fn next_chunk(&mut self) -> Result<Option<&[u8]>, CitedBlobReadError> {
        if let Some(verdict) = &self.verdict {
            return verdict.clone().map(|()| None);
        }
        match self.fill().await {
            Ok(0) => {
                let verdict = self.verdict();
                self.verdict = Some(verdict.clone());
                verdict.map(|()| None)
            }
            Ok(read) => Ok(Some(&self.chunk[..read])),
            Err(error) => {
                self.verdict = Some(Err(error.clone()));
                Err(error)
            }
        }
    }

    /// Read the next chunk into the buffer and hash it, answering its length.
    async fn fill(&mut self) -> Result<usize, CitedBlobReadError> {
        // Read at most the remaining recorded bytes plus one sentinel byte, so
        // a changed object cannot make a small blob consume a whole chunk
        // before the mismatch is detected.
        let remaining = self.expected.byte_len.saturating_sub(self.byte_len);
        let limit = usize::try_from(remaining.saturating_add(1))
            .unwrap_or(usize::MAX)
            .min(self.chunk.len());
        let read = self
            .body
            .read(&mut self.chunk[..limit])
            .await
            .map_err(|err| CitedBlobReadError::Unavailable(format!("stream cited blob: {err}")))?;
        self.byte_len = self.byte_len.saturating_add(count_u64(read));
        if self.byte_len > self.expected.byte_len {
            return Err(CitedBlobReadError::IntegrityMismatch(
                CitedBlobIntegrityMismatch::ByteLength,
            ));
        }
        let chunk = &self.chunk[..read];
        self.blake3.update(chunk);
        self.sha256.update(chunk);
        Ok(read)
    }

    /// The verdict on a body read to its end.
    fn verdict(&self) -> Result<(), CitedBlobReadError> {
        let mismatch = if self.byte_len != self.expected.byte_len {
            Some(CitedBlobIntegrityMismatch::ByteLength)
        } else if self.blake3.finalize().as_bytes() != &self.expected.content_hash {
            Some(CitedBlobIntegrityMismatch::ContentHash)
        } else if <[u8; 32]>::from(self.sha256.clone().finalize()) != self.expected.sha256 {
            Some(CitedBlobIntegrityMismatch::Sha256)
        } else {
            None
        };
        mismatch.map_or(Ok(()), |which| {
            Err(CitedBlobReadError::IntegrityMismatch(which))
        })
    }
}

/// A completed cited blob's metadata and its fresh [`VerifiedBlobRead`].
/// No storage coordinate or presigned locator crosses this boundary.
#[derive(Debug)]
pub struct VerifiedCitedBlobRead {
    pub cited_object_id: Uuid,
    pub mime: String,
    pub filename: String,
    pub bytes: VerifiedBlobRead,
}

impl VerifiedCitedBlobRead {
    /// Read the whole blob into memory, answering it only once its verdict
    /// passed.
    ///
    /// # Errors
    ///
    /// As [`VerifiedBlobRead::collect`].
    pub async fn collect(self) -> Result<VerifiedCitedBlob, CitedBlobReadError> {
        let Self {
            cited_object_id,
            mime,
            filename,
            bytes,
        } = self;
        let expected = *bytes.expected();
        Ok(VerifiedCitedBlob {
            cited_object_id,
            content_hash: expected.content_hash,
            sha256: expected.sha256,
            byte_len: expected.byte_len,
            mime,
            filename,
            bytes: bytes.collect().await?,
        })
    }
}

/// Cited-blob read admission and bounded, integrity-checked byte reads.
#[async_trait::async_trait]
pub trait CitedBlobReadPort: Send + Sync {
    /// Resolve one host delivery request without reading bytes. Implementors
    /// must authorize and resolve the locator atomically with the route.
    /// A backend without a delivery adapter refuses by default.
    ///
    /// # Errors
    ///
    /// Returns `AccessDenied` for missing authority, `NotFound` for an absent
    /// or non-canonical object or publication, and `Unavailable` for storage
    /// failures. No object-storage request may be made by this method.
    async fn authorize_delivery(
        &self,
        _permit: CitedBlobDeliveryPermit<'_>,
    ) -> Result<CitedBlobDeliveryTarget, CitedBlobReadError> {
        Err(CitedBlobReadError::AccessDenied)
    }

    /// Open one completed blob's verified read
    /// (`Proxiima.Citations.verifiedReadOrder`): authorize Fact-read access
    /// before reading a storage locator or making a network call, admit the
    /// recorded length against `max_bytes` ([`AdmittedBlobRead::admit`])
    /// before fetching a byte, then stream the stored object through
    /// [`AdmittedBlobRead::read`].
    ///
    /// # Errors
    ///
    /// Returns [`CitedBlobReadError::AccessDenied`] before backend access,
    /// [`CitedBlobReadError::NotFound`] for an absent or non-canonical owner
    /// row, [`CitedBlobReadError::TooLarge`] before streaming when stored
    /// metadata exceeds `max_bytes`, [`CitedBlobReadError::NotCarried`] for
    /// a file its import declared unavailable,
    /// [`CitedBlobReadError::Unavailable`] for backend faults, and
    /// [`CitedBlobReadError::IntegrityMismatch`] when the store's own answer
    /// disagrees with the recorded length before any byte. The stream answers
    /// the verdict on the bytes themselves.
    async fn open_verified(
        &self,
        authz: &AuthzContext,
        owner: OwnerId,
        cited_object_id: Uuid,
        max_bytes: NonZeroU64,
    ) -> Result<VerifiedCitedBlobRead, CitedBlobReadError>;

    /// Open one cited blob's verified read admitted through an exact Goal
    /// route. The backend must re-check the route and the Fact/blob link
    /// under the same owner-scoped transaction; this is not an owner-role
    /// conversion.
    async fn open_verified_for_goal(
        &self,
        _authz: &AuthzContext,
        _owner: OwnerId,
        _goal: GoalHandle,
        _fact_memory: crate::MemoryId,
        _cited_object_id: Uuid,
        _max_bytes: NonZeroU64,
    ) -> Result<VerifiedCitedBlobRead, CitedBlobReadError> {
        Err(CitedBlobReadError::AccessDenied)
    }
}

/// Shared verified-read handle published through the composed spiice services.
#[derive(Clone)]
pub struct CitedBlobReadService {
    port: Arc<dyn CitedBlobReadPort>,
    runtime_binding: Option<DelegationRuntimeBinding>,
}

impl std::fmt::Debug for CitedBlobReadService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("CitedBlobReadService")
            .field(&"<dyn CitedBlobReadPort>")
            .finish()
    }
}

impl CitedBlobReadService {
    #[cfg(any(test, feature = "testkit"))]
    #[doc(hidden)]
    #[must_use]
    pub fn backend_identity_for_tests(&self) -> *const () {
        Arc::as_ptr(&self.port).cast::<()>()
    }

    /// Build an unbound service for ordinary authenticated calls and test
    /// fakes. Redeemed phases are rejected by an unbound service.
    #[must_use]
    pub fn new(port: Arc<dyn CitedBlobReadPort>) -> Self {
        Self {
            port,
            runtime_binding: None,
        }
    }

    /// Runtime composition seam binding this service to the same booted
    /// Engine as delegated phases.
    #[doc(hidden)]
    #[must_use]
    pub fn new_runtime(
        port: Arc<dyn CitedBlobReadPort>,
        authority: &DelegationRuntimeAuthority,
    ) -> Self {
        Self {
            port,
            runtime_binding: Some(authority.binding()),
        }
    }

    pub(super) fn is_bound_to(&self, authority: &DelegationRuntimeAuthority) -> bool {
        self.runtime_binding.as_ref() == Some(&authority.binding())
    }

    /// Collect verified bytes after checking an ordinary or redeemed phase
    /// authority at operation start.
    ///
    /// # Errors
    ///
    /// Returns `AccessDenied` for an invalid/expired authority before the
    /// backend observes owner, object id, or byte ceiling; otherwise forwards
    /// the verified-read taxonomy.
    pub async fn collect_verified<A>(
        &self,
        authority: &A,
        owner: OwnerId,
        cited_object_id: Uuid,
        max_bytes: NonZeroU64,
    ) -> Result<VerifiedCitedBlob, CitedBlobReadError>
    where
        A: EngineAuthority + ?Sized,
    {
        // `Proxiima.Authentication.delegateBlobOperation`.
        let operation = context_for_engine_operation(authority)
            .map_err(|_| CitedBlobReadError::AccessDenied)?;
        operation
            .validate_runtime_binding(self.runtime_binding.as_ref())
            .map_err(|_| CitedBlobReadError::AccessDenied)?;
        self.port
            .open_verified(operation.authz(), owner, cited_object_id, max_bytes)
            .await?
            .collect()
            .await
    }

    /// Admit one host-managed delivery request. The returned decision is
    /// one-shot and contains no client-facing URL or serialized credential.
    /// Call again for every new request, including cache hits, retries and
    /// ranges; this is not a reusable authorization grant. The host supplies
    /// the delivery transport and keeps the target out of client responses.
    ///
    /// # Errors
    ///
    /// Returns `AccessDenied` before invoking the backend for an expired or
    /// invalid authority or a mismatched runtime binding. Otherwise returns
    /// the backend's read refusal without exposing a locator.
    pub(crate) async fn authorize_delivery<A>(
        &self,
        authority: &A,
        request: CitedBlobDeliveryRequest,
    ) -> Result<AdmittedCitedBlobDelivery, CitedBlobReadError>
    where
        A: EngineAuthority + ?Sized,
    {
        let operation = context_for_engine_operation(authority)
            .map_err(|_| CitedBlobReadError::AccessDenied)?;
        operation
            .validate_runtime_binding(self.runtime_binding.as_ref())
            .map_err(|_| CitedBlobReadError::AccessDenied)?;
        let scope = operation
            .authz()
            .owner_scope()
            .ok_or(CitedBlobReadError::AccessDenied)?;
        if scope.is_expired() {
            return Err(CitedBlobReadError::AccessDenied);
        }
        // Mint a fresh consuming permit only after checking this request.
        let target = self
            .port
            .authorize_delivery(CitedBlobDeliveryPermit::new(
                operation.authz(),
                request.clone(),
            ))
            .await?;
        Ok(AdmittedCitedBlobDelivery::new(request, target))
    }

    /// Collect a cited blob through an exact, currently visible Goal route.
    /// The storage backend performs the atomic route, Fact, and blob checks.
    ///
    /// # Errors
    ///
    /// Returns [`CitedBlobReadError::AccessDenied`] when the authority is not
    /// a bound Goal principal or the runtime binding does not match, and
    /// otherwise forwards the backend's verified-read taxonomy.
    pub async fn collect_verified_for_goal<A>(
        &self,
        authority: &A,
        owner: OwnerId,
        goal: GoalHandle,
        fact_memory: crate::MemoryId,
        cited_object_id: Uuid,
        max_bytes: NonZeroU64,
    ) -> Result<VerifiedCitedBlob, CitedBlobReadError>
    where
        A: EngineAuthority + ?Sized,
    {
        let operation = context_for_engine_operation(authority)
            .map_err(|_| CitedBlobReadError::AccessDenied)?;
        operation
            .validate_runtime_binding(self.runtime_binding.as_ref())
            .map_err(|_| CitedBlobReadError::AccessDenied)?;
        if operation
            .authz()
            .owner_scope()
            .and_then(|scope| scope.goal_principal())
            .is_none()
        {
            return Err(CitedBlobReadError::AccessDenied);
        }
        self.port
            .open_verified_for_goal(
                operation.authz(),
                owner,
                goal,
                fact_memory,
                cited_object_id,
                max_bytes,
            )
            .await?
            .collect()
            .await
    }
}

#[cfg(test)]
#[path = "cited_blob_read_tests.rs"]
mod tests;
