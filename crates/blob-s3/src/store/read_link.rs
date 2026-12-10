//! The stock host's read link: one signed GET of one admitted cited object on
//! the public endpoint, valid for `Proxiima.Citations.signedLinkSeconds`. The
//! locator is signed into the link and goes nowhere else.

use std::time::Duration;

use aws_sdk_s3::presigning::PresigningConfig;
use proxiima_core::storage_ports::{AdmittedCitedBlobDelivery, CitedBlobDeliveryTarget};
use time::OffsetDateTime;

use super::CitedBlobStore;
use crate::BlobError;

/// How long a signed read link stays valid, and so a bearer.
const SIGNED_LINK_LIFETIME: Duration =
    Duration::from_secs(proxiima_core::ledger!(Proxiima.Citations.signedLinkSeconds));

/// Signs read links for the store's public endpoint with its key pair. It
/// exists only for a store with a public endpoint
/// ([`CitedBlobStore::read_link_signer`]).
#[derive(Clone)]
pub struct ReadLinkSigner {
    client: aws_sdk_s3::Client,
}

impl std::fmt::Debug for ReadLinkSigner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReadLinkSigner")
            .finish_non_exhaustive()
    }
}

/// One signed GET, when it stops working, and the file it reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedReadLink {
    pub read_url: String,
    pub expires_at: OffsetDateTime,
    pub filename: String,
    pub mime: String,
    pub byte_len: u64,
}

impl CitedBlobStore {
    /// The signer of read links on the public endpoint; `None` when the
    /// store has none, so no link is signed.
    #[must_use]
    pub fn read_link_signer(&self) -> Option<ReadLinkSigner> {
        self.config
            .public_signing_client()
            .map(|client| ReadLinkSigner { client })
    }
}

impl ReadLinkSigner {
    /// Sign one GET of the admitted object at `now`, valid for
    /// `Proxiima.Citations.signedLinkSeconds`, answered as an attachment of a
    /// non-renderable type. Each admission signs one link.
    ///
    /// # Errors
    ///
    /// [`BlobError::S3`] when the request cannot be signed.
    pub async fn sign(
        &self,
        admission: AdmittedCitedBlobDelivery,
        now: OffsetDateTime,
    ) -> Result<SignedReadLink, BlobError> {
        let (_, target) = admission.into_parts();
        self.sign_target(target, now).await
    }

    async fn sign_target(
        &self,
        target: CitedBlobDeliveryTarget,
        now: OffsetDateTime,
    ) -> Result<SignedReadLink, BlobError> {
        let sign =
            |error: &dyn std::fmt::Display| BlobError::S3(format!("sign read link: {error}"));
        // SigV4 dates are whole seconds; the answered expiry is the signed one.
        let now = now.replace_nanosecond(0).map_err(|error| sign(&error))?;
        let presigning = PresigningConfig::builder()
            .start_time(now.into())
            .expires_in(SIGNED_LINK_LIFETIME)
            .build()
            .map_err(|error| sign(&error))?;
        let signed = self
            .client
            .get_object()
            .bucket(target.bucket)
            .key(target.object_key)
            .response_content_disposition("attachment")
            .response_content_type("application/octet-stream")
            .presigned(presigning)
            .await
            .map_err(|error| sign(&error))?;
        Ok(SignedReadLink {
            read_url: signed.uri().to_owned(),
            expires_at: now + SIGNED_LINK_LIFETIME,
            filename: target.filename,
            mime: target.mime,
            byte_len: target.byte_len,
        })
    }
}

#[cfg(test)]
mod tests {
    use proxiima_core::{ObjectStoreId, OwnerId, UserId};
    use uuid::Uuid;

    use super::super::testkit::{lazy_test_pool, store_config};
    use super::*;

    fn store(public_endpoint_url: Option<&str>) -> CitedBlobStore {
        let config = crate::S3RuntimeConfig {
            public_endpoint_url: public_endpoint_url.map(ToOwned::to_owned),
            ..store_config(Some("https://objects.internal.example"), None)
        };
        CitedBlobStore::new(
            lazy_test_pool(),
            config,
            proxiima_storage_pg::PgPlatformScope::for_tests(),
        )
        .expect("a valid store")
    }

    fn target(upload_id: Uuid) -> CitedBlobDeliveryTarget {
        CitedBlobDeliveryTarget {
            cited_object_id: Uuid::now_v7(),
            owner: OwnerId::from(UserId::new(Uuid::now_v7())),
            upload_id,
            mounted_from_upload_id: None,
            object_store: ObjectStoreId::operator("test").expect("a store id"),
            bucket: "test-bucket".into(),
            object_key: format!("objects/{upload_id}"),
            content_hash: [0; 32],
            sha256: [0; 32],
            byte_len: 5,
            mime: "text/html".into(),
            filename: "page.html".into(),
        }
    }

    #[tokio::test]
    async fn a_store_without_a_public_endpoint_signs_no_link() {
        assert!(store(None).read_link_signer().is_none());
    }

    /// The link is a path-style GET on the public endpoint's origin, signed
    /// at `now` for the ledger's lifetime, answered as a download whatever
    /// the file's own type; the answer names the file.
    #[tokio::test]
    async fn a_link_is_one_download_on_the_public_endpoint_for_the_signed_lifetime() {
        let signer = store(Some("https://files.example"))
            .read_link_signer()
            .expect("a public endpoint");
        let upload_id = Uuid::now_v7();
        let now = OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap()
            + time::Duration::milliseconds(700);
        let link = signer.sign_target(target(upload_id), now).await.unwrap();
        let url = reqwest::Url::parse(&link.read_url).unwrap();
        assert_eq!(url.origin().ascii_serialization(), "https://files.example");
        assert_eq!(url.path(), format!("/test-bucket/objects/{upload_id}"));
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(query["X-Amz-Algorithm"], "AWS4-HMAC-SHA256");
        assert_eq!(query["X-Amz-Date"], "20270115T080000Z");
        assert_eq!(query["X-Amz-Expires"], "300");
        assert_eq!(query["response-content-disposition"], "attachment");
        assert_eq!(query["response-content-type"], "application/octet-stream");
        assert_eq!(
            link.expires_at,
            OffsetDateTime::from_unix_timestamp(1_800_000_300).unwrap()
        );
        assert_eq!(
            (link.filename.as_str(), link.mime.as_str(), link.byte_len),
            ("page.html", "text/html", 5)
        );
    }
}
