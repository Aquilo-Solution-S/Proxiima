//! Quiesce and resume of the embedding worker (docs/configuration.md §Quiesce and resume)
//! against a real Postgres: the worker stops claiming and holds nothing
//! while serving continues, and resume drains what queued meanwhile.
//!
//! The worker interval is an hour in every case that does not count
//! intervals, so only the gate's wake-ups and committed writes can end an
//! idle sleep.

use crate::setup_error;
use setup_error::expect_described;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures::FutureExt;
use proxiima::spiice::{NamedMigrator, SpiiceBundle, SpiiceRegistry, SpiiceRegistryError};
use proxiima::{
    AppInfo, Feature, FeatureControl, FeatureControlError, FeatureStatus, Proxiima, ServedSurface,
    SpiiceApp, company_owner,
};
use proxiima_core::embedding::{EmbeddingClient, LlmError};
use proxiima_core::test_fixtures::ConstantEmbedding;
use proxiima_core::{
    AgentNoteV1, AuthError, AuthPath, Authenticator, AuthzContext, Credentials, OwnerId, Role,
    UserId,
};
use proxiima_pg_testkit::{SplitRoleDb, db_url};
use tokio::sync::Notify;
use uuid::Uuid;

use crate::migrated_app;

const MODEL: &str = "feature-control-embed";
const PATIENCE: Duration = Duration::from_secs(30);

struct BareApp;

impl SpiiceBundle for BareApp {
    fn register(_registry: &mut SpiiceRegistry) -> Result<(), SpiiceRegistryError> {
        Ok(())
    }

    fn migrators() -> Vec<NamedMigrator> {
        Vec::new()
    }
}

impl SpiiceApp for BareApp {
    fn app_info() -> AppInfo {
        AppInfo {
            id: "feature-control",
            title: "Feature Control",
            version: "1",
        }
    }
}

#[derive(Debug)]
struct StubAuth {
    subject: UserId,
    owner: OwnerId,
}

#[async_trait]
impl Authenticator for StubAuth {
    async fn authenticate(&self, _credentials: &Credentials) -> Result<AuthzContext, AuthError> {
        Ok(AuthzContext::for_subject_with_role(
            self.subject,
            [(self.owner, Role::admin())],
            AuthPath::HostBearer,
        ))
    }
}

/// An embedding client that can hold its next call: `entered` fires when the
/// call is made, and the call returns only after `release`.
#[derive(Debug)]
struct GatedEmbedding {
    inner: ConstantEmbedding,
    hold_next: AtomicBool,
    entered: Notify,
    release: Notify,
}

impl GatedEmbedding {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: ConstantEmbedding::prefixed(MODEL, &[0.25, 0.5, 0.75]),
            hold_next: AtomicBool::new(false),
            entered: Notify::new(),
            release: Notify::new(),
        })
    }

    fn hold_next_call(&self) {
        self.hold_next.store(true, Ordering::Release);
    }

    async fn in_flight(&self) {
        tokio::time::timeout(Duration::from_secs(15), self.entered.notified())
            .await
            .expect("an embedding call is in flight");
    }
}

#[async_trait]
impl EmbeddingClient for GatedEmbedding {
    async fn embed(&self, text: &str) -> Result<Vec<f32>, LlmError> {
        if self.hold_next.swap(false, Ordering::AcqRel) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        self.inner.embed(text).await
    }

    async fn embed_many(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, LlmError> {
        if self.hold_next.swap(false, Ordering::AcqRel) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        self.inner.embed_many(texts).await
    }

    fn batches_requests(&self) -> bool {
        true
    }

    fn model_id(&self) -> &str {
        self.inner.model_id()
    }

    fn dim(&self) -> usize {
        self.inner.dim()
    }
}

#[derive(Debug)]
struct MisconfiguredEmbedding {
    inner: Arc<GatedEmbedding>,
    calls: AtomicUsize,
}

#[async_trait]
impl EmbeddingClient for MisconfiguredEmbedding {
    async fn embed(&self, _text: &str) -> Result<Vec<f32>, LlmError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(LlmError::Configuration(
            proxiima_core::EmbeddingConfigurationFault::Unauthorized,
        ))
    }

    fn model_id(&self) -> &str {
        self.inner.model_id()
    }

    fn dim(&self) -> usize {
        self.inner.dim()
    }
}

struct World {
    db: SplitRoleDb,
    inspection: sqlx::PgPool,
    owner: OwnerId,
    subject: UserId,
    client: Arc<GatedEmbedding>,
}

/// Rows of `proxiima_core.embedding_jobs` by status, and finished vectors.
#[derive(Debug, PartialEq, Eq)]
struct Queue {
    pending: i64,
    processing: i64,
    embedded: i64,
}

impl World {
    async fn new(prefix: &str) -> Self {
        let db = expect_described(
            "PG required for tests",
            SplitRoleDb::create(prefix, &[]).await,
        )
        .await;
        migrated_app::migrate_app::<BareApp>(db.platform_url()).await;
        let inspection = expect_described(
            "inspection pool",
            sqlx::PgPool::connect(&db_url(db.name())).await,
        )
        .await;
        Self {
            db,
            inspection,
            owner: company_owner(Uuid::now_v7()),
            subject: UserId::new(Uuid::now_v7()),
            client: GatedEmbedding::new(),
        }
    }

    fn app(&self, worker_interval: Duration) -> Proxiima<'static, BareApp> {
        self.base_app(worker_interval)
            .configure(|b| b.embed_client(self.client.clone()))
    }

    fn base_app(&self, worker_interval: Duration) -> Proxiima<'static, BareApp> {
        Proxiima::<BareApp>::app().configure(|b| {
            b.database_url(self.db.runtime_url())
                .store_number(0)
                .platform_database_url(self.db.platform_url())
                .owner(self.owner)
                .authenticator(Arc::new(StubAuth {
                    subject: self.subject,
                    owner: self.owner,
                }))
                .served_surface(ServedSurface::All)
                .embedding_runtime_policy(
                    proxiima::EmbeddingRuntimePolicy::new(
                        Duration::from_mins(2),
                        32,
                        worker_interval,
                        Duration::from_mins(15),
                    )
                    .expect("embedding policy"),
                )
        })
    }

    /// Accept a write: it enqueues one embedding job.
    async fn write_note(&self, engine: &proxiima::Engine, title: &str) {
        self.write_note_for(engine, self.owner, title).await;
    }

    async fn write_note_for(&self, engine: &proxiima::Engine, owner: OwnerId, title: &str) {
        let authz = proxiima_core::test_fixtures::authenticated_context(
            AuthzContext::for_subject_with_role(
                self.subject,
                [(owner, Role::admin())],
                AuthPath::HostBearer,
            ),
        )
        .narrowed_to_owner(owner)
        .expect("trusted host resolved this exact owner");
        proxiima::testkit::store_sealed_memberships(&self.inspection, &authz)
            .await
            .expect("the subject is stored as the owner's admin");
        let note = AgentNoteV1 {
            note_id: Uuid::now_v7(),
            title: title.into(),
            body: title.into(),
            tags: Vec::new(),
            idempotency_key: Some(title.into()),
        };
        engine
            .ingest_fact(
                &authz,
                proxiima::FactWrite::new(owner, "test/feature-control", &note),
            )
            .await
            .expect("a quiescent worker does not stop writes");
    }

    async fn queue(&self) -> Queue {
        let (pending, processing, embedded) = sqlx::query_as::<_, (i64, i64, i64)>(
            "SELECT \
               (SELECT count(*) FROM proxiima_core.embedding_jobs WHERE status = 'pending')::bigint, \
               (SELECT count(*) FROM proxiima_core.embedding_jobs WHERE status = 'processing')::bigint, \
               (SELECT count(*) FROM proxiima_core.embeddings)::bigint",
        )
        .fetch_one(&self.inspection)
        .await
        .expect("queue counts");
        Queue {
            pending,
            processing,
            embedded,
        }
    }

    /// Wait until `embedded` vectors exist and no job is left.
    async fn wait_until_drained(&self, embedded: i64) {
        let drained = Queue {
            pending: 0,
            processing: 0,
            embedded,
        };
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if self.queue().await == drained {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the queue did not drain to {drained:?}"));
    }

    async fn close(self) {
        self.inspection.close().await;
    }
}

async fn serving(
    client: &reqwest::Client,
    base: &str,
    owner: OwnerId,
) -> (reqwest::StatusCode, reqwest::StatusCode) {
    let ready = client
        .get(format!("{base}/readyz"))
        .send()
        .await
        .expect("readyz answers")
        .status();
    let initialize = client
        .post(format!("{base}/mcp"))
        .header("Origin", "http://localhost")
        .header("Authorization", "Bearer any")
        .header("X-Proxiima-Owner", proxiima_server::owner_key(owner))
        .header("MCP-Protocol-Version", "2025-03-26")
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .json(&serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "feature-control-test", "version": "0"}
            }
        }))
        .send()
        .await
        .expect("MCP answers")
        .status();
    (ready, initialize)
}

/// A settlement that never comes fails the test instead of hanging it.
async fn within<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(PATIENCE, future)
        .await
        .expect("the operation settles")
}

#[tokio::test]
async fn configuration_fault_health_tracks_the_worker_and_clears_after_rebinding() {
    use proxiima_core::embedding::BoundEmbeddingClient;
    use proxiima_core::test_fixtures::TestEmbeddingRouter;

    let world = World::new("feature_control_configuration_health").await;
    let refused = Arc::new(MisconfiguredEmbedding {
        inner: world.client.clone(),
        calls: AtomicUsize::new(0),
    });
    let router = Arc::new(TestEmbeddingRouter::default());
    router.set_owner(
        world.owner,
        Some(BoundEmbeddingClient::bind(refused.clone()).unwrap()),
    );
    let running = expect_described(
        "host runs with a configured client",
        world
            .base_app(Duration::from_hours(1))
            .configure(|b| {
                b.embedding_router(router.clone())
                    .mcp_bind("127.0.0.1:0".parse().unwrap())
                    .health_endpoints(true)
            })
            .run()
            .await,
    )
    .await;
    let control = running.feature_control(Feature::EmbeddingWorker).unwrap();
    let base = format!("http://{}", running.mcp_addr().unwrap());
    let http = reqwest::Client::new();
    assert_eq!(within(control.quiesce()).await, Ok(()));
    let engine = running.host().engine();
    world
        .write_note(engine, "accepted before configuration refusal")
        .await;
    assert_eq!(refused.calls.load(Ordering::SeqCst), 0);
    assert_eq!(control.resume(), Ok(()));
    within(async {
        while engine.embedding_configuration_faults().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert_eq!(
        engine.embedding_configuration_faults(),
        vec![proxiima_core::EmbeddingConfigurationFault::Unauthorized]
    );
    let ready = http.get(format!("{base}/readyz")).send().await.unwrap();
    assert_eq!(ready.status(), reqwest::StatusCode::OK);
    assert_eq!(
        ready.text().await.unwrap(),
        "degraded: embedding configuration fault: HTTP 401"
    );
    assert_eq!(
        http.get(format!("{base}/healthz"))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::OK
    );
    assert_eq!(within(control.quiesce()).await, Ok(()));
    world
        .write_note(engine, "accepted while client is paused")
        .await;
    assert_eq!(
        world.queue().await,
        Queue {
            pending: 2,
            processing: 0,
            embedded: 0
        }
    );
    assert_eq!(refused.calls.load(Ordering::SeqCst), 1);

    router.set_owner(
        world.owner,
        Some(BoundEmbeddingClient::bind(world.client.clone()).unwrap()),
    );
    assert_eq!(control.resume(), Ok(()));
    within(async {
        while world.queue().await
            != (Queue {
                pending: 0,
                processing: 0,
                embedded: 2,
            })
        {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let ready = http.get(format!("{base}/readyz")).send().await.unwrap();
    assert_eq!(ready.status(), reqwest::StatusCode::OK);
    assert_eq!(ready.text().await.unwrap(), "ready");
    assert!(engine.embedding_configuration_faults().is_empty());
    assert_eq!(refused.calls.load(Ordering::SeqCst), 1);
    running.shutdown().await;
    world.close().await;
}

/// The acceptance path: after `quiesce()` returns, a write enqueues its job
/// and nothing claims it; serving answers the same before, during and after;
/// a direct `drain_embedding_jobs` call is outside the gate; `resume()` drains
/// what queued without waiting out the (hour-long) interval.
#[tokio::test]
async fn a_quiescent_worker_claims_nothing_while_serving_continues_and_resume_drains() {
    let world = World::new("feature_control_serving").await;
    let running = expect_described(
        "run",
        world
            .app(Duration::from_hours(1))
            .configure(|b| {
                b.mcp_bind("127.0.0.1:0".parse().expect("loopback bind"))
                    .health_endpoints(true)
            })
            .run()
            .await,
    )
    .await;
    let base = format!("http://{}", running.mcp_addr().expect("MCP bound"));
    let http = reqwest::Client::new();
    let control = running
        .feature_control(Feature::EmbeddingWorker)
        .expect("a configured embedding client starts the worker");
    assert_eq!(control.feature(), Feature::EmbeddingWorker);

    let before = serving(&http, &base, world.owner).await;
    assert_eq!(before.0, reqwest::StatusCode::OK);
    assert!(before.1.is_success(), "initialize: {}", before.1);

    // Quiesce first: whether the worker was in its startup reconcile, in its
    // first pass or already idle, it parks before it can claim anything.
    assert_eq!(within(control.quiesce()).await, Ok(()));
    assert_eq!(control.status(), FeatureStatus::Quiescent);

    let engine = running.host().engine();
    world.write_note(engine, "written while quiescent").await;
    assert_eq!(
        world.queue().await,
        Queue {
            pending: 1,
            processing: 0,
            embedded: 0
        },
        "the write enqueued its job and the parked worker did not claim it"
    );
    assert_eq!(
        serving(&http, &base, world.owner).await,
        before,
        "serving is unaffected"
    );

    // Not drained, not gated: a host that drains by hand is outside the gate.
    let direct = engine
        .drain_embedding_jobs(8)
        .await
        .expect("a direct drain");
    assert_eq!(direct.processed, 1);
    assert_eq!(control.status(), FeatureStatus::Quiescent);
    world.wait_until_drained(1).await;

    world
        .write_note(engine, "second write while quiescent")
        .await;
    assert_eq!(
        world.queue().await,
        Queue {
            pending: 1,
            processing: 0,
            embedded: 1
        }
    );

    assert_eq!(control.resume(), Ok(()));
    world.wait_until_drained(2).await;
    assert_eq!(control.status(), FeatureStatus::Running);
    assert_eq!(
        serving(&http, &base, world.owner).await,
        before,
        "serving after resume"
    );

    running.shutdown().await;
    world.close().await;
}

/// Absence has no signal once the worker is parked: `quiesce` has already
/// resolved, so later intervals cannot claim. The control half proves the
/// worker drains within them when it is not paused. The policy floor is one
/// second, so this test does not shrink the interval the way the outbox
/// poll does under `cfg(test)`.
#[tokio::test]
async fn a_job_enqueued_after_quiesce_stays_pending_across_several_worker_intervals() {
    const INTERVAL: Duration = Duration::from_secs(1);
    let world = World::new("feature_control_intervals").await;
    let built = expect_described("build", world.app(INTERVAL).build().await).await;
    let control = built
        .feature_control(Feature::EmbeddingWorker)
        .expect("a configured embedding client starts the worker");
    let engine = built.host().engine();

    world
        .write_note(engine, "control: the worker is draining")
        .await;
    world.wait_until_drained(1).await;

    assert_eq!(within(control.quiesce()).await, Ok(()));
    world.write_note(engine, "after quiesce").await;
    let held = Queue {
        pending: 1,
        processing: 0,
        embedded: 1,
    };
    // The worker is parked; poll the row instead of sitting out 3 s of
    // INTERVAL. A claim would move pending/processing, so several looks
    // still prove the job was never taken.
    for _ in 0..5 {
        assert_eq!(
            world.queue().await,
            held,
            "the quiescent worker never claimed the job"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(control.resume(), Ok(()));
    world.wait_until_drained(2).await;

    built.shutdown().await;
    world.close().await;
}

/// Kick one drain call that stops inside its first embedding call, with all
/// three jobs claimed: the worker is quiesced, three notes queue, and resume
/// sends it into the call.
async fn drain_call_in_flight(world: &World, built: &proxiima::BuiltProxiima) -> FeatureControl {
    let control = built
        .feature_control(Feature::EmbeddingWorker)
        .expect("a configured embedding client starts the worker");
    assert_eq!(within(control.quiesce()).await, Ok(()));
    for title in ["one", "two", "three"] {
        world.write_note(built.host().engine(), title).await;
    }
    world.client.hold_next_call();
    assert_eq!(control.resume(), Ok(()));
    world.client.in_flight().await;
    assert_eq!(
        world.queue().await,
        Queue {
            pending: 0,
            processing: 3,
            embedded: 0
        },
        "one drain call holds a claimed batch it has not processed"
    );
    control
}

#[tokio::test]
async fn a_quiesce_mid_batch_returns_only_after_the_drain_call_settles_every_claim() {
    let world = World::new("feature_control_midbatch").await;
    let built = expect_described("build", world.app(Duration::from_hours(1)).build().await).await;
    let control = drain_call_in_flight(&world, &built).await;

    let mut quiesce = Box::pin(control.quiesce());
    assert!(
        quiesce.as_mut().now_or_never().is_none(),
        "the quiesce waits for the call in progress"
    );
    assert_eq!(control.status(), FeatureStatus::Quiescing);

    world.client.release.notify_one();
    assert_eq!(within(quiesce).await, Ok(()));
    assert_eq!(
        world.queue().await,
        Queue {
            pending: 0,
            processing: 0,
            embedded: 3
        },
        "every claim of the call is completed before the quiesce returns"
    );
    assert_eq!(control.status(), FeatureStatus::Quiescent);

    // Shutdown while quiescent joins, and the handle outlives it.
    tokio::time::timeout(Duration::from_secs(10), built.shutdown())
        .await
        .expect("shutdown of a quiescent worker joins");
    assert_eq!(control.status(), FeatureStatus::Stopped);
    world.close().await;
}

/// A storage error after the claim must not leave claims behind for the
/// quiesce to outlive. The second vector write of the call is made to fail
/// (a trigger on `embeddings`): the call's one transaction rolls back, and all
/// three jobs are still `processing` when the error surfaces.
#[tokio::test]
async fn a_storage_error_mid_batch_returns_the_unsettled_claims_before_the_quiesce_resolves() {
    let world = World::new("feature_control_storage_error").await;
    let built = expect_described("build", world.app(Duration::from_hours(1)).build().await).await;
    let control = built
        .feature_control(Feature::EmbeddingWorker)
        .expect("a configured embedding client starts the worker");
    assert_eq!(within(control.quiesce()).await, Ok(()));
    sqlx::query(
        "CREATE FUNCTION proxiima_core.fail_second_vector() RETURNS trigger \
         LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog AS $$ \
         BEGIN \
           IF (SELECT count(*) FROM proxiima_core.embeddings) >= 1 THEN \
             RAISE EXCEPTION 'injected vector write failure'; \
           END IF; \
           RETURN NEW; \
         END $$",
    )
    .execute(&world.inspection)
    .await
    .expect("failure function");
    sqlx::query(
        "CREATE TRIGGER fail_second_vector BEFORE INSERT ON proxiima_core.embeddings \
         FOR EACH ROW EXECUTE FUNCTION proxiima_core.fail_second_vector()",
    )
    .execute(&world.inspection)
    .await
    .expect("failure trigger");
    for title in ["one", "two", "three"] {
        world.write_note(built.host().engine(), title).await;
    }
    world.client.hold_next_call();
    assert_eq!(control.resume(), Ok(()));
    world.client.in_flight().await;

    let mut quiesce = Box::pin(control.quiesce());
    assert!(quiesce.as_mut().now_or_never().is_none());
    world.client.release.notify_one();
    assert_eq!(within(quiesce).await, Ok(()));
    assert_eq!(
        world.queue().await,
        Queue {
            pending: 3,
            processing: 0,
            embedded: 0
        },
        "the batch commits as one: none of it is written, and its jobs are back to pending, not processing"
    );

    // Nothing was lost or doubled: with the fault gone, resume finishes the rest.
    sqlx::query("DROP TRIGGER fail_second_vector ON proxiima_core.embeddings")
        .execute(&world.inspection)
        .await
        .expect("drop failure trigger");
    assert_eq!(control.resume(), Ok(()));
    world.wait_until_drained(3).await;

    built.shutdown().await;
    world.close().await;
}

#[tokio::test]
async fn resume_while_quiescing_returns_resumed_and_the_worker_goes_on() {
    let world = World::new("feature_control_resumed").await;
    let built = expect_described("build", world.app(Duration::from_hours(1)).build().await).await;
    let control = drain_call_in_flight(&world, &built).await;

    let mut quiesce = Box::pin(control.quiesce());
    assert!(quiesce.as_mut().now_or_never().is_none());
    assert_eq!(control.resume(), Ok(()));
    assert_eq!(within(quiesce).await, Err(FeatureControlError::Resumed));
    assert_eq!(control.status(), FeatureStatus::Running);

    world.client.release.notify_one();
    world.wait_until_drained(3).await;
    // Still responsive: it did not park behind the abandoned quiesce.
    assert_eq!(within(control.quiesce()).await, Ok(()));

    built.shutdown().await;
    world.close().await;
}

#[tokio::test]
async fn shutdown_while_quiescing_stops_the_pending_quiesce_and_joins() {
    let world = World::new("feature_control_shutdown").await;
    let built = expect_described("build", world.app(Duration::from_hours(1)).build().await).await;
    let control = drain_call_in_flight(&world, &built).await;

    // One task polls the quiesce, then starts the shutdown (which cancels the
    // runtime), then releases the call: the worker meets a cancelled token.
    let (quiesced, (), ()) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(control.quiesce(), built.shutdown(), async {
            world.client.release.notify_one();
        })
    })
    .await
    .expect("shutdown joins");
    assert_eq!(quiesced, Err(FeatureControlError::Stopped));

    assert_eq!(control.status(), FeatureStatus::Stopped);
    assert_eq!(control.resume(), Err(FeatureControlError::Stopped));
    assert_eq!(control.quiesce().await, Err(FeatureControlError::Stopped));
    assert_eq!(
        world.queue().await,
        Queue {
            pending: 0,
            processing: 0,
            embedded: 3
        },
        "the call in flight still finished its batch"
    );
    world.close().await;
}

/// With an hour between idle polls, a write still gets its embedding within
/// a second: the committed write wakes the worker.
#[tokio::test]
async fn a_committed_write_wakes_a_worker_whose_interval_is_an_hour() {
    let world = World::new("feature_control_wake").await;
    let built = expect_described("build", world.app(Duration::from_hours(1)).build().await).await;
    // Let the boot reconcile and the first, empty drain run, so the worker
    // is asleep.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(world.queue().await.embedded, 0);

    let written = tokio::time::Instant::now();
    world
        .write_note(built.host().engine(), "wakes the worker")
        .await;
    world.wait_until_drained(1).await;
    assert!(
        written.elapsed() < Duration::from_secs(1),
        "embedded {:?} after the write, not after the hour",
        written.elapsed()
    );

    built.shutdown().await;
    world.close().await;
}

/// Shutdown does not wait out a stalled embedding route gateway during the
/// worker's startup reconciliation.
#[tokio::test]
async fn shutdown_cancels_startup_reconcile_while_a_route_lookup_is_held_open() {
    let world = World::new("feature_control_startup_cancel").await;
    // Seed a live head so startup reconciliation looks up this Owner's route.
    let seeded = expect_described(
        "seed build",
        world.base_app(Duration::from_hours(1)).build().await,
    )
    .await;
    world
        .write_note(seeded.host().engine(), "needs startup route lookup")
        .await;
    seeded.shutdown().await;

    let entered = Arc::new(Notify::new());
    let entered_route = Arc::clone(&entered);
    let app = axum::Router::new().route(
        "/v1/embeddings/route",
        axum::routing::get(move || {
            let entered = Arc::clone(&entered_route);
            async move {
                entered.notify_one();
                std::future::pending::<()>().await;
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind held gateway");
    let addr = listener.local_addr().expect("gateway address");
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("gateway serves");
    });

    let router = proxiima::EmbeddingRouterClient::new(
        proxiima::EmbeddingRouterConfig::new(format!("http://{addr}/v1"), None)
            .with_timeout(Duration::from_secs(60)),
    )
    .expect("loopback router client");
    let built = expect_described(
        "router build",
        world
            .base_app(Duration::from_hours(1))
            .configure(|b| b.embedding_router(Arc::new(router)))
            .build()
            .await,
    )
    .await;
    let control = built
        .feature_control(Feature::EmbeddingWorker)
        .expect("embedding worker started");

    tokio::time::timeout(Duration::from_secs(15), entered.notified())
        .await
        .expect("startup reconcile reaches the held gateway");

    tokio::time::timeout(Duration::from_secs(5), built.shutdown())
        .await
        .expect("shutdown cancels startup reconcile without waiting for the 60s gateway timeout");
    assert_eq!(control.status(), FeatureStatus::Stopped);

    server.abort();
    world.close().await;
}

/// A quiesce request reaches the worker's checkpoint without waiting out a
/// route gateway lookup held open during startup reconciliation.
#[tokio::test]
async fn quiesce_reaches_worker_checkpoint_while_startup_route_lookup_is_held_open() {
    let world = World::new("feature_control_startup_quiesce").await;
    let seeded = expect_described(
        "seed build",
        world.base_app(Duration::from_hours(1)).build().await,
    )
    .await;
    world
        .write_note(seeded.host().engine(), "needs startup route lookup")
        .await;
    seeded.shutdown().await;

    let entered = Arc::new(Notify::new());
    let entered_route = Arc::clone(&entered);
    let app = axum::Router::new().route(
        "/v1/embeddings/route",
        axum::routing::get(move || {
            let entered = Arc::clone(&entered_route);
            async move {
                entered.notify_one();
                std::future::pending::<()>().await;
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind held gateway");
    let addr = listener.local_addr().expect("gateway address");
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("gateway serves");
    });

    let router = proxiima::EmbeddingRouterClient::new(
        proxiima::EmbeddingRouterConfig::new(format!("http://{addr}/v1"), None)
            .with_timeout(Duration::from_secs(60)),
    )
    .expect("loopback router client");
    let built = expect_described(
        "router build",
        world
            .base_app(Duration::from_hours(1))
            .configure(|b| b.embedding_router(Arc::new(router)))
            .build()
            .await,
    )
    .await;
    let control = built
        .feature_control(Feature::EmbeddingWorker)
        .expect("embedding worker started");

    tokio::time::timeout(Duration::from_secs(15), entered.notified())
        .await
        .expect("startup reconcile reaches the held gateway");

    let quiesced = tokio::time::timeout(Duration::from_secs(5), control.quiesce())
        .await
        .expect("quiesce reaches checkpoint without waiting for the 60s gateway timeout");
    assert_eq!(quiesced, Ok(()));
    assert_eq!(control.status(), FeatureStatus::Quiescent);

    tokio::time::timeout(Duration::from_secs(5), built.shutdown())
        .await
        .expect("shutdown after quiesce");
    assert_eq!(control.status(), FeatureStatus::Stopped);

    server.abort();
    world.close().await;
}

/// While a startup reconcile write transaction is in flight in PostgreSQL,
/// `quiesce()` waits for that transaction to finish committing before the
/// worker reports `Quiescent`, and no subsequent reconcile page transaction
/// begins after the stop signal arrives.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn quiesce_waits_for_in_flight_startup_reconcile_write_to_commit() {
    const PAGE: i64 = proxiima_core::ledger!(Proxiima.Embeddings.reconcilePageSize);
    const SECOND_PAGE_ROWS: i64 = 5;
    let world = World::new("feature_control_startup_commit").await;
    // Seed PAGE + SECOND_PAGE_ROWS uncovered heads in bulk so startup reconcile
    // spans two separate PostgreSQL page transactions.
    let mut tx = world.inspection.begin().await.expect("seed tx");
    sqlx::query("LOCK TABLE proxiima_core.memory, proxiima_core.goal IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await
        .expect("lock tables for bulk seed");
    sqlx::query(
        "INSERT INTO proxiima_core.owners (owner_id, kind)
         VALUES ($1, 'group') ON CONFLICT DO NOTHING",
    )
    .bind(world.owner.into_inner())
    .execute(&mut *tx)
    .await
    .expect("seed owner");
    sqlx::query(
        "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
         SELECT uuidv7(), 'fact', 'core/agent-note-v1', $1, uuidv7()
           FROM generate_series(1, $2)",
    )
    .bind(world.owner.into_inner())
    .bind(PAGE + SECOND_PAGE_ROWS)
    .execute(&mut *tx)
    .await
    .expect("seed memory_head");
    sqlx::query(
        "INSERT INTO proxiima_core.memory
             (handle, t, kind, owner_id, schema_id, sidecar_tables, occurred_at, \"by\", via)
         SELECT h.handle, h.t, 'fact', $1, h.schema_id,
                ARRAY['proxiima_core.agent_note_v1'], uuid_extract_timestamp(h.t),
                $2, NULL
           FROM proxiima_core.memory_head h
          WHERE h.owner_id = $1",
    )
    .bind(world.owner.into_inner())
    .bind(world.subject.into_inner())
    .execute(&mut *tx)
    .await
    .expect("seed memory");
    sqlx::query(
        "INSERT INTO proxiima_core.agent_note_v1 (t, note_id, title, body, tags)
         SELECT m.t, uuidv7(), 'reconcile commit fence', 'body', '{}'
           FROM proxiima_core.memory m
          WHERE m.owner_id = $1",
    )
    .bind(world.owner.into_inner())
    .execute(&mut *tx)
    .await
    .expect("seed agent_note_v1");
    tx.commit().await.expect("commit bulk seed");

    // Hold an advisory lock on a dedicated session connection and block any
    // INSERT into `embedding_jobs` on it via an AFTER INSERT trigger so we can
    // observe Page 1's write transaction actively open before COMMIT.
    let mut holder = world.inspection.acquire().await.expect("holder conn");
    sqlx::query("SELECT pg_advisory_lock(4242, 1)")
        .execute(&mut *holder)
        .await
        .expect("take advisory lock");
    sqlx::raw_sql(
        "CREATE FUNCTION hold_startup_reconcile_commit() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             PERFORM pg_advisory_lock(4242, 1);
             PERFORM pg_advisory_unlock(4242, 1);
             RETURN NULL;
         END;
         $$;
         CREATE TRIGGER hold_startup_reconcile_commit_trig
             AFTER INSERT ON proxiima_core.embedding_jobs
             FOR EACH STATEMENT
             EXECUTE FUNCTION hold_startup_reconcile_commit();",
    )
    .execute(&world.inspection)
    .await
    .expect("install commit-hold trigger");

    let built = expect_described("build", world.app(Duration::from_hours(1)).build().await).await;
    let control = built
        .feature_control(Feature::EmbeddingWorker)
        .expect("embedding worker started");

    // Wait until Page 1's INSERT transaction is blocked inside the trigger
    // waiting on our advisory lock (before COMMIT).
    within(async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                     SELECT 1 FROM pg_locks
                      WHERE locktype = 'advisory'
                        AND classid = 4242
                        AND objid = 1
                        AND NOT granted
                 )",
            )
            .fetch_one(&world.inspection)
            .await
            .expect("check pg_locks");
            if waiting {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;

    let mut quiesce = Box::pin(control.quiesce());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        quiesce.as_mut().now_or_never().is_none(),
        "quiesce must not report Quiescent while the startup reconcile write is still uncommitted"
    );
    assert_eq!(control.status(), FeatureStatus::Quiescing);
    assert_eq!(
        world.queue().await.pending,
        0,
        "uncommitted insert is not visible yet"
    );

    // Let Page 1's write transaction finish and commit; quiesce now settles
    // with Page 1's jobs committed while Page 2's rows remain untouched.
    sqlx::query("SELECT pg_advisory_unlock(4242, 1)")
        .execute(&mut *holder)
        .await
        .expect("release advisory lock");
    assert_eq!(within(quiesce).await, Ok(()));
    assert_eq!(control.status(), FeatureStatus::Quiescent);
    assert_eq!(
        world.queue().await,
        Queue {
            pending: PAGE,
            processing: 0,
            embedded: 0
        },
        "Page 1 committed before Quiescent, Page 2 never started, and no claim ran after"
    );

    sqlx::raw_sql(
        "DROP TRIGGER hold_startup_reconcile_commit_trig ON proxiima_core.embedding_jobs;
         DROP FUNCTION hold_startup_reconcile_commit();",
    )
    .execute(&world.inspection)
    .await
    .expect("drop trigger");
    drop(holder);
    built.shutdown().await;
    world.close().await;
}

/// One stalled route lookup on an owner page must not prevent startup
/// reconciliation from queueing jobs for healthy Owners on the same page.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn startup_reconcile_queues_healthy_owner_while_another_route_is_held_open() {
    use axum::extract::RawQuery;

    let world = World::new("feature_control_startup_healthy").await;
    let stalled_owner = company_owner(Uuid::from_u128(1));
    let healthy_owner = company_owner(Uuid::from_u128(2));
    let seeded = expect_described(
        "seed build",
        world.base_app(Duration::from_hours(1)).build().await,
    )
    .await;
    for (owner, title) in [
        (stalled_owner, "stalled note"),
        (healthy_owner, "healthy note"),
    ] {
        let authz = proxiima_core::test_fixtures::authenticated_context(
            AuthzContext::for_subject_with_role(
                world.subject,
                [(owner, Role::admin())],
                AuthPath::HostBearer,
            ),
        )
        .narrowed_to_owner(owner)
        .expect("trusted owner");
        proxiima::testkit::store_sealed_memberships(&world.inspection, &authz)
            .await
            .expect("the subject is stored as the owner's admin");
        let note = AgentNoteV1 {
            note_id: Uuid::now_v7(),
            title: title.into(),
            body: title.into(),
            tags: Vec::new(),
            idempotency_key: Some(title.into()),
        };
        seeded
            .host()
            .engine()
            .ingest_fact(
                &authz,
                proxiima::FactWrite::new(owner, "test/startup", &note),
            )
            .await
            .expect("seed fact");
    }
    seeded.shutdown().await;

    let stalled_entered = Arc::new(Notify::new());
    let stalled_entered_srv = Arc::clone(&stalled_entered);
    let stalled_query = format!("owner={}", stalled_owner.into_inner());
    let healthy_query = format!("owner={}", healthy_owner.into_inner());
    let app = axum::Router::new().route(
        "/v1/embeddings/route",
        axum::routing::get(move |RawQuery(query): RawQuery| {
            let stalled_entered = Arc::clone(&stalled_entered_srv);
            let stalled_query = stalled_query.clone();
            let healthy_query = healthy_query.clone();
            async move {
                if query.as_deref() == Some(stalled_query.as_str()) {
                    stalled_entered.notify_one();
                    std::future::pending::<String>().await
                } else if query.as_deref() == Some(healthy_query.as_str()) {
                    r#"{"current":{"model_id":"m768","dim":768},"next":null,"revision":1}"#
                        .to_owned()
                } else {
                    r#"{"current":null,"next":null,"revision":1}"#.to_owned()
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind gateway");
    let addr = listener.local_addr().expect("gateway addr");
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("gateway serves");
    });

    let router = proxiima::EmbeddingRouterClient::new(
        proxiima::EmbeddingRouterConfig::new(format!("http://{addr}/v1"), None)
            .with_timeout(Duration::from_secs(60)),
    )
    .expect("loopback router");
    let built = expect_described(
        "router build",
        world
            .base_app(Duration::from_hours(1))
            .configure(|b| b.embedding_router(Arc::new(router)))
            .build()
            .await,
    )
    .await;
    let control = built
        .feature_control(Feature::EmbeddingWorker)
        .expect("embedding worker started");

    within(stalled_entered.notified()).await;

    // While `stalled_owner`'s lookup is still held open, `healthy_owner`'s job
    // is already queued in Postgres.
    within(async {
        loop {
            let count: i64 = sqlx::query_scalar(
                "SELECT count(*)::bigint FROM proxiima_core.embedding_jobs
                  WHERE owner_id = $1 AND model_id = 'm768' AND status = 'pending'",
            )
            .bind(healthy_owner.into_inner())
            .fetch_one(&world.inspection)
            .await
            .expect("count healthy jobs");
            if count == 1 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;

    // Quiesce still reaches the checkpoint immediately without waiting for the
    // stalled route lookup.
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), control.quiesce())
            .await
            .expect("quiesce while stalled owner held open"),
        Ok(())
    );
    let stalled_jobs: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM proxiima_core.embedding_jobs WHERE owner_id = $1",
    )
    .bind(stalled_owner.into_inner())
    .fetch_one(&world.inspection)
    .await
    .expect("count stalled jobs");
    assert_eq!(stalled_jobs, 0);

    built.shutdown().await;
    server.abort();
    world.close().await;
}

/// When blocked Owners' route gateway hangs, `drain_embedding_jobs` refreshes
/// concurrently within the pass budget instead of waiting serially for every
/// blocked Owner's HTTP timeout, backs off timed-out Owners, still drains
/// healthy queued work, and yields immediately to `stop` before claiming.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn drain_blocked_route_refresh_is_bounded_and_yields_to_stop() {
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Debug)]
    struct FaultyEmbedding;

    #[async_trait::async_trait]
    impl proxiima_core::embedding::EmbeddingClient for FaultyEmbedding {
        async fn embed(&self, _text: &str) -> Result<Vec<f32>, proxiima_core::embedding::LlmError> {
            // Returning a configuration fault pauses the Owner in `EmbeddingControl`.
            Err(LlmError::Configuration(
                proxiima_core::EmbeddingConfigurationFault::Unauthorized,
            ))
        }
        fn model_id(&self) -> &'static str {
            "faulty-768"
        }
        fn dim(&self) -> usize {
            768
        }
    }

    #[derive(Debug)]
    struct HealthyEmbedding(&'static str);

    #[async_trait::async_trait]
    impl proxiima_core::embedding::EmbeddingClient for HealthyEmbedding {
        async fn embed(&self, _text: &str) -> Result<Vec<f32>, proxiima_core::embedding::LlmError> {
            Ok(vec![0.5; 768])
        }
        fn model_id(&self) -> &'static str {
            self.0
        }
        fn dim(&self) -> usize {
            768
        }
    }

    #[derive(Debug)]
    struct ToggleHangRouter {
        blocked: Vec<OwnerId>,
        healthy: OwnerId,
        hang_blocked: AtomicBool,
        release_as_good: AtomicBool,
        release_blocked: tokio::sync::Notify,
        blocked_entered: tokio::sync::Notify,
        faulty: proxiima_core::embedding::BoundEmbeddingClient,
        repaired: proxiima_core::embedding::BoundEmbeddingClient,
        good: proxiima_core::embedding::BoundEmbeddingClient,
    }

    #[async_trait::async_trait]
    impl proxiima_core::embedding::EmbeddingRouter for ToggleHangRouter {
        async fn route(
            &self,
            owner: &OwnerId,
        ) -> Result<
            proxiima_core::embedding::EmbeddingRoute,
            proxiima_core::embedding::EmbeddingRouteError,
        > {
            if self.blocked.contains(owner) {
                if self.release_as_good.load(Ordering::SeqCst) {
                    return Ok(proxiima_core::embedding::EmbeddingRoute::current(
                        self.repaired.clone(),
                    ));
                }
                if self.hang_blocked.load(Ordering::SeqCst) {
                    let notified = self.release_blocked.notified();
                    self.blocked_entered.notify_waiters();
                    notified.await;
                    if self.release_as_good.load(Ordering::SeqCst) {
                        return Ok(proxiima_core::embedding::EmbeddingRoute::current(
                            self.repaired.clone(),
                        ));
                    }
                    std::future::pending::<()>().await;
                }
                return Ok(proxiima_core::embedding::EmbeddingRoute::current(
                    self.faulty.clone(),
                ));
            }
            if *owner == self.healthy {
                return Ok(proxiima_core::embedding::EmbeddingRoute::current(
                    self.good.clone(),
                ));
            }
            Ok(proxiima_core::embedding::EmbeddingRoute::none())
        }
    }

    let world = World::new("feature_control_blocked_refresh").await;
    let blocked_owners = vec![
        company_owner(Uuid::from_u128(11)),
        company_owner(Uuid::from_u128(12)),
        company_owner(Uuid::from_u128(13)),
    ];
    let healthy_owner = company_owner(Uuid::from_u128(20));

    let router = Arc::new(ToggleHangRouter {
        blocked: blocked_owners.clone(),
        healthy: healthy_owner,
        hang_blocked: AtomicBool::new(false),
        release_as_good: AtomicBool::new(false),
        release_blocked: tokio::sync::Notify::new(),
        blocked_entered: tokio::sync::Notify::new(),
        faulty: proxiima_core::embedding::BoundEmbeddingClient::bind(Arc::new(FaultyEmbedding))
            .expect("768"),
        repaired: proxiima_core::embedding::BoundEmbeddingClient::bind(Arc::new(HealthyEmbedding(
            "faulty-768",
        )))
        .expect("768"),
        good: proxiima_core::embedding::BoundEmbeddingClient::bind(Arc::new(HealthyEmbedding(
            "healthy-768",
        )))
        .expect("768"),
    });
    let built = expect_described(
        "build",
        world
            .base_app(Duration::from_hours(1))
            .configure(|b| b.embedding_router(router.clone()))
            .build()
            .await,
    )
    .await;
    let control = built
        .feature_control(Feature::EmbeddingWorker)
        .expect("embedding worker started");
    // Quiesce the background worker so this test drives every drain pass explicitly.
    assert_eq!(within(control.quiesce()).await, Ok(()));

    // 1. Seed one job per blocked owner and trigger the configuration fault
    //    so all three owners become blocked in EmbeddingControl.
    for (idx, owner) in blocked_owners.iter().enumerate() {
        world
            .write_note_for(built.host().engine(), *owner, &format!("blocked {idx}"))
            .await;
    }
    let first = built
        .host()
        .engine()
        .drain_embedding_jobs(10)
        .await
        .expect("initial fault drain");
    assert!(
        !first.configuration_faults.is_empty(),
        "configuration fault must pause the blocked owners' client"
    );

    // 2. Hang the blocked owners' route lookups and enqueue a healthy owner job.
    //    `drain_embedding_jobs` must bound refresh at the 2s pass budget and
    //    still drain the healthy job rather than stalling indefinitely.
    router.hang_blocked.store(true, Ordering::SeqCst);
    world
        .write_note_for(built.host().engine(), healthy_owner, "healthy note")
        .await;
    let started = tokio::time::Instant::now();
    let drained = tokio::time::timeout(
        Duration::from_secs(6),
        built.host().engine().drain_embedding_jobs(10),
    )
    .await
    .expect("blocked route refresh must respect the pass budget")
    .expect("drain succeeds for healthy work");
    assert_eq!(
        (drained.processed, drained.failed),
        (1, 0),
        "healthy owner's job must drain after refresh budget expires"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "drain returned within refresh budget: {:?}",
        started.elapsed()
    );

    // 3. In-flight blocked refreshes continue in the background without
    //    re-stalling an immediate second pass for healthy work.
    world
        .write_note_for(built.host().engine(), healthy_owner, "healthy note 2")
        .await;
    let fast_start = tokio::time::Instant::now();
    let fast = built
        .host()
        .engine()
        .drain_embedding_jobs(10)
        .await
        .expect("second pass");
    assert_eq!((fast.processed, fast.failed), (1, 0));
    assert!(
        fast_start.elapsed() < Duration::from_secs(1),
        "in-flight blocked refreshes must not re-stall the next pass: {:?}",
        fast_start.elapsed()
    );

    // 3b. When the slow refreshes finally complete AFTER the 2s pass budget
    //     with the repaired route, the background tasks apply the new route to
    //     EmbeddingControl so configuration faults clear and all three blocked
    //     owners' pending jobs drain immediately on the next pass.
    router.release_as_good.store(true, Ordering::SeqCst);
    router.release_blocked.notify_waiters();
    within(async {
        while !built
            .host()
            .engine()
            .embedding_configuration_faults()
            .is_empty()
        {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let recovered = built
        .host()
        .engine()
        .drain_embedding_jobs(10)
        .await
        .expect("recovered blocked owners drain");
    assert_eq!(
        (recovered.processed, recovered.failed),
        (3, 0),
        "slow background route recovery must unblock all three owners"
    );

    // 4. On a fresh engine with a hanging blocked owner, triggering `stop`
    //    yields immediately before claiming any pending healthy job.
    let stop_router = Arc::new(ToggleHangRouter {
        blocked: vec![blocked_owners[0]],
        healthy: healthy_owner,
        hang_blocked: AtomicBool::new(false),
        release_as_good: AtomicBool::new(false),
        release_blocked: tokio::sync::Notify::new(),
        blocked_entered: tokio::sync::Notify::new(),
        faulty: proxiima_core::embedding::BoundEmbeddingClient::bind(Arc::new(FaultyEmbedding))
            .expect("768"),
        repaired: proxiima_core::embedding::BoundEmbeddingClient::bind(Arc::new(HealthyEmbedding(
            "faulty-768",
        )))
        .expect("768"),
        good: proxiima_core::embedding::BoundEmbeddingClient::bind(Arc::new(HealthyEmbedding(
            "healthy-768",
        )))
        .expect("768"),
    });
    let built2 = expect_described(
        "build2",
        world
            .base_app(Duration::from_hours(1))
            .configure(|b| b.embedding_router(stop_router.clone()))
            .build()
            .await,
    )
    .await;
    let control2 = built2
        .feature_control(Feature::EmbeddingWorker)
        .expect("embedding worker 2");
    assert_eq!(within(control2.quiesce()).await, Ok(()));
    world
        .write_note_for(built2.host().engine(), blocked_owners[0], "blocked stop")
        .await;
    let _ = built2
        .host()
        .engine()
        .drain_embedding_jobs(10)
        .await
        .expect("prime blocked owner");
    stop_router.hang_blocked.store(true, Ordering::SeqCst);
    world
        .write_note_for(built2.host().engine(), healthy_owner, "unclaimed on stop")
        .await;
    let stop_signal = Arc::new(tokio::sync::Notify::new());
    let trigger = stop_signal.clone();
    let entered = stop_router.clone();
    let stopper = tokio::spawn(async move {
        entered.blocked_entered.notified().await;
        trigger.notify_one();
    });
    let yield_start = tokio::time::Instant::now();
    let yielded = tokio::time::timeout(
        Duration::from_secs(2),
        built2
            .host()
            .engine()
            .drain_embedding_jobs_until(10, stop_signal.notified()),
    )
    .await
    .expect("drain must yield immediately to stop during blocked refresh")
    .expect("yielded drain");
    stopper.await.expect("stopper");
    assert_eq!(
        (yielded.processed, yielded.failed),
        (0, 0),
        "yielded pass must not claim any jobs"
    );
    assert!(
        yield_start.elapsed() < Duration::from_secs(1),
        "yielded promptly before pass budget: {:?}",
        yield_start.elapsed()
    );

    built2.shutdown().await;
    built.shutdown().await;
    world.close().await;
}
