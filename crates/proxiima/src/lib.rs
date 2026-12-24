//! Embedded-engine facade: env config -> migrations -> compose -> start.
//!
//! Wraps the blessed `Engine::try_compose` embedding entry point
//! (`proxiima_core::engine`) for host binaries. Host wiring template:
//! `apps/proxiima-mcp`. Cohabitation contract: core, spiices, and the
//! host's own sqlx migrations share one database; core records into the
//! default `_sqlx_migrations` and each spiice into its own tracking table
//! (see the `migrations` module). Migration ledgers reject versions absent
//! from the composed binary unless the host explicitly opts in through
//! [`MissingMigrationPolicy`]. Host tables stay outside the core and
//! per-spiice schemas.
//!
//! # Public surface tiers
//!
//! This facade exposes two intentional, supported tiers:
//!
//! - **Host entry point (most hosts use only this):** [`Proxiima`], [`run`],
//!   [`RuntimeBuilder`]/[`RuntimeConfig`], and the `from_env` → migrate →
//!   compose → `build`/`run` flow. Every runtime feature starts when its
//!   config is present ([`Feature`], [`BootReport`]); the booted handle's
//!   host accessors are one [`ProxiimaHost`]. A host binary that just stands
//!   up the MCP server needs nothing below this line.
//! - **Spiice SDK:** the `proxiima-spiice` crate, which a spiice depends on
//!   alone; this facade re-exports it as [`spiice`] for host code. The SDK
//!   exposes payload traits, ids, `proxiima_spiice!`, `spiice_bundle!`,
//!   `Tool`/`ToolCtx`, payload reference declarations, sidecar macros/traits,
//!   registry types, and an owner-scoped transaction for the spiice's own
//!   tables ([`spiice::owner_transaction`]). It does not expose raw `PgPool`,
//!   raw storage verbs, or proofless append helpers. A spiice served as an
//!   app implements [`SpiiceApp`] through [`spiice_app!`], which is host tier.
//!   Host extra-table wiring uses [`ProxiimaHost::owner_transactions_for_host`]
//!   via [`AppContext::host`] inside [`SpiiceApp::services`]. The store begins
//!   each operation with the authenticated caller and served owner. Atomic host-state with
//!   Fact writes uses [`crate::UnitOfWork::apply_host_state`] on a
//!   startup-registered [`crate::PgHostStateParticipant`].
//!   Spiice crates should avoid direct `proxiima-core` / `proxiima-storage-pg`
//!   dependencies except backend-owned adapters explicitly outside the stable
//!   SDK boundary.
//!
//! One rule governs both tiers: a type that appears in a public signature of
//! this facade is nameable through it, in the tier of the signature that
//! exposes it. A host-tier signature gets its types at the root (`host.rs`
//! groups them by the signature that needs them); a Spiice SDK signature gets
//! its types in `proxiima-spiice` ([`spiice::HostStateEraseDisposition`], for
//! [`spiice::EraseRule::HostState`], is the latest). Host-only names stay out of
//! the SDK. Third-party crates stay the host's own dependencies, with one
//! exception: [`rmcp`] is re-exported at the version and feature set the
//! workspace pins, because a host implements its `ServerHandler` around
//! [`DynamicHandler`].
//!
//! Nothing finds a signature whose type is missing from the facade: a host or
//! spiice that cannot write the name down is the report.
//!
//! The host-only capability and its permit cannot be caller-constructed:
//!
//! ```compile_fail
//! use proxiima::HostStateMaintenanceAuthority;
//! let _authority = HostStateMaintenanceAuthority::new();
//! ```
//!
//! ```compile_fail
//! fn clone_authority(authority: &proxiima::HostStateMaintenanceAuthority) {
//!     let _copy = Clone::clone(authority);
//! }
//! ```
//!
//! ```compile_fail
//! use proxiima::{
//!     HostStateParticipantId, HostStateWriteOrigin, HostStateWritePermit, OwnerId, StateSurfaceName,
//! };
//! let _permit = HostStateWritePermit::new(
//!     OwnerId::from(proxiima::UserId::new(uuid::Uuid::nil())),
//!     HostStateParticipantId::new("fixture"),
//!     &[StateSurfaceName::new("fixture.state")],
//!     HostStateWriteOrigin::Maintenance,
//! );
//! ```

//! ```compile_fail
//! use proxiima::{HostStateWriteOrigin, HostStateWritePermit};
//! fn overwrite_origin(permit: &mut HostStateWritePermit) {
//!     permit.origin = HostStateWriteOrigin::Maintenance;
//! }
//! ```
//!
//! A host-state stamp cannot be widened into an ordinary owner write permit:
//!
//! ```compile_fail
//! use proxiima::HostStateWritePermit;
//! fn widen(permit: HostStateWritePermit) -> proxiima_core::storage_ports::OwnerWritePermit {
//!     permit.into()
//! }
//! ```
//!
//! The maintenance unit exposes only `apply_host_state` and `commit`. It has
//! no cognitive write or read methods:
//!
//! ```compile_fail,E0599
//! # use proxiima_core::FactPayload;
//! # use proxiima_core::engine::FactWrite;
//! async fn fact<P: FactPayload + Clone>(
//!     unit: &mut proxiima::HostStateUnitOfWork<'_>, write: FactWrite<'_, P>,
//! ) {
//!     let _ = unit.ingest_fact(write).await;
//! }
//! ```
//!
//! ```compile_fail,E0599
//! # use proxiima_core::GoalPayload;
//! # use proxiima_core::verbs::goal_write::GoalCreateRequest;
//! async fn goal<P: GoalPayload>(
//!     unit: &mut proxiima::HostStateUnitOfWork<'_>, request: GoalCreateRequest<P>,
//! ) {
//!     let _ = unit.create_goal(request).await;
//! }
//! ```
//!
//! ```compile_fail,E0599
//! # use proxiima_core::{OwnerId, SchemaId};
//! async fn read_head(
//!     unit: &mut proxiima::HostStateUnitOfWork<'_>, owner: OwnerId, schema: &SchemaId,
//! ) {
//!     let _ = unit.owned_series_head_memory_id(owner, schema, "example.note", &[]).await;
//! }
//! ```
//!
//! ```compile_fail,E0599
//! # use proxiima_core::{MemoryId, OwnerId};
//! async fn forget(unit: &mut proxiima::HostStateUnitOfWork<'_>, owner: OwnerId, id: MemoryId) {
//!     let _ = unit.forget(owner, id).await;
//! }
//! ```

mod app;
#[cfg(feature = "auth-oidc")]
pub mod auth;
mod boot;
mod config;
mod connected_storage;
mod core_mcp;
#[cfg(feature = "openai-compat-embed")]
pub mod embedding_router_http;
mod export_archive;
mod features;
mod health;
pub mod host;
mod http_client;
mod in_process_outbox;
mod mcp_edge;
mod metrics;
mod migrations;
mod object_maintenance;
mod outbox_http;
mod outbox_test_fixture;
mod owner_access;
mod proxiima_host;
mod read_url;
mod retention_http;
mod runtime;
mod runtime_config;
mod runtime_grants;
pub mod settings;
#[cfg(feature = "testkit")]
pub mod testkit;
pub mod vector_index_http;
mod workers;

pub use export_archive::{
    ArchiveFileEntries, FILES_PREFIX, MISSING_ENTRY, OWNER_EXPORT_ENTRY, OwnerExportArchive,
    OwnerExportArchiveError, open_owner_export_archive,
};
pub use host::*;
pub use object_maintenance::{ObjectMaintenanceOutcome, object_maintenance_pass};
pub use proxiima_core::authz::SystemAuthority;
/// Declares a host's own settings ([`SpiiceApp::settings`]).
pub use proxiima_core::settings;
pub use proxiima_spiice as spiice;
/// A store's chunk vectors in Qdrant, for [`RuntimeBuilder::qdrant_vector_index`].
#[cfg(feature = "vector-qdrant")]
pub use proxiima_vector_qdrant as vector_qdrant;

/// One Owner per embedded host: a Group principal.
///
/// This is the single place embedded hosts construct `Owner`. `Owner` is
/// `OwnerId` and carries no org scalar: tenancy is a spiice/app concern,
/// not a substrate one.
#[must_use]
pub fn company_owner(id: uuid::Uuid) -> OwnerId {
    OwnerId::from(GroupId::new(id))
}

#[cfg(test)]
mod tests {
    use proxiima_core::OwnerId;

    #[test]
    fn company_owner_is_the_bare_company_id() {
        let id = uuid::Uuid::now_v7();
        let owner = super::company_owner(id);
        assert_eq!(owner, OwnerId::new(id));
        assert_eq!(owner.as_group().into_inner(), id);
    }
}
