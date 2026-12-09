//! An owner archive's file, checked against its receipt and placed in this
//! store before the import's transaction publishes the receipts naming it.

use std::num::NonZeroU64;

use aws_sdk_s3::primitives::ByteStream;
use proxiima_core::authz::SystemAuthorityBinding;
use proxiima_core::storage_ports::{CitedBlobIntegrityMismatch, CitedBlobReadError};
use proxiima_core::{
    ArchiveFileDigest, ArchiveFileError, FileLocator, ImportFile, ImportObjectStore, StorageError,
};

use super::CitedBlobStore;
use super::digest::StreamedObject;
use super::keys::canonical_object_key;
use super::upload::publish_canonical;
use super::verified_read::verify_body;
use crate::error::BlobError;

#[cfg(test)]
#[path = "archive_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "archive_import_tests.rs"]
mod import_tests;

/// Name the verified read's refusal of archive bytes.
fn refusing(error: CitedBlobReadError) -> ArchiveFileError {
    match error {
        CitedBlobReadError::IntegrityMismatch(CitedBlobIntegrityMismatch::ByteLength) => {
            ArchiveFileError::WrongLength
        }
        CitedBlobReadError::IntegrityMismatch(CitedBlobIntegrityMismatch::ContentHash) => {
            ArchiveFileError::Altered(ArchiveFileDigest::ContentHash)
        }
        CitedBlobReadError::IntegrityMismatch(CitedBlobIntegrityMismatch::Sha256) => {
            ArchiveFileError::Altered(ArchiveFileDigest::Sha256)
        }
        CitedBlobReadError::TooLarge {
            byte_len,
            max_bytes,
        } => ArchiveFileError::TooLarge {
            byte_len,
            max_bytes,
        },
        error @ (CitedBlobReadError::AccessDenied
        | CitedBlobReadError::NotFound
        | CitedBlobReadError::NotCarried { .. }
        | CitedBlobReadError::Unavailable(_)) => {
            ArchiveFileError::Store(StorageError::Unavailable(error.to_string()))
        }
    }
}

/// A placement's failure as the engine reads it.
fn store_error(error: BlobError) -> StorageError {
    match error {
        BlobError::Storage(error) => error,
        BlobError::State(message) | BlobError::Denied(message) => {
            StorageError::ConstraintViolation(message)
        }
        other => StorageError::Unavailable(other.to_string()),
    }
}

#[async_trait::async_trait]
impl ImportObjectStore for CitedBlobStore {
    fn max_object_bytes(&self) -> u64 {
        self.max_blob_bytes
    }

    /// The check is the verified read's: length, BLAKE3 and SHA-256, before
    /// anything is written. Placement is the upload lane's conditional
    /// publication, so an object already at the key is adopted only when
    /// its digests match.
    async fn place(
        &self,
        boot: &SystemAuthorityBinding,
        file: &ImportFile,
        bytes: Vec<u8>,
    ) -> Result<FileLocator, ArchiveFileError> {
        self.require_boot(boot, "archive file placement")?;
        let receipt = file.digests();
        let max_bytes = NonZeroU64::new(self.max_blob_bytes).ok_or(ArchiveFileError::TooLarge {
            byte_len: receipt.byte_len,
            max_bytes: 0,
        })?;
        // `Proxiima.ObjectMaintenance.stagesPerStore`.
        let _slot = self.stage_slots.acquire().await.map_err(|_| {
            ArchiveFileError::Store(StorageError::Unavailable("stage slots closed".into()))
        })?;
        let bytes = verify_body(ByteStream::from(bytes), &receipt, max_bytes)
            .await
            .map_err(refusing)?;
        let candidate = StreamedObject {
            blake3: receipt.content_hash,
            sha256: receipt.sha256,
            byte_len: receipt.byte_len,
            bytes: Vec::new(),
        };
        let (object_key, _) = publish_canonical(
            self.client(),
            self.bucket(),
            &canonical_object_key(file.minting_upload_id()),
            &candidate,
            bytes,
            self.max_blob_bytes,
        )
        .await
        .map_err(store_error)?;
        Ok(FileLocator::new(
            self.store_id.clone(),
            self.bucket().to_owned(),
            object_key,
        ))
    }

    fn locate(
        &self,
        boot: &SystemAuthorityBinding,
        file: &ImportFile,
    ) -> Result<FileLocator, ArchiveFileError> {
        self.require_boot(boot, "archive file location")?;
        Ok(FileLocator::new(
            self.store_id.clone(),
            self.bucket().to_owned(),
            canonical_object_key(file.minting_upload_id()),
        ))
    }

    async fn holds(&self, locator: &FileLocator) -> Result<bool, StorageError> {
        self.object_exists(locator.object_key()).await
    }
}
