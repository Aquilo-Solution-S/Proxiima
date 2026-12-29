use proxiima_core::{EmbeddableEntityRef, GoalId, MemoryId, StorageError};

mod jobs;
mod ops;
mod passages;
mod reconcile;
pub(crate) use reconcile::{
    embedding_owner_page, embedding_owner_page_until, embedding_route_min_revisions_until,
    end_reconcile_backend, reconcile_embeddings_with_lease, reconcile_embeddings_with_platform,
    reconcile_embeddings_with_platform_until, reconcile_owner_embeddings, since_floor,
};
mod route_revision;
pub use route_revision::publish_embedding_route_revisions;
pub(crate) use route_revision::{
    RouteAdmission, RouteWrite, admit_held_route_tx, admit_read_routes_tx, admit_route_revision_tx,
    admit_write_routes_tx, advance_embedding_route_revision, embedding_catch_ups,
    embedding_route_min_revisions, hold_route_revision_tx, route_min_revision_tx,
    settle_embedding_catch_up, try_hold_route_revision_tx,
};
mod spaces;
pub(crate) use spaces::{
    RouteSpaces, embedding_coverage, enqueue_series_heads_in_tx, purge_embedding_spaces,
    purge_series_embedding_spaces_in_tx,
};
#[cfg(test)]
mod purge_lock_pg_tests;
#[cfg(test)]
mod route_publication_pg_tests;
#[cfg(test)]
mod tests;
mod text;
mod write;

pub(crate) use jobs::enqueue_embedding_jobs_in_tx;
#[cfg(test)]
use jobs::release_embedding_jobs;
#[cfg(any(test, feature = "testkit"))]
pub use jobs::{claim_embedding_jobs_sql_for_tests, reclaim_stale_embedding_jobs_sql_for_tests};
pub(crate) use jobs::{
    claim_pending_embedding_jobs, complete_embedding_job, count_embedding_job_status,
    defer_embedding_jobs_on_connection, embedding_job_diagnostics, enqueue_missing_embedding_jobs,
    fail_embedding_job, fail_embedding_job_permanently, list_missing_embeddings,
    reclaim_stale_embedding_jobs, release_embedding_jobs_on_connection, renew_embedding_jobs,
};
pub(crate) use ops::{
    embedding_ann_observability, embedding_job_backlog, sweep_orphan_embedding_rows,
    sweep_orphan_embedding_rows_with_lease,
};
pub(crate) use passages::nearest_passages_on_connection;
#[cfg(test)]
use reconcile::reconcile_embeddings;
#[cfg(any(test, feature = "testkit"))]
pub use reconcile::reconcile_embeddings_sql_for_tests;
pub use reconcile::{
    EmbeddingReconcileOptions, EmbeddingReconcileOutcome, EmbeddingReconcileScope,
};
#[cfg(any(test, feature = "testkit"))]
pub use spaces::embedding_coverage_sql_for_tests;
pub use text::load_embedding_text;
#[cfg(test)]
use text::load_embedding_texts;
pub(crate) use text::{
    load_embedding_text_on_connection, load_embedding_texts_on_connection,
    load_fact_text_on_connection,
};
pub(crate) use write::{
    EmbeddingHeadWrite, commit_remote_publish_heads, complete_embedding_job_claims,
    embedding_head_lock_keys, insert_embeddings, lock_embedding_keys_batch,
    lock_embedding_write_fences, prepare_remote_publish_intent, try_lock_embedding_key,
    validate_embedding_vectors, verify_embedding_job_claim,
};

/// The entity `id` names in a row that reads a memory's kind and leaves it
/// null for a Goal version, which has none.
fn embeddable_entity(
    kind: Option<crate::pg_enums::PgMemoryKind>,
    id: uuid::Uuid,
) -> EmbeddableEntityRef {
    match kind {
        Some(kind) => EmbeddableEntityRef::Memory {
            kind: kind.into(),
            memory_id: MemoryId::new(id),
        },
        None => EmbeddableEntityRef::Goal(GoalId::new(id)),
    }
}

fn ensure_nonnegative_limit(limit: i64) -> Result<i64, StorageError> {
    if limit < 0 {
        return Err(StorageError::ConstraintViolation(
            "limit must be nonnegative".into(),
        ));
    }
    Ok(limit)
}

fn usize_count(value: usize, name: &str) -> Result<u64, StorageError> {
    u64::try_from(value).map_err(|_| StorageError::Internal(format!("{name} count too large")))
}
