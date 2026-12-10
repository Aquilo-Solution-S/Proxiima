//! Verified reads: the stored object streamed through the core's
//! [`AdmittedBlobRead`], which checks its length and digests as it passes.

use std::num::NonZeroU64;

use proxiima_core::storage_ports::{
    AdmittedBlobRead, CitedBlobDeliveryPermit, CitedBlobDeliveryRequest, CitedBlobDeliveryTarget,
    CitedBlobIntegrityMismatch, CitedBlobReadError, CitedBlobReadPort, VerifiedCitedBlobRead,
};
use proxiima_core::{AuthzContext, GoalHandle, MemoryId, OwnerId};
use uuid::Uuid;

use super::CitedBlobStore;
use super::rows::BlobReadRecord;

// `Proxiima.Citations.verifiedReadOrder`.
async fn open_record(
    store: &CitedBlobStore,
    row: BlobReadRecord,
    max_bytes: NonZeroU64,
) -> Result<VerifiedCitedBlobRead, CitedBlobReadError> {
    // Reject from immutable metadata before issuing GET.
    let admitted = AdmittedBlobRead::admit(row.digests(), max_bytes)?;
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
    Ok(VerifiedCitedBlobRead {
        cited_object_id: row.cited_object_id,
        mime: row.mime,
        filename: row.filename,
        bytes: admitted.read(object.body.into_async_read()),
    })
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

    async fn open_verified(
        &self,
        authz: &AuthzContext,
        owner: OwnerId,
        cited_object_id: Uuid,
        max_bytes: NonZeroU64,
    ) -> Result<VerifiedCitedBlobRead, CitedBlobReadError> {
        let (_, row) = self
            .authorize_read_record(
                authz,
                CitedBlobDeliveryRequest::Owner {
                    owner,
                    cited_object_id,
                },
            )
            .await?;
        open_record(self, row, max_bytes).await
    }

    async fn open_verified_for_goal(
        &self,
        authz: &AuthzContext,
        owner: OwnerId,
        goal: GoalHandle,
        fact_memory: MemoryId,
        cited_object_id: Uuid,
        max_bytes: NonZeroU64,
    ) -> Result<VerifiedCitedBlobRead, CitedBlobReadError> {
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
        open_record(self, row, max_bytes).await
    }
}

#[cfg(test)]
mod tests {
    use super::super::testkit::{lazy_test_pool, store_config};
    use super::*;
    use proxiima_core::{AuthPath, UserId};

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
            .open_verified(&authz, denied, Uuid::now_v7(), NonZeroU64::new(1).unwrap())
            .await
            .expect_err("foreign owner denied");

        assert_eq!(error, CitedBlobReadError::AccessDenied);
    }
}
