//! The store every replica shares for vector search continuation plans.

use uuid::Uuid;

use crate::storage::StorageError;

/// Page one's frozen search plan as the store keeps it: the two fingerprints
/// a continuation is checked against, and the plan's body, which only the
/// search that froze it reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchContinuationPlan {
    /// The query, mode, filters, order, stores and searched Owners, without
    /// any route: what a continuation can check before it looks up a route.
    pub base_fingerprint: String,
    /// The base plus each lane Owner's route binding: the cursor's
    /// fingerprint.
    pub fingerprint: String,
    pub body: Vec<u8>,
}

/// Search continuation plans shared by every replica of a store, so a
/// vector-scored search pages on whichever replica serves its next page.
///
/// The store keeps a plan for `Proxiima.Search.continuationPlanTtlSeconds`
/// after it was stored or last continued, and removes plans past that and
/// the least recently continued plans beyond
/// `Proxiima.Search.continuationPlanMaxEntries` and
/// `Proxiima.Search.continuationPlanMaxBytes` itself.
#[async_trait::async_trait]
pub trait SearchContinuationPort: Send + Sync {
    /// Keep `plan` under the random handle `plan_id`.
    async fn store_search_continuation(
        &self,
        plan_id: Uuid,
        plan: &SearchContinuationPlan,
    ) -> Result<(), StorageError>;

    /// The live plan under `plan_id`, without extending its life: the
    /// continuation has not proven its routes yet.
    async fn peek_search_continuation(
        &self,
        plan_id: Uuid,
    ) -> Result<Option<SearchContinuationPlan>, StorageError>;

    /// Extend the life of the live plan under `plan_id` when it was frozen
    /// for `fingerprint`, and answer whether it was.
    async fn continue_search_continuation(
        &self,
        plan_id: Uuid,
        fingerprint: &str,
    ) -> Result<bool, StorageError>;
}
