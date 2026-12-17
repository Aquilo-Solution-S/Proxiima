//! The proposal an upload's completion settles: mount an earlier payload of
//! the same file, read and hashed equal, or keep the upload's own object.
//!
//! No transaction is held across the reads. The completing transaction
//! checks the proposal again under its locks
//! (`Proxiima.Citations.settleProposal`).

use proxiima_core::OwnerId;
use proxiima_core::storage_ports::{ReuseProposal, VerifiedPayload};
use proxiima_storage_pg::access::upload_completion::{
    ReuseAction, earlier_receipts, integrity_refusal,
};
use sqlx::Row;
use uuid::Uuid;

use crate::error::BlobError;

use super::CitedBlobStore;
use super::digest::{LengthExpectation, Retain};
use super::keys::canonical_object_key;
use super::upload::{ObjectReadError, read_hashed_object};

/// The staged digests an earlier payload must hash to.
struct Staged {
    content_hash: Vec<u8>,
    sha256: Vec<u8>,
    byte_len: u64,
}

impl CitedBlobStore {
    /// Propose what the staged upload `upload_id`'s completion attaches its
    /// receipt to. Each earlier receipt of the file is compared on
    /// `Proxiima.Citations.reuseFields`; the payloads that may be mounted
    /// are read through to the end, in order of the upload that minted them,
    /// and the first that hashes equal is proposed
    /// (`Proxiima.Citations.reuseAction`). A payload that is missing, reads
    /// other bytes, or cannot be read at all is remembered as failed: reuse
    /// never costs the upload its completion, which then keeps its own
    /// object. The caller holds a stage slot, which bounds the reads.
    ///
    /// The reads go to this store's endpoint and bucket, and only for an
    /// upload of this store and bucket: the proposal names them, and the
    /// completion settles it only on such a receipt.
    ///
    /// # Errors
    ///
    /// A database failure, an upload not found for `owner`, an upload of
    /// another object store or bucket (before any read), and an earlier
    /// receipt of the file that records other bytes.
    pub(super) async fn propose_reuse_in_slot(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        owner: &OwnerId,
        upload_id: Uuid,
    ) -> Result<ReuseProposal, BlobError> {
        let mut tx = self.begin_owner_tx(owner_scope).await?;
        let staged = sqlx::query(
            "SELECT object_store, bucket, content_hash, sha256, expected_byte_len
               FROM proxiima_core.blob_uploads
              WHERE owner_id = $1 AND upload_id = $2",
        )
        .bind(owner.into_inner())
        .bind(upload_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(BlobError::Db)?
        .ok_or_else(|| BlobError::State("upload not found for Owner".into()))?;
        self.ensure_receipt_here(upload_id, staged.get("object_store"), staged.get("bucket"))?;
        let staged = match (
            staged.get::<Option<Vec<u8>>, _>("content_hash"),
            staged.get::<Option<Vec<u8>>, _>("sha256"),
        ) {
            (Some(content_hash), Some(sha256)) => Staged {
                content_hash,
                sha256,
                byte_len: super::rows::byte_len_from_column(staged.get("expected_byte_len"))?,
            },
            // Not staged: there is nothing to compare, and the completion
            // refuses it before it reads a proposal.
            _ => return Ok(ReuseProposal::own_object()),
        };
        let earlier = earlier_receipts(&mut tx, owner, upload_id).await?;
        tx.commit().await.map_err(BlobError::Db)?;

        if let Some(contradiction) = earlier
            .iter()
            .find(|receipt| receipt.candidate().action(true) == ReuseAction::RefuseIntegrity)
        {
            return Err(integrity_refusal(contradiction).into());
        }
        let mut failed: Vec<Uuid> = Vec::new();
        for receipt in &earlier {
            let candidate = receipt.candidate();
            if candidate.action(true) != ReuseAction::Mount || failed.contains(&receipt.mint) {
                continue;
            }
            let (verified, etag) = self.read_and_hash(&staged, receipt.mint).await;
            if candidate.action(verified) == ReuseAction::Mount {
                return Ok(ReuseProposal::Mount(VerifiedPayload::read_and_hashed(
                    self.store_id.clone(),
                    self.config.bucket.clone(),
                    receipt.mint,
                    receipt.upload_id,
                    etag,
                )));
            }
            failed.push(receipt.mint);
        }
        Ok(ReuseProposal::Own { failed })
    }

    /// Refuse an upload this store was not configured for: its reads and
    /// deletions would go to another endpoint or bucket than the receipt's.
    pub(super) fn ensure_receipt_here(
        &self,
        upload_id: Uuid,
        object_store: &str,
        bucket: &str,
    ) -> Result<(), BlobError> {
        if self.is_this_store(object_store, bucket) {
            Ok(())
        } else {
            Err(BlobError::State(format!(
                "upload {upload_id} is in object store {object_store} bucket {bucket}; \
                 this store is {} bucket {}",
                self.store_id, self.config.bucket
            )))
        }
    }

    /// Whether the payload minted by `mint` holds the staged bytes, read
    /// through to the end and hashed, and the entity tag the read returned.
    async fn read_and_hash(&self, staged: &Staged, mint: Uuid) -> (bool, Option<String>) {
        let key = canonical_object_key(mint);
        match read_hashed_object(
            self.client(),
            &self.config.bucket,
            &key,
            LengthExpectation::Declared(staged.byte_len),
            self.max_blob_bytes,
            Retain::DigestsOnly,
        )
        .await
        {
            Ok((read, etag)) => (
                read.blake3[..] == staged.content_hash[..]
                    && read.sha256[..] == staged.sha256[..]
                    && read.byte_len == staged.byte_len,
                etag,
            ),
            Err(ObjectReadError::Missing) => {
                tracing::warn!(store = %self.store_id, %mint, "an earlier payload of the file is missing; the upload keeps its own object");
                (false, None)
            }
            Err(ObjectReadError::Other(error)) => {
                tracing::warn!(store = %self.store_id, %mint, %error, "an earlier payload of the file could not be read; the upload keeps its own object");
                (false, None)
            }
        }
    }
}
