//! Integration tests sharing one binary, so they link once.
//! A suite that owns its process, or that CI or the docs select by
//! binary name, stays its own file beside this directory.

#[path = "../fixtures/example_engine.rs"]
mod example_engine;
#[path = "../fixtures/host_state/mod.rs"]
mod host_state_fixture;
#[path = "../fixtures/migrated_app.rs"]
mod migrated_app;
#[path = "../fixtures/setup_error.rs"]
mod setup_error;
#[path = "../fixtures/split_core_db.rs"]
mod split_core_db;

pub mod automatic_natural_key_pg;
pub mod boot_pg;
pub mod cold_unconfigured_pg;
pub mod core_mcp_pg;
pub mod delegated_authority_pg;
pub mod derived_supersession_pg;
pub mod detached_ingest_pg;
pub mod embedding_router_http;
pub mod erase_conversation_turns_pg;
pub mod erase_own_series_pg;
pub mod facade_goalwrite_surface;
pub mod facade_graph_surface_pg;
pub mod facade_one_dependency;
pub mod fact_without_table_pg;
pub mod feature_control_pg;
pub mod forget_note_pg;
pub mod forwarded_transfer_pg;
pub mod goal_collaboration_pg;
pub mod goal_group_audience_pg;
pub mod goal_metadata_pg;
pub mod goal_read_paths_pg;
pub mod goal_targeting_pg;
pub mod goal_work_pg;
pub mod goal_work_unit_pg;
pub mod host_membership_transaction_pg;
pub mod host_template_pg;
pub mod install_reference_pg;
pub mod install_sidecar_pg;
pub mod kind_rule_pg;
pub mod layered_router;
pub mod ledger_assignment_pg;
pub mod ledger_lineage_pg;
pub mod mcp_host_surface_pg;
pub mod memory_fork_pg;
pub mod migration_policy_pg;
pub mod not_transferable_pg;
pub mod object_purge_runtime_pg;
pub mod owner_column_boot_pg;
pub mod owner_inverse_reach_pg;
pub mod owner_rls_boot_pg;
pub mod owner_rls_installer_pg;
pub mod owner_rls_table_pg;
pub mod pending_migrations_pg;
pub mod pg_sidecar_columns_pg;
pub mod pg_sidecar_facade;
pub mod public_api_tiers;
pub mod publication_boot_pg;
pub mod publication_supervision_pg;
pub mod registry_conformance;
pub mod retention_pg;
pub mod retired_fact_boot_pg;
pub mod retired_fact_erase_pg;
pub mod runtime_grants_pg;
pub mod s3_restart_pg;
pub mod schema_evolution_goal_pg;
pub mod schema_evolution_pg;
pub mod scope_fence_pg;
pub mod sidecar_heads_pg;
pub mod spiice_migrations_pg;
pub mod spiice_sdk_conformance;
pub mod spiice_workers_pg;
pub mod stamp_follows_pg;
pub mod stateful_heads_pg;
pub mod system_witness_pg;
pub mod unit_of_work_authority_pg;
pub mod unit_of_work_host_state_pg;
pub mod unit_of_work_pg;
pub mod vector_index_http;
