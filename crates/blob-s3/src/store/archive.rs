//! An owner archive's file, checked against its receipt and placed in this
//! store before the import's transaction publishes the receipts naming it.

use std::num::NonZeroU64;
use std::time::Duration;

use proxiima_core::authz::SystemAuthorityBinding;
use proxiima_core::storage_ports::{
    AdmittedBlobRead, CitedBlobIntegrityMismatch, CitedBlobReadError,
};
use proxiima_core::{
    ArchiveFileDigest, ArchiveFileError, FileLocator, ImportFile, ImportLease, ImportObjectStore,
    ObjectCallDeadline, StorageError,
};

use super::CitedBlobStore;
use super::digest::StreamedObject;
use super::keys::canonical_object_key;
use super::upload::publish_canonical;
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

/// How long an import holds a key after its latest placement. Nothing ends a
/// lease sooner; the placement's write is abandoned after the store's call
/// deadline, at most [`ObjectCallDeadline::MAX`], so it lands while the lease
/// runs. An import that is still placing files when it ends is refused at its
/// commit. A day outlasts the import of any archive this store takes.
pub(super) const IMPORT_LEASE: Duration = Duration::from_hours(24);
const _: () = assert!(IMPORT_LEASE.as_secs() > 4 * ObjectCallDeadline::MAX.as_secs());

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
        lease: ImportLease,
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
        let bytes = AdmittedBlobRead::admit(receipt, max_bytes)
            .map_err(refusing)?
            .read(std::io::Cursor::new(bytes))
            .collect()
            .await
            .map_err(refusing)?;
        let candidate = StreamedObject {
            blake3: receipt.content_hash,
            sha256: receipt.sha256,
            byte_len: receipt.byte_len,
            bytes: Vec::new(),
        };
        let key = canonical_object_key(file.minting_upload_id());
        self.lease_key(lease, &key).await?;
        // Each call is abandoned after the deadline by the client; the whole
        // placement is too.
        let deadline = self.call_deadline().get();
        let (object_key, _) = tokio::time::timeout(
            deadline,
            publish_canonical(
                self.client(),
                self.bucket(),
                &key,
                &candidate,
                bytes,
                self.max_blob_bytes,
            ),
        )
        .await
        .map_err(|_| {
            ArchiveFileError::Store(StorageError::Unavailable(format!(
                "placing an archive file outlasted its deadline of {deadline:?}"
            )))
        })?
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

impl CitedBlobStore {
    /// Hold `key` for `lease` before a file's bytes are written to it: the
    /// lease's purge debt, which no drain takes before the lease ends.
    /// Another import's running lease passes to this one, and runs at least
    /// as long as it did, so that import's commit is refused unless it
    /// already named the key and its writes still land under the lease; a
    /// key the purge queue owes otherwise is refused. The rows' clock is
    /// read when the row is locked.
    async fn lease_key(&self, lease: ImportLease, key: &str) -> Result<(), ArchiveFileError> {
        let fault = |error: sqlx::Error| {
            ArchiveFileError::Store(StorageError::Unavailable(format!(
                "lease an archive file's key: {error}"
            )))
        };
        let mut tx = self.platform_scope.begin().await?;
        // `owner_id` is NULL: the debt is the import's, not an owner's.
        let leased = sqlx::query(
            "INSERT INTO proxiima_core.cold_purge_pending
                (object_key, owner_id, object_store, next_attempt_at, import_lease,
                 lease_until)
             VALUES ($1, NULL, $2, clock_timestamp() + make_interval(secs => $3), $4,
                     clock_timestamp() + make_interval(secs => $3))
             ON CONFLICT (object_store, object_key) DO UPDATE
                SET import_lease = excluded.import_lease,
                    lease_until = GREATEST(cold_purge_pending.lease_until, excluded.lease_until)
              WHERE cold_purge_pending.lease_until > clock_timestamp()
                AND cold_purge_pending.purge_claimed_until IS NULL",
        )
        .bind(key)
        .bind(self.store_id.as_str())
        .bind(IMPORT_LEASE.as_secs_f64())
        .bind(lease.id())
        .execute(&mut *tx)
        .await
        .map_err(fault)?
        .rows_affected();
        if leased == 0 {
            return Err(ArchiveFileError::Owed);
        }
        tx.commit().await.map_err(fault)
    }
}
