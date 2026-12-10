//! The booted runtime's host accessors, defined once.

use std::sync::Arc;

use proxiima_blob_s3::CitedBlobStore;
use proxiima_core::storage_ports::publication::{OriginScope, PublicationOriginEligibilityPort};
use proxiima_core::{Engine, OwnerId, SpiiceRegistryFrozen, SpiiceServiceError, SpiiceServices};
pub use proxiima_storage_pg::{HostMemoryForget, HostOwnerTransactions};
use proxiima_storage_pg::{PgHostStateEraseContext, PgPlatformScope, PgSidecarRegistryFrozen};
use sqlx::PgPool;

use crate::CoreMcpTools;

/// Host accessors of one booted runtime, reached the same way from every
/// handle on it: [`crate::BuiltProxiima::host`], [`crate::RunningProxiima::host`]
/// and [`crate::AppContext::host`].
///
/// Host API, not Spiice SDK. It carries no authority: the boot-held
/// [`crate::SystemAuthority`] and [`crate::HostStateMaintenanceAuthority`] stay
/// on `BuiltProxiima` / `RunningProxiima`, so a spiice handed an `AppContext`
/// cannot reach either. Cheap to clone — every handle is shared.
#[derive(Clone)]
pub struct ProxiimaHost {
    pub(crate) engine: Arc<Engine>,
    pub(crate) registry: Arc<SpiiceRegistryFrozen>,
    pub(crate) pool: PgPool,
    pub(crate) owner_transactions: HostOwnerTransactions,
    pub(crate) platform_scope: PgPlatformScope,
    pub(crate) pg_sidecars: Arc<PgSidecarRegistryFrozen>,
    pub(crate) erase_context: PgHostStateEraseContext,
    pub(crate) memory_forget: HostMemoryForget,
    pub(crate) origin_scope: OriginScope,
    pub(crate) publication_origin_eligibility: Arc<dyn PublicationOriginEligibilityPort>,
    pub(crate) blobs: Option<CitedBlobStore>,
    pub(crate) owner: Option<OwnerId>,
    pub(crate) services: SpiiceServices,
    /// What the object-purge feature last saw of the purge queue.
    pub(crate) object_purge_health: crate::object_maintenance::ObjectPurgeHealth,
    /// The background workers that ended before shutdown.
    pub(crate) ended_workers: crate::workers::EndedWorkers,
}

impl ProxiimaHost {
    #[must_use]
    pub const fn engine(&self) -> &Arc<Engine> {
        &self.engine
    }

    /// The boot-frozen spiice registry.
    #[must_use]
    pub const fn registry(&self) -> &Arc<SpiiceRegistryFrozen> {
        &self.registry
    }

    /// The configured engine `Owner`, if any.
    #[must_use]
    pub const fn owner(&self) -> Option<OwnerId> {
        self.owner
    }

    /// Typed services published to this runtime.
    ///
    /// Inside [`crate::SpiiceApp::services`] this is the host's own set
    /// ([`crate::RuntimeBuilder::services`]), so a spiice can build on a
    /// host-provided client. Everywhere after — [`crate::SpiiceApp::mount_http`],
    /// the served paths and the booted handles — it is the composed set every
    /// tool, request behavior, and worker sees: host, spiices, and substrate
    /// services.
    #[must_use]
    pub const fn services(&self) -> &SpiiceServices {
        &self.services
    }

    /// The owner-scoped transaction service for host-migrated extra tables.
    ///
    /// Use this inside [`crate::SpiiceApp::services`] to construct a typed store.
    /// Begin each operation with the authenticated caller and served owner.
    /// Atomic writes alongside a Fact use [`crate::UnitOfWork::apply_host_state`].
    #[must_use]
    pub fn owner_transactions_for_host(&self) -> HostOwnerTransactions {
        self.owner_transactions.clone()
    }

    /// The boot-validated platform scope for the host's own SQL adapters.
    ///
    /// Transactions begun from this scope use the platform role and are never
    /// handed to a spiice or tool.
    #[must_use]
    pub fn platform_scope_for_host(&self) -> PgPlatformScope {
        self.platform_scope.clone()
    }

    /// The sidecar registry this boot froze, for a host-owned store that
    /// has to reach the substrate through a storage verb.
    ///
    /// Handing over the boot's registry rather than composing a second one
    /// is the point: two compositions can disagree, and the one the write
    /// path used is the only one whose table list matches what is actually
    /// in the rows. A spiice erasing its own series does not need it:
    /// `UnitOfWork::erase_own_series` runs on the Engine's own.
    ///
    /// Cheap to clone — the entries live behind an `Arc`.
    #[must_use]
    pub fn pg_sidecars_for_host(&self) -> PgSidecarRegistryFrozen {
        self.pg_sidecars.as_ref().clone()
    }

    /// The full boot-frozen registry and callback required by a host that
    /// invokes physical memory erasure on its own storage. The context is
    /// opaque and grants no erase authority by itself. A spiice uses
    /// `UnitOfWork::erase_own_series`, which carries the Engine's own.
    #[must_use]
    pub fn host_state_erase_context_for_host(&self) -> PgHostStateEraseContext {
        self.erase_context.clone()
    }

    /// The memory forget a host runs on its own platform transaction, with
    /// the boot-frozen sidecar registry and surfaces. It grants nothing by
    /// itself: the caller supplies the platform connection.
    #[must_use]
    pub fn memory_forget_for_host(&self) -> HostMemoryForget {
        self.memory_forget.clone()
    }

    /// This installation's minted identity, for a host that forwards the
    /// outbox to its own broker: it stamps this on its copies, and its cleaner
    /// ignores any message that does not carry it (docs/host-integration.md).
    #[must_use]
    pub const fn origin_scope_for_host(&self) -> OriginScope {
        self.origin_scope
    }

    /// Narrow host-only provenance check for intake and backlog re-offer.
    /// The port reveals only eligible/ineligible for one typed owner/Fact
    /// pair, never Fact contents or a general core read capability.
    #[must_use]
    pub fn publication_origin_eligibility_for_host(
        &self,
    ) -> Arc<dyn PublicationOriginEligibilityPort> {
        self.publication_origin_eligibility.clone()
    }

    /// The registry's tools over this runtime's composed service set.
    #[must_use]
    pub fn core_mcp_tools(&self) -> CoreMcpTools {
        CoreMcpTools::new(self.engine.clone(), self.services.clone())
    }

    /// Same as [`Self::core_mcp_tools`], with a per-request
    /// [`SpiiceServices`] bag merged onto the boot set (`try_extend`).
    ///
    /// # Errors
    ///
    /// [`SpiiceServiceError::DuplicateService`] when `request` repeats a
    /// type already in the boot bag.
    pub fn core_mcp_tools_with_request_services(
        &self,
        request: SpiiceServices,
    ) -> Result<CoreMcpTools, SpiiceServiceError> {
        let mut services = self.services.clone();
        services.try_extend(request)?;
        Ok(CoreMcpTools::new(self.engine.clone(), services))
    }

    /// Test-only backend pool access for integration fixtures.
    #[cfg(any(test, feature = "testkit"))]
    #[must_use]
    pub const fn pool_for_tests(&self) -> &PgPool {
        &self.pool
    }

    /// A host over a lazy pool and an unbooted engine, for unit tests that
    /// exercise composition without storage.
    #[cfg(test)]
    pub(crate) fn for_tests(engine: Arc<Engine>) -> Self {
        Self {
            registry: Arc::new(engine.registry().clone()),
            engine,
            pool: PgPool::connect_lazy_with(sqlx::postgres::PgConnectOptions::new()),
            owner_transactions: HostOwnerTransactions::for_tests(),
            platform_scope: PgPlatformScope::for_tests(),
            pg_sidecars: Arc::default(),
            erase_context: PgHostStateEraseContext::for_surfaces_for_tests(
                proxiima_core::owner_inverse::OwnerSurfaces::from_surfaces(Vec::new()),
            )
            .expect("empty fixture registry has no host lifecycle tables"),
            memory_forget: HostMemoryForget::for_tests(),
            origin_scope: OriginScope::new(uuid::Uuid::nil()),
            publication_origin_eligibility: Arc::new(IneligibleForTests),
            blobs: None,
            owner: None,
            services: SpiiceServices::default(),
            object_purge_health: crate::object_maintenance::ObjectPurgeHealth::default(),
            ended_workers: crate::workers::EndedWorkers::default(),
        }
    }
}

impl std::fmt::Debug for ProxiimaHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxiimaHost")
            .field("pool", &self.pool)
            .field("blobs", &self.blobs)
            .field("owner", &self.owner)
            .field("services", &self.services)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
struct IneligibleForTests;

#[cfg(test)]
#[async_trait::async_trait]
impl PublicationOriginEligibilityPort for IneligibleForTests {
    async fn check_committed(
        &self,
        _original_owner: OwnerId,
        _fact_id: proxiima_core::MemoryId,
    ) -> Result<
        proxiima_core::storage_ports::publication::PublicationOriginEligibility,
        proxiima_core::StorageError,
    > {
        Ok(proxiima_core::storage_ports::publication::PublicationOriginEligibility::Ineligible)
    }

    async fn check_in_transaction(
        &self,
        _tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        _original_owner: OwnerId,
        _fact_id: proxiima_core::MemoryId,
    ) -> Result<
        proxiima_core::storage_ports::publication::PublicationOriginEligibility,
        proxiima_core::StorageError,
    > {
        Ok(proxiima_core::storage_ports::publication::PublicationOriginEligibility::Ineligible)
    }
}
