//! What a spiice's background workers receive and return.

use std::sync::Arc;

use proxiima_core::{Engine, SpiiceServices};
use tokio_util::sync::CancellationToken;

/// Runtime handles passed to [`SpiiceBundle::spawn_workers`].
///
/// The `cancel` token is an observation of the serving runtime's
/// shutdown, not a control over it: it is a child of the runtime's own
/// token, so it fires when the runtime shuts down, but cancelling it
/// only reaches this context's clones. Every worker spawned from this
/// context MUST observe it and terminate when it is cancelled. The runtime
/// aborts a contributed task that exceeds its shutdown grace (5 s,
/// `Proxiima.Operations.workerShutdownGraceSeconds`) or whose runtime is dropped.
///
/// `service::<T>()` resolves from the same composed service set used by MCP
/// and REST tools. `CitedBlobService` and `CitedBlobReadService` are absent
/// unless the host configured S3, so a worker that needs either must fail its
/// job typed rather than silently no-op. A queued worker stores only a
/// [`DelegationId`](proxiima_core::DelegationId), resolves the shared
/// [`DelegatedAuthorityService`](proxiima_core::DelegatedAuthorityService),
/// and redeems a non-cloneable
/// [`DelegatedPhase`](proxiima_core::DelegatedPhase) at job claim and at each
/// subsequent phase boundary. The service is absent when the host has no
/// authenticator.
/// Delegated-capable Engine methods and the bound `CitedBlobService` /
/// `CitedBlobReadService` accept that phase; raw delegated `AuthzContext`
/// values are rejected. `collect_verified` requires a non-zero
/// byte ceiling and returns bytes only after length, BLAKE3, and SHA-256
/// verification. Owner reconciliation is not delegated-capable.
///
/// [`SpiiceBundle::spawn_workers`]: crate::SpiiceBundle::spawn_workers
#[derive(Clone)]
pub struct SpiiceWorkerContext {
    /// The serving engine. Holding it grants no System authority, not even
    /// once the host has shut the runtime down and dropped its own handles.
    /// The engine's constructor issues the runtime's
    /// [`SystemAuthority`](proxiima_core::SystemAuthority) to the host, and no
    /// engine value yields it afterwards
    /// (`Proxiima.Authentication.only_construction_issues_the_witness`). An
    /// engine a spiice unwraps from this handle cannot mint the witness:
    ///
    /// ```compile_fail,E0599
    /// fn mint(ctx: proxiima_spiice::SpiiceWorkerContext) {
    ///     if let Some(engine) = std::sync::Arc::into_inner(ctx.engine) {
    ///         let _ = engine.into_system_authority();
    ///     }
    /// }
    /// ```
    ///
    /// nor the delegation witness beside it:
    ///
    /// ```compile_fail,E0599
    /// fn mint(ctx: proxiima_spiice::SpiiceWorkerContext) {
    ///     if let Some(engine) = std::sync::Arc::into_inner(ctx.engine) {
    ///         let _ = engine.into_runtime_authorities();
    ///     }
    /// }
    /// ```
    ///
    /// The unwrap itself compiles, and yields an engine and nothing else:
    ///
    /// ```
    /// fn unwrap(ctx: proxiima_spiice::SpiiceWorkerContext) {
    ///     if let Some(engine) = std::sync::Arc::into_inner(ctx.engine) {
    ///         let _ = engine.registry();
    ///     }
    /// }
    /// ```
    pub engine: Arc<Engine>,
    pub cancel: CancellationToken,
    services: SpiiceServices,
}

impl SpiiceWorkerContext {
    /// The context the serving runtime hands to
    /// [`SpiiceBundle::spawn_workers`](crate::SpiiceBundle::spawn_workers): its engine, a child of its
    /// cancellation token, and the composed service set every tool sees.
    /// Host wiring; a test that drives `spawn_workers` builds one here too.
    #[must_use]
    pub fn new(engine: Arc<Engine>, cancel: CancellationToken, services: SpiiceServices) -> Self {
        Self {
            engine,
            cancel,
            services,
        }
    }

    #[must_use]
    pub fn service<T>(&self) -> Option<Arc<T>>
    where
        T: Send + Sync + 'static,
    {
        self.services.get::<T>()
    }
}

impl std::fmt::Debug for SpiiceWorkerContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpiiceWorkerContext")
            .field("cancel", &self.cancel)
            .field("services", &self.services)
            .finish_non_exhaustive()
    }
}

/// One spawned spiice worker: a join handle plus the name the runtime logs
/// and lists on `/readyz` when it ends before shutdown.
#[derive(Debug)]
pub struct SpiiceWorker {
    pub name: &'static str,
    pub handle: tokio::task::JoinHandle<()>,
}
