//! Bounded in-process reads that return bytes only after integrity verification.

use proxiima_core::count_u64;
use std::num::NonZeroU64;

use proxiima_core::storage_ports::{
    CitedBlobDeliveryPermit, CitedBlobDeliveryRequest, CitedBlobDeliveryTarget,
    CitedBlobIntegrityMismatch, CitedBlobReadError, CitedBlobReadPort, VerifiedCitedBlob,
};
use proxiima_core::{AuthzContext, GoalHandle, MemoryId, OwnerId};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use uuid::Uuid;

use super::CitedBlobStore;
use super::rows::BlobReadRecord;
use proxiima_core::CompletedBlobDigests;

fn within_ceiling(byte_len: u64, max_bytes: NonZeroU64) -> Result<(), CitedBlobReadError> {
    if byte_len > max_bytes.get() {
        Err(CitedBlobReadError::TooLarge {
            byte_len,
            max_bytes: max_bytes.get(),
        })
    } else {
        Ok(())
    }
}

pub(super) async fn verify_body(
    body: aws_sdk_s3::primitives::ByteStream,
    expected: &CompletedBlobDigests,
    max_bytes: NonZeroU64,
) -> Result<Vec<u8>, CitedBlobReadError> {
    within_ceiling(expected.byte_len, max_bytes)?;
    let capacity =
        usize::try_from(expected.byte_len).map_err(|_| CitedBlobReadError::TooLarge {
            byte_len: expected.byte_len,
            max_bytes: max_bytes.get(),
        })?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(capacity)
        .map_err(|err| CitedBlobReadError::Unavailable(format!("reserve read buffer: {err}")))?;

    let mut reader = body.into_async_read();
    let mut blake3_hasher = blake3::Hasher::new();
    let mut sha256_hasher = Sha256::new();
    let mut buffer = vec![0_u8; 64 * 1024].into_boxed_slice();
    let mut byte_len = 0_u64;
    loop {
        // Read at most the remaining declared bytes plus one sentinel byte.
        // A forged/changed object therefore cannot make a small caller cap
        // consume a whole 64 KiB chunk before the mismatch is detected.
        let remaining = expected.byte_len.saturating_sub(byte_len);
        let read_limit = usize::try_from(remaining.saturating_add(1))
            .unwrap_or(usize::MAX)
            .min(buffer.len());
        let read = reader
            .read(&mut buffer[..read_limit])
            .await
            .map_err(|err| CitedBlobReadError::Unavailable(format!("stream cited blob: {err}")))?;
        if read == 0 {
            break;
        }
        byte_len = byte_len
            .checked_add(count_u64(read))
            .ok_or(CitedBlobReadError::TooLarge {
                byte_len: u64::MAX,
                max_bytes: max_bytes.get(),
            })?;
        if byte_len > expected.byte_len {
            return Err(CitedBlobReadError::IntegrityMismatch(
                CitedBlobIntegrityMismatch::ByteLength,
            ));
        }
        within_ceiling(byte_len, max_bytes)?;
        let chunk = &buffer[..read];
        blake3_hasher.update(chunk);
        sha256_hasher.update(chunk);
        bytes.extend_from_slice(chunk);
    }

    if byte_len != expected.byte_len {
        return Err(CitedBlobReadError::IntegrityMismatch(
            CitedBlobIntegrityMismatch::ByteLength,
        ));
    }
    if blake3_hasher.finalize().as_bytes() != &expected.content_hash {
        return Err(CitedBlobReadError::IntegrityMismatch(
            CitedBlobIntegrityMismatch::ContentHash,
        ));
    }
    let sha256: [u8; 32] = sha256_hasher.finalize().into();
    if sha256 != expected.sha256 {
        return Err(CitedBlobReadError::IntegrityMismatch(
            CitedBlobIntegrityMismatch::Sha256,
        ));
    }
    Ok(bytes)
}

// `Proxiima.Citations.verifiedReadOrder`.
async fn collect_record_bytes(
    store: &CitedBlobStore,
    row: &BlobReadRecord,
    max_bytes: NonZeroU64,
) -> Result<Vec<u8>, CitedBlobReadError> {
    within_ceiling(row.byte_len, max_bytes)?;
    let object = store
        .client()
        .get_object()
        .bucket(&row.bucket)
        .key(&row.object_key)
        .send()
        .await
        .map_err(|err| {
            if err
                .as_service_error()
                .is_some_and(aws_sdk_s3::operation::get_object::GetObjectError::is_no_such_key)
            {
                CitedBlobReadError::NotFound
            } else {
                CitedBlobReadError::Unavailable(format!("read cited blob: {err}"))
            }
        })?;
    if let Some(content_length) = object.content_length()
        && u64::try_from(content_length).ok() != Some(row.byte_len)
    {
        return Err(CitedBlobReadError::IntegrityMismatch(
            CitedBlobIntegrityMismatch::ByteLength,
        ));
    }
    verify_body(object.body, &row.digests(), max_bytes).await
}

#[async_trait::async_trait]
impl CitedBlobReadPort for CitedBlobStore {
    async fn authorize_delivery(
        &self,
        permit: CitedBlobDeliveryPermit<'_>,
    ) -> Result<CitedBlobDeliveryTarget, CitedBlobReadError> {
        let (authz, request) = permit.into_parts();
        self.authorize_delivery_record(authz, request).await
    }

    async fn collect_verified(
        &self,
        authz: &AuthzContext,
        owner: OwnerId,
        cited_object_id: Uuid,
        max_bytes: NonZeroU64,
    ) -> Result<VerifiedCitedBlob, CitedBlobReadError> {
        let (_, row) = self
            .authorize_read_record(
                authz,
                CitedBlobDeliveryRequest::Owner {
                    owner,
                    cited_object_id,
                },
            )
            .await?;
        // Reject from immutable metadata before constructing the S3 client or
        // issuing GET. The stream repeats this bound against the actual bytes.
        let bytes = collect_record_bytes(self, &row, max_bytes).await?;

        Ok(VerifiedCitedBlob {
            cited_object_id: row.cited_object_id,
            content_hash: row.content_hash,
            sha256: row.sha256,
            byte_len: row.byte_len,
            mime: row.mime,
            filename: row.filename,
            bytes,
        })
    }

    async fn collect_verified_for_goal(
        &self,
        authz: &AuthzContext,
        owner: OwnerId,
        goal: GoalHandle,
        fact_memory: MemoryId,
        cited_object_id: Uuid,
        max_bytes: NonZeroU64,
    ) -> Result<VerifiedCitedBlob, CitedBlobReadError> {
        let (_, row) = self
            .authorize_read_record(
                authz,
                CitedBlobDeliveryRequest::GoalPublication {
                    owner,
                    goal,
                    fact_memory,
                    cited_object_id,
                },
            )
            .await?;
        let bytes = collect_record_bytes(self, &row, max_bytes).await?;
        Ok(VerifiedCitedBlob {
            cited_object_id: row.cited_object_id,
            content_hash: row.content_hash,
            sha256: row.sha256,
            byte_len: row.byte_len,
            mime: row.mime,
            filename: row.filename,
            bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::testkit::{lazy_test_pool, store_config};
    use super::*;
    use proxiima_core::{AuthPath, UserId};

    fn record(bytes: &[u8]) -> BlobReadRecord {
        let sha256: [u8; 32] = Sha256::digest(bytes).into();
        BlobReadRecord {
            cited_object_id: Uuid::now_v7(),
            upload_id: Uuid::now_v7(),
            mounted_from_upload_id: None,
            content_hash: *blake3::hash(bytes).as_bytes(),
            bucket: "bucket".into(),
            object_store: "s3:aws/bucket".into(),
            object_key: "objects/owner/core/uploaded-blob-v1/hash".into(),
            sha256,
            byte_len: u64::try_from(bytes.len()).unwrap(),
            mime: "application/octet-stream".into(),
            filename: "blob.bin".into(),
            not_carried: None,
        }
    }

    #[tokio::test]
    async fn denial_happens_before_locator_lookup() {
        let store = CitedBlobStore::new(
            lazy_test_pool(),
            store_config(None, None),
            proxiima_storage_pg::PgPlatformScope::for_tests(),
        )
        .expect("test store");
        let allowed = OwnerId::from(UserId::new(Uuid::now_v7()));
        let denied = OwnerId::from(UserId::new(Uuid::now_v7()));
        let authz = AuthzContext::single_owner(&allowed, AuthPath::HostBearer);

        let error = store
            .collect_verified(&authz, denied, Uuid::now_v7(), NonZeroU64::new(1).unwrap())
            .await
            .expect_err("foreign owner denied");

        assert_eq!(error, CitedBlobReadError::AccessDenied);
    }

    #[tokio::test]
    async fn ceiling_rejects_from_metadata_before_streaming() {
        let row = record(b"four");
        let error = verify_body(
            aws_sdk_s3::primitives::ByteStream::from_static(b"four"),
            &row.digests(),
            NonZeroU64::new(3).unwrap(),
        )
        .await
        .expect_err("over-ceiling metadata rejected");

        assert_eq!(
            error,
            CitedBlobReadError::TooLarge {
                byte_len: 4,
                max_bytes: 3,
            }
        );
    }

    #[tokio::test]
    async fn truncated_body_returns_no_bytes() {
        let row = record(b"complete");
        let error = verify_body(
            aws_sdk_s3::primitives::ByteStream::from_static(b"short"),
            &row.digests(),
            NonZeroU64::new(64).unwrap(),
        )
        .await
        .expect_err("truncated body rejected");

        assert_eq!(
            error,
            CitedBlobReadError::IntegrityMismatch(CitedBlobIntegrityMismatch::ByteLength)
        );
    }

    #[tokio::test]
    async fn overlong_body_stops_at_the_first_extra_byte() {
        let row = record(b"four");
        let error = verify_body(
            aws_sdk_s3::primitives::ByteStream::from_static(b"five!"),
            &row.digests(),
            NonZeroU64::new(64).unwrap(),
        )
        .await
        .expect_err("overlong body rejected");

        assert_eq!(
            error,
            CitedBlobReadError::IntegrityMismatch(CitedBlobIntegrityMismatch::ByteLength)
        );
    }

    #[tokio::test]
    async fn digest_mismatch_returns_no_bytes() {
        let mut row = record(b"same-len");
        row.content_hash = [7; 32];
        let error = verify_body(
            aws_sdk_s3::primitives::ByteStream::from_static(b"same-len"),
            &row.digests(),
            NonZeroU64::new(64).unwrap(),
        )
        .await
        .expect_err("BLAKE3 mismatch rejected");
        assert_eq!(
            error,
            CitedBlobReadError::IntegrityMismatch(CitedBlobIntegrityMismatch::ContentHash)
        );

        let mut row = record(b"same-len");
        row.sha256 = [9; 32];
        let error = verify_body(
            aws_sdk_s3::primitives::ByteStream::from_static(b"same-len"),
            &row.digests(),
            NonZeroU64::new(64).unwrap(),
        )
        .await
        .expect_err("SHA-256 mismatch rejected");
        assert_eq!(
            error,
            CitedBlobReadError::IntegrityMismatch(CitedBlobIntegrityMismatch::Sha256)
        );
    }

    #[tokio::test]
    async fn valid_body_is_returned_only_after_all_checks() {
        let row = record(b"verified");
        let bytes = verify_body(
            aws_sdk_s3::primitives::ByteStream::from_static(b"verified"),
            &row.digests(),
            NonZeroU64::new(64).unwrap(),
        )
        .await
        .expect("valid body");

        assert_eq!(bytes, b"verified");
    }
}
