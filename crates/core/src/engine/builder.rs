use std::sync::Arc;

use tokio::sync::RwLock;

use super::Engine;
use crate::SpiiceRegistryError;
use crate::authz::{
    DelegationRuntimeAuthority, DelegationRuntimeBinding, SystemAuthority, SystemAuthorityBinding,
};
use crate::publication::{PublicationConfig, PublicationError};
use crate::storage_ports::{EngineStoragePorts, StoragePorts};
use crate::verbs::schema::SpiiceRegistryFrozen;

impl Engine {
    /// Build an engine with the deployment's publication source and bounds.
    ///
    /// # Errors
    ///
    /// Returns a publication error when a listenable schema requires a source.
    pub fn new(
        registry: SpiiceRegistryFrozen,
        storage: StoragePorts,
        publication: PublicationConfig,
    ) -> Result<Self, PublicationError> {
        publication.validate_against(registry.listenable_schema_ids())?;
        Ok(Self {
            registry,
            system_authority_binding: SystemAuthorityBinding::fresh(),
            delegation_runtime_binding: DelegationRuntimeBinding::fresh(),
            storage: EngineStoragePorts::from(storage),
            embedding_router: None,
            import_objects: None,
            embedding_runtime_policy: crate::embedding::EmbeddingRuntimePolicy::default(),
            embedding_control: Arc::new(super::embeddings::EmbeddingControl::default()),
            refresh_shutdown: tokio::sync::watch::channel(()).0,
            publication,
            mcp_url: Arc::new(RwLock::new(None)),
        })
    }

    /// Assemble an engine with the fixed test publication source.
    ///
    /// # Panics
    ///
    /// Panics if the test publication configuration is invalid.
    #[cfg(any(test, feature = "testkit"))]
    #[doc(hidden)]
    #[must_use]
    pub fn new_or_panic_for_tests(registry: SpiiceRegistryFrozen, storage: StoragePorts) -> Self {
        let source = "urn:proxiima:test"
            .parse()
            .expect("valid test publication source");
        Self::new(registry, storage, PublicationConfig::new(source))
            .expect("valid test engine configuration")
    }

    /// Split out the host-held System write witness while the caller still
    /// owns the engine value. Tool contexts receive only shared engine handles,
    /// so they cannot extract this after boot.
    #[must_use]
    pub fn into_system_authority(self) -> (Self, SystemAuthority) {
        let authority = SystemAuthority::new(self.system_authority_binding.clone());
        (self, authority)
    }

    /// Split out both boot-only runtime witnesses while the caller still owns
    /// the Engine. The delegation witness has no accessor and is withheld
    /// from tool/worker contexts after composing the one bound service set.
    #[doc(hidden)]
    #[must_use]
    pub fn into_runtime_authorities(self) -> (Self, SystemAuthority, DelegationRuntimeAuthority) {
        let system = SystemAuthority::new(self.system_authority_binding.clone());
        let delegation = DelegationRuntimeAuthority::new(self.delegation_runtime_binding.clone());
        (self, system, delegation)
    }

    /// Test-only infallible composite assembly.
    ///
    /// Production hosts call [`Self::try_compose`] and propagate the typed
    /// registry error.
    ///
    /// # Panics
    ///
    /// Panics if registry registration or freeze fails.
    #[cfg(any(test, feature = "testkit"))]
    #[doc(hidden)]
    #[must_use]
    pub fn compose_or_panic_for_tests(
        storage: StoragePorts,
        register: impl FnOnce(&mut crate::SpiiceRegistry),
    ) -> Self {
        let mut registry = crate::SpiiceRegistry::new();
        register(&mut registry);
        Self::new_or_panic_for_tests(registry.freeze_or_panic_for_tests(), storage)
    }

    /// One-call composite assembly: build a [`crate::SpiiceRegistry`],
    /// hand it to `register` for each linked spiice's `register` fn,
    /// freeze it, and wire the engine over `storage`. Authentication lives
    /// at the transport edge; chain `with_*` builders on the result for MCP,
    /// providers, and tuning.
    ///
    /// Migrations are NOT run here — the host runs substrate and
    /// per-spiice migrators against its pool before composing.
    ///
    /// # Errors
    ///
    /// Returns a registry error from spiice registration or freeze, or a
    /// publication configuration error when a listenable schema requires a source.
    pub fn try_compose(
        storage: StoragePorts,
        publication: PublicationConfig,
        register: impl FnOnce(&mut crate::SpiiceRegistry) -> Result<(), SpiiceRegistryError>,
    ) -> Result<Self, SpiiceRegistryError> {
        let mut registry = crate::SpiiceRegistry::new();
        register(&mut registry)?;
        Ok(Self::new(registry.try_freeze()?, storage, publication)?)
    }

    /// Get a reference to the schema registry.
    #[must_use]
    pub fn registry(&self) -> &SpiiceRegistryFrozen {
        &self.registry
    }

    /// Install the host's embedding router: every write, drain and search
    /// embeds through the route of the Owner whose memories it touches.
    /// Without one, nothing is embedded and search is lexical.
    #[must_use]
    pub fn with_embedding_router(
        mut self,
        router: Arc<dyn crate::embedding::EmbeddingRouter>,
    ) -> Self {
        self.embedding_router = Some(router);
        self
    }

    /// Install the object store this engine's boot assembled, which places
    /// the files of an owner archive [`Self::import_owner_archive`] imports.
    /// It answers only to this engine's boot once the boot binds it.
    #[must_use]
    pub fn with_import_object_store(
        mut self,
        store: Arc<dyn crate::owner_inverse::ImportObjectStore>,
    ) -> Self {
        self.import_objects = Some(store);
        self
    }

    /// Set provider batching and durable-claim lifecycle policy for the
    /// installed embedding clients. Direct core composition defaults to the
    /// generic finite policy; hosts should pass their resolved deployment
    /// policy explicitly.
    #[must_use]
    pub const fn with_embedding_runtime_policy(
        mut self,
        policy: crate::embedding::EmbeddingRuntimePolicy,
    ) -> Self {
        self.embedding_runtime_policy = policy;
        self
    }

    /// The bound publication configuration.
    #[must_use]
    pub const fn publication_config(&self) -> &crate::publication::PublicationConfig {
        &self.publication
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;

    use super::Engine;
    use crate::{EmbeddingClient, EmbeddingRuntimePolicy, LlmError, SpiiceRegistry, StoragePorts};

    #[test]
    fn compose_assembles_engine_over_registry_closure() {
        let engine =
            Engine::compose_or_panic_for_tests(StoragePorts::rejecting_for_tests(), |_registry| {});
        assert!(engine.mcp_url().is_none());
        assert!(engine.embedding_router().is_none());
    }

    #[derive(Debug)]
    struct HangingCustomEmbedding;

    #[async_trait]
    impl EmbeddingClient for HangingCustomEmbedding {
        async fn embed(&self, _text: &str) -> Result<Vec<f32>, LlmError> {
            std::future::pending().await
        }

        async fn embed_many(&self, _texts: &[String]) -> Result<Vec<Vec<f32>>, LlmError> {
            std::future::pending().await
        }

        fn batches_requests(&self) -> bool {
            true
        }

        fn model_id(&self) -> &'static str {
            "hanging-custom"
        }

        fn dim(&self) -> usize {
            crate::embedding::EmbeddingDim::D1024.width()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn engine_enforces_request_timeout_for_custom_client_batches() {
        let policy = EmbeddingRuntimePolicy::new(
            Duration::from_secs(1),
            2,
            Duration::from_secs(1),
            Duration::from_secs(3),
        )
        .expect("valid policy");
        let engine = Engine::new_or_panic_for_tests(
            SpiiceRegistry::new().freeze_or_panic_for_tests(),
            StoragePorts::rejecting_for_tests(),
        )
        .with_embedding_runtime_policy(policy)
        .with_embedding_router(Arc::new(
            crate::embedding::SingleClientRouter::bind(Arc::new(HangingCustomEmbedding))
                .expect("supported lane"),
        ));

        let owner = crate::OwnerId::from(crate::UserId::new(uuid::Uuid::now_v7()));
        let route = engine.embedding_route(&owner).await.expect("route");
        let result = route
            .current_client()
            .expect("client")
            .embed_many(&["one".to_owned(), "two".to_owned()])
            .await;
        assert!(
            matches!(result, Err(LlmError::Retryable { ref message, .. }) if message.contains("timed out")),
            "engine timeout must remain retryable: {result:?}"
        );
    }

    /// A deployment that freezes a listenable schema and binds no source
    /// would refuse every write of that schema. The host learns it at boot,
    /// and the message names the schema that made a source required.
    #[test]
    fn a_listenable_registry_refuses_to_boot_without_a_source() {
        let err = Engine::new(
            crate::test_fixtures::probe_registry(),
            StoragePorts::rejecting_for_tests(),
            crate::publication::PublicationConfig::default(),
        )
        .expect_err("an unbound source must fail the build");
        assert!(
            matches!(
                err,
                crate::publication::PublicationError::SourceUnbound { ref schema_id }
                    if schema_id == "probe/listenable-v1"
            ),
            "unexpected error: {err:?}"
        );
    }
    #[test]
    fn closure_composition_refuses_an_unbound_source() {
        use crate::publication::{PublicationConfig, PublicationError};
        use crate::test_fixtures::register_probe_schemas;

        let composed = Engine::try_compose(
            StoragePorts::rejecting_for_tests(),
            PublicationConfig::default(),
            register_probe_schemas,
        );
        assert!(
            matches!(
                composed,
                Err(crate::SpiiceRegistryError::Publication(
                    PublicationError::SourceUnbound { .. }
                ))
            ),
            "{composed:?}"
        );
    }
}
