//! An owner archive's file, checked against its receipt and placed in this
//! store before the database commit that publishes its metadata.

use std::num::NonZeroU64;

use aws_sdk_s3::primitives::ByteStream;
use proxiima_core::authz::SystemAuthority;
use proxiima_core::storage_ports::{CitedBlobIntegrityMismatch, CitedBlobReadError};
use proxiima_core::{ObjectStoreId, StorageError};
use uuid::Uuid;

use super::CitedBlobStore;
use super::digest::StreamedObject;
use super::keys::canonical_object_key;
use super::upload::publish_canonical;
use super::verified_read::verify_body;
use crate::error::BlobError;

#[cfg(test)]
#[path = "archive_tests.rs"]
mod tests;

/// What a completed upload's receipt records about its bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompletedBlobDigests {
    pub byte_len: u64,
    pub sha256: [u8; 32],
    /// The BLAKE3 digest, the blob's content hash.
    pub content_hash: [u8; 32],
}

/// Which digest of an archive file differs from its receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveFileDigest {
    ContentHash,
    Sha256,
}

/// Why an archive file was not staged. Each refusal is decided before the
/// store is written to.
#[derive(Debug, thiserror::Error)]
pub enum ArchiveFileError {
    #[error("the archive file's length differs from its receipt")]
    WrongLength,
    #[error("the archive file's bytes differ from its receipt: {0:?}")]
    Altered(ArchiveFileDigest),
    #[error("the archive file is {byte_len} bytes; this store holds at most {max_bytes}")]
    TooLarge { byte_len: u64, max_bytes: u64 },
    /// The file was not checked or not placed: the caller is not this
    /// store's boot, or the object store failed.
    #[error(transparent)]
    Store(#[from] BlobError),
}

impl ArchiveFileError {
    /// Name the verified read's refusal of archive bytes.
    fn refusing(error: CitedBlobReadError) -> Self {
        match error {
            CitedBlobReadError::IntegrityMismatch(CitedBlobIntegrityMismatch::ByteLength) => {
                Self::WrongLength
            }
            CitedBlobReadError::IntegrityMismatch(CitedBlobIntegrityMismatch::ContentHash) => {
                Self::Altered(ArchiveFileDigest::ContentHash)
            }
            CitedBlobReadError::IntegrityMismatch(CitedBlobIntegrityMismatch::Sha256) => {
                Self::Altered(ArchiveFileDigest::Sha256)
            }
            CitedBlobReadError::TooLarge {
                byte_len,
                max_bytes,
            } => Self::TooLarge {
                byte_len,
                max_bytes,
            },
            error @ (CitedBlobReadError::AccessDenied
            | CitedBlobReadError::NotFound
            | CitedBlobReadError::Unavailable(_)) => Self::Store(BlobError::Storage(
                StorageError::Unavailable(error.to_string()),
            )),
        }
    }
}

/// Where a staged archive file lives: the locator an upload row records
/// (`Proxiima.Citations.locatorFields`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveFilePlacement {
    object_store: ObjectStoreId,
    bucket: String,
    object_key: String,
}

impl ArchiveFilePlacement {
    #[must_use]
    pub const fn object_store(&self) -> &ObjectStoreId {
        &self.object_store
    }

    #[must_use]
    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    /// The canonical key of the upload that minted the blob.
    #[must_use]
    pub fn object_key(&self) -> &str {
        &self.object_key
    }
}

/// The database commit over staged archive files failed and published
/// nothing. The staged objects stay in the store. A key may still be named
/// by another import's committed rows, since two stagings can place the same
/// object; reconcile reports the unnamed ones as orphans, and removing them is
/// the importer's cleanup, which first checks that no row names a key.
#[derive(Debug, thiserror::Error)]
#[error("the commit failed; {} staged object(s) stay for cleanup: {commit}", staged.len())]
pub struct StagedCommitError<E> {
    pub commit: E,
    /// Every key this staging placed, written or adopted, once each.
    pub staged: Vec<String>,
}

/// Archive files checked and placed in one store, whose metadata no
/// database commit has published yet.
#[derive(Debug)]
#[must_use = "commit the staging, or its objects stay without a row naming them"]
pub struct ArchiveStaging<'store> {
    store: &'store CitedBlobStore,
    placements: Vec<ArchiveFilePlacement>,
}

impl CitedBlobStore {
    /// Begin staging an owner archive's files into this store.
    ///
    /// # Errors
    ///
    /// Returns [`BlobError::State`] unless `authority` booted this store.
    pub fn archive_staging(
        &self,
        authority: &SystemAuthority,
    ) -> Result<ArchiveStaging<'_>, BlobError> {
        self.require_system_authority(authority, "archive file staging")?;
        Ok(ArchiveStaging {
            store: self,
            placements: Vec::new(),
        })
    }
}

impl ArchiveStaging<'_> {
    /// Check one completed blob's archive bytes against its receipt, then
    /// place them at the canonical key of the upload that minted the blob.
    ///
    /// The check is the verified read's: length, BLAKE3 and SHA-256, before
    /// anything is written. Placement is the upload lane's conditional
    /// publication, so an object already at the key is adopted only when its
    /// digests match.
    ///
    /// # Errors
    ///
    /// [`ArchiveFileError::WrongLength`], [`ArchiveFileError::Altered`] and
    /// [`ArchiveFileError::TooLarge`] refuse the bytes and write nothing.
    /// [`ArchiveFileError::Store`] reports an object-store failure or a
    /// different object already at the key.
    pub async fn stage(
        &mut self,
        minting_upload_id: Uuid,
        receipt: CompletedBlobDigests,
        bytes: Vec<u8>,
    ) -> Result<ArchiveFilePlacement, ArchiveFileError> {
        let store = self.store;
        let max_bytes =
            NonZeroU64::new(store.max_blob_bytes).ok_or(ArchiveFileError::TooLarge {
                byte_len: receipt.byte_len,
                max_bytes: 0,
            })?;
        // `Proxiima.ObjectMaintenance.stagesPerStore`.
        let _slot = store
            .stage_slots
            .acquire()
            .await
            .map_err(|_| BlobError::State("stage slots closed".into()))?;
        let bytes = verify_body(ByteStream::from(bytes), &receipt, max_bytes)
            .await
            .map_err(ArchiveFileError::refusing)?;
        let candidate = StreamedObject {
            blake3: receipt.content_hash,
            sha256: receipt.sha256,
            byte_len: receipt.byte_len,
            bytes: Vec::new(),
        };
        let (object_key, _) = publish_canonical(
            store.client(),
            store.bucket(),
            &canonical_object_key(minting_upload_id),
            &candidate,
            bytes,
            store.max_blob_bytes,
        )
        .await?;
        let placement = ArchiveFilePlacement {
            object_store: store.store_id.clone(),
            bucket: store.bucket().to_owned(),
            object_key,
        };
        self.placements.push(placement.clone());
        Ok(placement)
    }

    /// Run the database commit that publishes the staged files' metadata.
    ///
    /// A failed commit removes nothing: another staging may have adopted a
    /// key and committed rows naming it, and a version listing cannot tell
    /// which object versions this staging wrote.
    ///
    /// # Errors
    ///
    /// Returns the commit's error with the keys this staging placed.
    pub async fn commit<T, E>(
        self,
        commit: impl AsyncFnOnce(&[ArchiveFilePlacement]) -> Result<T, E>,
    ) -> Result<T, StagedCommitError<E>> {
        commit(&self.placements).await.map_err(|commit| {
            let mut staged: Vec<String> = self
                .placements
                .into_iter()
                .map(|placement| placement.object_key)
                .collect();
            staged.sort_unstable();
            staged.dedup();
            StagedCommitError { commit, staged }
        })
    }
}
