//! `Query` verb — paginated read starting at `memory_head` / `goal_head`.
//! Payload projection: selected rows hydrate through typed PG sidecar loaders.

mod citations;
mod counts;
mod earlier_goal_words;
mod edges;
mod embedding_candidates;
mod forgotten;
mod goal_link_rows;
mod goals;
mod lineage;
mod memories;
mod retracted_grounds;
mod rows;
mod search;
mod series_handle;
mod sidecar_heads;
mod surroundings;
mod turns_apart;
mod why;

use proxiima_core::verbs::query::QueryRequest;

fn page_fetch_limit(req: &QueryRequest) -> u64 {
    // `Proxiima.Query.memoryPageExtraRows`.
    u64::from(req.limit) + u64::from(req.entity_kind.is_some())
}

pub(crate) use citations::citations_of_facts_on_connection;
pub(crate) use citations::facts_citing_object_on_connection;
pub(crate) use counts::count_memories_on_connection;
#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
pub use counts::live_heads_count_sql_for_tests;
pub(crate) use earlier_goal_words::earlier_goal_words_on_connection;
#[cfg(any(test, feature = "testkit"))]
pub use edges::inbound_pin_sql_for_tests;
pub(crate) use edges::{
    load_inbound_pin_nodes_on_connection, load_pin_nodes_on_connection,
    load_visible_goal_ids_on_connection,
};
pub(crate) use forgotten::forgotten_on_connection;
pub(crate) use goal_link_rows::goal_link_rows_on_connection;
#[cfg(any(test, feature = "testkit"))]
pub use goals::goal_page_sql_for_tests;
#[cfg(any(test, feature = "testkit"))]
pub use lineage::{ancestor_hop_sql_for_tests, descendant_hop_sql_for_tests};
pub(crate) use lineage::{
    external_edges_on_connection, lineage_nodes_on_connection, unread_targets_on_connection,
    walk_memory_lineage_on_connection,
};
pub(crate) use memories::query_memories_on_connection;
#[cfg(any(test, feature = "testkit"))]
pub use memories::{memory_page_sql_for_tests, memory_page_sql_for_tests_with_schemas};
#[cfg(any(test, feature = "testkit"))]
pub(crate) use retracted_grounds::list_retracted_grounds_with_bounds_on_connection;
#[cfg(any(test, feature = "testkit"))]
pub use retracted_grounds::{
    explain_retracted_grounds_forgotten_probe_for_tests,
    retracted_grounds_forward_window_sql_for_tests, retracted_grounds_reverse_window_sql_for_tests,
};
pub(crate) use retracted_grounds::{
    list_retracted_grounds_on_connection, retracted_grounds_for_ids_on_connection,
};
pub(crate) use search::Searched;
pub(crate) use search::load_turns_around_on_connection;
pub(crate) use search::observed_window_sql;
pub(crate) use search::search_memories;
pub(crate) use search::{
    LexicalCandidates, RankedCandidates, StagedCandidates, SubstringCandidates, probe_limit_sql,
    projection_ranked_candidates, projection_substring_candidates,
};
#[cfg(any(test, feature = "testkit"))]
pub use search::{
    conversation_listing_sql_for_tests, goal_visible_memories_sql_for_tests,
    observed_listing_sql_for_tests, ranked_candidate_sql_for_tests,
    ranked_projection_sql_for_tests, search_admit_sql_for_tests, search_owners_sql_for_tests,
    semantic_candidate_admission_sql_for_tests, staged_candidate_sql_for_tests,
    staged_probe_sql_for_tests, substring_candidate_sql_for_tests, substring_sql_for_tests,
    turns_around_sql_for_tests,
};
#[cfg(any(test, feature = "testkit"))]
pub use series_handle::explain_owned_head_handle_for_tests;
pub(crate) use series_handle::{owned_head_handle, owned_head_memory_id, push_atom};
pub(crate) use sidecar_heads::sidecar_heads_by_key_on_connection;
pub(crate) use surroundings::surrounding_pins_on_connection;
#[cfg(any(test, feature = "testkit"))]
pub use surroundings::surrounding_pins_sql_for_tests;
pub(crate) use turns_apart::turns_apart_on_connection;
pub(crate) use why::{
    conversation_turns_on_connection, decision_sentences_on_connection, givable,
    why_rows_on_connection,
};

#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
#[must_use]
pub fn set_hnsw_search_sql_for_tests(tuning: &crate::tuning::PgTuning) -> proxiima_core::SqlText {
    crate::pgvector::set_hnsw_search_sql(tuning)
}
