//! Runtime feature startup and control. Config resolution precedes storage access.
//! A half-configured feature never reaches this module: resolve refuses it. Features are decided once per boot, in `build()` and `run()` alike.

use std::sync::Arc;
use std::time::Duration;

use proxiima_core::engine::EmbeddingDrainOutcome;
use proxiima_core::quiesce::GateWorker;
use proxiima_core::storage_ports::publication::{
    PublicationConsumerPort, PublicationOutboxPort, PublicationRetentionPort,
};
use proxiima_core::storage_ports::{ReconcileCursor, UnsettledBackends};
use proxiima_core::write_wake::WriteWake;
use proxiima_core::{
    Engine, FeatureControlError, FeatureStatus, QuiesceGate, SpiiceServices, StorageError,
};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::RuntimeConfig;
use crate::in_process_outbox::{Drain, Proceed, Settings};
use crate::metrics::{Metrics, SAMPLER_LABEL, Sample};
use crate::object_maintenance::ObjectPurgeHealth;
use crate::workers::{Backoff, EndedWorkers, Pass, Wake, WorkerPass, Workers};
use proxiima_spiice::{SpiiceBundle, SpiiceWorkerContext};

/// One runtime feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Feature {
    /// Starts when a bind address is configured (`PROXIIMA_MCP_BIND` /
    /// `mcp_bind`). `run()` listens; `build()` hands the router to the host.
    Mcp,
    /// Starts when a linked spiice contributes a worker.
    SpiiceWorkers,
    /// Starts when an embedding client or router is configured: startup
    /// reconcile, then drain.
    EmbeddingWorker,
    /// Starts when an outbox consumer is configured (`outbox_intake` /
    /// `outbox_consumer`): the captured outbox is delivered to each, in this
    /// process, by one drain per consumer.
    OutboxPublisher,
    /// Starts when the publisher runs AND a retention horizon is configured
    /// (`PROXIIMA_OUTBOX_PUBLISHED_RETENTION_SECS` / `published_retention`).
    PublishedRecordPrune,
    /// Starts when an object store is configured (`PROXIIMA_S3_*` / `s3`),
    /// unless its interval is zero (`PROXIIMA_OBJECT_PURGE_INTERVAL_SECS` /
    /// `object_purge_interval`): sweeps expired uploads and drains due
    /// object purge debt, in this process, under the storage maintenance
    /// lock.
    ObjectPurge,
}

impl Feature {
    /// Every feature, in boot-report order.
    pub const ALL: [Self; 6] = [
        Self::Mcp,
        Self::SpiiceWorkers,
        Self::EmbeddingWorker,
        Self::OutboxPublisher,
        Self::PublishedRecordPrune,
        Self::ObjectPurge,
    ];

    /// The `feature=` value of this feature's boot-report line.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Mcp => "mcp",
            Self::SpiiceWorkers => "spiice-workers",
            Self::EmbeddingWorker => "embedding-worker",
            Self::OutboxPublisher => "outbox-publisher",
            Self::PublishedRecordPrune => "published-record-prune",
            Self::ObjectPurge => "object-purge",
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::Mcp => 0,
            Self::SpiiceWorkers => 1,
            Self::EmbeddingWorker => 2,
            Self::OutboxPublisher => 3,
            Self::PublishedRecordPrune => 4,
            Self::ObjectPurge => 5,
        }
    }
}

/// The pause and resume handle of one started claim-based feature.
///
/// [`BuiltProxiima::feature_control`](crate::BuiltProxiima::feature_control) and
/// [`RunningProxiima::feature_control`](crate::RunningProxiima::feature_control)
/// return it for the [`Feature::EmbeddingWorker`], the
/// [`Feature::OutboxPublisher`] and the [`Feature::ObjectPurge`] only. It is owned and cheap to clone, so a host
/// can move one into a signal handler and still call `shutdown(self)` later.
///
/// A host cannot build one; it only receives them from the runtime:
///
/// ```compile_fail,E0624
/// let (gate, _worker) = proxiima_core::QuiesceGate::new();
/// let _ = proxiima::FeatureControl::new(proxiima::Feature::EmbeddingWorker, gate);
/// ```
///
/// The publisher runs one drain per consumer; its handle pauses, resumes and
/// reports them together.
#[derive(Debug, Clone)]
pub struct FeatureControl {
    feature: Feature,
    gates: Vec<QuiesceGate>,
}

impl FeatureControl {
    pub(crate) const fn new(feature: Feature, gates: Vec<QuiesceGate>) -> Self {
        Self { feature, gates }
    }

    /// The feature this handle controls.
    #[must_use]
    pub const fn feature(&self) -> Feature {
        self.feature
    }

    /// Stop the feature from claiming and wait for its current pass to return.
    ///
    /// Closes the gate, then resolves once the worker task itself has parked:
    /// no claim starts after it returns, and the embedding worker's current
    /// `drain_embedding_jobs` call, or the publisher's record in flight, has
    /// settled. Concurrent calls resolve together; on a quiescent feature it
    /// resolves at once. The task stays alive.
    ///
    /// Quiescent is not drained. Serving continues, so writes accepted now
    /// still enqueue embedding jobs and outbox records, and they wait for
    /// [`Self::resume`]. A release that failed leaves its lease to expire
    /// (the outbox drain's 30 s lease; the embedding policy's stale-claim
    /// timeout, see `Proxiima.Embeddings.claimRecovery`), so a row may remain
    /// claimed. A host that calls `Engine::drain_embedding_jobs` itself is
    /// outside this gate. Dropping the
    /// future does not reopen the gate.
    ///
    /// # Errors
    ///
    /// [`FeatureControlError::Stopped`] when the feature has stopped, also
    /// while the call is pending; [`FeatureControlError::Resumed`] when
    /// [`Self::resume`] reopens the gate while the call is pending.
    pub async fn quiesce(&self) -> Result<(), FeatureControlError> {
        // Polled together, in place: the first poll closes every gate, so
        // the status reads `Quiescing` at once and the pause costs the
        // slowest drain's record in flight, not the sum of them.
        let mut pauses: Vec<_> = self
            .gates
            .iter()
            .map(|gate| (Box::pin(gate.quiesce()), None))
            .collect();
        std::future::poll_fn(|cx| {
            let mut waiting = false;
            for (pause, outcome) in &mut pauses {
                if outcome.is_none() {
                    match pause.as_mut().poll(cx) {
                        std::task::Poll::Ready(settled) => *outcome = Some(settled),
                        std::task::Poll::Pending => waiting = true,
                    }
                }
            }
            if waiting {
                std::task::Poll::Pending
            } else {
                std::task::Poll::Ready(())
            }
        })
        .await;
        pauses
            .into_iter()
            .filter_map(|(_, outcome)| outcome)
            .fold(Ok(()), Result::and)
    }

    /// Reopen the gate and wake the worker, which claims again at once. It
    /// does not repeat the embedding worker's startup reconcile. `Ok` and no
    /// change on a running feature.
    ///
    /// # Errors
    ///
    /// [`FeatureControlError::Stopped`] when the feature has stopped.
    pub fn resume(&self) -> Result<(), FeatureControlError> {
        // Every gate reopens even when one has stopped.
        self.gates
            .iter()
            .map(QuiesceGate::resume)
            .fold(Ok(()), Result::and)
    }

    /// Where the feature is in its pause/resume cycle. Says nothing about
    /// queue depth. Across several drains: `Stopped` when any has stopped,
    /// `Running` or `Quiescent` when all are, `Quiescing` in between.
    #[must_use]
    pub fn status(&self) -> FeatureStatus {
        let statuses: Vec<FeatureStatus> = self.gates.iter().map(QuiesceGate::status).collect();
        joint_gate_status(&statuses)
    }
}

fn joint_gate_status(statuses: &[FeatureStatus]) -> FeatureStatus {
    // `Proxiima.Operations.jointGateStatus`
    if statuses.contains(&FeatureStatus::Stopped) {
        FeatureStatus::Stopped
    } else if statuses
        .iter()
        .all(|status| *status == FeatureStatus::Running)
    {
        FeatureStatus::Running
    } else if statuses
        .iter()
        .all(|status| *status == FeatureStatus::Quiescent)
    {
        FeatureStatus::Quiescent
    } else {
        FeatureStatus::Quiescing
    }
}

impl std::fmt::Display for Feature {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// What the start rule decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeatureState {
    Started,
    Off,
}

impl std::fmt::Display for FeatureState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Started => "started",
            Self::Off => "off",
        })
    }
}

/// One feature's decision and the rule that made it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureDecision {
    pub feature: Feature,
    pub state: FeatureState,
    /// The rule that decided, naming its config key: the `reason=` value.
    pub reason: String,
}

impl FeatureDecision {
    fn started(feature: Feature, reason: impl Into<String>) -> Self {
        Self {
            feature,
            state: FeatureState::Started,
            reason: reason.into(),
        }
    }

    fn off(feature: Feature, reason: impl Into<String>) -> Self {
        Self {
            feature,
            state: FeatureState::Off,
            reason: reason.into(),
        }
    }

    pub(crate) fn mcp_off() -> Self {
        Self::off(
            Feature::Mcp,
            "no bind address configured (PROXIIMA_MCP_BIND / mcp_bind)",
        )
    }

    pub(crate) fn mcp_listening(bound: std::net::SocketAddr) -> Self {
        Self::started(
            Feature::Mcp,
            format!("bind address configured (PROXIIMA_MCP_BIND / mcp_bind); listening on {bound}"),
        )
    }

    pub(crate) fn mcp_router_handed(bind: std::net::SocketAddr) -> Self {
        Self::started(
            Feature::Mcp,
            format!(
                "bind address {bind} configured (PROXIIMA_MCP_BIND / mcp_bind); build() binds no \
                 listener, BuiltProxiima::service carries the router"
            ),
        )
    }
}

/// Every feature's decision for one boot, in [`Feature::ALL`] order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootReport {
    decisions: [FeatureDecision; 6],
}

impl BootReport {
    /// This boot's decision for `feature`.
    #[must_use]
    pub const fn get(&self, feature: Feature) -> &FeatureDecision {
        &self.decisions[feature.index()]
    }

    #[must_use]
    pub const fn decisions(&self) -> &[FeatureDecision] {
        &self.decisions
    }

    /// One INFO line per feature:
    /// `feature=<name> state=started|off reason=<rule>`.
    fn log(&self) {
        for decision in &self.decisions {
            tracing::info!(
                feature = %decision.feature,
                state = %decision.state,
                reason = %decision.reason,
            );
        }
    }
}

/// What starting the features needs from boot.
pub(crate) struct FeatureInputs<'a> {
    pub(crate) engine: &'a Arc<Engine>,
    pub(crate) services: &'a SpiiceServices,
    pub(crate) cancel: &'a CancellationToken,
    /// Where the supervisor lists a worker that ends before shutdown.
    pub(crate) ended: EndedWorkers,
    pub(crate) config: &'a RuntimeConfig,
    pub(crate) publication: PublicationHandles,
    /// The object store and what draining it needs; `None` without one.
    pub(crate) objects: Option<ObjectPurgeHandles>,
    pub(crate) metrics: MetricsHandles,
}

/// What the metrics instruments read: the purge snapshot the object-purge
/// worker writes, and the storage the sampler counts queues in.
pub(crate) struct MetricsHandles {
    pub(crate) purge_health: ObjectPurgeHealth,
    pub(crate) storage: proxiima_storage_pg::PgStorage,
    pub(crate) consumers: Arc<dyn PublicationConsumerPort>,
}

/// What the object-purge feature runs over, when an object store is wired.
pub(crate) struct ObjectPurgeHandles {
    pub(crate) storage: proxiima_storage_pg::PgStorage,
    pub(crate) blobs: proxiima_blob_s3::CitedBlobStore,
    pub(crate) authority: Arc<proxiima_core::authz::SystemAuthority>,
    pub(crate) health: ObjectPurgeHealth,
}

/// The host-only publication handles, moved into the tasks that use them.
pub(crate) struct PublicationHandles {
    pub(crate) outbox: Arc<dyn PublicationOutboxPort>,
    pub(crate) retention: Arc<dyn PublicationRetentionPort>,
}

/// The started features: their decisions, the pause gates of the ones that
/// claim, and the supervisor of every worker the runtime started.
#[derive(Debug)]
pub(crate) struct Features {
    pub(crate) report: BootReport,
    embedding: Option<QuiesceGate>,
    /// One pause gate per consumer drain.
    publisher: Option<Vec<QuiesceGate>>,
    object_purge: Option<QuiesceGate>,
    /// Owns the [`Workers`] set; finishes once every worker has ended.
    supervisor: JoinHandle<()>,
}

impl Features {
    /// The pause control of `feature`; `None` unless it is a started worker
    /// that claims queue rows through a gate. The match names every feature,
    /// so a new one must decide whether it claims.
    pub(crate) fn feature_control(&self, feature: Feature) -> Option<FeatureControl> {
        // `Proxiima.Operations.claimControl`
        let gates = match feature {
            Feature::EmbeddingWorker => self.embedding.as_ref().map(|gate| vec![gate.clone()]),
            Feature::OutboxPublisher => self.publisher.clone(),
            Feature::ObjectPurge => self.object_purge.as_ref().map(|gate| vec![gate.clone()]),
            // Serving continues by definition; the other two claim no
            // queue row through the runtime's gate.
            Feature::Mcp | Feature::SpiiceWorkers | Feature::PublishedRecordPrune => None,
        }?;
        Some(FeatureControl::new(feature, gates))
    }

    /// Join every started worker. The caller cancelled their token first.
    pub(crate) async fn join(self) {
        if let Err(err) = self.supervisor.await {
            tracing::warn!(error = %err, "worker supervisor join failed");
        }
    }
}

/// Decide every feature, start the ones whose config is present, and log
/// the boot report. Infallible on purpose: it runs after the last fallible
/// boot step, so an early return can never leave a task running detached.
/// Every task observes a child of `cancel`, so none can trigger shutdown.
pub(crate) fn start<A: SpiiceBundle>(mcp: FeatureDecision, inputs: &FeatureInputs<'_>) -> Features {
    const WORKER_SHUTDOWN_GRACE: Duration = Duration::from_secs(proxiima_core::ledger!(
        Proxiima.Operations.workerShutdownGraceSeconds
    ));
    let worker_ctx = SpiiceWorkerContext::new(
        inputs.engine.clone(),
        inputs.cancel.child_token(),
        inputs.services.clone(),
    );
    let mut workers = Workers::default();
    let spiice_workers = A::spawn_workers(&worker_ctx);
    // `Proxiima.Operations.featureRequirements`
    let workers_decision = if spiice_workers.is_empty() {
        FeatureDecision::off(
            Feature::SpiiceWorkers,
            "no linked spiice contributes a worker",
        )
    } else {
        let names: Vec<&str> = spiice_workers.iter().map(|worker| worker.name).collect();
        FeatureDecision::started(
            Feature::SpiiceWorkers,
            format!("linked spiices contribute {}", names.join(", ")),
        )
    };
    for worker in spiice_workers {
        workers.adopt(worker, inputs.cancel.clone(), WORKER_SHUTDOWN_GRACE);
    }

    // `Proxiima.Operations.featureRequirements`
    let (embedding, embedding_decision) = if inputs.engine.embedding_router().is_some() {
        let (gate, worker) = QuiesceGate::new();
        workers.spawn(
            "embedding-drain",
            None,
            embedding_worker(inputs.engine.clone(), inputs.cancel.child_token(), worker),
        );
        (
            Some(gate),
            FeatureDecision::started(
                Feature::EmbeddingWorker,
                "an embedding client or router is configured (embed_client / embedding_router)",
            ),
        )
    } else {
        (
            None,
            FeatureDecision::off(
                Feature::EmbeddingWorker,
                "no embedding client or router configured (embed_client / embedding_router)",
            ),
        )
    };

    let (publisher, publisher_decision, prune_decision) = start_publisher(inputs, &mut workers);
    let (object_purge, object_purge_decision) = start_object_purge(inputs, &mut workers);
    // A provider set later does not reach a meter taken earlier.
    let metrics = Metrics::new(
        &opentelemetry::global::meter("proxiima"),
        inputs.metrics.purge_health.clone(),
    );
    let sampled = &inputs.metrics;
    let (storage, consumers) = (sampled.storage.clone(), sampled.consumers.clone());
    workers.spawn(
        SAMPLER_LABEL,
        None,
        metrics.sampler(inputs.cancel.child_token(), move || {
            let (storage, consumers) = (storage.clone(), consumers.clone());
            async move {
                Ok(Sample {
                    outbox: consumers.pending_by_consumer().await?,
                    embedding: storage.embedding_job_backlog().await?,
                })
            }
        }),
    );
    // `Proxiima.Operations.bootReportOrder`
    let report = BootReport {
        decisions: [
            mcp,
            workers_decision,
            embedding_decision,
            publisher_decision,
            prune_decision,
            object_purge_decision,
        ],
    };
    report.log();
    Features {
        report,
        embedding,
        publisher,
        object_purge,
        supervisor: workers.supervise(inputs.cancel.clone(), inputs.ended.clone(), metrics),
    }
}

/// The expired-upload sweep and purge-debt drain, on by default whenever an
/// object store is configured.
fn start_object_purge(
    inputs: &FeatureInputs<'_>,
    workers: &mut Workers,
) -> (Option<QuiesceGate>, FeatureDecision) {
    // `Proxiima.Operations.featureRequirements`
    let Some(objects) = &inputs.objects else {
        return (
            None,
            FeatureDecision::off(
                Feature::ObjectPurge,
                "no object store configured (PROXIIMA_S3_* / s3)",
            ),
        );
    };
    let Some(interval) = inputs.config.object_purge_interval else {
        return (
            None,
            FeatureDecision::off(
                Feature::ObjectPurge,
                "an object store is configured but the interval is 0 \
                 (PROXIIMA_OBJECT_PURGE_INTERVAL_SECS / object_purge_interval)",
            ),
        );
    };
    let worker = crate::object_maintenance::ObjectPurgeWorker {
        storage: objects.storage.clone(),
        blobs: objects.blobs.clone(),
        authority: objects.authority.clone(),
        interval,
        health: objects.health.clone(),
    };
    let (gate, gate_worker) = QuiesceGate::new();
    workers.spawn(
        "object-purge",
        None,
        crate::object_maintenance::object_purge_worker(
            worker,
            inputs.cancel.child_token(),
            gate_worker,
        ),
    );
    (
        Some(gate),
        FeatureDecision::started(
            Feature::ObjectPurge,
            format!(
                "an object store is configured (PROXIIMA_S3_* / s3); every {}s \
                 (PROXIIMA_OBJECT_PURGE_INTERVAL_SECS / object_purge_interval)",
                interval.as_secs()
            ),
        ),
    )
}

/// The publisher, and the prune that rides on it.
fn start_publisher(
    inputs: &FeatureInputs<'_>,
    workers: &mut Workers,
) -> (Option<Vec<QuiesceGate>>, FeatureDecision, FeatureDecision) {
    let horizon = inputs.config.published_retention;
    let consumers = &inputs.config.outbox_consumers;
    // `Proxiima.Operations.featureRequirements`
    if consumers.is_empty() {
        let prune = match horizon {
            Some(_) => "the outbox publisher is off, so no delivered record exists to prune",
            None => {
                "retention is off (PROXIIMA_OUTBOX_PUBLISHED_RETENTION_SECS=0 / \
                     published_retention)"
            }
        };
        return (
            None,
            FeatureDecision::off(
                Feature::OutboxPublisher,
                "no intake configured (outbox_intake / outbox_consumer)",
            ),
            FeatureDecision::off(Feature::PublishedRecordPrune, prune),
        );
    }
    // `Proxiima.Operations.featureRequirements`
    let prune = match horizon {
        Some(older_than) => {
            let retention = PublicationRetention {
                port: inputs.publication.retention.clone(),
                older_than,
            };
            workers.spawn(
                "outbox-prune",
                None,
                prune_worker(retention, inputs.cancel.child_token()),
            );
            FeatureDecision::started(
                Feature::PublishedRecordPrune,
                format!(
                    "the outbox publisher runs and a retention of {}s is configured \
                     (PROXIIMA_OUTBOX_PUBLISHED_RETENTION_SECS / published_retention)",
                    older_than.as_secs()
                ),
            )
        }
        None => FeatureDecision::off(
            Feature::PublishedRecordPrune,
            "retention is off (PROXIIMA_OUTBOX_PUBLISHED_RETENTION_SECS=0 / \
             published_retention)",
        ),
    };
    // One worker per consumer, so a consumer whose `accept` blocks holds up
    // only itself.
    let gates = consumers
        .iter()
        .map(|(name, intake)| {
            let drain = Drain::new(
                inputs.publication.outbox.clone(),
                name.clone(),
                intake.clone(),
                Settings::new(),
                Arc::new(Proceed),
            );
            let (gate, worker) = QuiesceGate::new();
            let cancel = inputs.cancel.child_token();
            // The consumer goes to the log only: `/readyz` is anonymous.
            workers.spawn("outbox-publisher", Some(name.to_string()), async move {
                drain.run(cancel, worker).await;
            });
            gate
        })
        .collect();
    let names: Vec<String> = consumers.names().map(ToString::to_string).collect();
    (
        Some(gates),
        FeatureDecision::started(
            Feature::OutboxPublisher,
            format!(
                "an intake is configured (outbox_intake / outbox_consumer): {}",
                names.join(", ")
            ),
        ),
        prune,
    )
}

/// The configured reclaim of DELIVERED records, and the handle that can
/// perform it. Absent when the deployment keeps published records forever.
struct PublicationRetention {
    port: Arc<dyn PublicationRetentionPort>,
    older_than: Duration,
}

impl std::fmt::Debug for PublicationRetention {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PublicationRetention")
            .field("older_than", &self.older_than)
            .finish_non_exhaustive()
    }
}

/// Records one prune statement may remove.
///
/// Bounded because the statement runs beside the live write path and must not
/// hold row locks over an unbounded delete. A backlog larger than this is
/// reclaimed by [`prune_until_short`], one statement at a time.
const RETENTION_PRUNE_BATCH: std::num::NonZeroU32 =
    std::num::NonZeroU32::new(proxiima_core::ledger!(Proxiima.Publication.retentionBatch))
        .expect("positive retention batch");

/// How often a prune sequence runs.
///
/// DELIBERATELY not once per drain pass: the drain polls every 500 ms, while
/// the horizon the prune enforces is at least a minute, so nothing becomes
/// prunable faster than this.
const RETENTION_PRUNE_INTERVAL: Duration = Duration::from_secs(proxiima_core::ledger!(
    Proxiima.Publication.retentionIntervalSeconds
));

/// One prune sequence: delete batches until one comes back short, so every
/// record past the horizon is gone when it returns. Each batch is its own
/// transaction, which keeps the row locks short; `cancel` ends the sequence
/// between batches. Returns how many records it removed.
async fn prune_until_short(
    port: &dyn PublicationRetentionPort,
    older_than: Duration,
    limit: std::num::NonZeroU32,
    cancel: &CancellationToken,
) -> Result<u64, StorageError> {
    let mut total = 0;
    while !cancel.is_cancelled() {
        // `Proxiima.Publication.pruneAgain`.
        let pruned = port.prune_published(older_than, limit).await?;
        total += pruned;
        if pruned < u64::from(limit.get()) {
            break;
        }
    }
    Ok(total)
}

/// Reclaim delivered records older than the configured horizon, one prune
/// sequence every [`RETENTION_PRUNE_INTERVAL`], until cancellation.
async fn prune_worker(retention: PublicationRetention, cancel: CancellationToken) {
    // The prune claims no queue row, so nothing pauses it: no handle holds
    // this gate's control.
    let (_, gate) = QuiesceGate::new();
    let backoff = Backoff::fixed(RETENTION_PRUNE_INTERVAL);
    crate::workers::run(gate, cancel, Wake::Never, backoff, retention).await;
}

impl WorkerPass for PublicationRetention {
    async fn once(&mut self, _gate: &GateWorker, cancel: &CancellationToken) -> Pass {
        match prune_until_short(
            self.port.as_ref(),
            self.older_than,
            RETENTION_PRUNE_BATCH,
            cancel,
        )
        .await
        {
            // A sequence runs until a batch comes back short, so the next
            // one waits the interval whatever this one removed.
            Ok(0) => Pass::Idle,
            Ok(pruned) => {
                tracing::debug!(
                    pruned,
                    horizon_secs = self.older_than.as_secs(),
                    "reclaimed delivered publication records"
                );
                Pass::Idle
            }
            // Never fatal. Housekeeping that cannot run is a growing table,
            // which is an operator's problem to see; stopping the publisher
            // over it would turn it into an undelivered backlog.
            Err(_) => {
                tracing::warn!(
                    "publication retention prune failed; delivered records are retained"
                );
                Pass::Failed
            }
        }
    }
}

/// The longest the embedding worker sleeps between idle drains when no
/// write commits in this process, unless the configured worker interval is
/// longer: how late it finds jobs enqueued by another process.
const EMBED_IDLE_POLL_MAX: Duration = Duration::from_secs(proxiima_core::ledger!(
    Proxiima.Embeddings.idleBackoffSeconds
));

/// Wall-clock ceiling for the embedding worker's best-effort startup
/// reconciliation before it proceeds to the gated drain loop.
const STARTUP_RECONCILE_BUDGET: Duration = Duration::from_secs(proxiima_core::ledger!(
    Proxiima.Embeddings.startupReconcileSeconds
));

async fn wait_until_closing(gate: &mut GateWorker) {
    while !gate.is_closing() {
        gate.changed().await;
    }
}

/// Startup reconcile (bounded by [`STARTUP_RECONCILE_BUDGET`]), then drain
/// until cancellation. Started only when the engine has an embedding router.
///
/// The gate is checked before every `drain_embedding_jobs` call, which claims
/// jobs and reclaims stale `processing` ones: a quiesce lets the call in
/// progress return, then parks. Startup reconcile streams completed route
/// lookups in bounded batches under [`STARTUP_RECONCILE_BUDGET`] and yields
/// pending lookups at once to a quiesce request, shutdown cancellation, or
/// budget expiry, while settling every started write transaction. A pass
/// that leaves a transaction PostgreSQL has not confirmed settled (an
/// already-sent `COMMIT` with no reply, say, so its backend may still hold
/// locks) neither starts the drain nor acknowledges quiescence until that
/// backend is seen gone: the worker ends it and probes `pg_stat_activity`,
/// [`embedding_backoff`] apart, until no row names it. The pass then runs
/// again, with the same backoff, until one settles its work. Every pass
/// resumes each Owner's scan where the worker's earlier passes stopped; a
/// restart starts at the first memory.
async fn embedding_worker(engine: Arc<Engine>, cancel: CancellationToken, mut gate: GateWorker) {
    let policy = engine.embedding_runtime_policy();
    let backoff = embedding_backoff(policy.worker_interval());
    let cursor = ReconcileCursor::default();
    let unsettled = UnsettledBackends::default();
    // `Proxiima.Embeddings.workerStart`. Recurring scans run through maintain-embeddings.
    if !cancel.is_cancelled() && !gate.is_closing() {
        let stop = async {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {}
                () = wait_until_closing(&mut gate) => {
                    tracing::info!(
                        "startup embedding reconcile yielded to quiesce; parking at worker checkpoint"
                    );
                }
            }
        };
        let settled = startup_reconcile(&engine, stop, &cursor, &unsettled).await;
        if !reconcile_until_settled(&engine, &cancel, backoff, &cursor, &unsettled, settled).await {
            return;
        }
    }
    if cancel.is_cancelled() {
        return;
    }
    let pass = EmbeddingDrain {
        engine,
        size: policy.drain_pass_size(),
    };
    crate::workers::run(
        gate,
        cancel,
        // Subscribed before the first drain, so a write that commits while
        // one runs wakes the worker right after it.
        Wake::OnIdle(WriteWake::subscribe()),
        backoff,
        pass,
    )
    .await;
}

/// One startup reconcile pass under [`STARTUP_RECONCILE_BUDGET`], ended
/// early by `stop`, resuming after `cursor`. False when PostgreSQL did not
/// confirm that a transaction the pass started settled; its backend is then
/// in `unsettled`.
async fn startup_reconcile(
    engine: &Engine,
    stop: impl std::future::Future<Output = ()> + Send,
    cursor: &ReconcileCursor,
    unsettled: &UnsettledBackends,
) -> bool {
    let deadline = tokio::time::Instant::now() + STARTUP_RECONCILE_BUDGET;
    match engine
        .reconcile_embeddings_until(
            proxiima_core::EmbeddingReconcileScope::MissingOnly,
            Some(proxiima_core::EMBEDDING_RECONCILE_DEFAULT_LIMIT),
            stop,
            Some(deadline),
            cursor,
            unsettled,
        )
        .await
    {
        Ok(
            res @ (proxiima_core::ReconcileUntilOutcome::Settled(_)
            | proxiima_core::ReconcileUntilOutcome::Stopped(_)),
        ) => {
            let outcome = res.counts();
            if tokio::time::Instant::now() >= deadline {
                tracing::warn!(
                    budget_secs = STARTUP_RECONCILE_BUDGET.as_secs(),
                    scanned = outcome.scanned,
                    enqueued = outcome.enqueued,
                    "startup embedding reconcile exceeded wall-clock budget; proceeding to drain"
                );
            } else if outcome.enqueued > 0 {
                tracing::info!(
                    scanned = outcome.scanned,
                    enqueued = outcome.enqueued,
                    "startup embedding reconcile enqueued missing jobs"
                );
            }
            true
        }
        Ok(proxiima_core::ReconcileUntilOutcome::Unsettled(outcome)) => {
            tracing::error!(
                scanned = outcome.scanned,
                enqueued = outcome.enqueued,
                unconfirmed_backends = unsettled.pending().len(),
                "startup embedding reconcile ended with an unconfirmed PostgreSQL transaction; \
                 the drain waits until its backend is seen gone"
            );
            false
        }
        Err(err) => {
            tracing::warn!(error = %err, "startup embedding reconcile failed");
            true
        }
    }
}

/// End every backend in `unsettled` and, unless the last pass `settled`,
/// run the startup reconcile again, `backoff` apart, until one settles.
/// False when the worker was cancelled first. A quiesce stops neither: the
/// worker reaches no checkpoint, so none acknowledges quiescence, while a
/// backend may still hold locks.
async fn reconcile_until_settled(
    engine: &Engine,
    cancel: &CancellationToken,
    backoff: Backoff,
    cursor: &ReconcileCursor,
    unsettled: &UnsettledBackends,
    mut settled: bool,
) -> bool {
    let mut wait = backoff.floor;
    let mut attempt = 0_u32;
    loop {
        if !end_unsettled_backends(engine, cancel, backoff, unsettled).await {
            return false;
        }
        if settled {
            return true;
        }
        attempt = attempt.saturating_add(1);
        tracing::warn!(
            attempt,
            retry_in_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
            "embedding worker runs the unsettled startup reconcile again"
        );
        tokio::select! {
            biased;
            () = cancel.cancelled() => return false,
            () = tokio::time::sleep(wait) => {}
        }
        settled = startup_reconcile(engine, cancel.cancelled(), cursor, unsettled).await;
        wait = backoff.next(wait, backoff.idle_max);
    }
}

/// How long one attempt to end an unconfirmed reconcile backend may take: a
/// probe, a termination that waits up to a second for the backend to exit,
/// and a second probe, each on a connection taken from the pool. An attempt
/// that has not answered by then failed, and the next one runs.
const END_BACKEND_ATTEMPT: Duration = Duration::from_secs(10);

/// End each backend in `unsettled` and probe, `backoff` apart, until its
/// instance shows it gone (`Proxiima.Embeddings.workerStart`). Nothing else
/// settles one: not a later pass, a stop, a failed or stalled attempt, an
/// answer from another instance, or a pass over other Owners. False when
/// the worker was cancelled first; the backend stays unsettled.
async fn end_unsettled_backends(
    engine: &Engine,
    cancel: &CancellationToken,
    backoff: Backoff,
    unsettled: &UnsettledBackends,
) -> bool {
    use proxiima_core::storage_ports::ReconcileBackendProbe;

    for backend in unsettled.pending() {
        let mut wait = backoff.floor;
        for attempt in 1_u32.. {
            let retry_in_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX);
            let ended = tokio::select! {
                biased;
                () = cancel.cancelled() => return false,
                ended = tokio::time::timeout(
                    END_BACKEND_ATTEMPT,
                    engine.end_reconcile_backend(&backend),
                ) => ended,
            };
            match ended {
                Ok(Ok(ReconcileBackendProbe::Gone)) => {
                    unsettled.settle(&backend);
                    tracing::info!(
                        pid = backend.pid,
                        attempt,
                        "unconfirmed reconcile backend is gone"
                    );
                    break;
                }
                Ok(Ok(ReconcileBackendProbe::Running)) => tracing::warn!(
                    pid = backend.pid,
                    attempt,
                    retry_in_ms,
                    "unconfirmed reconcile backend still runs; ending it again"
                ),
                Ok(Ok(ReconcileBackendProbe::OtherInstance)) => tracing::warn!(
                    pid = backend.pid,
                    attempt,
                    retry_in_ms,
                    "the probe reached another PostgreSQL instance than the unconfirmed \
                     reconcile backend's; probing again"
                ),
                Ok(Err(err)) => tracing::warn!(
                    pid = backend.pid,
                    attempt,
                    retry_in_ms,
                    error = %err,
                    "could not end an unconfirmed reconcile backend"
                ),
                Err(_) => tracing::warn!(
                    pid = backend.pid,
                    attempt,
                    retry_in_ms,
                    timeout_secs = END_BACKEND_ATTEMPT.as_secs(),
                    "ending an unconfirmed reconcile backend did not answer in time"
                ),
            }
            tokio::select! {
                biased;
                () = cancel.cancelled() => return false,
                () = tokio::time::sleep(wait) => {}
            }
            wait = backoff.next(wait, backoff.idle_max);
        }
    }
    true
}

/// Idle drains wait longer each round that found nothing, from the
/// configured worker interval up to [`EMBED_IDLE_POLL_MAX`] (or the
/// interval, if longer), until a write commits here; jobs enqueued by
/// another process are found by the poll. A drain that failed retries on
/// the plain interval, not on every write.
fn embedding_backoff(floor: Duration) -> Backoff {
    Backoff {
        floor,
        idle_max: EMBED_IDLE_POLL_MAX.max(floor),
        failed_max: floor,
    }
}

/// What one `drain_embedding_jobs` call means for the next wait.
fn embedding_pass(drained: &Result<EmbeddingDrainOutcome, StorageError>) -> Pass {
    match drained {
        // It may have left more: the next drain starts at once. A job that
        // failed for good is settled, and counts as processed.
        Ok(outcome) if outcome.processed > 0 => Pass::Worked,
        Ok(_) => Pass::Idle,
        Err(_) => Pass::Failed,
    }
}

/// One `drain_embedding_jobs` call of `size` jobs per pass.
struct EmbeddingDrain {
    engine: Arc<Engine>,
    size: usize,
}

impl WorkerPass for EmbeddingDrain {
    async fn once(&mut self, gate: &GateWorker, cancel: &CancellationToken) -> Pass {
        let stop = async {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {}
                () = gate.closing() => {}
            }
        };
        let drained = self
            .engine
            .drain_embedding_jobs_until(self.size, stop)
            .await;
        match &drained {
            Ok(outcome) => {
                if !outcome.configuration_faults.is_empty() {
                    tracing::warn!(
                        faults = ?outcome.configuration_faults,
                        "embedding clients paused for configuration faults"
                    );
                }
                if outcome.processed > 0 || outcome.failed > 0 {
                    tracing::info!(
                        processed = outcome.processed,
                        failed = outcome.failed,
                        "drained embedding jobs"
                    );
                }
            }
            Err(err) => tracing::warn!(error = %err, "embedding drain failed"),
        }
        embedding_pass(&drained)
    }
}

#[cfg(test)]
mod embedding_tests {
    use super::*;

    fn drained(processed: usize, failed: usize) -> Pass {
        embedding_pass(&Ok(EmbeddingDrainOutcome {
            processed,
            failed,
            ..EmbeddingDrainOutcome::default()
        }))
    }

    #[test]
    fn a_drain_report_decides_the_next_wait() {
        assert_eq!(drained(3, 0), Pass::Worked);
        assert_eq!(drained(3, 2), Pass::Worked);
        assert_eq!(drained(0, 0), Pass::Idle);
        assert_eq!(
            embedding_pass(&Err(StorageError::ConstraintViolation("down".into()))),
            Pass::Failed
        );
    }

    /// A failed pass waits the floor: `failed_max` is the floor, so the
    /// failure wait never doubles past it. Idle passes back off to a minute.
    #[test]
    fn failures_retry_on_the_interval_and_idle_drains_back_off_to_a_minute() {
        let floor = Duration::from_secs(5);
        let backoff = embedding_backoff(floor);
        assert_eq!(backoff.floor, floor);
        assert_eq!(backoff.failed_max, floor);
        assert_eq!(backoff.idle_max, Duration::from_mins(1));
        let slow = Duration::from_mins(5);
        assert_eq!(
            embedding_backoff(slow).idle_max,
            slow,
            "a longer interval wins"
        );
    }

    #[tokio::test(start_paused = true)]
    #[allow(clippy::too_many_lines)]
    async fn startup_reconcile_streams_healthy_owners_and_settles_started_writes() {
        use proxiima_core::embedding::{BoundEmbeddingClient, EmbeddingRoute};
        use proxiima_core::quiesce::Checkpoint;
        use proxiima_core::test_fixtures::ConstantEmbedding;
        use proxiima_core::{EmbeddingReconcileOutcome, OwnerId};
        use std::sync::atomic::{AtomicBool, Ordering};

        let stalled = OwnerId::new(uuid::Uuid::from_u128(1));
        let healthy = OwnerId::new(uuid::Uuid::from_u128(2));
        let bound =
            BoundEmbeddingClient::bind(Arc::new(ConstantEmbedding::prefixed("m768", &[1.0_f32])))
                .expect("bound client");

        // Healthy owner reconciles even while the other owner's route stays
        // pending until budget expiry.
        let reconciled = Arc::new(std::sync::Mutex::new(Vec::new()));
        let reconciled_rec = Arc::clone(&reconciled);
        let bound_budget = bound.clone();
        let outcome = proxiima_core::storage_ports::ReconcileStop::drive(
            tokio::time::sleep(STARTUP_RECONCILE_BUDGET),
            |stop| async move {
                proxiima_core::engine::reconcile_routed_owners_until(
                    Some(100),
                    &stop,
                    |after, _| async move {
                        Ok(proxiima_core::OwnerPageUntilOutcome::Settled(
                            if after.is_none() {
                                vec![stalled, healthy]
                            } else {
                                Vec::new()
                            },
                        ))
                    },
                    |owner| {
                        let bound = bound_budget.clone();
                        async move {
                            if owner == stalled {
                                std::future::pending().await
                            } else {
                                Ok(EmbeddingRoute::current(bound))
                            }
                        }
                    },
                    move |_space, _revision, owners, _| {
                        let rec = Arc::clone(&reconciled_rec);
                        async move {
                            rec.lock().unwrap().extend(owners);
                            Ok(proxiima_core::ReconcileUntilOutcome::Settled(
                                EmbeddingReconcileOutcome {
                                    scanned: 1,
                                    enqueued: 1,
                                    skipped: 0,
                                },
                            ))
                        }
                    },
                )
                .await
            },
        )
        .await
        .expect("reconcile stops on budget");
        assert_eq!(outcome.counts().enqueued, 1);
        assert!(!outcome.is_unsettled());
        assert_eq!(*reconciled.lock().unwrap(), vec![healthy]);

        // Quiesce arriving while a write batch is in progress waits for that
        // write to finish before parking at the checkpoint.
        let (control, mut gate) = QuiesceGate::new();
        let cancel = CancellationToken::new();
        let cancel_c = cancel.clone();
        let write_entered = Arc::new(tokio::sync::Notify::new());
        let write_release = Arc::new(tokio::sync::Notify::new());
        let write_committed = Arc::new(AtomicBool::new(false));
        let entered_c = Arc::clone(&write_entered);
        let release_c = Arc::clone(&write_release);
        let committed_c = Arc::clone(&write_committed);
        let worker = tokio::spawn(async move {
            let _ = proxiima_core::storage_ports::ReconcileStop::drive(
                wait_until_closing(&mut gate),
                |stop| async move {
                    proxiima_core::engine::reconcile_routed_owners_until(
                        Some(100),
                        &stop,
                        |after, _| async move {
                            Ok(proxiima_core::OwnerPageUntilOutcome::Settled(
                                if after.is_none() {
                                    vec![healthy]
                                } else {
                                    Vec::new()
                                },
                            ))
                        },
                        |_| {
                            let bound = bound.clone();
                            async move { Ok(EmbeddingRoute::current(bound)) }
                        },
                        move |_space, _revision, _owners, _| {
                            let entered = Arc::clone(&entered_c);
                            let release = Arc::clone(&release_c);
                            let committed = Arc::clone(&committed_c);
                            async move {
                                entered.notify_one();
                                release.notified().await;
                                committed.store(true, Ordering::SeqCst);
                                Ok(proxiima_core::ReconcileUntilOutcome::Settled(
                                    EmbeddingReconcileOutcome {
                                        scanned: 1,
                                        enqueued: 1,
                                        skipped: 0,
                                    },
                                ))
                            }
                        },
                    )
                    .await
                },
            )
            .await;
            assert_eq!(
                gate.checkpoint(cancel_c.cancelled()).await,
                Checkpoint::Cancelled
            );
        });
        write_entered.notified().await;
        let mut quiesce = Box::pin(control.quiesce());
        tokio::task::yield_now().await;
        assert!(
            futures::FutureExt::now_or_never(quiesce.as_mut()).is_none(),
            "quiesce must wait for the started write batch to commit"
        );
        assert!(!write_committed.load(Ordering::SeqCst));
        write_release.notify_one();
        assert_eq!(quiesce.await, Ok(()));
        assert!(
            write_committed.load(Ordering::SeqCst),
            "write committed before Quiescent was acknowledged"
        );
        cancel.cancel();
        worker.await.expect("worker ends cleanly");
    }

    /// Crossed moving routes (`X -> Y` and `Y -> X`) in one ready batch must
    /// reconcile `current` bindings before any `next` binding so a tight limit
    /// never spends budget on one Owner's `next` space ahead of an Owner's
    /// uncovered `current` space.
    #[tokio::test]
    async fn crossed_moving_routes_reconcile_current_before_next_under_tight_limit() {
        use proxiima_core::embedding::{BoundEmbeddingClient, EmbeddingRoute};
        use proxiima_core::test_fixtures::ConstantEmbedding;
        use proxiima_core::{EmbeddingReconcileOutcome, OwnerId};

        let owner_a = OwnerId::new(uuid::Uuid::from_u128(1));
        let owner_b = OwnerId::new(uuid::Uuid::from_u128(2));
        let space_x =
            BoundEmbeddingClient::bind(Arc::new(ConstantEmbedding::prefixed("model-x", &[1.0])))
                .expect("bound X");
        let space_y =
            BoundEmbeddingClient::bind(Arc::new(ConstantEmbedding::prefixed("model-y", &[1.0])))
                .expect("bound Y");

        let current_pairs = [
            ("model-x".to_owned(), vec![owner_a]),
            ("model-y".to_owned(), vec![owner_b]),
        ];
        let next_pairs = [
            ("model-x".to_owned(), vec![owner_b]),
            ("model-y".to_owned(), vec![owner_a]),
        ];

        for limit in [1_i64, 2, 4] {
            let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
            let calls_rec = Arc::clone(&calls);
            let space_x = space_x.clone();
            let space_y = space_y.clone();
            let outcome = proxiima_core::engine::reconcile_routed_owners(
                Some(limit),
                |after, _| async move {
                    Ok(if after.is_none() {
                        vec![owner_a, owner_b]
                    } else {
                        Vec::new()
                    })
                },
                move |owner| {
                    let space_x = space_x.clone();
                    let space_y = space_y.clone();
                    async move {
                        if owner == owner_a {
                            EmbeddingRoute::moving(Some(space_x), space_y)
                        } else {
                            EmbeddingRoute::moving(Some(space_y), space_x)
                        }
                    }
                },
                move |space, _revision, owners, budget| {
                    let calls = Arc::clone(&calls_rec);
                    async move {
                        let used = usize::try_from(budget).unwrap_or(0).min(owners.len());
                        calls
                            .lock()
                            .unwrap()
                            .push((space.model_id().to_owned(), owners));
                        Ok(EmbeddingReconcileOutcome {
                            scanned: used as u64,
                            enqueued: used as u64,
                            skipped: 0,
                        })
                    }
                },
            )
            .await
            .expect("crossed reconcile");
            assert_eq!(outcome.enqueued, u64::try_from(limit).unwrap());
            let recorded = calls.lock().unwrap().clone();
            match limit {
                1 => {
                    assert_eq!(recorded.len(), 1);
                    assert!(
                        current_pairs.contains(&recorded[0]),
                        "limit=1 must reconcile only a current binding, got {recorded:?}"
                    );
                }
                2 => {
                    let mut got = recorded;
                    got.sort();
                    assert_eq!(got, current_pairs);
                }
                4 => {
                    assert_eq!(recorded.len(), 4);
                    let mut first = recorded[..2].to_vec();
                    let mut second = recorded[2..].to_vec();
                    first.sort();
                    second.sort();
                    assert_eq!(first, current_pairs, "current bindings run first");
                    assert_eq!(second, next_pairs, "next bindings run after current");
                }
                _ => unreachable!(),
            }
        }
    }

    /// How one scripted startup pass ends.
    #[derive(Debug, Clone, Copy)]
    enum PassEnd {
        /// The reconcile leaves backend `pid` unconfirmed once `wait` is over.
        Unconfirmed {
            pid: i32,
            wait: PassWait,
        },
        /// The Owner-page read leaves backend `pid` unconfirmed once released.
        UnconfirmedOwnerPage {
            pid: i32,
        },
        Stopped,
        Settled,
    }

    #[derive(Debug, Clone, Copy)]
    enum PassWait {
        /// Until the test releases the pass.
        Release,
        /// Until the pass's budget runs out.
        Deadline,
    }

    type Events = Arc<std::sync::Mutex<Vec<String>>>;

    fn push(events: &Events, event: impl Into<String>) {
        events.lock().expect("events").push(event.into());
    }

    /// What one scripted attempt to end a backend answers; `None` never
    /// answers.
    type ProbeAnswer = Option<proxiima_core::storage_ports::ReconcileBackendProbe>;

    /// One Owner whose startup passes end as `passes` says (then `Settled`),
    /// and whose attempts to end an unconfirmed backend answer as `probes`
    /// says, the last answer repeating. Every pass, attempt and claim lands
    /// in `events`; `recorded` is the worker's record of unsettled backends.
    #[derive(Debug)]
    struct ScriptedReconcile {
        owner: proxiima_core::OwnerId,
        passes: Vec<PassEnd>,
        probes: Vec<ProbeAnswer>,
        pass: std::sync::atomic::AtomicUsize,
        attempts: std::sync::atomic::AtomicUsize,
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
        probed: tokio::sync::Notify,
        recorded: std::sync::Mutex<Option<UnsettledBackends>>,
        events: Events,
    }

    /// A backend of the instance a scripted pass ran on.
    fn scripted_backend(pid: i32) -> proxiima_core::storage_ports::ReconcileBackend {
        proxiima_core::storage_ports::ReconcileBackend {
            pid,
            backend_start: time::OffsetDateTime::UNIX_EPOCH,
            postmaster_start: time::OffsetDateTime::UNIX_EPOCH,
            system_identifier: 1,
            timeline_id: 1,
        }
    }

    impl ScriptedReconcile {
        fn current(&self) -> (usize, PassEnd) {
            let pass = self.pass.load(std::sync::atomic::Ordering::SeqCst);
            (
                pass,
                self.passes
                    .get(pass - 1)
                    .copied()
                    .unwrap_or(PassEnd::Settled),
            )
        }

        async fn leave_unconfirmed(
            &self,
            stop: &proxiima_core::storage_ports::ReconcileStop,
            pid: i32,
            wait: PassWait,
        ) {
            match wait {
                PassWait::Release => {
                    self.entered.notify_one();
                    self.release.notified().await;
                }
                PassWait::Deadline => {
                    tokio::time::sleep_until(stop.deadline().expect("a startup budget")).await;
                }
            }
            let unsettled = stop
                .unsettled()
                .expect("the worker records unconfirmed backends");
            unsettled.record(scripted_backend(pid));
            *self.recorded.lock().expect("recorded") = Some(unsettled.clone());
        }
    }

    #[async_trait::async_trait]
    impl proxiima_core::storage_ports::EmbeddingMaintenancePort for ScriptedReconcile {
        async fn embedding_ann_observability(
            &self,
            _policy: proxiima_core::EmbeddingRuntimePolicy,
            _proof: proxiima_core::OperatorMaintenanceProof,
        ) -> Result<proxiima_core::storage_ports::EmbeddingAnnObservability, StorageError> {
            Err(StorageError::Internal("unused".into()))
        }
        async fn sweep_orphan_embedding_rows(
            &self,
            _proof: proxiima_core::OperatorMaintenanceProof,
        ) -> Result<proxiima_core::storage_ports::EmbeddingOrphanSweepOutcome, StorageError>
        {
            Err(StorageError::Internal("unused".into()))
        }
        async fn reconcile_embeddings(
            &self,
            _options: proxiima_core::EmbeddingReconcileOptions<'_>,
            _policy: proxiima_core::EmbeddingRuntimePolicy,
            _proof: proxiima_core::OperatorMaintenanceProof,
        ) -> Result<proxiima_core::EmbeddingReconcileOutcome, StorageError> {
            Err(StorageError::Internal("unused".into()))
        }
        async fn reconcile_embeddings_until(
            &self,
            _options: proxiima_core::EmbeddingReconcileOptions<'_>,
            _policy: proxiima_core::EmbeddingRuntimePolicy,
            stop: &proxiima_core::storage_ports::ReconcileStop,
            _cursor: &ReconcileCursor,
            _proof: proxiima_core::OperatorMaintenanceProof,
        ) -> Result<proxiima_core::ReconcileUntilOutcome, StorageError> {
            let counts = proxiima_core::EmbeddingReconcileOutcome::default();
            let (pass, end) = self.current();
            Ok(match end {
                PassEnd::Unconfirmed { pid, wait } => {
                    self.leave_unconfirmed(stop, pid, wait).await;
                    push(&self.events, format!("pass {pass} left backend {pid}"));
                    proxiima_core::ReconcileUntilOutcome::Unsettled(counts)
                }
                PassEnd::UnconfirmedOwnerPage { .. } => unreachable!("the page ended the pass"),
                PassEnd::Stopped => {
                    push(&self.events, format!("pass {pass} stopped"));
                    proxiima_core::ReconcileUntilOutcome::Stopped(counts)
                }
                PassEnd::Settled => {
                    push(&self.events, format!("pass {pass} settled"));
                    proxiima_core::ReconcileUntilOutcome::Settled(counts)
                }
            })
        }
        async fn end_reconcile_backend(
            &self,
            backend: &proxiima_core::storage_ports::ReconcileBackend,
            _proof: proxiima_core::OperatorMaintenanceProof,
        ) -> Result<proxiima_core::storage_ports::ReconcileBackendProbe, StorageError> {
            use proxiima_core::storage_ports::ReconcileBackendProbe;

            let attempt = self
                .attempts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let answer = self
                .probes
                .get(attempt)
                .or(self.probes.last())
                .copied()
                .expect("a scripted answer");
            let said = match answer {
                Some(ReconcileBackendProbe::Gone) => "gone",
                Some(ReconcileBackendProbe::Running) => "running",
                Some(ReconcileBackendProbe::OtherInstance) => "other instance",
                None => "no answer",
            };
            push(&self.events, format!("end {}: {said}", backend.pid));
            self.probed.notify_one();
            match answer {
                Some(answer) => Ok(answer),
                None => std::future::pending().await,
            }
        }
        async fn embedding_owner_page(
            &self,
            _after: Option<proxiima_core::OwnerId>,
            _limit: i64,
            _proof: proxiima_core::OperatorMaintenanceProof,
        ) -> Result<Vec<proxiima_core::OwnerId>, StorageError> {
            Err(StorageError::Internal("unused".into()))
        }
        async fn embedding_owner_page_until(
            &self,
            after: Option<proxiima_core::OwnerId>,
            _limit: i64,
            stop: &proxiima_core::storage_ports::ReconcileStop,
            _proof: proxiima_core::OperatorMaintenanceProof,
        ) -> Result<proxiima_core::OwnerPageUntilOutcome, StorageError> {
            if after.is_some() {
                return Ok(proxiima_core::OwnerPageUntilOutcome::Settled(Vec::new()));
            }
            self.pass.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let (pass, end) = self.current();
            if let PassEnd::UnconfirmedOwnerPage { pid } = end {
                self.leave_unconfirmed(stop, pid, PassWait::Release).await;
                push(&self.events, format!("pass {pass} page left backend {pid}"));
                return Ok(proxiima_core::OwnerPageUntilOutcome::Unsettled);
            }
            Ok(proxiima_core::OwnerPageUntilOutcome::Settled(vec![
                self.owner,
            ]))
        }
        async fn embedding_coverage(
            &self,
            _owner: &proxiima_core::OwnerId,
            _spaces: &[proxiima_core::EmbeddingSpace],
            _non_embeddable_schemas: &[String],
            _route_revision: Option<u64>,
            _proof: proxiima_core::OperatorMaintenanceProof,
        ) -> Result<
            Vec<(
                proxiima_core::EmbeddingSpace,
                proxiima_core::storage_ports::EmbeddingSpaceCounts,
            )>,
            StorageError,
        > {
            Err(StorageError::Internal("unused".into()))
        }
        async fn purge_embedding_spaces(
            &self,
            _owner: &proxiima_core::OwnerId,
            _keep: &[proxiima_core::EmbeddingSpace],
            _limit: i64,
            _route_revision: Option<u64>,
            _proof: proxiima_core::OperatorMaintenanceProof,
        ) -> Result<proxiima_core::storage_ports::EmbeddingPurgeOutcome, StorageError> {
            Err(StorageError::Internal("unused".into()))
        }
        async fn reconcile_owner_embeddings(
            &self,
            _options: proxiima_core::OwnerReconcileOptions<'_>,
            _policy: proxiima_core::EmbeddingRuntimePolicy,
            _proof: proxiima_core::OperatorMaintenanceProof,
        ) -> Result<proxiima_core::EmbeddingReconcileOutcome, StorageError> {
            Err(StorageError::Internal("unused".into()))
        }
        async fn embedding_catch_ups(
            &self,
            _cursor: Option<proxiima_core::CatchUpCursor>,
            _limit: i64,
            _proof: proxiima_core::OperatorMaintenanceProof,
        ) -> Result<proxiima_core::EmbeddingCatchUps, StorageError> {
            Ok(proxiima_core::EmbeddingCatchUps::default())
        }
        async fn settle_embedding_catch_up(
            &self,
            _catch_up: &proxiima_core::EmbeddingCatchUp,
            _proof: proxiima_core::OperatorMaintenanceProof,
        ) -> Result<(), StorageError> {
            Ok(())
        }
        async fn advance_embedding_route_revision(
            &self,
            _owner: &proxiima_core::OwnerId,
            min_revision: u64,
            _routed: &[proxiima_core::EmbeddingSpace],
            _proof: proxiima_core::OperatorMaintenanceProof,
        ) -> Result<u64, StorageError> {
            Ok(min_revision)
        }
        async fn embedding_route_min_revisions(
            &self,
            _owners: &[proxiima_core::OwnerId],
            _proof: proxiima_core::OperatorMaintenanceProof,
        ) -> Result<std::collections::HashMap<proxiima_core::OwnerId, u64>, StorageError> {
            Ok(std::collections::HashMap::new())
        }
    }

    /// Logs each claim (which finds no job) in `events`.
    #[derive(Debug)]
    struct ClaimLog {
        events: Events,
        claimed: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl proxiima_core::storage_ports::EmbeddingJobPort for ClaimLog {
        async fn claim_pending_embedding_jobs(
            &self,
            _limit: i64,
            _skip_owners: &[proxiima_core::OwnerId],
            _skip_owner_spaces: &[(proxiima_core::OwnerId, proxiima_core::EmbeddingSpace)],
        ) -> Result<Vec<proxiima_core::EmbeddingJobClaim>, StorageError> {
            push(&self.events, "claim");
            self.claimed.notify_one();
            Ok(Vec::new())
        }
        async fn complete_embedding_job(
            &self,
            _claim: &proxiima_core::EmbeddingJobClaim,
        ) -> Result<(), StorageError> {
            Ok(())
        }
        async fn drain_vector_index_debt(&self, _limit: i64) -> Result<u64, StorageError> {
            Ok(0)
        }
        async fn renew_embedding_jobs(
            &self,
            _claims: &[proxiima_core::EmbeddingJobClaim],
        ) -> Result<u64, StorageError> {
            Ok(0)
        }
        async fn reclaim_stale_embedding_jobs(
            &self,
            _older_than_seconds: i64,
        ) -> Result<u64, StorageError> {
            Ok(0)
        }
        async fn fail_embedding_job(
            &self,
            _claim: &proxiima_core::EmbeddingJobClaim,
            _error: &str,
        ) -> Result<(), StorageError> {
            Ok(())
        }
        async fn fail_embedding_job_permanently(
            &self,
            _claim: &proxiima_core::EmbeddingJobClaim,
            _route_revision: Option<u64>,
            _error: &str,
        ) -> Result<(), StorageError> {
            Ok(())
        }
        async fn release_embedding_jobs(
            &self,
            _claims: &[proxiima_core::EmbeddingJobClaim],
            _error: &str,
        ) -> Result<(), StorageError> {
            Ok(())
        }
        async fn defer_embedding_jobs(
            &self,
            _claims: &[proxiima_core::EmbeddingJobClaim],
            _error: &str,
        ) -> Result<(), StorageError> {
            Ok(())
        }
        async fn enqueue_missing_embedding_jobs(
            &self,
            _permit: &proxiima_core::storage_ports::OwnerWritePermit,
            _spaces: &proxiima_core::WriteSpaces,
            _limit: i64,
            _non_embeddable_schemas: &[String],
        ) -> Result<u64, StorageError> {
            Ok(0)
        }
        async fn count_embedding_job_status(
            &self,
            _scope: Option<&proxiima_core::OwnerScope>,
            _owner: &proxiima_core::OwnerId,
        ) -> Result<proxiima_core::storage_ports::EmbeddingJobStatusCounts, StorageError> {
            Ok(proxiima_core::storage_ports::EmbeddingJobStatusCounts::default())
        }
        async fn embedding_job_diagnostics(
            &self,
            _scope: Option<&proxiima_core::OwnerScope>,
            _owner: &proxiima_core::OwnerId,
            _entities: &[proxiima_core::MemoryId],
        ) -> Result<Vec<proxiima_core::storage_ports::EmbeddingJobDiagnostic>, StorageError>
        {
            Ok(Vec::new())
        }
    }

    /// The embedding worker over a routed Owner whose startup passes end as
    /// `passes` say, its scripted port, and the claim log.
    fn scripted_worker(
        passes: Vec<PassEnd>,
        probes: Vec<ProbeAnswer>,
    ) -> (Arc<Engine>, Arc<ScriptedReconcile>, Arc<ClaimLog>, Events) {
        use proxiima_core::embedding::BoundEmbeddingClient;
        use proxiima_core::test_fixtures::{ConstantEmbedding, TestEmbeddingRouter};

        let owner = proxiima_core::OwnerId::new(uuid::Uuid::from_u128(99));
        let events = Events::default();
        let maintenance = Arc::new(ScriptedReconcile {
            owner,
            passes,
            probes,
            pass: std::sync::atomic::AtomicUsize::new(0),
            attempts: std::sync::atomic::AtomicUsize::new(0),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            probed: tokio::sync::Notify::new(),
            recorded: std::sync::Mutex::new(None),
            events: Arc::clone(&events),
        });
        let claims = Arc::new(ClaimLog {
            events: Arc::clone(&events),
            claimed: tokio::sync::Notify::new(),
        });
        let ports = proxiima_core::StoragePorts::rejecting_with_embedding_ports_for_tests(
            claims.clone(),
            maintenance.clone(),
        );
        let router = Arc::new(TestEmbeddingRouter::default());
        router.set_owner(
            owner,
            Some(
                BoundEmbeddingClient::bind(Arc::new(ConstantEmbedding::prefixed(
                    "scripted-768",
                    &[1.0_f32],
                )))
                .expect("bound"),
            ),
        );
        let engine = Arc::new(
            Engine::new_or_panic_for_tests(
                proxiima_core::SpiiceRegistry::new()
                    .try_freeze()
                    .expect("freeze"),
                ports,
            )
            .with_embedding_router(router),
        );
        (engine, maintenance, claims, events)
    }

    /// Quiesce the worker while its first pass is held, release the pass,
    /// and resume once quiescence resolves; the events up to the first claim.
    async fn quiesce_through(passes: Vec<PassEnd>, probes: Vec<ProbeAnswer>) -> Vec<String> {
        let (engine, maintenance, claims, events) = scripted_worker(passes, probes);
        let (control, gate) = QuiesceGate::new();
        let cancel = CancellationToken::new();
        let worker = tokio::spawn(embedding_worker(engine, cancel.clone(), gate));

        maintenance.entered.notified().await;
        let mut quiesce = Box::pin(control.quiesce());
        assert!(
            futures::FutureExt::now_or_never(quiesce.as_mut()).is_none(),
            "quiesce waits while the first pass runs"
        );
        assert_eq!(control.status(), FeatureStatus::Quiescing);
        maintenance.release.notify_one();
        assert_eq!(quiesce.await, Ok(()));
        push(&events, "quiesced");
        control.resume().expect("the worker is running");
        claims.claimed.notified().await;
        cancel.cancel();
        worker.await.expect("worker exits cleanly");
        let events = events.lock().expect("events").clone();
        events[..=events.iter().position(|e| e == "claim").expect("a claim")].to_vec()
    }

    /// A pass that leaves a transaction unconfirmed acknowledges no
    /// quiescence until its backend is seen gone. A later pass that only
    /// stops settles nothing; the probe does
    /// (`Proxiima.Embeddings.workerStart`).
    #[tokio::test(start_paused = true)]
    async fn an_unconfirmed_pass_holds_quiescence_until_its_backend_is_seen_gone() {
        let events = quiesce_through(
            vec![
                PassEnd::Unconfirmed {
                    pid: 7,
                    wait: PassWait::Release,
                },
                PassEnd::Stopped,
            ],
            vec![
                Some(proxiima_core::storage_ports::ReconcileBackendProbe::Running),
                Some(proxiima_core::storage_ports::ReconcileBackendProbe::Gone),
            ],
        )
        .await;
        assert_eq!(
            events,
            [
                "pass 1 left backend 7",
                "end 7: running",
                "end 7: gone",
                "pass 2 stopped",
                "quiesced",
                "claim",
            ]
        );
    }

    /// An unconfirmed Owner-page read holds quiescence the same way: the
    /// pass waits for the read's cleanup, and its backend is seen gone
    /// before the worker parks.
    #[tokio::test(start_paused = true)]
    async fn an_unconfirmed_owner_page_holds_quiescence_until_its_backend_is_seen_gone() {
        let events = quiesce_through(
            vec![PassEnd::UnconfirmedOwnerPage { pid: 8 }, PassEnd::Settled],
            vec![Some(
                proxiima_core::storage_ports::ReconcileBackendProbe::Gone,
            )],
        )
        .await;
        assert_eq!(
            events,
            [
                "pass 1 page left backend 8",
                "end 8: gone",
                "pass 2 settled",
                "quiesced",
                "claim",
            ]
        );
    }

    /// A pass that runs out its budget with its transaction unconfirmed
    /// starts no drain until its backend is seen gone: an answer from
    /// another instance settles nothing, nor does one that it still runs.
    /// The first claim follows the attempt that sees it gone and the pass
    /// run again.
    #[tokio::test(start_paused = true)]
    async fn an_expired_pass_drains_once_its_backend_is_seen_gone() {
        let start = tokio::time::Instant::now();
        let (engine, _maintenance, claims, events) = scripted_worker(
            vec![PassEnd::Unconfirmed {
                pid: 9,
                wait: PassWait::Deadline,
            }],
            vec![
                Some(proxiima_core::storage_ports::ReconcileBackendProbe::OtherInstance),
                Some(proxiima_core::storage_ports::ReconcileBackendProbe::Running),
                Some(proxiima_core::storage_ports::ReconcileBackendProbe::Gone),
            ],
        );
        let cancel = CancellationToken::new();
        let (_control, gate) = QuiesceGate::new();
        let worker = tokio::spawn(embedding_worker(engine, cancel.clone(), gate));
        claims.claimed.notified().await;
        cancel.cancel();
        worker.await.expect("worker exits cleanly");
        assert!(start.elapsed() >= STARTUP_RECONCILE_BUDGET);
        let events = events.lock().expect("events").clone();
        assert_eq!(
            events[..6],
            [
                "pass 1 left backend 9",
                "end 9: other instance",
                "end 9: running",
                "end 9: gone",
                "pass 2 settled",
                "claim",
            ]
        );
    }

    /// An attempt to end a backend that never answers counts as failed once
    /// its time is up, and the next attempt runs; shutdown interrupts the
    /// one in flight, and the worker exits with the backend unsettled and
    /// no claim made.
    #[tokio::test(start_paused = true)]
    async fn shutdown_interrupts_an_attempt_that_never_answers() {
        let (engine, maintenance, _claims, events) = scripted_worker(
            vec![PassEnd::Unconfirmed {
                pid: 10,
                wait: PassWait::Deadline,
            }],
            vec![None],
        );
        let cancel = CancellationToken::new();
        let (_control, gate) = QuiesceGate::new();
        let worker = tokio::spawn(embedding_worker(engine, cancel.clone(), gate));
        maintenance.probed.notified().await;
        maintenance.probed.notified().await;
        cancel.cancel();
        worker.await.expect("worker exits cleanly");
        assert_eq!(
            *events.lock().expect("events"),
            [
                "pass 1 left backend 10",
                "end 10: no answer",
                "end 10: no answer",
            ]
        );
        let recorded = maintenance.recorded.lock().expect("recorded").clone();
        assert_eq!(
            recorded.expect("the pass recorded its backend").pending(),
            [scripted_backend(10)]
        );
    }
}

#[cfg(test)]
mod prune_tests {
    use std::num::NonZeroU32;
    use std::sync::Mutex;

    use super::*;

    /// A port holding `eligible` records past the horizon.
    struct Backlog(Mutex<u64>);

    #[async_trait::async_trait]
    impl PublicationRetentionPort for Backlog {
        async fn prune_published(
            &self,
            _older_than: Duration,
            limit: NonZeroU32,
        ) -> Result<u64, StorageError> {
            let mut eligible = self.0.lock().unwrap();
            let deleted = (*eligible).min(u64::from(limit.get()));
            *eligible -= deleted;
            Ok(deleted)
        }
    }

    #[tokio::test]
    async fn one_prune_sequence_removes_every_eligible_record() {
        let limit = NonZeroU32::new(1_000).unwrap();
        for eligible in [0, 1, 999, 1_000, 1_001, 4_500] {
            let port = Backlog(Mutex::new(eligible));
            let removed = prune_until_short(
                &port,
                Duration::from_mins(1),
                limit,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
            assert_eq!(removed, eligible);
            assert_eq!(*port.0.lock().unwrap(), 0);
        }
    }

    #[tokio::test]
    async fn a_cancelled_sequence_stops_between_batches() {
        let port = Backlog(Mutex::new(5_000));
        let cancel = CancellationToken::new();
        cancel.cancel();
        let removed = prune_until_short(
            &port,
            Duration::from_mins(1),
            NonZeroU32::new(1_000).unwrap(),
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(removed, 0);
    }
}

#[cfg(test)]
mod ledger_tests {
    use super::*;

    #[test]
    fn joint_status_matches_ledger_vectors() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../core/tests/ledger_vectors.json")).unwrap();
        let rows = vectors["Proxiima.Operations.jointGateStatus"]
            .as_array()
            .expect("joint status ledger vectors");
        let status = |value: &serde_json::Value| match value.as_str().unwrap() {
            "running" => FeatureStatus::Running,
            "quiescing" => FeatureStatus::Quiescing,
            "quiescent" => FeatureStatus::Quiescent,
            "stopped" => FeatureStatus::Stopped,
            other => panic!("unknown gate status: {other}"),
        };
        for row in rows {
            assert_eq!(
                joint_gate_status(&[status(&row["in"][0]), status(&row["in"][1])]),
                status(&row["out"]),
            );
        }
    }
}
