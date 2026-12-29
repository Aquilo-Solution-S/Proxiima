//! Per-verb PG implementations.
//!
//! Each module exposes `pub(crate)` async functions with the same
//! shape as the narrow storage-port methods. The `PgStorage` port
//! impls in `lib.rs` are thin delegation layers over these.

pub(crate) mod active_goals;
pub(crate) mod consolidate;
pub(crate) mod content;
pub(crate) mod decision_proof;
#[cfg(any(test, feature = "testkit"))]
pub use decision_proof::noted_sentences_sql_for_tests;
pub(crate) mod decision_sentences;
// Nothing in here is API any more: the derive verb is the body of the
// memory-write ports. The module stays visible to the crate only.
pub(crate) mod derive_append;
pub(crate) mod erased_conversations;
pub mod fact_embeddings;
pub(crate) mod fact_ingest;
pub mod forget;
pub(crate) mod goal_forget;
pub mod goal_timeseries;
pub(crate) mod goal_work;
pub(crate) mod goal_write;
pub(crate) mod ingest_receipt;
pub(crate) mod maintenance;
pub(crate) mod memory_fork;
pub(crate) mod memory_timeseries;
pub(crate) mod owner_erase;
pub(crate) mod owner_export;
pub(crate) mod owner_import;
pub(crate) mod owner_reads;
pub(crate) mod publication_outbox;
#[cfg(any(test, feature = "testkit"))]
pub use publication_outbox::{fresh_backlog_estimate_sql_for_tests, prune_published_sql_for_tests};
pub mod query;
pub mod query_timeseries;
pub(crate) mod request_keys;
pub(crate) mod retention;
pub(crate) mod series_erase;
#[cfg(any(test, feature = "testkit"))]
pub use series_erase::conversation_turns_before_sql_for_tests;
pub(crate) mod sketch;
pub(crate) mod source_cursors;
pub(crate) mod turn_ingest;
