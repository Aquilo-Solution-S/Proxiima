use std::marker::PhantomData;
use std::net::SocketAddr;
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;

use axum::Router;
use proxiima_blob_s3::CitedBlobStore;
use proxiima_core::authz::{SystemAuthority, SystemContextSealer};
use proxiima_core::storage_ports::{
    CitedBlobDeliveryBindingError, CitedBlobDeliveryService, CitedBlobOwnerReconcileService,
    CitedBlobReadService, CitedBlobService, DelegatedAuthorityService,
};
use proxiima_core::{
    Authenticator, AuthzContext, DelegationRuntimeAuthority, EnvLookup, OwnerAccessPort,
    ProcessEnv, RevalidationConfig, ServedSurface, SpiiceRegistryFrozen, SpiiceServices,
};
use proxiima_server::{
    EdgeAuth, HostAllowlist, McpStreamableService, OriginAllowlist, ToolHost, assert_loopback,
    default_allowlist, guard_listener,
};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::boot::{Booted, ValidatedStorage};
use crate::connected_storage::{ConnectedStorage, StorageUploadSweeper};
use crate::features::{
    BootReport, Feature, FeatureControl, FeatureDecision, FeatureInputs, Features,
};
use crate::owner_access::ForwarderPolicy;
use crate::runtime_config::cause_with;
use crate::{AppContext, ProxiimaError, ProxiimaHost, RuntimeBuilder, SpiiceApp};
#[cfg(test)]
use proxiima_storage_pg::PgPlatformScope;
use proxiima_storage_pg::{PgDelegationStore, PgOwnerAccessResolver};

/// Application runtime facade.
///
/// Configuration layers, lowest first, are [`SpiiceApp::configure`] (the app's
/// defaults), the environment ([`Self::from_env`] / [`Self::from_lookup`]), and
/// this value's own builder calls, which take precedence
/// (`Proxiima.Configuration.layerPrecedence`).
///
/// Every feature starts when its config is present (docs/configuration.md § Runtime features).
/// [`Self::build`] and [`Self::run`] start the same features.
pub struct Proxiima<'env, A: SpiiceApp> {
    overlay: RuntimeBuilder,
    environment: Option<Environment<'env>>,
    _app: PhantomData<A>,
}

type Lookup<'env> = Arc<dyn EnvLookup + Send + Sync + 'env>;

#[derive(Clone)]
enum Environment<'env> {
    Serving(Lookup<'env>),
    StorageOnly(Lookup<'env>),
}

impl Environment<'_> {
    fn into_storage(self) -> Self {
        match self {
            Self::Serving(lookup) | Self::StorageOnly(lookup) => Self::StorageOnly(lookup),
        }
    }
}

impl<A: SpiiceApp> std::fmt::Debug for Proxiima<'_, A> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Proxiima")
            .field("overlay", &self.overlay)
            .field("has_environment", &self.environment.is_some())
            .finish()
    }
}

impl<'env, A: SpiiceApp + 'static> Proxiima<'env, A> {
    #[must_use]
    pub fn app() -> Self {
        Self {
            overlay: RuntimeBuilder::default(),
            environment: None,
            _app: PhantomData,
        }
    }

    /// Select the process environment and report unknown names.
    #[must_use]
    pub fn from_env(mut self) -> Self {
        crate::settings::warn_unknown_env(A::settings());
        self.environment = Some(Environment::Serving(Arc::new(ProcessEnv)));
        self
    }

    /// Supply a lookup of environment variables, validated when the facade runs the operation.
    #[must_use]
    pub fn from_lookup<'lookup>(
        self,
        lookup: impl Fn(&str) -> Option<String> + Send + Sync + 'lookup,
    ) -> Proxiima<'lookup, A> {
        self.from_lookup_source(lookup)
    }

    /// Supply a typed settings lookup used when the facade resolves its configuration.
    #[must_use]
    pub fn from_lookup_source<'lookup>(
        self,
        lookup: impl EnvLookup + Send + Sync + 'lookup,
    ) -> Proxiima<'lookup, A> {
        self.with_environment(Environment::Serving(Arc::new(lookup)))
    }

    fn with_environment(self, environment: Environment<'_>) -> Proxiima<'_, A> {
        Proxiima {
            overlay: self.overlay,
            environment: Some(environment),
            _app: PhantomData,
        }
    }

    /// Use the same application, options and lookup for a storage command.
    ///
    /// ```compile_fail,E0599
    /// fn migrate<A: proxiima::SpiiceApp + 'static>(app: proxiima::Proxiima<'_, A>) {
    ///     let _ = app.migrate();
    /// }
    /// ```
    #[must_use]
    pub fn storage(&self) -> StorageProxiima<'env, A> {
        StorageProxiima(Proxiima {
            overlay: self.overlay.clone(),
            environment: self.environment.clone().map(Environment::into_storage),
            _app: PhantomData,
        })
    }

    /// Set options that override the environment and [`SpiiceApp::configure`],
    /// with each call receiving the options already set.
    #[must_use]
    pub fn configure(mut self, f: impl FnOnce(RuntimeBuilder) -> RuntimeBuilder) -> Self {
        // `Proxiima.Configuration.lastConfiguredSlot`
        self.overlay = f(self.overlay);
        self
    }

    /// Resolve, validate, boot, and start every configured feature, without
    /// binding a listener: with a bind address configured, MCP is assembled
    /// and handed to the host as [`BuiltProxiima::service`] /
    /// [`BuiltProxiima::mcp_edge`].
    ///
    /// # Errors
    ///
    /// Returns config, security, storage, engine, or MCP assembly errors.
    pub async fn build(self) -> Result<BuiltProxiima, ProxiimaError> {
        let BootedRuntime {
            config,
            parts,
            allowlist,
            booted,
            cancel,
            app_ctx,
            owner_access,
        } = Box::pin(self.boot_common()).await?;

        // `Proxiima.Operations.featureRequirements`
        let (service, mcp_edge, mcp) = match (config.mcp, allowlist) {
            (Some(mcp), Some(allowlist)) => {
                // An embedding host answers `core_read_url` itself.
                let edge = resolve_mcp_edge(
                    &app_ctx,
                    &parts,
                    owner_access,
                    allowlist,
                    &cancel,
                    &config,
                    None,
                );
                let service = build_router::<A>(
                    app_ctx.clone(),
                    &edge,
                    &booted.system_authority,
                    &cancel,
                    &config,
                );
                (
                    Some(service),
                    Some(edge),
                    FeatureDecision::mcp_router_handed(mcp.bind),
                )
            }
            _ => (None, None, FeatureDecision::mcp_off()),
        };
        let runtime = Runtime::start::<A>(booted, app_ctx.host, cancel, &config, mcp);
        Ok(BuiltProxiima {
            runtime,
            service,
            mcp_edge,
        })
    }

    /// Resolve, validate and boot the engine, and drain retired Facts, without
    /// starting the runtime: no runtime feature starts, so no spiice worker,
    /// sampler, publisher, drain or listener runs while the host holds the
    /// engine. Host services are not composed. For host work that must finish
    /// before any of that runs; the host drops the engine, then builds or runs
    /// the app.
    ///
    /// # Errors
    ///
    /// Returns config, security, storage, or engine errors.
    pub async fn boot_engine(&self) -> Result<BootedEngine, ProxiimaError> {
        let (config, parts) = self.resolve()?;
        let booted = boot_app::<A>(&config, &parts).await?;
        Box::pin(drain_retired_facts(&booted)).await?;
        Ok(BootedEngine {
            engine: booted.engine,
            system_authority: booted.system_authority,
        })
    }

    /// Resolve, validate, boot, start every configured feature, and listen
    /// when a bind address is configured.
    ///
    /// # Errors
    ///
    /// Returns config, security, storage, engine, bind, or MCP serving errors.
    pub async fn run(self) -> Result<RunningProxiima, ProxiimaError> {
        let BootedRuntime {
            config,
            parts,
            allowlist,
            booted,
            cancel,
            app_ctx,
            owner_access,
        } = Box::pin(self.boot_common()).await?;

        // `Proxiima.Operations.featureRequirements` and `Proxiima.Operations.bindsListener`
        let (mcp_addr, server, mcp) = if let (Some(mcp), Some(allowlist)) = (config.mcp, allowlist)
        {
            if !config.expose_network {
                assert_loopback(&mcp.bind)
                    .map_err(|err| ProxiimaError::Security(err.to_string()))?;
            }
            // The stock host answers `core_read_url` (`Proxiima.Citations.readUrlTool`).
            let read_url = crate::read_url::ReadUrl::bind(
                &app_ctx.host,
                &booted.delegation_runtime_authority,
            )?;
            let edge = resolve_mcp_edge(
                &app_ctx,
                &parts,
                owner_access,
                allowlist,
                &cancel,
                &config,
                read_url,
            );
            let app = build_router::<A>(
                app_ctx.clone(),
                &edge,
                &booted.system_authority,
                &cancel,
                &config,
            );
            let listener = tokio::net::TcpListener::bind(mcp.bind)
                .await
                .map_err(|err| ProxiimaError::Mcp(err.into()))?;
            let bound = listener
                .local_addr()
                .map_err(|err| ProxiimaError::Mcp(err.into()))?;
            let shutdown = cancel.clone();
            let server = tokio::spawn(async move {
                if let Err(err) = axum::serve(listener, app)
                    .with_graceful_shutdown(async move {
                        shutdown.cancelled_owned().await;
                    })
                    .await
                {
                    tracing::warn!(error = %err, "proxiima facade server failed");
                }
            });
            booted
                .engine
                .set_mcp_url(format!("http://{bound}/mcp"))
                .await;
            (
                Some(bound),
                Some(server),
                FeatureDecision::mcp_listening(bound),
            )
        } else {
            (None, None, FeatureDecision::mcp_off())
        };

        let runtime = Runtime::start::<A>(booted, app_ctx.host, cancel, &config, mcp);
        Ok(RunningProxiima {
            runtime,
            mcp_addr,
            server,
        })
    }

    /// The boot prelude both entry points share, in the order boot has to
    /// happen: resolve configuration, resolve the origin allowlist, then
    /// touch storage.
    ///
    /// That order is the point of having one copy. `ListenerAllowlists::resolve`
    /// runs before `boot_app`, so a deployment naming an unparseable
    /// origin or host is refused before a connection is opened. The
    /// `build_refuses_*_before_storage` tests do not reach this: they pin
    /// refusals `resolve` itself raises, which precede storage whatever
    /// this function does. `run_refuses_an_unparseable_origin_before_storage`
    /// is what pins the ordering here, for both entry points at once.
    async fn boot_common(self) -> Result<BootedRuntime, ProxiimaError> {
        let (config, mut parts) = self.resolve()?;
        let allowlist = if config.mcp.is_some() {
            Some(ListenerAllowlists::resolve(&config)?)
        } else {
            None
        };
        let booted = boot_app::<A>(&config, &parts).await?;
        let cancel = CancellationToken::new();
        let mut app_ctx = AppContext {
            host: ProxiimaHost {
                engine: booted.engine.clone(),
                registry: booted.registry.clone(),
                pool: booted.pool.clone(),
                owner_transactions: booted.storage.owner_transactions_for_host(),
                platform_scope: booted.platform_scope.clone(),
                pg_sidecars: booted.pg_sidecars.clone(),
                erase_context: booted.erase_context.clone(),
                memory_forget: booted.storage.memory_forget_for_host(),
                origin_scope: booted.origin_scope,
                publication_origin_eligibility: booted.publication_origin_eligibility.clone(),
                blobs: booted.blobs.clone(),
                owner: config.owner,
                services: parts.services.clone(),
                object_purge_health: crate::object_maintenance::ObjectPurgeHealth::default(),
                ended_workers: crate::workers::EndedWorkers::default(),
            },
        };
        let owner_access = runtime_owner_access(
            &app_ctx,
            parts.owner_access.clone(),
            config.forwarder.clone(),
        );
        // `Proxiima.Authentication.ownerResolverConsumers`.
        if let Some(late) = &parts.late_owner_access {
            late.bind(owner_access.clone());
        }
        if let Some(factory) = parts.platform_authenticator.take() {
            let platform_scope = app_ctx.host.platform_scope.clone();
            parts.authenticator = Some(factory(crate::PlatformAuthContext {
                platform_scope,
                owner_access: owner_access.clone(),
            })?);
        }
        let services = assemble_services::<A>(
            &app_ctx,
            &booted.registry,
            &config.served_surface,
            parts.authenticator.as_ref(),
            &owner_access,
            &booted.delegation_runtime_authority,
        )?;
        app_ctx.host.services = services;
        // Keep the one-time erase transaction state out of the serving future.
        Box::pin(drain_retired_facts(&booted)).await?;
        Ok(BootedRuntime {
            config,
            parts,
            allowlist,
            booted,
            cancel,
            app_ctx,
            owner_access,
        })
    }

    fn merged_builder(&self) -> Result<RuntimeBuilder, ProxiimaError> {
        let base = A::configure(RuntimeBuilder::default());
        let overlay = self.overlay.clone();
        let overlay = match &self.environment {
            Some(Environment::Serving(lookup)) => overlay.apply_lookup_source(lookup.as_ref())?,
            Some(Environment::StorageOnly(lookup)) => {
                overlay.apply_storage_lookup_source(lookup.as_ref())?
            }
            None => overlay,
        };
        // `Proxiima.Configuration.layerPrecedence`
        Ok(overlay.merge_over(base))
    }

    fn resolve(&self) -> Result<(crate::RuntimeConfig, crate::RuntimeParts), ProxiimaError> {
        self.merged_builder()?.resolve()
    }
}

/// Application facade for migration and one-shot storage commands.
pub struct StorageProxiima<'env, A: SpiiceApp>(Proxiima<'env, A>);

impl<A: SpiiceApp> std::fmt::Debug for StorageProxiima<'_, A> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("StorageProxiima").field(&self.0).finish()
    }
}

impl<'env, A: SpiiceApp + 'static> StorageProxiima<'env, A> {
    /// Start a storage command for this application.
    #[must_use]
    pub fn app() -> Self {
        Self(Proxiima::app())
    }

    /// Use the process environment as the command's lookup source.
    #[must_use]
    pub fn from_env(self) -> Self {
        crate::settings::warn_unknown_env(A::settings());
        self.from_lookup_source(ProcessEnv)
    }

    /// Supply a lookup of storage variables, validated when the command runs.
    #[must_use]
    pub fn from_lookup<'lookup>(
        self,
        lookup: impl Fn(&str) -> Option<String> + Send + Sync + 'lookup,
    ) -> StorageProxiima<'lookup, A> {
        self.from_lookup_source(lookup)
    }

    /// Supply the typed settings lookup the command will use.
    #[must_use]
    pub fn from_lookup_source<'lookup>(
        self,
        lookup: impl EnvLookup + Send + Sync + 'lookup,
    ) -> StorageProxiima<'lookup, A> {
        StorageProxiima(
            self.0
                .with_environment(Environment::StorageOnly(Arc::new(lookup))),
        )
    }

    /// Set command options through the same overlay as [`Proxiima::configure`].
    #[must_use]
    pub fn configure(self, f: impl FnOnce(RuntimeBuilder) -> RuntimeBuilder) -> Self {
        Self(self.0.configure(f))
    }

    /// Assemble a runtime from command settings and explicit options.
    #[must_use]
    pub fn into_app(self) -> Proxiima<'env, A> {
        self.0
    }

    fn resolve(&self) -> Result<(crate::StorageConfig, crate::StorageParts), ProxiimaError> {
        self.0.merged_builder()?.resolve_storage()
    }

    /// Bring the database to this binary using only storage settings.
    ///
    /// On [`crate::StorageConfig::migrations_url`] it applies
    /// every pending core and spiice migration under the configured
    /// missing-migration policy, initializes the store number, and applies
    /// the runtime grants when [`RuntimeBuilder::runtime_grants`] or
    /// `PROXIIMA_RUNTIME_GRANTS` asks for them.
    /// Serving ([`Proxiima::build`], [`Proxiima::run`]) and [`Self::connect_storage`]
    /// only validate, and refuse a database this step has not brought
    /// current with [`ProxiimaError::MigrationRequired`].
    ///
    /// # Errors
    ///
    /// Returns config errors, [`ProxiimaError::SchemaResetRequired`] for a
    /// database off the current baseline, and storage errors for a failed
    /// connection, migration, store number or grant.
    pub async fn migrate(&self) -> Result<(), ProxiimaError> {
        let (config, parts) = self.resolve()?;
        crate::boot::migrate::<A>(&config, &parts).await
    }

    /// Use only storage settings to validate the schema and connect storage
    /// for a one-shot command.
    ///
    /// # Errors
    ///
    /// Returns config errors, [`ProxiimaError::MigrationRequired`] for a
    /// database [`Self::migrate`] has not brought to this binary,
    /// [`ProxiimaError::SchemaResetRequired`], and storage errors.
    pub async fn connect_storage(&self) -> Result<ConnectedStorage, ProxiimaError> {
        let (config, parts) = self.resolve()?;
        Ok(ConnectedStorage(
            Self::connect_validated_storage(&config, &parts)
                .await?
                .storage,
        ))
    }

    /// Compose an engine for an operator command using validated storage.
    ///
    /// Serving startup can drain retired Facts and register outbox consumers.
    /// This path keeps database writes under the command's own transaction.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::connect_storage`] and engine composition errors.
    pub async fn boot_engine(&self) -> Result<BootedEngine, ProxiimaError> {
        let builder = self.0.merged_builder()?;
        let publication = builder.publication_config();
        let (config, parts) = builder.resolve_storage()?;
        let ValidatedStorage {
            storage, registry, ..
        } = Self::connect_validated_storage(&config, &parts).await?;
        let (engine, authority) = crate::Engine::new_with_system_authority(
            registry,
            Arc::new(storage).storage_ports(),
            publication,
        )
        .map_err(|error| ProxiimaError::Engine(error.into()))?;
        Ok(BootedEngine {
            engine: Arc::new(engine),
            system_authority: Arc::new(authority),
        })
    }

    /// [`Self::boot_engine`] with the S3 cited-blob store wired in and bound
    /// to the engine's authority, for a one-shot command that writes
    /// objects, such as an owner import with files
    /// ([`crate::Engine::import_owner_archive`]).
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::boot_engine`], and config errors for
    /// the S3 block.
    pub async fn boot_engine_with_s3(
        &self,
        s3: crate::S3RuntimeConfig,
    ) -> Result<BootedEngine, ProxiimaError> {
        let builder = self.0.merged_builder()?;
        let publication = builder.publication_config();
        let (config, parts) = builder.resolve_storage()?;
        let ValidatedStorage {
            storage, registry, ..
        } = Self::connect_validated_storage(&config, &parts).await?;
        let (storage, blobs) = crate::boot::connect_blob_store(storage, s3)?;
        let (engine, authority) = crate::Engine::new_with_system_authority(
            registry,
            Arc::new(storage).storage_ports(),
            publication,
        )
        .map_err(|error| ProxiimaError::Engine(error.into()))?;
        let engine = engine.with_import_object_store(Arc::new(blobs.clone()));
        blobs
            .bind_system_authority(&authority)
            .map_err(|error| ProxiimaError::Config(error.to_string()))?;
        Ok(BootedEngine {
            engine: Arc::new(engine),
            system_authority: Arc::new(authority),
        })
    }

    /// Connect validated storage and wire one S3 store for upload expiry and purge.
    ///
    /// # Errors
    /// Returns the errors of [`Self::connect_storage`] and configuration errors
    /// from wiring the object store.
    pub async fn connect_storage_with_s3(
        &self,
        s3: crate::S3RuntimeConfig,
    ) -> Result<(ConnectedStorage, StorageUploadSweeper), ProxiimaError> {
        let builder = self.0.merged_builder()?;
        let publication = builder.publication_config();
        let (config, parts) = builder.resolve_storage()?;
        let ValidatedStorage {
            storage, registry, ..
        } = Self::connect_validated_storage(&config, &parts).await?;
        let (storage, blobs) = crate::boot::connect_blob_store(storage, s3)?;
        // The one-shot command owns the authority of the engine it composes.
        let (_, authority) = crate::Engine::new_with_system_authority(
            registry,
            Arc::new(storage.clone()).storage_ports(),
            publication,
        )
        .map_err(|error| ProxiimaError::Config(error.to_string()))?;
        blobs
            .bind_system_authority(&authority)
            .map_err(|error| ProxiimaError::Config(error.to_string()))?;
        Ok((
            ConnectedStorage(storage),
            StorageUploadSweeper { blobs, authority },
        ))
    }

    async fn connect_validated_storage(
        config: &crate::StorageConfig,
        parts: &crate::StorageParts,
    ) -> Result<ValidatedStorage, ProxiimaError> {
        let registry = crate::boot::compose_registry::<A>(false)?;
        crate::boot::connect_storage::<A>(config, parts, registry).await
    }
}

/// What `BuiltProxiima` and `RunningProxiima` share: the booted engine, its
/// authorities, and the features the runtime started and owns.
struct Runtime {
    host: ProxiimaHost,
    /// Shared with the object-purge worker, which sweeps every owner's
    /// expired uploads under it.
    system_authority: Arc<SystemAuthority>,
    /// Kept on host runtime handles, never on `AppContext` or shared services.
    delegation_runtime_authority: DelegationRuntimeAuthority,
    host_state_maintenance_authority: Option<proxiima_core::engine::HostStateMaintenanceAuthority>,
    /// The runtime's own token. Every task it started observes a child of
    /// it; [`Self::shutdown`] cancels it, and so does dropping the runtime
    /// (`_cancel_on_drop`), so no feature outlives its last handle.
    cancel: CancellationToken,
    _cancel_on_drop: tokio_util::sync::DropGuard,
    insecure_single_owner: bool,
    features: Features,
    /// The operator's registry of outbox consumers; see
    /// `runtime_handle_methods!`'s `outbox_consumers`.
    outbox_consumers: Arc<dyn proxiima_core::storage_ports::publication::PublicationConsumerPort>,
    /// The host-only outbox drain, kept for unit tests that drive a
    /// publisher over a wrapped port. Production code never holds it
    /// outside the publisher task.
    #[cfg(test)]
    outbox_for_tests: Arc<dyn proxiima_core::storage_ports::publication::PublicationOutboxPort>,
    /// Claim calls the runtime drain (and any test wrapping this handle)
    /// has issued, including empty idle passes.
    #[cfg(test)]
    outbox_claims_for_tests: Arc<AtomicUsize>,
}

impl Runtime {
    /// Start every configured feature over a booted engine. Infallible: it
    /// runs after the last fallible boot step.
    fn start<A: SpiiceApp>(
        booted: Booted,
        host: ProxiimaHost,
        cancel: CancellationToken,
        config: &crate::RuntimeConfig,
        mcp: FeatureDecision,
    ) -> Self {
        let system_authority = booted.system_authority;
        let objects = host
            .blobs
            .clone()
            .map(|blobs| crate::features::ObjectPurgeHandles {
                storage: booted.storage.clone(),
                blobs,
                authority: system_authority.clone(),
                health: host.object_purge_health.clone(),
            });
        let metrics = crate::features::MetricsHandles {
            purge_health: host.object_purge_health.clone(),
            storage: booted.storage.clone(),
            consumers: booted.outbox_consumers.clone(),
        };
        #[cfg(test)]
        let (counted_outbox, outbox_claims_for_tests) =
            crate::in_process_outbox::CountingOutbox::wrap(booted.outbox.clone());
        let publication_outbox = {
            #[cfg(test)]
            {
                counted_outbox.clone()
            }
            #[cfg(not(test))]
            {
                booted.outbox.clone()
            }
        };
        let features = crate::features::start::<A>(
            mcp,
            &FeatureInputs {
                engine: &host.engine,
                services: &host.services,
                cancel: &cancel,
                ended: host.ended_workers.clone(),
                config,
                publication: crate::features::PublicationHandles {
                    outbox: publication_outbox,
                    retention: booted.outbox_retention,
                },
                objects,
                metrics,
            },
        );
        Self {
            host,
            system_authority,
            delegation_runtime_authority: booted.delegation_runtime_authority,
            host_state_maintenance_authority: booted.host_state_maintenance_authority,
            _cancel_on_drop: cancel.clone().drop_guard(),
            cancel,
            insecure_single_owner: config.insecure_single_owner,
            features,
            outbox_consumers: booted.outbox_consumers,
            #[cfg(test)]
            outbox_for_tests: counted_outbox,
            #[cfg(test)]
            outbox_claims_for_tests,
        }
    }

    fn single_owner_authz(&self) -> Option<AuthzContext> {
        self.insecure_single_owner
            .then_some(self.host.owner.as_ref())
            .flatten()
            .map(|owner| AuthzContext::for_insecure_single_owner(&self.system_authority, *owner))
    }

    /// Cancel every started feature and join it.
    async fn shutdown(self) {
        self.cancel.cancel();
        self.features.join().await;
    }
}

impl std::fmt::Debug for Runtime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Runtime")
            .field("host", &self.host)
            .field("insecure_single_owner", &self.insecure_single_owner)
            .field("features", &self.features)
            .finish_non_exhaustive()
    }
}

/// The handle methods `BuiltProxiima` and `RunningProxiima` share, spelled
/// once.
macro_rules! runtime_handle_methods {
    () => {
        /// The booted runtime's host accessors — the same [`ProxiimaHost`]
        /// [`crate::AppContext::host`] returns.
        #[must_use]
        pub const fn host(&self) -> &ProxiimaHost {
            &self.runtime.host
        }

        /// The S3 cited-blob store; `None` unless S3 is configured.
        ///
        /// This concrete backend accessor belongs to the boot handle. The
        /// authority-free `AppContext::host()` intentionally exposes only
        /// host-safe capabilities.
        #[must_use]
        pub const fn blobs(&self) -> Option<&CitedBlobStore> {
            self.runtime.host.blobs.as_ref()
        }

        #[must_use]
        pub fn system_authority(&self) -> &SystemAuthority {
            &self.runtime.system_authority
        }

        /// An owned [`SystemContextSealer`] under this boot's witness, for a
        /// host writer that outlives a borrow of this handle: a spawned task,
        /// or an object registered at boot. A context it seals creates new
        /// entries and nothing else: everything that names committed state
        /// is refused before storage is asked, except replaying a context
        /// sealer's own request keys. So every Fact of a schema that declares
        /// a natural key is refused, core's `AgentNoteV1` included; a
        /// writer's Facts need a schema without one. It reads nothing
        /// through the engine, administers no owner, and is refused owner
        /// export, import and erase, group-admin bootstrap and operator
        /// maintenance
        /// (`Proxiima.Authentication.systemHoldGrants`). Every sealer this
        /// boot's witness issues shares one key space, so hand them only to
        /// writers trusted with each other's replays. Keep it out of
        /// everything a spiice reaches.
        ///
        /// ```
        /// fn spawn_writer(built: &proxiima::BuiltProxiima) -> std::thread::JoinHandle<()> {
        ///     let sealer = built.system_context_sealer();
        ///     std::thread::spawn(move || drop(sealer))
        /// }
        /// ```
        ///
        /// The witness itself stays a borrow of this handle:
        ///
        /// ```compile_fail,E0521
        /// fn spawn_writer(built: &proxiima::BuiltProxiima) -> std::thread::JoinHandle<()> {
        ///     let authority = built.system_authority();
        ///     std::thread::spawn(move || drop(authority))
        /// }
        /// ```
        #[must_use]
        pub fn system_context_sealer(&self) -> SystemContextSealer {
            self.runtime.system_authority.context_sealer()
        }

        /// Bind host-managed download admission to this boot's registered read operation.
        ///
        /// Construct this handle once for the host's route. The retained boot
        /// witness keeps a spiice's shared read service from creating its own
        /// locator-bearing delivery handle with another engine or registry.
        /// Returns `None` when this runtime has no cited-blob backend.
        ///
        /// The request-facing `AppContext` carries no boot witness:
        ///
        /// ```compile_fail
        /// fn no_boot_delivery(context: &proxiima::AppContext, operation: proxiima::ScopeKey) {
        ///     let _ = context.host().blob_delivery(operation);
        /// }
        /// ```
        ///
        /// It also cannot reach the concrete object-store backend:
        ///
        /// ```compile_fail
        /// fn no_context_store(context: &proxiima::AppContext) {
        ///     let _: Option<&proxiima::CitedBlobStore> = context.host().blobs();
        /// }
        /// ```
        ///
        /// # Errors
        ///
        /// Returns a binding error for an absent, write or inexact operation
        /// key, or for a read service from another runtime.
        pub fn blob_delivery(
            &self,
            operation: proxiima_core::ScopeKey,
        ) -> Result<Option<CitedBlobDeliveryService>, CitedBlobDeliveryBindingError> {
            let host = &self.runtime.host;
            let Some(read) = host.services.get::<CitedBlobReadService>() else {
                return Ok(None);
            };
            CitedBlobDeliveryService::bind(
                (*read).clone(),
                &host.registry,
                operation,
                &self.runtime.delegation_runtime_authority,
            )
            .map(Some)
        }

        /// Every owner's retention rows, for the host's retention clock, without
        /// those for core memory that never ages (docs/data-and-erasure.md).
        ///
        /// # Errors
        ///
        /// Storage faults.
        pub async fn retention(
            &self,
        ) -> Result<Vec<proxiima_core::Retention>, proxiima_core::ProtocolError> {
            self.runtime
                .host
                .engine
                .all_retention(&self.runtime.system_authority)
                .await
        }

        /// Boot-held authority for the registered host-state participant.
        /// Absent when the runtime booted without such a participant.
        #[must_use]
        pub const fn host_state_maintenance_authority(
            &self,
        ) -> Option<&proxiima_core::engine::HostStateMaintenanceAuthority> {
            self.runtime.host_state_maintenance_authority.as_ref()
        }

        /// The single owner's context in insecure single-owner mode; `None`
        /// otherwise.
        #[must_use]
        pub fn single_owner_authz(&self) -> Option<AuthzContext> {
            self.runtime.single_owner_authz()
        }

        /// Every feature's start decision for this boot, as logged.
        #[must_use]
        pub const fn boot_report(&self) -> &BootReport {
            &self.runtime.features.report
        }

        /// The pause and resume handle of a started claim-based feature.
        ///
        /// `Some` for a started [`Feature::EmbeddingWorker`],
        /// [`Feature::OutboxPublisher`] or [`Feature::ObjectPurge`].
        /// `None` for a feature that is off and
        /// for [`Feature::Mcp`] (serving continues by definition),
        /// [`Feature::SpiiceWorkers`] and [`Feature::PublishedRecordPrune`]: the
        /// runtime has no gate for them. The handle outlives `shutdown(self)`,
        /// after which every call on it reports `Stopped`.
        #[must_use]
        pub fn feature_control(&self, feature: Feature) -> Option<FeatureControl> {
            self.runtime.features.feature_control(feature)
        }

        /// The registry of outbox consumers (docs/host-integration.md §Consumers): list them,
        /// or retire one this deployment no longer runs.
        ///
        /// Boot registers every configured consumer; nothing but
        /// [`retire`](crate::PublicationConsumerPort::retire) removes one, so
        /// a consumer missing from one binary of a rolling deploy keeps its
        /// backlog. Retiring cancels every delivery the consumer was still
        /// owed, and a record no other consumer owes is published at once.
        /// Host-only, like the authorities above: no spiice reaches it.
        #[must_use]
        pub fn outbox_consumers(
            &self,
        ) -> Arc<dyn proxiima_core::storage_ports::publication::PublicationConsumerPort> {
            self.runtime.outbox_consumers.clone()
        }
    };
}

/// An engine booted without a runtime through [`Proxiima::boot_engine`] or
/// [`StorageProxiima::boot_engine`].
pub struct BootedEngine {
    engine: Arc<crate::Engine>,
    system_authority: Arc<SystemAuthority>,
}

impl std::fmt::Debug for BootedEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BootedEngine").finish_non_exhaustive()
    }
}

impl BootedEngine {
    #[must_use]
    pub const fn engine(&self) -> &Arc<crate::Engine> {
        &self.engine
    }

    #[must_use]
    pub fn system_authority(&self) -> &SystemAuthority {
        &self.system_authority
    }
}

/// A booted app whose features run, without a bound listener.
///
/// Dropping it cancels every started feature; [`Self::shutdown`] also joins
/// them.
pub struct BuiltProxiima {
    runtime: Runtime,
    service: Option<Router>,
    /// What [`Self::service`] was layered with; see [`Self::mcp_edge`].
    mcp_edge: Option<crate::McpEdge>,
}

impl BuiltProxiima {
    runtime_handle_methods!();

    /// The MCP router — `/mcp`, `/v1` and the health probes as configured —
    /// for the host to serve; `None` without a bind address.
    #[must_use]
    pub const fn service(&self) -> Option<&Router> {
        self.service.as_ref()
    }

    /// The resolved MCP edge [`Self::service`] was built from, `None`
    /// without MCP: a host composing its own router takes the tool host,
    /// allowlists, revalidation and resource metadata from here, or
    /// [`McpEdge::router`](crate::McpEdge::router) for `/mcp` behind bearer
    /// auth beside its own unauthenticated routes.
    #[must_use]
    pub const fn mcp_edge(&self) -> Option<&crate::McpEdge> {
        self.mcp_edge.as_ref()
    }

    /// Stop and join every started feature.
    pub async fn shutdown(self) {
        self.runtime.shutdown().await;
    }

    /// The host-only outbox drain, for unit tests that wrap it.
    #[cfg(test)]
    pub(crate) fn outbox_for_tests(
        &self,
    ) -> Arc<dyn proxiima_core::storage_ports::publication::PublicationOutboxPort> {
        self.runtime.outbox_for_tests.clone()
    }

    /// Claim calls issued through [`Self::outbox_for_tests`] and the runtime
    /// drain, including empty idle passes.
    #[cfg(test)]
    pub(crate) fn outbox_claims_for_tests(&self) -> &Arc<AtomicUsize> {
        &self.runtime.outbox_claims_for_tests
    }
}

impl std::fmt::Debug for BuiltProxiima {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuiltProxiima")
            .field("has_service", &self.service.is_some())
            .field("runtime", &self.runtime)
            .finish_non_exhaustive()
    }
}

/// A booted app whose features run, listening when a bind is configured.
///
/// Dropping it cancels the listener and every started feature;
/// [`Self::shutdown`] also joins them.
pub struct RunningProxiima {
    runtime: Runtime,
    mcp_addr: Option<SocketAddr>,
    server: Option<JoinHandle<()>>,
}

impl RunningProxiima {
    runtime_handle_methods!();

    /// The bound MCP address; `None` without a bind address.
    #[must_use]
    pub const fn mcp_addr(&self) -> Option<SocketAddr> {
        self.mcp_addr
    }

    /// Serve until SIGTERM or SIGINT (Ctrl-C off Unix), then drain as
    /// [`Self::shutdown`] does: readiness turns unavailable, the listener
    /// stops accepting, in-flight requests and streams finish, every feature
    /// joins.
    ///
    /// Installs the process's signal handlers, so it belongs in a binary's
    /// `main`, never in a library.
    ///
    /// # Errors
    ///
    /// [`ProxiimaError::Mcp`] when the handlers cannot be installed, or when
    /// the listener stopped on its own before any signal — a process whose
    /// server died must not keep running as if healthy. The runtime is shut
    /// down on both paths.
    pub async fn until_shutdown_signal(self) -> Result<(), ProxiimaError> {
        self.until(shutdown_signal()).await
    }

    /// [`Self::until_shutdown_signal`] with the trigger supplied: shut down
    /// when `signal` resolves.
    ///
    /// # Errors
    ///
    /// As [`Self::until_shutdown_signal`], with `signal`'s own error.
    pub async fn until<F>(mut self, signal: F) -> Result<(), ProxiimaError>
    where
        F: std::future::Future<Output = Result<(), ProxiimaError>>,
    {
        let mut listener_stopped = false;
        let outcome = match self.server.as_mut() {
            Some(server) => tokio::select! {
                received = signal => received,
                joined = server => {
                    listener_stopped = true;
                    Err(ProxiimaError::Mcp(match joined {
                        Ok(()) => "the listener stopped before a shutdown signal".into(),
                        Err(err) => cause_with(format!("the listener task failed: {err}"), err),
                    }))
                }
            },
            None => signal.await,
        };
        if listener_stopped {
            self.server = None;
        }
        if outcome.is_ok() {
            tracing::info!("shutdown signal received; draining");
        }
        self.shutdown().await;
        outcome
    }

    /// Stop the listener, then stop and join every started feature.
    pub async fn shutdown(self) {
        // `Proxiima.Operations.shutdownOrder`
        self.runtime.cancel.cancel();
        if let Some(server) = self.server
            && let Err(err) = server.await
        {
            tracing::warn!(error = %err, "proxiima facade server join failed");
        }
        self.runtime.shutdown().await;
    }
}

impl std::fmt::Debug for RunningProxiima {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunningProxiima")
            .field("mcp_addr", &self.mcp_addr)
            .field("has_server", &self.server.is_some())
            .field("runtime", &self.runtime)
            .finish_non_exhaustive()
    }
}

/// Run the configured app from process environment.
///
/// # Errors
///
/// Returns config, security, storage, engine, bind, or MCP serving errors.
pub async fn run<A: SpiiceApp + 'static>() -> Result<RunningProxiima, ProxiimaError> {
    Proxiima::<A>::app().from_env().run().await
}

/// [`run`], then serve until SIGTERM or SIGINT and drain — the whole `main`
/// of a stock host:
///
/// ```no_run
/// // `main` of a host composing `TheSpiice`: `serve::<(TheSpiice,)>()`.
/// async fn main_for<TheSpiice: proxiima::SpiiceApp + 'static>()
/// -> Result<(), proxiima::ProxiimaError> {
///     proxiima::serve::<(TheSpiice,)>().await
/// }
/// ```
///
/// # Errors
///
/// As [`run`] and [`RunningProxiima::until_shutdown_signal`].
pub async fn serve<A: SpiiceApp + 'static>() -> Result<(), ProxiimaError> {
    run::<A>().await?.until_shutdown_signal().await
}

/// SIGTERM (what an orchestrator sends) or SIGINT; Ctrl-C off Unix.
async fn shutdown_signal() -> Result<(), ProxiimaError> {
    let install = |err: std::io::Error| {
        ProxiimaError::Mcp(cause_with(
            format!("installing the shutdown signal handler: {err}"),
            err,
        ))
    };
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate()).map_err(install)?;
        let mut interrupt = signal(SignalKind::interrupt()).map_err(install)?;
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await.map_err(install)
    }
}

/// Compose rmcp and host-mounted routes behind one body, Host, and auth policy.
///
/// `host_allowlist` must also be passed to
/// [`streamable_http_service`](proxiima_server::streamable_http_service) so the
/// listener guard and rmcp's inner `/mcp` guard enforce the same authorities.
pub fn layered_router(
    mcp_service: McpStreamableService,
    app_router: Router,
    edge_auth: Arc<EdgeAuth>,
    allowlist: OriginAllowlist,
    host_allowlist: HostAllowlist,
) -> Router {
    layered_router_with_revalidation(
        mcp_service,
        app_router,
        edge_auth,
        allowlist,
        host_allowlist,
        RevalidationConfig::default(),
    )
}

/// Compose rmcp and host-mounted routes with explicit stream revalidation.
///
/// Layer order is body limit, listener-wide Host validation, browser CORS,
/// then bearer auth.
pub fn layered_router_with_revalidation(
    mcp_service: McpStreamableService,
    app_router: Router,
    edge_auth: Arc<EdgeAuth>,
    allowlist: OriginAllowlist,
    host_allowlist: HostAllowlist,
    revalidation: RevalidationConfig,
) -> Router {
    let auth_layer = proxiima_server::auth_layer_with_config(&mcp_service, edge_auth, revalidation);
    let router = Router::new()
        .nest_service(proxiima_server::MCP_PATH, mcp_service)
        .merge(app_router)
        .layer(auth_layer);
    guard_listener(
        router,
        allowlist,
        host_allowlist,
        proxiima_server::MAX_REQUEST_BODY_BYTES,
    )
}

/// Erase the concrete store once, then expose its disjoint capabilities over
/// one shared allocation. MCP, REST, and workers receive clones of the same
/// immutable [`SpiiceServices`] set; none can recover the concrete backend.
fn cited_blob_services(
    blobs: Option<&CitedBlobStore>,
    runtime_authority: &DelegationRuntimeAuthority,
) -> Option<(
    CitedBlobService,
    CitedBlobReadService,
    CitedBlobOwnerReconcileService,
)> {
    blobs.map(|store| {
        let store = Arc::new(store.clone());
        (
            CitedBlobService::new_runtime(store.clone(), runtime_authority),
            CitedBlobReadService::new_runtime(store.clone(), runtime_authority),
            CitedBlobOwnerReconcileService::new(store),
        )
    })
}

/// Everything [`Proxiima::boot_common`] produced, for the two tails that
/// diverge after it: `build` hands the router to the host, `run` binds a
/// listener and spawns the server. Both then start the same features.
///
/// A named struct rather than a tuple because the tail reads seven fields
/// of four visually similar types, and a 7-tuple is both unreadable at the
/// destructuring site and `clippy::type_complexity` on the signature.
struct BootedRuntime {
    config: crate::RuntimeConfig,
    parts: crate::RuntimeParts,
    /// `Some` exactly when MCP is configured — the two are resolved
    /// together so a tail can never serve MCP without its allowlists.
    allowlist: Option<ListenerAllowlists>,
    booted: Booted,
    cancel: CancellationToken,
    /// Its host carries the composed service set.
    app_ctx: AppContext,
    /// The one port the edge, the delegation service, and an environment
    /// OIDC authenticator resolve roles through.
    owner_access: Arc<dyn OwnerAccessPort>,
}

impl std::fmt::Debug for BootedRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BootedRuntime")
            .field("config", &self.config)
            .field("parts", &self.parts)
            .field("booted", &self.booted)
            .field("app_ctx", &self.app_ctx)
            .finish_non_exhaustive()
    }
}

/// The host's owner-access port, else the Postgres resolver under this
/// runtime's platform authority, with the configured forwarding policy.
fn runtime_owner_access(
    app_ctx: &AppContext,
    host: Option<Arc<dyn OwnerAccessPort>>,
    forwarder: Option<ForwarderPolicy>,
) -> Arc<dyn OwnerAccessPort> {
    let resolver = {
        let host = app_ctx.host();
        Arc::new(PgOwnerAccessResolver::new(
            host.pool.clone(),
            host.platform_scope.clone(),
        ))
    };
    let port: Arc<dyn OwnerAccessPort> = host.unwrap_or_else(|| resolver.clone());
    match forwarder {
        // Registration is always this runtime's own PostgreSQL registry,
        // whatever port resolves ordinary memberships.
        Some(policy) => policy.wrap(port, resolver),
        None => port,
    }
}

/// Spiice services plus the substrate-owned services every composed
/// binary gets for free. When S3 is configured, the store is published as
/// [`CitedBlobService`] for presigned uploads, [`CitedBlobReadService`]
/// for bounded verified bytes, and the separately authorized
/// [`CitedBlobOwnerReconcileService`] for redacted owner reports. Tools,
/// REST, and spiice workers receive the same immutable service set.
///
/// The delegation service is published only with an authenticator, and
/// redeems through `owner_access`. The host transaction service begins the
/// owner-scoped transactions a tool runs on its spiice's own tables
/// (`proxiima_spiice::owner_transaction`).
fn assemble_services<A: SpiiceApp>(
    app_ctx: &AppContext,
    registry: &Arc<SpiiceRegistryFrozen>,
    deployment_served_surface: &ServedSurface,
    authenticator: Option<&Arc<dyn Authenticator>>,
    owner_access: &Arc<dyn OwnerAccessPort>,
    runtime_authority: &DelegationRuntimeAuthority,
) -> Result<SpiiceServices, ProxiimaError> {
    let host = app_ctx.host();
    let mut services = host.services.clone();
    // The service hook sees the host-provided set; the composed set serves routes, tools and workers.
    services.try_extend(A::services(app_ctx)?)?;
    debug_assert!(
        services
            .get::<proxiima_core::engine::HostStateMaintenanceAuthority>()
            .is_none(),
        "host-state maintenance authority must remain outside SpiiceServices"
    );
    host.owner_transactions.publish_to_tools(&mut services)?;
    if let Some((transfer, verified_read, owner_reconcile)) =
        cited_blob_services(host.blobs.as_ref(), runtime_authority)
    {
        services.try_insert(transfer)?;
        services.try_insert(verified_read)?;
        services.try_insert(owner_reconcile)?;
    }
    // `Proxiima.Composition.maySupplyRequestHeaders`.
    if services.get::<proxiima_core::RequestHeaders>().is_some() {
        return Err(ProxiimaError::Config(
            "a spiice published RequestHeaders as a boot service; it is request-scoped and \
             only the header allowlist may produce it"
                .into(),
        ));
    }
    // Issuing and redeeming delegation grants requires an authenticator.
    if authenticator.is_some() {
        let store = Arc::new(PgDelegationStore::new(host.platform_scope.clone()));
        services.try_insert(DelegatedAuthorityService::new(
            store,
            owner_access.clone(),
            registry.clone(),
            deployment_served_surface.clone(),
            runtime_authority,
        ))?;
    }
    Ok(services)
}

/// `Proxiima.SchemaEvolution.retiredDrain`. Reuse the lifecycle inverse.
async fn drain_retired_facts(booted: &Booted) -> Result<(), ProxiimaError> {
    for retired in booted.registry.retired_facts() {
        let retirement = booted
            .engine
            .retired_fact_erase(
                &booted.system_authority,
                retired.id.spiice,
                &retired.id.schema_id(),
            )
            .map_err(|error| ProxiimaError::Engine(error.into()))?;
        let mut after = None;
        loop {
            let owners = retirement
                .owners(after)
                .await
                .map_err(|error| ProxiimaError::Engine(error.into()))?;
            if owners.is_empty() {
                break;
            }
            for owner in owners {
                loop {
                    let page = retirement
                        .erase_page(owner)
                        .await
                        .map_err(|error| ProxiimaError::Engine(error.into()))?;
                    if !page.more_remaining {
                        break;
                    }
                }
                after = Some(owner);
            }
        }
    }
    Ok(())
}

async fn boot_app<A: SpiiceApp + 'static>(
    config: &crate::RuntimeConfig,
    parts: &crate::RuntimeParts,
) -> Result<Booted, ProxiimaError> {
    // Boot holds migration and role-census state. Keep that one-time future
    // out of every caller's runtime construction state machine.
    Box::pin(crate::boot::boot::<A>(config, parts)).await
}

/// Resolve the MCP edge both entry points serve: bearer auth over the
/// runtime's owner-access port, the tool host (engine, request headers,
/// host tools, call recording), the Host allowlist and the REST routes.
/// `read_url`, the stock host's, is served beside the app's host tools.
fn resolve_mcp_edge(
    app_ctx: &AppContext,
    parts: &crate::RuntimeParts,
    owner_access: Arc<dyn OwnerAccessPort>,
    allowlist: ListenerAllowlists,
    cancel: &CancellationToken,
    config: &crate::RuntimeConfig,
    read_url: Option<crate::read_url::ReadUrl>,
) -> crate::McpEdge {
    let engine = app_ctx.host().engine.clone();
    let services = app_ctx.host().services.clone();
    let mut edge_auth = EdgeAuth::headless().with_served_surface(config.served_surface.clone());
    if let Some(authenticator) = parts.authenticator.clone() {
        // The runtime's one owner-access port resolves ordinary memberships
        // and a forwarder's verified owner claim. Registration comes from
        // this runtime's authoritative registry, even with a host resolver.
        edge_auth = edge_auth
            .with_host(authenticator)
            .with_owner_access(owner_access);
    }
    let mut tool_host = ToolHost::from_engine(engine, services)
        .with_request_headers(config.request_headers.clone());
    let host_tools = match read_url {
        Some(read_url) => Some(Arc::new(crate::read_url::StockHostTools::new(
            read_url,
            parts.host_tools.clone(),
        )) as Arc<dyn proxiima_server::HostTools>),
        None => parts.host_tools.clone(),
    };
    if let Some(host_tools) = host_tools {
        tool_host = tool_host.with_host_tools(host_tools);
    }
    if let Some(host_resources) = parts.host_resources.clone() {
        tool_host = tool_host.with_host_resources(host_resources);
    }
    let rest_router = rest_router(&tool_host, config);
    crate::McpEdge {
        tool_host,
        edge_auth: Arc::new(edge_auth),
        origin_allowlist: allowlist.origins,
        host_allowlist: allowlist.hosts,
        revalidation: config.stream_revalidation,
        resource_metadata: config.resource_metadata.clone(),
        transport: config.mcp_transport,
        rest_router,
        cancel: cancel.clone(),
    }
}

fn build_router<A: SpiiceApp>(
    app_ctx: AppContext,
    edge: &crate::McpEdge,
    system_authority: &Arc<SystemAuthority>,
    cancel: &CancellationToken,
    config: &crate::RuntimeConfig,
) -> Router {
    let health_router = if config.health_endpoints {
        crate::health::router(
            app_ctx.host().pool.clone(),
            cancel.clone(),
            app_ctx.host().engine.clone(),
            app_ctx.host().object_purge_health.clone(),
            app_ctx.host().ended_workers.clone(),
        )
    } else {
        Router::new()
    };
    let retention_router =
        crate::retention_http::router(app_ctx.host().engine.clone(), Arc::clone(system_authority));
    let owner_erase_router = crate::retention_http::owner_erase_router(
        app_ctx.host().engine.clone(),
        Arc::clone(system_authority),
    );
    let owner_content_router = crate::retention_http::owner_content_router(
        app_ctx.host().engine.clone(),
        Arc::clone(system_authority),
    );
    let app_router = A::mount_http(Router::new(), app_ctx.clone());
    let public_router = A::mount_public_http(Router::new(), app_ctx);
    let mcp_service = edge.mcp_service();
    let auth_layer = proxiima_server::auth_layer_with_metadata(
        &mcp_service,
        Arc::clone(&edge.edge_auth),
        edge.revalidation,
        edge.resource_metadata.as_ref(),
    );
    // The route that also admits a forwarded credential for an owner this
    // store does not hold (`Proxiima.Authentication.ownerEraseForwardingChecks`).
    let owner_erase_router = owner_erase_router.layer(proxiima_server::owner_erase_auth_layer(
        &mcp_service,
        Arc::clone(&edge.edge_auth),
        edge.revalidation,
        edge.resource_metadata.as_ref(),
    ));
    // The content routes check verified forwarding and `vouch = owner-content`
    // before any role or owner-registry lookup (`Proxiima.ErasureExport.admitVouchedRoute`).
    let owner_content_router =
        owner_content_router.layer(proxiima_server::vouched_forwarded_auth_layer(
            &mcp_service,
            Arc::clone(&edge.edge_auth),
            edge.revalidation,
            edge.resource_metadata.as_ref(),
            crate::retention_http::OWNER_CONTENT_VOUCH,
        ));
    let protected_router = Router::new()
        .nest_service(proxiima_server::MCP_PATH, mcp_service)
        .merge(edge.rest_router.clone())
        .merge(retention_router)
        .merge(app_router)
        .layer(auth_layer);
    // `Proxiima.Transport.routeGuards`; overlapping method/path pairs panic at merge.
    let mut router = protected_router
        .merge(owner_erase_router)
        .merge(owner_content_router)
        .merge(public_router);
    if let Some(md) = &edge.resource_metadata {
        router = router.merge(proxiima_server::public_discovery_router(md));
    }
    // A fallback service puts the listener guards on unmatched routes as well.
    let guarded = guard_listener(
        router,
        edge.origin_allowlist.clone(),
        edge.host_allowlist.clone(),
        config.mcp_transport.max_request_body_bytes,
    );
    // The orchestrator probes the pod address, and the probes disclose nothing a rebinding page could use.
    // A `merge` here would replace the guarded fallback with an unguarded one.
    health_router.fallback_service(guarded)
}

/// The `/v1` REST surface, merged inside the shared auth, Host, and body-limit
/// layers. Its routes already carry the `/v1` prefix, so this is a `merge`, not
/// a `nest`: nesting would rewrite the inner request URI and strip the prefix
/// off every problem document's `instance`.
#[cfg(feature = "rest")]
fn rest_router(host: &ToolHost, config: &crate::RuntimeConfig) -> Router {
    // `Proxiima.Transport.restExposure`.
    if !config.rest_enabled {
        return Router::new();
    }
    proxiima_server::rest::router(
        host.clone(),
        config
            .resource_metadata
            .as_ref()
            .map(|md| md.public_url.clone()),
    )
}

/// Feature-off shape. `PROXIIMA_REST_ENABLED` in a binary built without the
/// `rest` feature is an operator asking for a surface that is not in the
/// build; say so once at boot rather than serving 404s that look like a
/// routing bug.
#[cfg(not(feature = "rest"))]
fn rest_router(host: &ToolHost, config: &crate::RuntimeConfig) -> Router {
    let _ = host;
    // `Proxiima.Transport.restExposure`.
    if config.rest_enabled {
        tracing::warn!(
            "PROXIIMA_REST_ENABLED is set but this binary was built without the `rest` \
             cargo feature; /v1 is not served"
        );
    }
    Router::new()
}

/// What the listener admits: the browser origins and the inbound `Host`
/// values, resolved together so a bad entry in either refuses boot.
struct ListenerAllowlists {
    origins: OriginAllowlist,
    /// Shared by the whole listener and rmcp.
    ///
    /// [`HostAllowlist`] always adds loopback (gateway rewrites and
    /// port-forwards keep working). Configured or derived public hosts are
    /// honored independently of bind address so a loopback listener behind a
    /// reverse proxy can preserve its public `Host`. Network exposure
    /// separately requires that public set to be non-empty in
    /// `RuntimeConfig::validate`.
    hosts: HostAllowlist,
}

impl ListenerAllowlists {
    fn resolve(config: &crate::RuntimeConfig) -> Result<Self, ProxiimaError> {
        let origins = if config.allowed_origins.is_empty() {
            default_allowlist()
        } else {
            OriginAllowlist::parse(&config.allowed_origins)
                .map_err(|err| ProxiimaError::Security(err.to_string()))?
        };
        let hosts = HostAllowlist::parse(config.public_allowed_hosts())
            .map_err(|err| ProxiimaError::Security(err.to_string()))?;
        Ok(Self { origins, hosts })
    }
}

#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;
