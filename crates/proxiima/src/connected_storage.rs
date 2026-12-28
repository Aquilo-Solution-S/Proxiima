//! The storage-only facade used by one-shot commands.

use proxiima_blob_s3::{CitedBlobStore, UploadExpirySweepOutcome};
use proxiima_core::{
    EmbeddingAnnObservability, EmbeddingOrphanSweepOutcome, StorageError, authz::SystemAuthority,
};
use proxiima_storage_pg::{
    ColdPurgeRetryOptions, ColdPurgeRetryOutcome, EmbeddingMaintenanceLock,
    EmbeddingReconcileOptions, EmbeddingReconcileOutcome, PgStorage, StorageMaintenanceLock,
};

use crate::HostOwnerTransactions;

/// Validated storage for one-shot maintenance commands and extra-table adapters.
///
/// ```compile_fail,E0599
/// fn pool(storage: &proxiima::ConnectedStorage) {
///     let _ = storage.clone_pool_for_backend();
/// }
/// ```
#[derive(Debug)]
pub struct ConnectedStorage(pub(crate) PgStorage);

impl ConnectedStorage {
    /// Open transactions for the authenticated caller and served owner.
    #[must_use]
    pub fn owner_transactions_for_host(&self) -> HostOwnerTransactions {
        self.0.owner_transactions_for_host()
    }

    /// Take the embedding maintenance lease, or return `None` if held.
    ///
    /// # Errors
    /// Returns storage errors from the lease transaction.
    pub async fn try_embedding_maintenance_lock(
        &self,
    ) -> Result<Option<EmbeddingMaintenanceLock>, StorageError> {
        self.0.try_embedding_maintenance_lock().await
    }

    /// Drain up to `limit` payable host vector-index debt rows, returning how
    /// many were settled (`0` when no payable debt remains). A local-vector
    /// store owes nothing: it discards the rows, and counts them. Call in a loop
    /// until `0` before running a cutover sweep so pre-existing metadata debt
    /// never masks a lost head.
    ///
    /// # Errors
    /// Returns storage or host vector-index errors from the drain.
    pub async fn drain_vector_index_debt(&self, limit: i64) -> Result<u64, StorageError> {
        self.0.drain_vector_index_debt(limit).await
    }

    /// Sweep orphan embedding rows and repair divergent vector-index heads.
    ///
    /// # Errors
    /// Returns storage errors from the sweep.
    pub async fn sweep_orphan_embedding_rows(
        &self,
    ) -> Result<EmbeddingOrphanSweepOutcome, StorageError> {
        self.0.sweep_orphan_embedding_rows().await
    }

    /// [`Self::sweep_orphan_embedding_rows`] fenced by `lock` inside the
    /// database orphan-sweep transaction and before each remote vector-index
    /// sweep page.
    ///
    /// # Errors
    /// Returns [`StorageError::Unavailable`] if `lock` is lost, or storage
    /// errors from the sweep.
    pub async fn sweep_orphan_embedding_rows_with_lock(
        &self,
        lock: &EmbeddingMaintenanceLock,
    ) -> Result<EmbeddingOrphanSweepOutcome, StorageError> {
        self.0.sweep_orphan_embedding_rows_with_lock(lock).await
    }

    /// Sweep up to `max_pages` pages of the host vector index starting strictly
    /// after `after`, returning a continuation cursor when more pages remain.
    /// Passing `max_pages == 0` performs no work and echoes `after` as `next`
    /// without indicating exhaustion; pass `max_pages >= 1` when paging.
    ///
    /// # Errors
    /// Returns storage errors from the sweep.
    pub async fn sweep_vector_index_slice(
        &self,
        after: Option<&proxiima_core::storage_ports::VectorKey>,
        max_pages: u32,
    ) -> Result<proxiima_core::storage_ports::VectorIndexSweepOutcome, StorageError> {
        self.0.sweep_vector_index_slice(after, max_pages).await
    }

    /// Enqueue missing embeddings under the supplied maintenance options.
    ///
    /// # Errors
    /// Returns storage errors from reconciliation.
    pub async fn reconcile_embeddings(
        &self,
        options: EmbeddingReconcileOptions<'_>,
    ) -> Result<EmbeddingReconcileOutcome, StorageError> {
        self.0.reconcile_embeddings(options).await
    }

    /// Enqueue missing embeddings under the supplied maintenance options while
    /// fencing every reclaim and enqueue transaction on `lock`.
    ///
    /// # Errors
    /// Returns [`StorageError::Unavailable`] if `lock` is lost, or storage
    /// errors from reconciliation.
    pub async fn reconcile_embeddings_with_lock(
        &self,
        options: EmbeddingReconcileOptions<'_>,
        lock: &EmbeddingMaintenanceLock,
    ) -> Result<EmbeddingReconcileOutcome, StorageError> {
        self.0.reconcile_embeddings_with_lock(options, lock).await
    }

    /// Enqueue missing embeddings across every Owner's configured write spaces
    /// (`current` then `next`) from `router`, verifying `lock` before each
    /// owner page and inside every reclaim and enqueue transaction.
    ///
    /// # Errors
    /// Returns [`StorageError::Unavailable`] if `lock` is lost, or storage
    /// errors from owner paging or reconciliation.
    pub async fn reconcile_embeddings_with_router(
        &self,
        router: &dyn proxiima_core::embedding::EmbeddingRouter,
        scope: proxiima_core::EmbeddingReconcileScope,
        limit: Option<i64>,
        non_embeddable_schemas: &[String],
        lock: &EmbeddingMaintenanceLock,
    ) -> Result<EmbeddingReconcileOutcome, StorageError> {
        self.0
            .reconcile_embeddings_with_router(router, scope, limit, non_embeddable_schemas, lock)
            .await
    }

    /// Read embedding backlog, orphan counts and the recall canary.
    ///
    /// # Errors
    /// Returns storage errors from the observability reads.
    pub async fn embedding_ann_observability(
        &self,
    ) -> Result<EmbeddingAnnObservability, StorageError> {
        self.0.embedding_ann_observability().await
    }

    /// Take the storage maintenance lease, or return `None` if held.
    ///
    /// # Errors
    /// Returns storage errors from the lease transaction.
    pub async fn try_storage_maintenance_lock(
        &self,
    ) -> Result<Option<StorageMaintenanceLock>, StorageError> {
        self.0.try_storage_maintenance_lock().await
    }

    /// Drain a bounded batch of due purge debts for the wired object store.
    ///
    /// # Errors
    /// Returns storage errors from the drain or a refusal for invalid options.
    pub async fn retry_cold_object_purges(
        &self,
        options: ColdPurgeRetryOptions,
    ) -> Result<ColdPurgeRetryOutcome, StorageError> {
        self.0.retry_cold_object_purges(options).await
    }

    /// Take the backend storage for a fixture that needs its pool or engine ports.
    #[cfg(feature = "testkit")]
    #[must_use]
    pub fn into_pg_storage_for_tests(self) -> PgStorage {
        self.0
    }
}

/// An expired-upload sweep bound to the object store of a storage command.
#[derive(Debug)]
pub struct StorageUploadSweeper {
    pub(crate) blobs: CitedBlobStore,
    pub(crate) authority: SystemAuthority,
}

impl StorageUploadSweeper {
    /// Expire up to `limit` uploads. Failed purges remain owed to the drain.
    ///
    /// # Errors
    /// Returns storage errors while finding or expiring uploads.
    pub async fn sweep_expired_uploads(
        &self,
        limit: u32,
    ) -> Result<UploadExpirySweepOutcome, StorageError> {
        self.blobs
            .sweep_expired_uploads(&self.authority, limit)
            .await
    }
}
