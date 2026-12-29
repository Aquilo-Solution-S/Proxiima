use super::{
    DrainAction, EmbeddingConfigurationFault, EmbeddingInputRefusal, LlmError, Stop, drain_action,
};

/// The Fact `memory_id` as a job names it.
const fn fact(memory_id: crate::MemoryId) -> crate::EmbeddableEntityRef {
    crate::EmbeddableEntityRef::Memory {
        kind: crate::MemoryKind::Fact,
        memory_id,
    }
}

#[test]
fn drain_actions_match_ledger_vectors() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/ledger_vectors.json"))
            .expect("parse ledger vectors");
    for row in vectors["Proxiima.Embeddings.drainAction"]
        .as_array()
        .expect("drain action vectors")
    {
        let result = match row["in"][0].as_str().expect("provider result") {
            "success" => Ok(vec![vec![1.0]]),
            "inputRefused" => Err(LlmError::InputRefused(
                EmbeddingInputRefusal::PayloadTooLarge,
            )),
            "transient" => Err(LlmError::retryable("provider unavailable")),
            "configuration" => Err(LlmError::Configuration(
                EmbeddingConfigurationFault::Unauthorized,
            )),
            "withheld" => Err(LlmError::BackedOff {
                status: Some(503),
                retry_after: std::time::Duration::from_secs(5),
            }),
            unknown => panic!("unknown provider result: {unknown}"),
        };
        let action = match drain_action(result) {
            DrainAction::Publish(_) => "publish",
            DrainAction::Isolate(_) => "isolate",
            DrainAction::Stop(Stop::Defer(_)) => "defer",
            DrainAction::Stop(Stop::Release(_)) => "release",
        };
        assert_eq!(row["out"], action, "{row}");
    }
}

/// If all 16 detached blocked-owner route refreshes stall on a host-provided
/// router, the finite detached timeout releases their slots into
/// `route_backoff` so a 17th paused owner can still refresh and recover.
#[tokio::test(start_paused = true)]
#[allow(clippy::too_many_lines)]
async fn stalled_detached_refreshes_release_slots_at_request_timeout() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use crate::OwnerId;
    use crate::embedding::{
        BoundEmbeddingClient, EmbeddingClient, EmbeddingRoute, EmbeddingRouteError, EmbeddingRouter,
    };

    #[derive(Debug)]
    struct FaultyClient;

    #[async_trait::async_trait]
    impl EmbeddingClient for FaultyClient {
        async fn embed(&self, _text: &str) -> Result<Vec<f32>, LlmError> {
            Err(LlmError::Configuration(
                EmbeddingConfigurationFault::Unauthorized,
            ))
        }
        fn model_id(&self) -> &'static str {
            "slot-test-768"
        }
        fn dim(&self) -> usize {
            768
        }
    }

    #[derive(Debug)]
    struct HealthyClient;

    #[async_trait::async_trait]
    impl EmbeddingClient for HealthyClient {
        async fn embed(&self, _text: &str) -> Result<Vec<f32>, LlmError> {
            Ok(vec![0.5; 768])
        }
        fn model_id(&self) -> &'static str {
            "slot-test-768"
        }
        fn dim(&self) -> usize {
            768
        }
    }

    #[derive(Debug)]
    struct SeventeenOwnerRouter {
        stalled: Vec<OwnerId>,
        seventeenth: OwnerId,
        armed: AtomicBool,
        faulty: BoundEmbeddingClient,
        healthy: BoundEmbeddingClient,
    }

    #[async_trait::async_trait]
    impl EmbeddingRouter for SeventeenOwnerRouter {
        async fn route(&self, owner: &OwnerId) -> Result<EmbeddingRoute, EmbeddingRouteError> {
            if self.armed.load(Ordering::SeqCst) {
                if self.stalled.contains(owner) {
                    std::future::pending::<()>().await;
                }
                if *owner == self.seventeenth {
                    return Ok(EmbeddingRoute::current(self.healthy.clone()));
                }
            }
            Ok(EmbeddingRoute::current(self.faulty.clone()))
        }
    }

    let stalled: Vec<OwnerId> = (1_u128..=16)
        .map(|n| OwnerId::new(uuid::Uuid::from_u128(n)))
        .collect();
    let seventeenth = OwnerId::new(uuid::Uuid::from_u128(17));
    let faulty = BoundEmbeddingClient::bind(Arc::new(FaultyClient)).expect("768");
    let healthy = BoundEmbeddingClient::bind(Arc::new(HealthyClient)).expect("768");
    let router = Arc::new(SeventeenOwnerRouter {
        stalled: stalled.clone(),
        seventeenth,
        armed: AtomicBool::new(false),
        faulty,
        healthy,
    });

    let engine = crate::Engine::new_or_panic_for_tests(
        crate::SpiiceRegistry::new().try_freeze().expect("freeze"),
        crate::StoragePorts::rejecting_for_tests(),
    )
    .with_embedding_router(router.clone());

    // Observe all 17 owners on the shared faulty client, then trigger a
    // configuration fault so all 17 are blocked.
    for owner in stalled.iter().copied().chain(std::iter::once(seventeenth)) {
        let _ = engine.embedding_route(&owner).await.expect("initial route");
    }
    let _ = engine
        .embedding_route(&stalled[0])
        .await
        .expect("route")
        .current_client()
        .expect("current")
        .embed("trigger pause")
        .await;
    assert_eq!(
        engine
            .embedding_control
            .blocked_pairs(tokio::time::Instant::now())
            .len(),
        17
    );

    // Arm the stall: pass 1 fills all 16 refresh slots with stalled owners 1..=16.
    router.armed.store(true, Ordering::SeqCst);
    let pending = std::pin::pin!(std::future::pending::<()>());
    let stop = super::DrainStop::new(pending);
    assert!(!engine.refresh_blocked_embedding_routes_until(&stop).await);
    assert!(
        engine
            .embedding_control
            .blocked_pairs(tokio::time::Instant::now())
            .iter()
            .any(|(owner, _)| *owner == seventeenth),
        "17th owner is still blocked while slots 1..=16 are occupied"
    );

    // Advance past the detached refresh timeout so all 16 stalled tasks time
    // out, release their slots, and move into route_backoff.
    tokio::time::advance(
        engine.embedding_runtime_policy().request_timeout() + Duration::from_secs(1),
    )
    .await;
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }

    // Pass 2 must now claim owner 17 and unblock it with its repaired route.
    assert!(!engine.refresh_blocked_embedding_routes_until(&stop).await);
    assert!(
        !engine
            .embedding_control
            .blocked_pairs(tokio::time::Instant::now())
            .iter()
            .any(|(owner, _)| *owner == seventeenth),
        "17th owner must refresh and unblock once stalled slots time out"
    );
}

/// A stop signal fired either before entry or before claiming (even with zero
/// blocked owners eligible for route refresh) must stop `drain_embedding_jobs_until`
/// from claiming any embedding jobs.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn stopped_drain_claims_zero_jobs_when_no_owner_refresh_is_eligible() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use crate::embedding::{EmbeddingRoute, EmbeddingRouteError, EmbeddingRouter};
    use crate::storage_ports::{
        EmbeddingJobDiagnostic, EmbeddingJobPort, EmbeddingJobStatusCounts, OwnerWritePermit,
    };
    use crate::{EmbeddingJobClaim, EmbeddingSpace, MemoryId, OwnerId, OwnerScope, StorageError};

    #[derive(Debug)]
    struct IdleRouter;

    #[async_trait::async_trait]
    impl EmbeddingRouter for IdleRouter {
        async fn route(&self, _owner: &OwnerId) -> Result<EmbeddingRoute, EmbeddingRouteError> {
            Ok(EmbeddingRoute::none())
        }
    }

    #[derive(Debug)]
    struct TriggerStopOnReclaimPort {
        claims_called: AtomicUsize,
        stop_tx: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }

    #[async_trait::async_trait]
    impl EmbeddingJobPort for TriggerStopOnReclaimPort {
        async fn claim_pending_embedding_jobs(
            &self,
            _limit: i64,
            _skip_owners: &[OwnerId],
            _skip_owner_spaces: &[(OwnerId, EmbeddingSpace)],
        ) -> Result<Vec<EmbeddingJobClaim>, StorageError> {
            self.claims_called.fetch_add(1, Ordering::SeqCst);
            Ok(Vec::new())
        }
        async fn complete_embedding_job(
            &self,
            _claim: &EmbeddingJobClaim,
        ) -> Result<(), StorageError> {
            Ok(())
        }
        async fn drain_vector_index_debt(&self, _limit: i64) -> Result<u64, StorageError> {
            Ok(0)
        }
        async fn renew_embedding_jobs(
            &self,
            _claims: &[EmbeddingJobClaim],
        ) -> Result<u64, StorageError> {
            Ok(0)
        }
        async fn reclaim_stale_embedding_jobs(
            &self,
            _older_than_seconds: i64,
        ) -> Result<u64, StorageError> {
            if let Some(tx) = self.stop_tx.lock().expect("lock").take() {
                let _ = tx.send(());
            }
            Ok(0)
        }
        async fn fail_embedding_job(
            &self,
            _claim: &EmbeddingJobClaim,
            _error: &str,
        ) -> Result<(), StorageError> {
            Ok(())
        }
        async fn fail_embedding_job_permanently(
            &self,
            _claim: &EmbeddingJobClaim,
            _route_revision: Option<u64>,
            _error: &str,
        ) -> Result<(), StorageError> {
            Ok(())
        }
        async fn release_embedding_jobs(
            &self,
            _claims: &[EmbeddingJobClaim],
            _error: &str,
        ) -> Result<(), StorageError> {
            Ok(())
        }
        async fn defer_embedding_jobs(
            &self,
            _claims: &[EmbeddingJobClaim],
            _error: &str,
        ) -> Result<(), StorageError> {
            Ok(())
        }
        async fn enqueue_missing_embedding_jobs(
            &self,
            _permit: &OwnerWritePermit,
            _spaces: &crate::WriteSpaces,
            _limit: i64,
            _non_embeddable_schemas: &[String],
        ) -> Result<u64, StorageError> {
            Ok(0)
        }
        async fn count_embedding_job_status(
            &self,
            _scope: Option<&OwnerScope>,
            _owner: &OwnerId,
        ) -> Result<EmbeddingJobStatusCounts, StorageError> {
            Ok(EmbeddingJobStatusCounts::default())
        }
        async fn embedding_job_diagnostics(
            &self,
            _scope: Option<&OwnerScope>,
            _owner: &OwnerId,
            _entities: &[MemoryId],
        ) -> Result<Vec<EmbeddingJobDiagnostic>, StorageError> {
            Ok(Vec::new())
        }
    }

    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let job_port = Arc::new(TriggerStopOnReclaimPort {
        claims_called: AtomicUsize::new(0),
        stop_tx: Mutex::new(Some(stop_tx)),
    });
    let engine = crate::Engine::new_or_panic_for_tests(
        crate::SpiiceRegistry::new().try_freeze().expect("freeze"),
        crate::StoragePorts::rejecting_with_embedding_job(job_port.clone()),
    )
    .with_embedding_router(Arc::new(IdleRouter));

    // Case 1: stop already ready on entry -> 0 claims.
    let outcome = engine
        .drain_embedding_jobs_until(10, std::future::ready(()))
        .await
        .expect("already-stopped drain returns cleanly");
    assert_eq!(outcome.processed, 0);
    assert_eq!(job_port.claims_called.load(Ordering::SeqCst), 0);

    // Case 2: stop fires during reclaim right before refresh_blocked_embedding_routes_until
    // with 0 blocked owners -> refresh returns true and 0 jobs are claimed.
    let outcome = engine
        .drain_embedding_jobs_until(10, async move {
            let _ = stop_rx.await;
        })
        .await
        .expect("mid-pass stopped drain returns cleanly");
    assert_eq!(outcome.processed, 0);
    assert_eq!(job_port.claims_called.load(Ordering::SeqCst), 0);
}

/// Replay `Proxiima.Embeddings.routeFailure` for every `RouteUse` entry point,
/// distinguishing sweep reconciliation (`skip`) from single-owner
/// reconciliation (`refuse`).
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn route_failure_matches_ledger_vectors() {
    use std::sync::Arc;

    use crate::embedding::{EmbeddingRoute, EmbeddingRouteError, EmbeddingRouter};
    use crate::storage_ports::{
        EmbeddingAnnObservability, EmbeddingMaintenancePort, EmbeddingOrphanSweepOutcome,
        EmbeddingPurgeOutcome, EmbeddingReconcileOptions, EmbeddingReconcileOutcome,
        EmbeddingSpaceCounts, OperatorMaintenanceProof, ReconcileStop, ReconcileUntilOutcome,
    };
    use crate::{EmbeddingReconcileScope, EmbeddingSpace, OwnerId, StorageError};

    #[derive(Debug)]
    struct FailingRouter;

    #[async_trait::async_trait]
    impl EmbeddingRouter for FailingRouter {
        async fn route(&self, _owner: &OwnerId) -> Result<EmbeddingRoute, EmbeddingRouteError> {
            Err(EmbeddingRouteError::new("route gateway unavailable"))
        }
    }

    #[derive(Debug)]
    struct OneOwnerMaintenance(OwnerId);

    #[async_trait::async_trait]
    impl EmbeddingMaintenancePort for OneOwnerMaintenance {
        async fn embedding_ann_observability(
            &self,
            _policy: crate::EmbeddingRuntimePolicy,
            _proof: OperatorMaintenanceProof,
        ) -> Result<EmbeddingAnnObservability, StorageError> {
            Err(StorageError::Internal("unused".into()))
        }
        async fn sweep_orphan_embedding_rows(
            &self,
            _proof: OperatorMaintenanceProof,
        ) -> Result<EmbeddingOrphanSweepOutcome, StorageError> {
            Err(StorageError::Internal("unused".into()))
        }
        async fn reconcile_embeddings(
            &self,
            _options: EmbeddingReconcileOptions<'_>,
            _policy: crate::EmbeddingRuntimePolicy,
            _proof: OperatorMaintenanceProof,
        ) -> Result<EmbeddingReconcileOutcome, StorageError> {
            Ok(EmbeddingReconcileOutcome::default())
        }
        async fn reconcile_embeddings_until(
            &self,
            _options: EmbeddingReconcileOptions<'_>,
            _policy: crate::EmbeddingRuntimePolicy,
            _stop: &ReconcileStop,
            _cursor: &crate::storage_ports::ReconcileCursor,
            _proof: OperatorMaintenanceProof,
        ) -> Result<ReconcileUntilOutcome, StorageError> {
            Ok(ReconcileUntilOutcome::Settled(
                EmbeddingReconcileOutcome::default(),
            ))
        }
        async fn end_reconcile_backend(
            &self,
            _backend: &crate::storage_ports::ReconcileBackend,
            _proof: crate::storage_ports::OperatorMaintenanceProof,
        ) -> Result<crate::storage_ports::ReconcileBackendProbe, crate::StorageError> {
            Ok(crate::storage_ports::ReconcileBackendProbe::Gone)
        }
        async fn embedding_owner_page(
            &self,
            after: Option<OwnerId>,
            _limit: i64,
            _proof: OperatorMaintenanceProof,
        ) -> Result<Vec<OwnerId>, StorageError> {
            Ok(if after.is_none() {
                vec![self.0]
            } else {
                Vec::new()
            })
        }
        async fn embedding_owner_page_until(
            &self,
            after: Option<OwnerId>,
            limit: i64,
            _stop: &ReconcileStop,
            proof: OperatorMaintenanceProof,
        ) -> Result<crate::OwnerPageUntilOutcome, StorageError> {
            self.embedding_owner_page(after, limit, proof)
                .await
                .map(crate::OwnerPageUntilOutcome::Settled)
        }
        async fn embedding_coverage(
            &self,
            _owner: &OwnerId,
            _spaces: &[EmbeddingSpace],
            _non_embeddable_schemas: &[String],
            _route_revision: Option<u64>,
            _proof: OperatorMaintenanceProof,
        ) -> Result<Vec<(EmbeddingSpace, EmbeddingSpaceCounts)>, StorageError> {
            Ok(Vec::new())
        }
        async fn purge_embedding_spaces(
            &self,
            _owner: &OwnerId,
            _keep: &[EmbeddingSpace],
            _limit: i64,
            _route_revision: Option<u64>,
            _proof: OperatorMaintenanceProof,
        ) -> Result<EmbeddingPurgeOutcome, StorageError> {
            Ok(EmbeddingPurgeOutcome::default())
        }

        async fn reconcile_owner_embeddings(
            &self,
            _options: crate::OwnerReconcileOptions<'_>,
            _policy: crate::EmbeddingRuntimePolicy,
            _proof: crate::OperatorMaintenanceProof,
        ) -> Result<crate::EmbeddingReconcileOutcome, crate::StorageError> {
            Ok(crate::EmbeddingReconcileOutcome::default())
        }

        async fn embedding_catch_ups(
            &self,
            _cursor: Option<crate::CatchUpCursor>,
            _limit: i64,
            _proof: crate::OperatorMaintenanceProof,
        ) -> Result<crate::EmbeddingCatchUps, crate::StorageError> {
            Ok(crate::EmbeddingCatchUps::default())
        }

        async fn settle_embedding_catch_up(
            &self,
            _catch_up: &crate::EmbeddingCatchUp,
            _proof: crate::OperatorMaintenanceProof,
        ) -> Result<(), crate::StorageError> {
            Ok(())
        }

        async fn advance_embedding_route_revision(
            &self,
            _owner: &OwnerId,
            min_revision: u64,
            _routed: &[crate::EmbeddingSpace],
            _proof: OperatorMaintenanceProof,
        ) -> Result<u64, StorageError> {
            Ok(min_revision)
        }

        async fn embedding_route_min_revisions(
            &self,
            _owners: &[OwnerId],
            _proof: OperatorMaintenanceProof,
        ) -> Result<std::collections::HashMap<OwnerId, u64>, StorageError> {
            Ok(std::collections::HashMap::new())
        }
    }

    let owner = OwnerId::new(uuid::Uuid::from_u128(42));
    let ports = crate::StoragePorts::rejecting_with_embedding_maintenance(Arc::new(
        OneOwnerMaintenance(owner),
    ));
    let engine = crate::Engine::new_or_panic_for_tests(
        crate::SpiiceRegistry::new().try_freeze().expect("freeze"),
        ports,
    )
    .with_embedding_router(Arc::new(FailingRouter));

    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/ledger_vectors.json"))
            .expect("parse ledger vectors");
    for row in vectors["Proxiima.Embeddings.routeFailure"]
        .as_array()
        .expect("routeFailure vectors")
    {
        let actual = match row["in"][0].as_str().expect("route use") {
            "write" => {
                assert!(engine.write_route(&owner).await.is_err());
                "refuse"
            }
            "search" => {
                let route = engine.search_route(&owner).await;
                assert!(route.current_client().is_none() && route.next_client().is_none());
                "lexical"
            }
            "reconcile" => {
                let outcome = engine
                    .reconcile_embeddings(EmbeddingReconcileScope::MissingOnly, Some(10))
                    .await
                    .expect("sweep skips unroutable owner");
                assert_eq!(outcome, EmbeddingReconcileOutcome::default());
                "skip"
            }
            "reconcileOwner" => {
                assert!(
                    engine
                        .reconcile_embeddings_for_owner(
                            &owner,
                            EmbeddingReconcileScope::MissingOnly,
                            Some(10)
                        )
                        .await
                        .is_err()
                );
                "refuse"
            }
            "purge" => {
                assert!(engine.purge_embedding_spaces(&owner).await.is_err());
                "refuse"
            }
            "drain" => {
                // Drain releases claims when route resolution fails; checked
                // structurally in `drain_owner_batch` and end-to-end in PG tests.
                "release"
            }
            unknown => panic!("unknown RouteUse vector: {unknown}"),
        };
        assert_eq!(row["out"], actual, "{row}");
    }
}

/// When `stop` fires after a multi-owner batch is claimed (either while an
/// owner's route lookup is stalled or between owners), `drain_embedding_jobs_until`
/// must not start HTTP route lookups for remaining owners and must release every
/// unstarted claim through the fenced `release_embedding_jobs` path.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn drain_embedding_jobs_until_stops_every_stalled_owner_and_releases_their_claims() {
    use std::sync::{Arc, Mutex};

    use crate::embedding::{EmbeddingDim, EmbeddingRoute, EmbeddingRouteError, EmbeddingRouter};
    use crate::{EmbeddingJobClaim, EmbeddingSpace, MemoryId, OwnerId};

    #[derive(Debug)]
    struct StallEveryOwnerRouter {
        entered: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl EmbeddingRouter for StallEveryOwnerRouter {
        async fn route(&self, _owner: &OwnerId) -> Result<EmbeddingRoute, EmbeddingRouteError> {
            self.entered.notify_one();
            std::future::pending::<()>().await;
            unreachable!()
        }
    }

    let owner_a = OwnerId::new(uuid::Uuid::from_u128(1001));
    let owner_b = OwnerId::new(uuid::Uuid::from_u128(1002));
    let job_a = uuid::Uuid::from_u128(2001);
    let job_b = uuid::Uuid::from_u128(2002);
    let space = EmbeddingSpace::new("test-768", EmbeddingDim::D768);
    let claim_a = EmbeddingJobClaim {
        job_id: job_a,
        owner: owner_a,
        entity: fact(MemoryId::new(uuid::Uuid::from_u128(3001))),
        space: space.clone(),
        deferred: false,
        claim_token: uuid::Uuid::from_u128(4001),
    };
    let claim_b = EmbeddingJobClaim {
        job_id: job_b,
        owner: owner_b,
        entity: fact(MemoryId::new(uuid::Uuid::from_u128(3002))),
        space,
        deferred: false,
        claim_token: uuid::Uuid::from_u128(4002),
    };

    let job_port = Arc::new(RecordingJobPort {
        pending: Mutex::new(vec![claim_a, claim_b]),
        ..RecordingJobPort::default()
    });
    let ports = crate::StoragePorts::rejecting_with_embedding_job_and_text(
        job_port.clone(),
        Arc::new(StaticTextPort::default()),
    );

    let entered = Arc::new(tokio::sync::Notify::new());
    let router = Arc::new(StallEveryOwnerRouter {
        entered: Arc::clone(&entered),
    });
    let engine = crate::Engine::new_or_panic_for_tests(
        crate::SpiiceRegistry::new().try_freeze().expect("freeze"),
        ports,
    )
    .with_embedding_router(router.clone());

    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let drain = tokio::spawn(async move {
        engine
            .drain_embedding_jobs_until(32, async move {
                let _ = stop_rx.await;
            })
            .await
    });

    for _ in 0..2 {
        tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
            .await
            .expect("each owner entered its stalled route lookup");
    }
    let _ = stop_tx.send(());

    let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), drain)
        .await
        .expect("drain stops promptly when stop fires during route lookup")
        .expect("join")
        .expect("drain returns Ok");
    assert_eq!(outcome.processed, 0);
    let mut released = job_port.released.lock().unwrap().clone();
    released.sort();
    let mut expected = vec![job_a, job_b];
    expected.sort();
    assert_eq!(
        released, expected,
        "every stalled owner's claims must be released through the fenced release path"
    );
}

/// Above 30 batches, `futures::future::join_all` switches to `FuturesOrdered`
/// with a distinct sub-waker per batch. Completing all 34 fast sibling batches
/// while batch 0 is stalled on a route lookup must never lose or drop the
/// parent task's stop wakeup.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn drain_embedding_jobs_until_wakes_stalled_batch_across_more_than_30_batches() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    use std::time::Duration;

    use crate::embedding::{
        EmbeddingDim, EmbeddingRoute, EmbeddingRouteError, EmbeddingRouter, EmbeddingRuntimePolicy,
    };
    use crate::storage_ports::{
        EmbeddingJobDiagnostic, EmbeddingJobPort, EmbeddingJobStatusCounts, OwnerWritePermit,
    };
    use crate::{EmbeddingJobClaim, EmbeddingSpace, MemoryId, OwnerId, OwnerScope, StorageError};

    const TOTAL_BATCHES: usize = 35;

    #[derive(Debug)]
    struct ManyBatchJobPort {
        pending: Mutex<Vec<EmbeddingJobClaim>>,
        released: Mutex<Vec<uuid::Uuid>>,
        completed: Arc<AtomicUsize>,
        siblings_done: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl EmbeddingJobPort for ManyBatchJobPort {
        async fn claim_pending_embedding_jobs(
            &self,
            _limit: i64,
            _skip_owners: &[OwnerId],
            _skip_owner_spaces: &[(OwnerId, EmbeddingSpace)],
        ) -> Result<Vec<EmbeddingJobClaim>, StorageError> {
            Ok(std::mem::take(&mut *self.pending.lock().unwrap()))
        }
        async fn complete_embedding_job(
            &self,
            _claim: &EmbeddingJobClaim,
        ) -> Result<(), StorageError> {
            Ok(())
        }
        async fn drain_vector_index_debt(&self, _limit: i64) -> Result<u64, StorageError> {
            Ok(0)
        }
        async fn renew_embedding_jobs(
            &self,
            _claims: &[EmbeddingJobClaim],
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
            _claim: &EmbeddingJobClaim,
            _error: &str,
        ) -> Result<(), StorageError> {
            Ok(())
        }
        async fn fail_embedding_job_permanently(
            &self,
            _claim: &EmbeddingJobClaim,
            _route_revision: Option<u64>,
            _error: &str,
        ) -> Result<(), StorageError> {
            Ok(())
        }
        async fn release_embedding_jobs(
            &self,
            claims: &[EmbeddingJobClaim],
            _error: &str,
        ) -> Result<(), StorageError> {
            self.released
                .lock()
                .unwrap()
                .extend(claims.iter().map(|c| c.job_id));
            Ok(())
        }
        async fn defer_embedding_jobs(
            &self,
            claims: &[EmbeddingJobClaim],
            _error: &str,
        ) -> Result<(), StorageError> {
            if self.completed.fetch_add(claims.len(), Ordering::SeqCst) + claims.len()
                >= TOTAL_BATCHES - 1
            {
                self.siblings_done.notify_one();
            }
            Ok(())
        }
        async fn enqueue_missing_embedding_jobs(
            &self,
            _permit: &OwnerWritePermit,
            _spaces: &crate::WriteSpaces,
            _limit: i64,
            _non_embeddable_schemas: &[String],
        ) -> Result<u64, StorageError> {
            Ok(0)
        }
        async fn count_embedding_job_status(
            &self,
            _scope: Option<&OwnerScope>,
            _owner: &OwnerId,
        ) -> Result<EmbeddingJobStatusCounts, StorageError> {
            Ok(EmbeddingJobStatusCounts::default())
        }
        async fn embedding_job_diagnostics(
            &self,
            _scope: Option<&OwnerScope>,
            _owner: &OwnerId,
            _entities: &[MemoryId],
        ) -> Result<Vec<EmbeddingJobDiagnostic>, StorageError> {
            Ok(Vec::new())
        }
    }

    #[derive(Debug)]
    struct StallFirstBatchRouter {
        stalled_owner: OwnerId,
        stalled_entered: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl EmbeddingRouter for StallFirstBatchRouter {
        async fn route(&self, owner: &OwnerId) -> Result<EmbeddingRoute, EmbeddingRouteError> {
            if *owner == self.stalled_owner {
                self.stalled_entered.notify_one();
                std::future::pending::<()>().await;
                unreachable!()
            }
            Ok(EmbeddingRoute::none())
        }
    }

    let space = EmbeddingSpace::new("test-768", EmbeddingDim::D768);
    let mut claims = Vec::with_capacity(TOTAL_BATCHES);
    for i in 0..TOTAL_BATCHES {
        let idx = u128::try_from(i).expect("fits u128");
        claims.push(EmbeddingJobClaim {
            job_id: uuid::Uuid::from_u128(10_000 + idx),
            owner: OwnerId::new(uuid::Uuid::from_u128(20_000 + idx)),
            entity: fact(MemoryId::new(uuid::Uuid::from_u128(30_000 + idx))),
            space: space.clone(),
            deferred: false,
            claim_token: uuid::Uuid::from_u128(40_000 + idx),
        });
    }
    let stalled_owner = claims[0].owner;
    let stalled_job_id = claims[0].job_id;

    let completed = Arc::new(AtomicUsize::new(0));
    let siblings_done = Arc::new(tokio::sync::Notify::new());
    let job_port = Arc::new(ManyBatchJobPort {
        pending: Mutex::new(claims),
        released: Mutex::new(Vec::new()),
        completed: Arc::clone(&completed),
        siblings_done: Arc::clone(&siblings_done),
    });
    let ports = crate::StoragePorts::rejecting_with_embedding_job_and_text(
        job_port.clone(),
        Arc::new(StaticTextPort::default()),
    );
    let stalled_entered = Arc::new(tokio::sync::Notify::new());
    let router = Arc::new(StallFirstBatchRouter {
        stalled_owner,
        stalled_entered: Arc::clone(&stalled_entered),
    });
    let policy = EmbeddingRuntimePolicy::new(
        Duration::from_secs(30),
        1,
        Duration::from_secs(5),
        Duration::from_secs(60),
    )
    .expect("valid policy");
    let engine = crate::Engine::new_or_panic_for_tests(
        crate::SpiiceRegistry::new().try_freeze().expect("freeze"),
        ports,
    )
    .with_embedding_runtime_policy(policy)
    .with_embedding_router(router);

    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let drain = tokio::spawn(async move {
        engine
            .drain_embedding_jobs_until(TOTAL_BATCHES, async move {
                let _ = stop_rx.await;
            })
            .await
    });

    tokio::time::timeout(Duration::from_secs(5), stalled_entered.notified())
        .await
        .expect("batch 0 entered stalled route lookup");
    if completed.load(Ordering::SeqCst) < TOTAL_BATCHES - 1 {
        tokio::time::timeout(Duration::from_secs(5), siblings_done.notified())
            .await
            .expect("all 34 fast sibling batches completed");
    }
    // Yield once so all completed sibling FuturesOrdered entries finish polling
    // before stop fires.
    tokio::task::yield_now().await;

    let _ = stop_tx.send(());

    let outcome = tokio::time::timeout(Duration::from_secs(2), drain)
        .await
        .expect("stop wakeup must reach stalled batch across >30 join_all batches")
        .expect("join")
        .expect("drain returns Ok");
    assert_eq!(outcome.processed, 0);
    assert_eq!(completed.load(Ordering::SeqCst), TOTAL_BATCHES - 1);
    assert_eq!(
        *job_port.released.lock().unwrap(),
        vec![stalled_job_id],
        "stalled batch claim must be released through the fenced release path"
    );
}

/// When group 1's bounded reconcile returns `ReconcileUntilOutcome::Stopped`
/// (e.g. PostgreSQL `25P04` fired during the cleanup reserve before the
/// wall-clock deadline), `reconcile_routed_owners_until` must end the pass
/// immediately and never open a transaction for group 2.
#[tokio::test]
async fn reconcile_routed_owners_until_does_not_open_second_group_after_storage_stopped() {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use crate::embedding::{BoundEmbeddingClient, EmbeddingClient, EmbeddingDim, EmbeddingRoute};
    use crate::storage_ports::{OwnerPageUntilOutcome, ReconcileStop, ReconcileUntilOutcome};
    use crate::{EmbeddingReconcileOutcome, EmbeddingSpace, OwnerId, StorageError};

    #[derive(Debug)]
    struct NamedClient(&'static str, EmbeddingDim);

    #[async_trait::async_trait]
    impl EmbeddingClient for NamedClient {
        async fn embed(&self, _text: &str) -> Result<Vec<f32>, LlmError> {
            Ok(vec![0.0; self.1.width()])
        }
        fn dim(&self) -> usize {
            self.1.width()
        }
        fn model_id(&self) -> &str {
            self.0
        }
    }

    let owner_a = OwnerId::new(uuid::Uuid::from_u128(50_001));
    let owner_b = OwnerId::new(uuid::Uuid::from_u128(50_002));
    let client_a = BoundEmbeddingClient::bind(Arc::new(NamedClient("space-a", EmbeddingDim::D768)))
        .expect("client_a");
    let client_b =
        BoundEmbeddingClient::bind(Arc::new(NamedClient("space-b", EmbeddingDim::D1024)))
            .expect("client_b");
    let route_a = EmbeddingRoute::current(client_a);
    let route_b = EmbeddingRoute::current(client_b);

    let invoked_spaces: Arc<Mutex<Vec<EmbeddingSpace>>> = Arc::new(Mutex::new(Vec::new()));
    // Give a generous deadline so `stop.deadline_expired()` stays false after
    // group 1 returns `Stopped` (modeling PostgreSQL's 25P04 firing inside the
    // cleanup reserve ahead of the wall-clock deadline).
    let (_tx, stop) = ReconcileStop::channel();
    let stop = stop.with_deadline(tokio::time::Instant::now() + Duration::from_secs(30));

    let spaces_ref = Arc::clone(&invoked_spaces);
    let outcome = super::reconcile_routed_owners_until(
        Some(100),
        &stop,
        |after, _limit| async move {
            if after.is_none() {
                Ok::<_, StorageError>(OwnerPageUntilOutcome::Settled(vec![owner_a, owner_b]))
            } else {
                Ok(OwnerPageUntilOutcome::Settled(Vec::new()))
            }
        },
        |owner| {
            let route = if owner == owner_a {
                route_a.clone()
            } else {
                route_b.clone()
            };
            async move { Ok(route) }
        },
        |space, _revision, _owners, _budget| {
            let spaces_ref = Arc::clone(&spaces_ref);
            async move {
                spaces_ref.lock().unwrap().push(space);
                Ok::<_, StorageError>(ReconcileUntilOutcome::Stopped(
                    EmbeddingReconcileOutcome::default(),
                ))
            }
        },
    )
    .await
    .expect("reconcile_routed_owners_until");

    assert_eq!(
        outcome,
        ReconcileUntilOutcome::Stopped(EmbeddingReconcileOutcome::default())
    );
    assert_eq!(
        invoked_spaces.lock().unwrap().len(),
        1,
        "second space group must never be opened after first group stopped"
    );
}

/// Owners A and B share one space and revision, on the last owner page;
/// storage refuses every reconcile that names A with `refusal`. Answers the
/// pass and the Owners of each reconcile it ran.
async fn reconcile_with_one_refused_owner(
    refusal: crate::StorageError,
) -> (
    Result<crate::storage_ports::ReconcileUntilOutcome, crate::StorageError>,
    [crate::OwnerId; 2],
    Vec<Vec<crate::OwnerId>>,
) {
    use std::sync::{Arc, Mutex};

    use crate::embedding::{BoundEmbeddingClient, EmbeddingClient, EmbeddingDim, EmbeddingRoute};
    use crate::storage_ports::{OwnerPageUntilOutcome, ReconcileStop, ReconcileUntilOutcome};
    use crate::{EmbeddingReconcileOutcome, OwnerId, StorageError};

    #[derive(Debug)]
    struct SharedSpace;

    #[async_trait::async_trait]
    impl EmbeddingClient for SharedSpace {
        async fn embed(&self, _text: &str) -> Result<Vec<f32>, LlmError> {
            Ok(vec![0.0; EmbeddingDim::D768.width()])
        }
        fn dim(&self) -> usize {
            EmbeddingDim::D768.width()
        }
        fn model_id(&self) -> &'static str {
            "shared-space"
        }
    }

    let lagging = OwnerId::new(uuid::Uuid::from_u128(60_001));
    let healthy = OwnerId::new(uuid::Uuid::from_u128(60_002));
    let route =
        EmbeddingRoute::current(BoundEmbeddingClient::bind(Arc::new(SharedSpace)).expect("a lane"))
            .with_revision(1);
    let calls: Arc<Mutex<Vec<Vec<OwnerId>>>> = Arc::default();
    let recorded = Arc::clone(&calls);
    let outcome = super::reconcile_routed_owners_until(
        Some(100),
        &ReconcileStop::never(),
        |after, _limit| async move {
            Ok::<_, StorageError>(OwnerPageUntilOutcome::Settled(if after.is_none() {
                vec![lagging, healthy]
            } else {
                Vec::new()
            }))
        },
        |_owner| {
            let route = route.clone();
            async move { Ok(route) }
        },
        |_space, revision, owners, _budget| {
            let recorded = Arc::clone(&recorded);
            let refusal = refusal.clone();
            async move {
                assert_eq!(revision, Some(1));
                recorded.lock().unwrap().push(owners.clone());
                if owners.contains(&lagging) {
                    return Err(refusal);
                }
                Ok(ReconcileUntilOutcome::Settled(EmbeddingReconcileOutcome {
                    scanned: 1,
                    enqueued: 1,
                    skipped: 0,
                }))
            }
        },
    )
    .await;
    let calls = calls.lock().unwrap().clone();
    (outcome, [lagging, healthy], calls)
}

/// A's minimum route revision rises after routing, so storage refuses the
/// grouped reconcile as stale: the pass reconciles B alone, skips A, and does
/// not fail.
#[tokio::test]
async fn a_refused_group_reconciles_its_other_owners_alone() {
    use crate::storage_ports::ReconcileUntilOutcome;
    use crate::{EmbeddingReconcileOutcome, StorageError};

    let (outcome, [lagging, healthy], calls) = reconcile_with_one_refused_owner(
        StorageError::RouteRevisionStale("embedding route revision below the minimum".into()),
    )
    .await;

    assert_eq!(
        outcome.expect("one lagging owner does not fail the pass"),
        ReconcileUntilOutcome::Settled(EmbeddingReconcileOutcome {
            scanned: 1,
            enqueued: 1,
            skipped: 0,
        })
    );
    assert_eq!(
        calls,
        vec![vec![lagging, healthy], vec![lagging], vec![healthy]]
    );
}

/// A store that is down on the last owner page fails the pass: it is not
/// mistaken for a lagging Owner and skipped into a settled reconcile.
#[tokio::test]
async fn an_unavailable_store_on_the_last_owner_page_fails_the_pass() {
    use crate::StorageError;

    let (outcome, [lagging, healthy], calls) =
        reconcile_with_one_refused_owner(StorageError::Unavailable("connection refused".into()))
            .await;

    assert!(
        matches!(outcome, Err(StorageError::Unavailable(_))),
        "{outcome:?}"
    );
    assert_eq!(calls, vec![vec![lagging, healthy]]);
}

/// If `embedding_owner_page_until` hits PostgreSQL's reserved timeout and
/// confirms backend exit while time still remains on the caller's deadline, it
/// returns `OwnerPageUntilOutcome::Stopped` and `reconcile_routed_owners_until`
/// must propagate `ReconcileUntilOutcome::Stopped` rather than treating the
/// stop as normal owner-list exhaustion (`Settled`).
#[tokio::test]
async fn reconcile_routed_owners_until_propagates_owner_page_stopped_before_caller_deadline() {
    use std::time::Duration;

    use crate::storage_ports::{OwnerPageUntilOutcome, ReconcileStop, ReconcileUntilOutcome};
    use crate::{EmbeddingReconcileOutcome, StorageError};

    let (_tx, stop) = ReconcileStop::channel();
    let stop = stop.with_deadline(tokio::time::Instant::now() + Duration::from_secs(30));

    let outcome = super::reconcile_routed_owners_until(
        Some(100),
        &stop,
        |_after, _limit| async move { Ok::<_, StorageError>(OwnerPageUntilOutcome::Stopped) },
        |_owner| async move { unreachable!("stopped owner page must not route owners") },
        |_space, _revision, _owners, _budget| async move {
            unreachable!("stopped owner page must not reconcile spaces")
        },
    )
    .await
    .expect("reconcile_routed_owners_until");

    assert!(!stop.is_stopped() && !stop.deadline_expired());
    assert_eq!(
        outcome,
        ReconcileUntilOutcome::Stopped(EmbeddingReconcileOutcome::default())
    );
}

/// Route lookups and space reconciles share one connection pool smaller than
/// the lookup concurrency: a lookup holds a connection across a yield, and a
/// reconcile needs one. Every Owner still reconciles, without waiting for a
/// pool timeout, because lookups in flight keep running while a group
/// reconciles.
#[tokio::test]
async fn reconcile_routed_owners_until_does_not_deadlock_when_lookup_concurrency_exceeds_shared_pool()
 {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use crate::embedding::{BoundEmbeddingClient, EmbeddingRoute};
    use crate::storage_ports::{OwnerPageUntilOutcome, ReconcileStop, ReconcileUntilOutcome};
    use crate::test_fixtures::ConstantEmbedding;
    use crate::{EmbeddingReconcileOutcome, OwnerId, StorageError};

    let pool = Arc::new(tokio::sync::Semaphore::new(2));
    let owners: Vec<OwnerId> = (0..24)
        .map(|n| OwnerId::new(uuid::Uuid::from_u128(70_000 + n)))
        .collect();
    let route = EmbeddingRoute::current(
        BoundEmbeddingClient::bind(Arc::new(ConstantEmbedding::zero("pooled"))).expect("bind"),
    );
    let reconciled: Arc<Mutex<Vec<OwnerId>>> = Arc::default();
    let recorded = Arc::clone(&reconciled);
    let page = owners.clone();
    let outcome = tokio::time::timeout(
        Duration::from_secs(2),
        super::reconcile_routed_owners_until(
            Some(100),
            &ReconcileStop::never(),
            |after, _limit| {
                let page = if after.is_none() {
                    page.clone()
                } else {
                    Vec::new()
                };
                async move { Ok::<_, StorageError>(OwnerPageUntilOutcome::Settled(page)) }
            },
            |_owner| {
                let pool = Arc::clone(&pool);
                let route = route.clone();
                async move {
                    let connection = pool.acquire().await.expect("pool open");
                    tokio::task::yield_now().await;
                    drop(connection);
                    Ok(route)
                }
            },
            |_space, _revision, owners, _budget| {
                let pool = Arc::clone(&pool);
                let recorded = Arc::clone(&recorded);
                async move {
                    let _connection = pool.acquire().await.expect("pool open");
                    let count = owners.len() as u64;
                    recorded.lock().unwrap().extend(owners);
                    Ok::<_, StorageError>(ReconcileUntilOutcome::Settled(
                        EmbeddingReconcileOutcome {
                            scanned: count,
                            enqueued: count,
                            skipped: 0,
                        },
                    ))
                }
            },
        ),
    )
    .await
    .expect("no route lookup holds the pool while a group reconciles")
    .expect("reconcile_routed_owners_until");

    assert_eq!(
        outcome,
        ReconcileUntilOutcome::Settled(EmbeddingReconcileOutcome {
            scanned: 24,
            enqueued: 24,
            skipped: 0,
        })
    );
    let mut reconciled = reconciled.lock().unwrap().clone();
    reconciled.sort_by_key(|owner| owner.into_inner());
    assert_eq!(reconciled, owners);
}

/// The job and text ports a drain test hands its claims through: claims are
/// taken once, and every released claim is recorded.
mod drain_ports {
    use std::sync::Mutex;

    use crate::EmbeddableEntityRef;
    use crate::storage_ports::{
        EmbeddingJobDiagnostic, EmbeddingJobPort, EmbeddingJobStatusCounts, EmbeddingTextPort,
        OwnerWritePermit,
    };
    use crate::{EmbeddingJobClaim, EmbeddingSpace, MemoryId, OwnerId, OwnerScope, StorageError};

    #[derive(Debug, Default)]
    pub(super) struct RecordingJobPort {
        pub(super) pending: Mutex<Vec<EmbeddingJobClaim>>,
        pub(super) released: Mutex<Vec<uuid::Uuid>>,
        pub(super) failed_permanently: Mutex<Vec<uuid::Uuid>>,
        pub(super) enqueued: Mutex<Vec<crate::WriteSpaces>>,
    }

    #[async_trait::async_trait]
    impl EmbeddingJobPort for RecordingJobPort {
        async fn claim_pending_embedding_jobs(
            &self,
            _limit: i64,
            _skip_owners: &[OwnerId],
            _skip_owner_spaces: &[(OwnerId, EmbeddingSpace)],
        ) -> Result<Vec<EmbeddingJobClaim>, StorageError> {
            Ok(std::mem::take(&mut *self.pending.lock().unwrap()))
        }
        async fn complete_embedding_job(
            &self,
            _claim: &EmbeddingJobClaim,
        ) -> Result<(), StorageError> {
            Ok(())
        }
        async fn drain_vector_index_debt(&self, _limit: i64) -> Result<u64, StorageError> {
            Ok(0)
        }
        async fn renew_embedding_jobs(
            &self,
            _claims: &[EmbeddingJobClaim],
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
            _claim: &EmbeddingJobClaim,
            _error: &str,
        ) -> Result<(), StorageError> {
            Ok(())
        }
        async fn fail_embedding_job_permanently(
            &self,
            claim: &EmbeddingJobClaim,
            _route_revision: Option<u64>,
            _error: &str,
        ) -> Result<(), StorageError> {
            self.failed_permanently.lock().unwrap().push(claim.job_id);
            Ok(())
        }
        async fn release_embedding_jobs(
            &self,
            claims: &[EmbeddingJobClaim],
            _error: &str,
        ) -> Result<(), StorageError> {
            self.released
                .lock()
                .unwrap()
                .extend(claims.iter().map(|c| c.job_id));
            Ok(())
        }
        async fn defer_embedding_jobs(
            &self,
            _claims: &[EmbeddingJobClaim],
            _error: &str,
        ) -> Result<(), StorageError> {
            Ok(())
        }
        async fn enqueue_missing_embedding_jobs(
            &self,
            _permit: &OwnerWritePermit,
            spaces: &crate::WriteSpaces,
            _limit: i64,
            _non_embeddable_schemas: &[String],
        ) -> Result<u64, StorageError> {
            self.enqueued.lock().unwrap().push(spaces.clone());
            Ok(0)
        }
        async fn count_embedding_job_status(
            &self,
            _scope: Option<&OwnerScope>,
            _owner: &OwnerId,
        ) -> Result<EmbeddingJobStatusCounts, StorageError> {
            Ok(EmbeddingJobStatusCounts::default())
        }
        async fn embedding_job_diagnostics(
            &self,
            _scope: Option<&OwnerScope>,
            _owner: &OwnerId,
            _entities: &[MemoryId],
        ) -> Result<Vec<EmbeddingJobDiagnostic>, StorageError> {
            Ok(Vec::new())
        }
    }

    /// Answers one text for every entity.
    #[derive(Debug)]
    pub(super) struct StaticTextPort(pub(super) String);

    impl Default for StaticTextPort {
        fn default() -> Self {
            Self("embeddable text".to_owned())
        }
    }

    #[async_trait::async_trait]
    impl EmbeddingTextPort for StaticTextPort {
        async fn load_embedding_text(
            &self,
            _scope: Option<&OwnerScope>,
            _owner: &OwnerId,
            _entity: EmbeddableEntityRef,
            _non_embeddable_schemas: &[String],
        ) -> Result<Option<String>, StorageError> {
            Ok(Some(self.0.clone()))
        }
        async fn load_embedding_texts(
            &self,
            _scope: Option<&OwnerScope>,
            items: &[(OwnerId, EmbeddableEntityRef)],
            _non_embeddable_schemas: &[String],
        ) -> Result<Vec<Option<String>>, StorageError> {
            Ok(vec![Some(self.0.clone()); items.len()])
        }
        async fn list_missing_embeddings(
            &self,
            _scope: Option<&OwnerScope>,
            _owner: &OwnerId,
            _space: &EmbeddingSpace,
            _limit: usize,
            _non_embeddable_schemas: &[String],
        ) -> Result<Vec<EmbeddableEntityRef>, StorageError> {
            Ok(Vec::new())
        }
    }
}

use drain_ports::{RecordingJobPort, StaticTextPort};

/// A writer replica whose cached route lags the published one: `route` answers
/// the cache, `route_fresh` the gateway.
#[derive(Debug)]
struct LaggingRouter {
    cached: std::sync::Mutex<crate::embedding::EmbeddingRoute>,
    fresh: std::sync::Mutex<crate::embedding::EmbeddingRoute>,
}

#[async_trait::async_trait]
impl crate::embedding::EmbeddingRouter for LaggingRouter {
    async fn route(
        &self,
        _owner: &crate::OwnerId,
    ) -> Result<crate::embedding::EmbeddingRoute, crate::embedding::EmbeddingRouteError> {
        Ok(self.cached.lock().expect("router lock").clone())
    }

    async fn route_fresh(
        &self,
        _owner: &crate::OwnerId,
    ) -> Result<crate::embedding::EmbeddingRoute, crate::embedding::EmbeddingRouteError> {
        Ok(self.fresh.lock().expect("router lock").clone())
    }
}

/// `Engine::fence_embedding_writes_at_revision` waits for a write admitted
/// before it and not for one admitted after it; once fenced, a write whose
/// route still lags the fence is refused instead of queueing only the old
/// space, on every engine sharing the store, fenced or not.
#[tokio::test]
async fn write_fence_drains_earlier_writes_and_refuses_a_lagging_route() {
    use std::sync::Arc;

    use crate::embedding::{BoundEmbeddingClient, EmbeddingRoute};
    use crate::test_fixtures::ConstantEmbedding;

    let bind = |model: &str| {
        BoundEmbeddingClient::bind(Arc::new(ConstantEmbedding::zero(model))).expect("bind")
    };
    let rev1 = EmbeddingRoute::current(bind("model-x")).with_revision(1);
    let rev2 = EmbeddingRoute::moving(Some(bind("model-x")), bind("model-y"))
        .expect("move")
        .with_revision(2);
    let router = Arc::new(LaggingRouter {
        cached: std::sync::Mutex::new(rev1.clone()),
        fresh: std::sync::Mutex::new(rev1.clone()),
    });
    let store = crate::StoragePorts::rejecting_for_tests();
    let replica = |router: Arc<LaggingRouter>| {
        crate::Engine::new_or_panic_for_tests(
            crate::SpiiceRegistry::new().try_freeze().expect("freeze"),
            store.clone(),
        )
        .with_embedding_router(router)
    };
    let engine = replica(router.clone());
    let owner = crate::OwnerId::from(crate::UserId::new(uuid::Uuid::now_v7()));

    let (route, earlier) = engine.write_route(&owner).await.expect("rev 1 write");
    assert_eq!(route.revision(), Some(1));
    assert_eq!(route.spaces().len(), 1);

    *router.fresh.lock().expect("router lock") = rev2;
    let fence = engine.fence_embedding_writes_at_revision(&owner, 2);
    tokio::pin!(fence);
    assert!(
        futures::FutureExt::now_or_never(fence.as_mut()).is_none(),
        "a write admitted before the fence holds it"
    );

    // The cache still answers revision 1; the fence sends the write past it.
    let (route, later) = engine.write_route(&owner).await.expect("fenced write");
    assert_eq!(route.revision(), Some(2));
    assert_eq!(
        route.spaces().len(),
        2,
        "the fenced write queues both spaces"
    );
    assert!(futures::FutureExt::now_or_never(fence.as_mut()).is_none());

    drop(earlier);
    let crate::AtRevision::Done(fenced) = fence
        .await
        .expect("fence settles once the earlier write drops")
    else {
        panic!("the route is at the fenced revision");
    };
    assert_eq!(fenced.revision(), Some(2));
    drop(later);

    *router.fresh.lock().expect("router lock") = rev1.clone();
    let refused = engine
        .write_route(&owner)
        .await
        .expect_err("a route below the fence refuses the write");
    assert_eq!(refused.code, crate::ErrorCode::Internal);
    assert!(
        engine
            .fence_embedding_writes_at_revision(&owner, 2)
            .await
            .is_err(),
        "a lagging gateway cannot raise the fence"
    );

    // The minimum is the store's: a replica never fenced refuses too.
    let unfenced = replica(Arc::new(LaggingRouter {
        cached: std::sync::Mutex::new(rev1.clone()),
        fresh: std::sync::Mutex::new(rev1),
    }));
    let refused = unfenced
        .write_route(&owner)
        .await
        .expect_err("a replica that never fenced reads the store's minimum");
    assert_eq!(refused.code, crate::ErrorCode::Internal);
}

/// A fence acts only at its own revision
/// (`Proxiima.Embeddings.exactRevision`): one named below the route the
/// gateway answers, or below the Owner's stored minimum, answers that the
/// route moved and records no minimum, so a fence never raises the minimum
/// above the revision it was asked for.
#[tokio::test]
async fn a_fence_records_no_minimum_but_the_revision_it_names() {
    use std::sync::Arc;

    use crate::embedding::{BoundEmbeddingClient, EmbeddingRoute};
    use crate::test_fixtures::ConstantEmbedding;

    let client =
        BoundEmbeddingClient::bind(Arc::new(ConstantEmbedding::zero("model-x"))).expect("bind");
    let rev7 = EmbeddingRoute::current(client.clone()).with_revision(7);
    let rev8 = EmbeddingRoute::current(client).with_revision(8);
    let router = Arc::new(LaggingRouter {
        cached: std::sync::Mutex::new(rev8.clone()),
        fresh: std::sync::Mutex::new(rev8),
    });
    let engine = crate::Engine::new_or_panic_for_tests(
        crate::SpiiceRegistry::new().try_freeze().expect("freeze"),
        crate::StoragePorts::rejecting_for_tests(),
    )
    .with_embedding_router(router.clone());
    let owner = crate::OwnerId::from(crate::UserId::new(uuid::Uuid::now_v7()));
    let minimum = || async {
        engine
            .embedding_route_min_revisions(std::slice::from_ref(&owner))
            .await
            .expect("minimum")
            .get(&owner)
            .copied()
    };
    let moved = engine
        .fence_embedding_writes_at_revision(&owner, 7)
        .await
        .expect("a fence below the route");
    assert!(matches!(moved, crate::AtRevision::RouteMoved), "{moved:?}");
    assert_eq!(minimum().await, None, "a fence at 7 records nothing of 8");

    let fenced = engine
        .fence_embedding_writes_at_revision(&owner, 8)
        .await
        .expect("the minimum rises to 8");
    assert!(matches!(fenced, crate::AtRevision::Done(_)), "{fenced:?}");
    assert_eq!(minimum().await, Some(8));

    *router.fresh.lock().expect("router lock") = rev7;
    let moved = engine
        .fence_embedding_writes_at_revision(&owner, 7)
        .await
        .expect("a route below the stored minimum");
    assert!(matches!(moved, crate::AtRevision::RouteMoved), "{moved:?}");
    assert_eq!(minimum().await, Some(8));
}

/// A drain whose cached route lacks a claimed job's space looks the route up
/// past the cache, and a gateway answering below the Owner's minimum
/// revision there backs the Owner off: the retired model it still names
/// never sees the memory's text.
#[tokio::test]
async fn a_drain_refresh_below_the_floor_never_embeds_in_the_retired_space() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use crate::embedding::{BoundEmbeddingClient, EmbeddingClient, EmbeddingRoute};
    use crate::test_fixtures::ConstantEmbedding;
    use crate::{EmbeddingJobClaim, MemoryId, OwnerId};

    #[derive(Debug)]
    struct CountingClient(ConstantEmbedding, Arc<AtomicUsize>);

    #[async_trait::async_trait]
    impl EmbeddingClient for CountingClient {
        async fn embed(&self, text: &str) -> Result<Vec<f32>, LlmError> {
            self.1.fetch_add(1, Ordering::SeqCst);
            self.0.embed(text).await
        }
        fn model_id(&self) -> &str {
            self.0.model_id()
        }
        fn dim(&self) -> usize {
            self.0.dim()
        }
    }

    let retired_calls = Arc::new(AtomicUsize::new(0));
    let retired = BoundEmbeddingClient::bind(Arc::new(CountingClient(
        ConstantEmbedding::zero("model-a"),
        Arc::clone(&retired_calls),
    )))
    .expect("bind");
    let current =
        BoundEmbeddingClient::bind(Arc::new(ConstantEmbedding::zero("model-b"))).expect("bind");
    let rev1 = EmbeddingRoute::current(retired.clone()).with_revision(1);
    let rev2 = EmbeddingRoute::current(current).with_revision(2);
    let router = Arc::new(LaggingRouter {
        cached: Mutex::new(rev2.clone()),
        fresh: Mutex::new(rev2.clone()),
    });

    let owner = OwnerId::new(uuid::Uuid::from_u128(5001));
    let job = uuid::Uuid::from_u128(5002);
    let job_port = Arc::new(RecordingJobPort {
        pending: Mutex::new(vec![EmbeddingJobClaim {
            job_id: job,
            owner,
            entity: fact(MemoryId::new(uuid::Uuid::from_u128(5003))),
            space: retired.space().clone(),
            deferred: false,
            claim_token: uuid::Uuid::from_u128(5004),
        }]),
        ..RecordingJobPort::default()
    });
    let engine = crate::Engine::new_or_panic_for_tests(
        crate::SpiiceRegistry::new().try_freeze().expect("freeze"),
        crate::StoragePorts::rejecting_with_embedding_job_and_text(
            job_port.clone(),
            Arc::new(StaticTextPort::default()),
        ),
    )
    .with_embedding_router(router.clone());
    assert!(matches!(
        engine
            .fence_embedding_writes_at_revision(&owner, 2)
            .await
            .expect("fence at revision 2"),
        crate::AtRevision::Done(_)
    ));

    // The gateway lags: past the cache it still answers revision 1.
    *router.fresh.lock().expect("router lock") = rev1;
    let outcome = engine.drain_embedding_jobs(32).await.expect("drain");

    assert_eq!(outcome.processed, 0);
    assert_eq!(
        retired_calls.load(Ordering::SeqCst),
        0,
        "the retired model never sees the memory's text"
    );
    assert_eq!(
        *job_port.released.lock().expect("released lock"),
        vec![job],
        "the Owner backs off and its claim goes back to the queue"
    );
}

/// Each Owner's route from a map, cached and fresh alike.
#[derive(Debug)]
struct MapRouter(std::collections::HashMap<crate::OwnerId, crate::embedding::EmbeddingRoute>);

#[async_trait::async_trait]
impl crate::embedding::EmbeddingRouter for MapRouter {
    async fn route(
        &self,
        owner: &crate::OwnerId,
    ) -> Result<crate::embedding::EmbeddingRoute, crate::embedding::EmbeddingRouteError> {
        self.0
            .get(owner)
            .cloned()
            .ok_or_else(|| crate::embedding::EmbeddingRouteError::new("unrouted owner"))
    }
}

/// Every requested Owner is `resolved`: an alias.
#[derive(Debug)]
struct AliasResolver {
    resolved: crate::OwnerId,
}

impl crate::authz::OwnerResolver for AliasResolver {
    fn resolve(
        &self,
        _authz: &crate::ShownContext<'_>,
        _requested: &crate::OwnerId,
    ) -> Result<crate::OwnerId, crate::ProtocolError> {
        Ok(self.resolved)
    }
}

/// Owner B, whom the alias A resolves to, moved to `model-new` at revision
/// 10, its minimum; A's own route still names the retired `model-old` at
/// revision 20. A write through A lands on B, so it routes B's spaces.
struct AliasMove {
    alias: crate::OwnerId,
    canonical: crate::OwnerId,
    authz: crate::AuthzContext,
    router: std::sync::Arc<MapRouter>,
    registry: crate::SpiiceRegistryFrozen,
}

impl AliasMove {
    fn new() -> Self {
        use std::sync::Arc;

        use crate::embedding::{BoundEmbeddingClient, EmbeddingRoute};
        use crate::test_fixtures::ConstantEmbedding;

        let bind = |model: &str| {
            BoundEmbeddingClient::bind(Arc::new(ConstantEmbedding::zero(model))).expect("bind")
        };
        let user = crate::UserId::new(uuid::Uuid::now_v7());
        let canonical = crate::OwnerId::from(user);
        let alias = crate::OwnerId::new(uuid::Uuid::now_v7());
        let router = Arc::new(MapRouter(
            [
                (
                    alias,
                    EmbeddingRoute::current(bind("model-old")).with_revision(20),
                ),
                (
                    canonical,
                    EmbeddingRoute::current(bind("model-new")).with_revision(10),
                ),
            ]
            .into_iter()
            .collect(),
        ));
        let mut registry = crate::SpiiceRegistry::new();
        registry.set_owner_resolver_or_panic_for_tests(Arc::new(AliasResolver {
            resolved: canonical,
        }));
        Self {
            alias,
            canonical,
            authz: crate::test_fixtures::authenticated_context(crate::AuthzContext::for_subject(
                user,
                crate::AuthPath::HostBearer,
            )),
            router,
            registry: registry.try_freeze().expect("freeze"),
        }
    }

    async fn engine(self, ports: crate::StoragePorts) -> (crate::Engine, Self) {
        let engine = crate::Engine::new_or_panic_for_tests(self.registry.clone(), ports)
            .with_embedding_router(self.router.clone());
        assert!(matches!(
            engine
                .fence_embedding_writes_at_revision(&self.canonical, 10)
                .await
                .expect("fence B at revision 10"),
            crate::AtRevision::Done(_)
        ));
        (engine, self)
    }

    fn assert_routed_for_canonical(&self, spaces: &crate::WriteSpaces) {
        assert_eq!(spaces.owner(), Some(&self.canonical), "{spaces:?}");
        assert_eq!(spaces.revision(), Some(10));
        assert_eq!(
            spaces
                .spaces()
                .iter()
                .map(crate::EmbeddingSpace::model_id)
                .collect::<Vec<_>>(),
            ["model-new"],
            "the retired model is never queued for B"
        );
        assert_ne!(spaces.owner(), Some(&self.alias));
    }
}

/// A restore through an alias queues B's current space at B's revision.
#[tokio::test]
async fn a_restore_through_an_alias_routes_the_resolved_owner() {
    use std::sync::{Arc, Mutex};

    use crate::storage_ports::{MemoryAuthoringPort, OperatorWriteProof, OwnerWritePermit};
    use crate::{AuthorDerivedOutcome, AuthorDerivedRequest, MemoryId, StorageError, WriteSpaces};

    #[derive(Debug, Default)]
    struct RecordingRestore(Mutex<Vec<(crate::OwnerId, WriteSpaces)>>);

    #[async_trait::async_trait]
    impl MemoryAuthoringPort for RecordingRestore {
        async fn author_derived(
            &self,
            _req: &AuthorDerivedRequest<'_>,
            _permit: &OwnerWritePermit,
            _proof: OperatorWriteProof,
        ) -> Result<AuthorDerivedOutcome, StorageError> {
            Err(StorageError::Internal("restore only".into()))
        }
        async fn forget_memory(
            &self,
            _permit: &OwnerWritePermit,
            _memory_id: MemoryId,
        ) -> Result<(), StorageError> {
            Err(StorageError::Internal("restore only".into()))
        }
        async fn restore_memory(
            &self,
            permit: &OwnerWritePermit,
            _memory_id: MemoryId,
            embedding_spaces: &WriteSpaces,
        ) -> Result<bool, StorageError> {
            self.0
                .lock()
                .unwrap()
                .push((*permit.owner(), embedding_spaces.clone()));
            Ok(true)
        }
    }

    let restores = Arc::new(RecordingRestore::default());
    let (engine, case) = AliasMove::new()
        .engine(crate::StoragePorts::rejecting_with_memory_authoring(
            restores.clone(),
        ))
        .await;
    engine
        .restore_memory(&case.authz, case.alias, MemoryId::new(uuid::Uuid::now_v7()))
        .await
        .expect("restore through the alias");
    let recorded = restores.0.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0, case.canonical, "the memory is B's");
    case.assert_routed_for_canonical(&recorded[0].1);
}

/// A backfill through an alias queues B's current space at B's revision.
#[tokio::test]
async fn a_backfill_through_an_alias_routes_the_resolved_owner() {
    use std::sync::Arc;

    let jobs = Arc::new(RecordingJobPort::default());
    let (engine, case) = AliasMove::new()
        .engine(crate::StoragePorts::rejecting_with_embedding_job(
            jobs.clone(),
        ))
        .await;
    engine
        .backfill_missing_embeddings(&case.authz, &case.alias, 10)
        .await
        .expect("backfill through the alias");
    let enqueued = jobs.enqueued.lock().unwrap().clone();
    assert_eq!(enqueued.len(), 1);
    case.assert_routed_for_canonical(&enqueued[0]);
}

/// One claimed batch holds an Owner's claims in two spaces, the current model
/// and the next. While the provider call for the first space is in flight, a
/// model move fences the Owner at revision 2, and its gateway then still
/// serves revision 1, which names the retired model for the second space. The
/// Owner's minimum is read again before the second space, so the retired
/// model never sees its text and its claim goes back to the queue.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn a_move_during_an_owners_embed_keeps_its_next_space_off_the_retired_model() {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use crate::embedding::{
        BoundEmbeddingClient, EmbeddingClient, EmbeddingRoute, EmbeddingRouteError, EmbeddingRouter,
    };
    use crate::test_fixtures::ConstantEmbedding;
    use crate::{EmbeddingJobClaim, MemoryId, OwnerId};

    /// Owner 1's provider: signals that its call started, then waits.
    #[derive(Debug)]
    struct HeldClient {
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl EmbeddingClient for HeldClient {
        async fn embed(&self, _text: &str) -> Result<Vec<f32>, LlmError> {
            self.started.notify_one();
            self.release.notified().await;
            Err(LlmError::retryable("provider busy"))
        }
        fn model_id(&self) -> &'static str {
            "model-held"
        }
        fn dim(&self) -> usize {
            1024
        }
    }

    #[derive(Debug)]
    struct CountingClient(ConstantEmbedding, Arc<AtomicUsize>);

    #[async_trait::async_trait]
    impl EmbeddingClient for CountingClient {
        async fn embed(&self, text: &str) -> Result<Vec<f32>, LlmError> {
            self.1.fetch_add(1, Ordering::SeqCst);
            self.0.embed(text).await
        }
        fn model_id(&self) -> &str {
            self.0.model_id()
        }
        fn dim(&self) -> usize {
            self.0.dim()
        }
    }

    #[derive(Debug)]
    struct Routes(Mutex<HashMap<OwnerId, EmbeddingRoute>>);

    #[async_trait::async_trait]
    impl EmbeddingRouter for Routes {
        async fn route(&self, owner: &OwnerId) -> Result<EmbeddingRoute, EmbeddingRouteError> {
            self.0
                .lock()
                .expect("routes lock")
                .get(owner)
                .cloned()
                .ok_or_else(|| EmbeddingRouteError::new("unrouted owner"))
        }
    }

    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let held = BoundEmbeddingClient::bind(Arc::new(HeldClient {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
    }))
    .expect("bind");
    let retired_calls = Arc::new(AtomicUsize::new(0));
    let retired = BoundEmbeddingClient::bind(Arc::new(CountingClient(
        ConstantEmbedding::zero("model-a"),
        Arc::clone(&retired_calls),
    )))
    .expect("bind");
    let replacement =
        BoundEmbeddingClient::bind(Arc::new(ConstantEmbedding::zero("model-b"))).expect("bind");

    let owner = OwnerId::new(uuid::Uuid::from_u128(6001));
    let lagging = EmbeddingRoute::moving(Some(held.clone()), retired.clone())
        .expect("a move to a new space")
        .with_revision(1);
    let router = Arc::new(Routes(Mutex::new(
        [(owner, lagging.clone())].into_iter().collect(),
    )));
    let claim = |n: u128, owner: OwnerId, space: &crate::EmbeddingSpace| EmbeddingJobClaim {
        job_id: uuid::Uuid::from_u128(n),
        owner,
        entity: fact(MemoryId::new(uuid::Uuid::from_u128(n + 100))),
        space: space.clone(),
        deferred: false,
        claim_token: uuid::Uuid::from_u128(n + 200),
    };
    let next_space_job = uuid::Uuid::from_u128(6012);
    let job_port = Arc::new(RecordingJobPort {
        pending: Mutex::new(vec![
            claim(6011, owner, held.space()),
            claim(6012, owner, retired.space()),
        ]),
        ..RecordingJobPort::default()
    });
    let engine = crate::Engine::new_or_panic_for_tests(
        crate::SpiiceRegistry::new().try_freeze().expect("freeze"),
        crate::StoragePorts::rejecting_with_embedding_job_and_text(
            job_port.clone(),
            Arc::new(StaticTextPort::default()),
        ),
    )
    .with_embedding_router(router.clone());

    let move_second = async {
        started.notified().await;
        let set = |route: EmbeddingRoute| {
            router.0.lock().expect("routes lock").insert(owner, route);
        };
        set(EmbeddingRoute::current(replacement).with_revision(2));
        assert!(matches!(
            engine
                .fence_embedding_writes_at_revision(&owner, 2)
                .await
                .expect("fence the owner at revision 2"),
            crate::AtRevision::Done(_)
        ));
        set(lagging);
        release.notify_one();
    };
    let (drained, ()) = tokio::join!(engine.drain_embedding_jobs(32), move_second);

    assert_eq!(drained.expect("drain").processed, 0);
    assert_eq!(
        retired_calls.load(Ordering::SeqCst),
        0,
        "the retired model never sees the owner's text"
    );
    assert_eq!(
        *job_port.released.lock().expect("released lock"),
        vec![next_space_job],
        "the owner backs off and its next-space claim goes back to the queue"
    );
}

/// A revision-7 batch the provider holds while a move raises the Owner's
/// minimum to revision 8, then refuses as too large: the drain sends no
/// isolation or chunked call to the revision-7 model, fails no job
/// permanently and releases every claim. One claim exercises the refusal
/// settled without an isolation call, two the isolation calls.
#[allow(clippy::too_many_lines)]
async fn refused_batch_after_a_move(claims: u128) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use crate::embedding::{BoundEmbeddingClient, EmbeddingClient, EmbeddingRoute};
    use crate::test_fixtures::ConstantEmbedding;
    use crate::{EmbeddingJobClaim, MemoryId, OwnerId};

    /// Holds its batch call until released, then refuses it; counts every
    /// single call.
    #[derive(Debug)]
    struct HeldBatchClient {
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        single_calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl EmbeddingClient for HeldBatchClient {
        async fn embed(&self, _text: &str) -> Result<Vec<f32>, LlmError> {
            self.single_calls.fetch_add(1, Ordering::SeqCst);
            Ok(vec![0.0; 1024])
        }
        async fn embed_many(&self, _texts: &[String]) -> Result<Vec<Vec<f32>>, LlmError> {
            self.started.notify_one();
            self.release.notified().await;
            Err(LlmError::InputRefused(
                EmbeddingInputRefusal::PayloadTooLarge,
            ))
        }
        fn batches_requests(&self) -> bool {
            true
        }
        fn model_id(&self) -> &'static str {
            "model-rev7"
        }
        fn dim(&self) -> usize {
            1024
        }
    }

    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let single_calls = Arc::new(AtomicUsize::new(0));
    let retired = BoundEmbeddingClient::bind(Arc::new(HeldBatchClient {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
        single_calls: Arc::clone(&single_calls),
    }))
    .expect("bind");
    let replacement =
        BoundEmbeddingClient::bind(Arc::new(ConstantEmbedding::zero("model-rev8"))).expect("bind");
    let rev7 = EmbeddingRoute::current(retired.clone()).with_revision(7);
    let router = Arc::new(LaggingRouter {
        cached: Mutex::new(rev7.clone()),
        fresh: Mutex::new(rev7),
    });
    let owner = OwnerId::new(uuid::Uuid::from_u128(7001));
    let jobs: Vec<uuid::Uuid> = (0..claims)
        .map(|n| uuid::Uuid::from_u128(7010 + n))
        .collect();
    let job_port = Arc::new(RecordingJobPort {
        pending: Mutex::new(
            jobs.iter()
                .map(|job| EmbeddingJobClaim {
                    job_id: *job,
                    owner,
                    entity: fact(MemoryId::new(uuid::Uuid::from_u128(job.as_u128() + 100))),
                    space: retired.space().clone(),
                    deferred: false,
                    claim_token: uuid::Uuid::from_u128(job.as_u128() + 200),
                })
                .collect(),
        ),
        ..RecordingJobPort::default()
    });
    let engine = crate::Engine::new_or_panic_for_tests(
        crate::SpiiceRegistry::new().try_freeze().expect("freeze"),
        crate::StoragePorts::rejecting_with_embedding_job_and_text(
            job_port.clone(),
            Arc::new(StaticTextPort::default()),
        ),
    )
    .with_embedding_router(router.clone());
    assert!(matches!(
        engine
            .fence_embedding_writes_at_revision(&owner, 7)
            .await
            .expect("fence at revision 7"),
        crate::AtRevision::Done(_)
    ));

    let move_owner = async {
        started.notified().await;
        let rev8 = EmbeddingRoute::current(replacement).with_revision(8);
        *router.cached.lock().expect("router lock") = rev8.clone();
        *router.fresh.lock().expect("router lock") = rev8;
        assert!(matches!(
            engine
                .fence_embedding_writes_at_revision(&owner, 8)
                .await
                .expect("fence at revision 8"),
            crate::AtRevision::Done(_)
        ));
        release.notify_one();
    };
    let (drained, ()) = tokio::join!(engine.drain_embedding_jobs(32), move_owner);

    let drained = drained.expect("drain");
    assert_eq!((drained.processed, drained.failed), (0, 0), "{claims}");
    assert_eq!(
        single_calls.load(Ordering::SeqCst),
        0,
        "{claims}: no isolation or chunked call reaches the revision-7 model"
    );
    assert!(
        job_port
            .failed_permanently
            .lock()
            .expect("failed lock")
            .is_empty(),
        "{claims}: no job fails permanently"
    );
    let mut released = job_port.released.lock().expect("released lock").clone();
    released.sort();
    released.dedup();
    assert_eq!(
        released, jobs,
        "{claims}: every claim goes back to the queue"
    );
}

#[tokio::test]
async fn a_refused_batch_after_a_move_sends_nothing_more_to_the_retired_model() {
    refused_batch_after_a_move(1).await;
    refused_batch_after_a_move(2).await;
}

/// `ensure_fact_embedding` routes, then loads the memory's text: a model
/// move that raises the Owner's minimum while the text loads keeps the text
/// from the model the move retired. The call answers the retryable
/// `RouteRevisionStale` without a provider call.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn an_inline_embedding_rechecks_the_floor_after_its_text_loads() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::EmbeddableEntityRef;
    use crate::embedding::{BoundEmbeddingClient, EmbeddingClient, EmbeddingRoute};
    use crate::storage_ports::EmbeddingTextPort;
    use crate::test_fixtures::ConstantEmbedding;
    use crate::{EmbeddingSpace, MemoryId, OwnerId, OwnerScope, StorageError};

    #[derive(Debug)]
    struct CountingClient(ConstantEmbedding, Arc<AtomicUsize>);

    #[async_trait::async_trait]
    impl EmbeddingClient for CountingClient {
        async fn embed(&self, text: &str) -> Result<Vec<f32>, LlmError> {
            self.1.fetch_add(1, Ordering::SeqCst);
            self.0.embed(text).await
        }
        fn model_id(&self) -> &str {
            self.0.model_id()
        }
        fn dim(&self) -> usize {
            self.0.dim()
        }
    }

    /// Answers the text once the test lets it go.
    #[derive(Debug, Default)]
    struct HeldTextPort {
        loading: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl EmbeddingTextPort for HeldTextPort {
        async fn load_embedding_text(
            &self,
            _scope: Option<&OwnerScope>,
            _owner: &OwnerId,
            _entity: EmbeddableEntityRef,
            _non_embeddable_schemas: &[String],
        ) -> Result<Option<String>, StorageError> {
            Ok(Some("held text".to_owned()))
        }
        async fn load_embedding_texts(
            &self,
            _scope: Option<&OwnerScope>,
            items: &[(OwnerId, EmbeddableEntityRef)],
            _non_embeddable_schemas: &[String],
        ) -> Result<Vec<Option<String>>, StorageError> {
            self.loading.notify_one();
            self.release.notified().await;
            Ok(vec![Some("held text".to_owned()); items.len()])
        }
        async fn list_missing_embeddings(
            &self,
            _scope: Option<&OwnerScope>,
            _owner: &OwnerId,
            _space: &EmbeddingSpace,
            _limit: usize,
            _non_embeddable_schemas: &[String],
        ) -> Result<Vec<EmbeddableEntityRef>, StorageError> {
            Ok(Vec::new())
        }
    }

    let retired_calls = Arc::new(AtomicUsize::new(0));
    let retired = BoundEmbeddingClient::bind(Arc::new(CountingClient(
        ConstantEmbedding::zero("model-a"),
        Arc::clone(&retired_calls),
    )))
    .expect("bind");
    let current =
        BoundEmbeddingClient::bind(Arc::new(ConstantEmbedding::zero("model-b"))).expect("bind");
    let rev1 = EmbeddingRoute::current(retired).with_revision(1);
    let rev2 = EmbeddingRoute::current(current).with_revision(2);
    let router = Arc::new(LaggingRouter {
        cached: std::sync::Mutex::new(rev1.clone()),
        fresh: std::sync::Mutex::new(rev1),
    });
    let text = Arc::new(HeldTextPort::default());
    let engine = crate::Engine::new_or_panic_for_tests(
        crate::SpiiceRegistry::new().try_freeze().expect("freeze"),
        crate::StoragePorts::rejecting_with_embedding_job_and_text(
            Arc::new(RecordingJobPort::default()),
            text.clone(),
        ),
    )
    .with_embedding_router(router.clone());
    let owner = OwnerId::new(uuid::Uuid::from_u128(6001));
    let memory = MemoryId::new(uuid::Uuid::from_u128(6002));

    let ensure = engine.ensure_fact_embedding(&owner, memory);
    tokio::pin!(ensure);
    tokio::select! {
        result = &mut ensure => panic!("the text load never paused: {result:?}"),
        () = text.loading.notified() => {}
    }
    // The move lands while the text loads: revision 2 retires model-a.
    *router.fresh.lock().expect("router lock") = rev2;
    assert!(matches!(
        engine
            .fence_embedding_writes_at_revision(&owner, 2)
            .await
            .expect("fence at revision 2"),
        crate::AtRevision::Done(_)
    ));
    text.release.notify_one();
    let refused = ensure.await;

    assert!(
        matches!(refused, Err(StorageError::RouteRevisionStale(_))),
        "{refused:?}"
    );
    assert_eq!(
        retired_calls.load(Ordering::SeqCst),
        0,
        "the retired model never sees the memory's text"
    );
}

/// A text of `count` passages.
fn passages_text(count: usize) -> String {
    vec!["x".repeat(crate::embedding::PASSAGE_CHARS); count].join(" ")
}

/// A client that sends one text in a request embeds a long one in several. A
/// move that raises the Owner's minimum during the first keeps the rest from the
/// model it retires.
#[tokio::test]
async fn a_move_between_two_passages_keeps_the_second_from_the_retired_model() {
    use std::sync::Arc;

    use crate::embedding::{BoundEmbeddingClient, EmbeddingClient, EmbeddingRoute};
    use crate::{MemoryId, OwnerId, StorageError};

    #[derive(Debug, Default)]
    struct HeldClient {
        asked: tokio::sync::Notify,
        release: tokio::sync::Notify,
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl EmbeddingClient for HeldClient {
        async fn embed(&self, _text: &str) -> Result<Vec<f32>, LlmError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.asked.notify_one();
            self.release.notified().await;
            Ok(vec![0.0; 1024])
        }
        fn model_id(&self) -> &'static str {
            "model-a"
        }
        fn dim(&self) -> usize {
            1024
        }
    }

    let client = Arc::new(HeldClient::default());
    let route = EmbeddingRoute::current(BoundEmbeddingClient::bind(client.clone()).expect("bind"));
    let router = Arc::new(LaggingRouter {
        cached: std::sync::Mutex::new(route.clone().with_revision(1)),
        fresh: std::sync::Mutex::new(route.clone().with_revision(1)),
    });
    let engine = crate::Engine::new_or_panic_for_tests(
        crate::SpiiceRegistry::new().try_freeze().expect("freeze"),
        crate::StoragePorts::rejecting_with_embedding_job_and_text(
            Arc::new(RecordingJobPort::default()),
            Arc::new(StaticTextPort(passages_text(2))),
        ),
    )
    .with_embedding_router(router.clone());
    let owner = OwnerId::new(uuid::Uuid::from_u128(6101));
    let memory = MemoryId::new(uuid::Uuid::from_u128(6102));
    let move_owner = async {
        client.asked.notified().await;
        *router.fresh.lock().expect("router lock") = route.with_revision(2);
        let raised = engine.fence_embedding_writes_at_revision(&owner, 2).await;
        assert!(matches!(raised, Ok(crate::AtRevision::Done(_))));
        client.release.notify_one();
    };
    let (refused, ()) = tokio::join!(engine.ensure_fact_embedding(&owner, memory), move_owner);
    assert!(
        matches!(refused, Err(StorageError::RouteRevisionStale(_))),
        "{refused:?}"
    );
    assert_eq!(client.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// A long text's last passage can stand alone in its request. Refused there, it
/// fails its job at once: sent again it would be refused again, and a transient
/// failure on the way would hide that.
#[tokio::test]
async fn a_passage_refused_alone_is_not_sent_again() {
    use std::sync::{Arc, Mutex};

    use crate::embedding::{BoundEmbeddingClient, EmbeddingClient, EmbeddingRoute};
    use crate::{EmbeddingJobClaim, MemoryId, OwnerId};

    /// Refuses what stands alone; keeps the size of each request.
    #[derive(Debug, Default)]
    struct PairsOnly(Mutex<Vec<usize>>);

    #[async_trait::async_trait]
    impl EmbeddingClient for PairsOnly {
        async fn embed(&self, text: &str) -> Result<Vec<f32>, LlmError> {
            let mut one = self.embed_many(&[text.to_owned()]).await?;
            Ok(one.remove(0))
        }
        async fn embed_many(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, LlmError> {
            self.0.lock().expect("requests").push(texts.len());
            if texts.len() == 1 {
                let refusal = EmbeddingInputRefusal::UnprocessableContent;
                return Err(LlmError::InputRefused(refusal));
            }
            Ok(vec![vec![0.0; 1024]; texts.len()])
        }
        fn batches_requests(&self) -> bool {
            true
        }
        fn model_id(&self) -> &'static str {
            "pairs"
        }
        fn dim(&self) -> usize {
            1024
        }
    }

    let client = Arc::new(PairsOnly::default());
    let bound = BoundEmbeddingClient::bind(client.clone()).expect("bind");
    let job = uuid::Uuid::from_u128(6201);
    let owner = OwnerId::new(uuid::Uuid::from_u128(6202));
    let jobs = Arc::new(RecordingJobPort {
        pending: Mutex::new(vec![EmbeddingJobClaim {
            job_id: job,
            owner,
            entity: fact(MemoryId::new(uuid::Uuid::from_u128(6203))),
            space: bound.space().clone(),
            deferred: false,
            claim_token: uuid::Uuid::from_u128(6204),
        }]),
        ..RecordingJobPort::default()
    });
    let defaults = crate::EmbeddingRuntimePolicy::default();
    let pairs = crate::EmbeddingRuntimePolicy::new(
        defaults.request_timeout(),
        2,
        defaults.worker_interval(),
        defaults.stale_claim_timeout(),
    );
    let route = EmbeddingRoute::current(bound).with_revision(1);
    let engine = crate::Engine::new_or_panic_for_tests(
        crate::SpiiceRegistry::new().try_freeze().expect("freeze"),
        crate::StoragePorts::rejecting_with_embedding_job_and_text(
            jobs.clone(),
            Arc::new(StaticTextPort(passages_text(3))),
        ),
    )
    .with_embedding_runtime_policy(pairs.expect("a policy"))
    .with_embedding_router(Arc::new(LaggingRouter {
        cached: Mutex::new(route.clone()),
        fresh: Mutex::new(route),
    }));
    let drained = engine.drain_embedding_jobs(8).await.expect("drain");
    assert_eq!((drained.processed, drained.failed), (1, 1));
    assert_eq!(*client.0.lock().expect("requests"), [2, 1]);
    assert_eq!(*jobs.failed_permanently.lock().expect("failed"), [job]);
}

/// A named reconcile refuses a negative limit at the Engine on both entry
/// points instead of answering zero work; a zero limit is a valid empty pass.
#[tokio::test]
async fn a_named_reconcile_refuses_a_negative_limit() {
    use std::sync::Arc;

    use crate::embedding::{BoundEmbeddingClient, EmbeddingRoute};
    use crate::test_fixtures::ConstantEmbedding;

    let engine_with = |route: EmbeddingRoute| {
        crate::Engine::new_or_panic_for_tests(
            crate::SpiiceRegistry::new().try_freeze().expect("freeze"),
            crate::StoragePorts::rejecting_for_tests(),
        )
        .with_embedding_router(Arc::new(LaggingRouter {
            cached: std::sync::Mutex::new(route.clone()),
            fresh: std::sync::Mutex::new(route),
        }))
    };
    let client =
        BoundEmbeddingClient::bind(Arc::new(ConstantEmbedding::zero("model-x"))).expect("bind");
    let owner = crate::OwnerId::from(crate::UserId::new(uuid::Uuid::now_v7()));
    let scope = crate::EmbeddingReconcileScope::MissingOnly;

    let unrevisioned = engine_with(EmbeddingRoute::current(client.clone()));
    let refused = unrevisioned
        .reconcile_embeddings_for_owner(&owner, scope, Some(-1))
        .await;
    assert!(
        matches!(refused, Err(crate::StorageError::ConstraintViolation(_))),
        "{refused:?}"
    );
    assert_eq!(
        unrevisioned
            .reconcile_embeddings_for_owner(&owner, scope, Some(0))
            .await
            .expect("a zero limit reconciles nothing"),
        crate::EmbeddingReconcileOutcome::default()
    );

    // At a revision, a pass with no budget or no space enqueues nothing but
    // still answers whether the minimum moved past it.
    let store = std::sync::Arc::new(MoveStore::default());
    let revisioned = move_engine(&store, EmbeddingRoute::current(client).with_revision(1));
    let refused = revisioned
        .reconcile_embeddings_for_owner_at_revision(&owner, scope, Some(-1), 1)
        .await;
    assert!(
        matches!(refused, Err(crate::StorageError::ConstraintViolation(_))),
        "{refused:?}"
    );
    for (floor, expected) in [
        (
            None,
            crate::AtRevision::Done(crate::EmbeddingReconcileOutcome::default()),
        ),
        (Some(2), crate::AtRevision::RouteMoved),
    ] {
        *store.floor.lock().expect("floor lock") = floor;
        let zero = revisioned
            .reconcile_embeddings_for_owner_at_revision(&owner, scope, Some(0), 1)
            .await
            .expect("a zero limit reconciles nothing");
        assert_eq!(zero, expected, "minimum {floor:?}");
    }
    let store = std::sync::Arc::new(MoveStore::default());
    *store.floor.lock().expect("floor lock") = Some(2);
    let empty = move_engine(&store, EmbeddingRoute::none().with_revision(1));
    assert_eq!(
        empty
            .reconcile_embeddings_for_owner_at_revision(&owner, scope, None, 1)
            .await
            .expect("a route with no space reconciles nothing"),
        crate::AtRevision::RouteMoved
    );
}

/// A store for the model-move calls: one Owner's durable minimum, which
/// refuses a route revision below it as storage does, and a count of the
/// calls that reached it.
#[derive(Debug, Default)]
struct MoveStore {
    floor: std::sync::Mutex<Option<u64>>,
    calls: std::sync::atomic::AtomicUsize,
    purged: crate::EmbeddingPurgeOutcome,
    /// What an Owner reconcile scans.
    scanned: u64,
    /// The catch-ups stored: each Owner and write id.
    owed: std::sync::Mutex<Vec<(crate::OwnerId, uuid::Uuid)>>,
    /// A write records one more catch-up for the first Owner a read names,
    /// right after the read.
    recorded_since: bool,
    /// Owners whose open writes hold their route revision lock for one
    /// reconcile.
    busy: std::sync::Mutex<std::collections::HashSet<crate::OwnerId>>,
    /// The one owner page a reconcile sweep reads.
    owners: Vec<crate::OwnerId>,
    /// The minimum the first minimum read raises the floor to, right after
    /// it answered.
    raised_after_read: std::sync::Mutex<Option<u64>>,
    /// How many Owners each minimum read named.
    floor_reads: std::sync::Mutex<Vec<usize>>,
    /// Each sweep reconcile: its route revision and Owners.
    reconciled: std::sync::Mutex<Vec<(Option<u64>, Vec<crate::OwnerId>)>>,
}

impl MoveStore {
    fn reach(&self, route_revision: Option<u64>) -> Result<(), crate::StorageError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let floor = *self.floor.lock().expect("floor lock");
        if crate::revision_meets_floor(route_revision, floor) {
            return Ok(());
        }
        Err(crate::StorageError::RouteRevisionStale(format!(
            "{route_revision:?} is below the minimum {floor:?}"
        )))
    }

    fn calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl crate::storage_ports::EmbeddingMaintenancePort for MoveStore {
    async fn embedding_ann_observability(
        &self,
        _policy: crate::EmbeddingRuntimePolicy,
        _proof: crate::storage_ports::OperatorMaintenanceProof,
    ) -> Result<crate::storage_ports::EmbeddingAnnObservability, crate::StorageError> {
        Err(crate::StorageError::Internal("unused".into()))
    }
    async fn sweep_orphan_embedding_rows(
        &self,
        _proof: crate::storage_ports::OperatorMaintenanceProof,
    ) -> Result<crate::storage_ports::EmbeddingOrphanSweepOutcome, crate::StorageError> {
        Err(crate::StorageError::Internal("unused".into()))
    }
    async fn reconcile_embeddings(
        &self,
        options: crate::EmbeddingReconcileOptions<'_>,
        _policy: crate::EmbeddingRuntimePolicy,
        _proof: crate::storage_ports::OperatorMaintenanceProof,
    ) -> Result<crate::EmbeddingReconcileOutcome, crate::StorageError> {
        self.reach(options.route_revision)?;
        Ok(crate::EmbeddingReconcileOutcome::default())
    }
    async fn reconcile_embeddings_until(
        &self,
        options: crate::EmbeddingReconcileOptions<'_>,
        _policy: crate::EmbeddingRuntimePolicy,
        _stop: &crate::storage_ports::ReconcileStop,
        _cursor: &crate::storage_ports::ReconcileCursor,
        _proof: crate::storage_ports::OperatorMaintenanceProof,
    ) -> Result<crate::storage_ports::ReconcileUntilOutcome, crate::StorageError> {
        let owners = options.owners.expect("a sweep names its owners").to_vec();
        self.reconciled
            .lock()
            .expect("reconciled lock")
            .push((options.route_revision, owners.clone()));
        self.reach(options.route_revision)?;
        let count = owners.len() as u64;
        Ok(crate::storage_ports::ReconcileUntilOutcome::Settled(
            crate::EmbeddingReconcileOutcome {
                scanned: count,
                enqueued: count,
                skipped: 0,
            },
        ))
    }
    async fn end_reconcile_backend(
        &self,
        _backend: &crate::storage_ports::ReconcileBackend,
        _proof: crate::storage_ports::OperatorMaintenanceProof,
    ) -> Result<crate::storage_ports::ReconcileBackendProbe, crate::StorageError> {
        Ok(crate::storage_ports::ReconcileBackendProbe::Gone)
    }
    async fn embedding_owner_page(
        &self,
        _after: Option<crate::OwnerId>,
        _limit: i64,
        _proof: crate::storage_ports::OperatorMaintenanceProof,
    ) -> Result<Vec<crate::OwnerId>, crate::StorageError> {
        Ok(Vec::new())
    }
    async fn embedding_owner_page_until(
        &self,
        after: Option<crate::OwnerId>,
        _limit: i64,
        _stop: &crate::storage_ports::ReconcileStop,
        _proof: crate::storage_ports::OperatorMaintenanceProof,
    ) -> Result<crate::OwnerPageUntilOutcome, crate::StorageError> {
        Ok(crate::OwnerPageUntilOutcome::Settled(if after.is_none() {
            self.owners.clone()
        } else {
            Vec::new()
        }))
    }
    async fn embedding_coverage(
        &self,
        _owner: &crate::OwnerId,
        _spaces: &[crate::EmbeddingSpace],
        _non_embeddable_schemas: &[String],
        route_revision: Option<u64>,
        _proof: crate::storage_ports::OperatorMaintenanceProof,
    ) -> Result<Vec<(crate::EmbeddingSpace, crate::EmbeddingSpaceCounts)>, crate::StorageError>
    {
        self.reach(route_revision)?;
        Ok(Vec::new())
    }
    async fn purge_embedding_spaces(
        &self,
        _owner: &crate::OwnerId,
        _keep: &[crate::EmbeddingSpace],
        _limit: i64,
        route_revision: Option<u64>,
        _proof: crate::storage_ports::OperatorMaintenanceProof,
    ) -> Result<crate::EmbeddingPurgeOutcome, crate::StorageError> {
        self.reach(route_revision)?;
        Ok(self.purged)
    }
    async fn reconcile_owner_embeddings(
        &self,
        options: crate::OwnerReconcileOptions<'_>,
        _policy: crate::EmbeddingRuntimePolicy,
        _proof: crate::storage_ports::OperatorMaintenanceProof,
    ) -> Result<crate::EmbeddingReconcileOutcome, crate::StorageError> {
        if self.busy.lock().expect("busy lock").remove(options.owner) {
            return Err(crate::StorageError::Retryable("open writes".into()));
        }
        self.reach(options.route_revision)?;
        Ok(crate::EmbeddingReconcileOutcome {
            scanned: self.scanned,
            ..crate::EmbeddingReconcileOutcome::default()
        })
    }
    async fn embedding_catch_ups(
        &self,
        cursor: Option<crate::CatchUpCursor>,
        limit: i64,
        _proof: crate::storage_ports::OperatorMaintenanceProof,
    ) -> Result<crate::EmbeddingCatchUps, crate::StorageError> {
        let mut owed = self.owed.lock().expect("catch-up lock");
        let Some(until) = cursor
            .map(|cursor| cursor.until)
            .or_else(|| owed.iter().map(|(_, write)| *write).max())
        else {
            return Ok(crate::EmbeddingCatchUps::default());
        };
        let mut read: Vec<(crate::OwnerId, uuid::Uuid)> = owed
            .iter()
            .filter(|(owner, write)| {
                *write <= until
                    && cursor.is_none_or(|cursor| owner.into_inner() > cursor.after.into_inner())
            })
            .copied()
            .collect();
        read.sort_by_key(|(owner, write)| (owner.into_inner(), *write));
        read.truncate(usize::try_from(limit).expect("limit"));
        let mut page = crate::EmbeddingCatchUps {
            owed: Vec::new(),
            until: Some(until),
        };
        for (owner, write) in read {
            match page.owed.last_mut() {
                Some(last) if last.owner == owner => last.writes.push(write),
                _ => page.owed.push(crate::EmbeddingCatchUp {
                    owner,
                    writes: vec![write],
                }),
            }
        }
        if self.recorded_since
            && let Some(first) = page.owed.first()
        {
            owed.push((first.owner, uuid::Uuid::now_v7()));
        }
        Ok(page)
    }
    async fn settle_embedding_catch_up(
        &self,
        catch_up: &crate::EmbeddingCatchUp,
        _proof: crate::storage_ports::OperatorMaintenanceProof,
    ) -> Result<(), crate::StorageError> {
        self.owed
            .lock()
            .expect("catch-up lock")
            .retain(|(owner, write)| *owner != catch_up.owner || !catch_up.writes.contains(write));
        Ok(())
    }
    async fn advance_embedding_route_revision(
        &self,
        _owner: &crate::OwnerId,
        min_revision: u64,
        _routed: &[crate::EmbeddingSpace],
        _proof: crate::storage_ports::OperatorMaintenanceProof,
    ) -> Result<u64, crate::StorageError> {
        self.reach(Some(min_revision))?;
        *self.floor.lock().expect("floor lock") = Some(min_revision);
        Ok(min_revision)
    }
    async fn embedding_route_min_revisions(
        &self,
        owners: &[crate::OwnerId],
        _proof: crate::storage_ports::OperatorMaintenanceProof,
    ) -> Result<std::collections::HashMap<crate::OwnerId, u64>, crate::StorageError> {
        self.floor_reads
            .lock()
            .expect("floor reads lock")
            .push(owners.len());
        let mut floor = self.floor.lock().expect("floor lock");
        let read = *floor;
        if let Some(raised) = self.raised_after_read.lock().expect("raise lock").take() {
            *floor = Some(raised);
        }
        Ok(owners
            .iter()
            .filter_map(|owner| read.map(|read| (*owner, read)))
            .collect())
    }
}

/// An engine over `store` whose router answers `route` for every Owner.
fn move_engine(
    store: &std::sync::Arc<MoveStore>,
    route: crate::embedding::EmbeddingRoute,
) -> crate::Engine {
    crate::Engine::new_or_panic_for_tests(
        crate::SpiiceRegistry::new().try_freeze().expect("freeze"),
        crate::StoragePorts::rejecting_with_embedding_maintenance(store.clone()),
    )
    .with_embedding_router(std::sync::Arc::new(LaggingRouter {
        cached: std::sync::Mutex::new(route.clone()),
        fresh: std::sync::Mutex::new(route),
    }))
}

/// `call` at route revision 2: whether it acted there.
async fn move_call_at_two(
    engine: &crate::Engine,
    owner: &crate::OwnerId,
    call: &str,
) -> Result<bool, crate::StorageError> {
    let scope = crate::EmbeddingReconcileScope::MissingOnly;
    Ok(match call {
        "fence" => engine
            .fence_embedding_writes_at_revision(owner, 2)
            .await?
            .done()
            .is_some(),
        "reconcile" => engine
            .reconcile_embeddings_for_owner_at_revision(owner, scope, None, 2)
            .await?
            .done()
            .is_some(),
        "coverage" => engine
            .embedding_coverage_at_revision(owner, 2)
            .await?
            .done()
            .is_some(),
        "purge" => engine
            .purge_embedding_spaces_at_revision(owner, 2)
            .await?
            .done()
            .is_some(),
        unknown => panic!("unknown model-move call: {unknown}"),
    })
}

/// Replays `Proxiima.Embeddings.exactRevision` through each model-move call
/// at revision 2: it acts only while the gateway answers 2 and the minimum
/// is not above it, and otherwise reaches no store, raises no minimum and
/// deletes nothing.
#[tokio::test]
async fn a_model_move_call_acts_only_at_its_own_revision() {
    use std::sync::Arc;

    use crate::embedding::{BoundEmbeddingClient, EmbeddingRoute};
    use crate::test_fixtures::ConstantEmbedding;

    let client =
        BoundEmbeddingClient::bind(Arc::new(ConstantEmbedding::zero("model-x"))).expect("bind");
    let owner = crate::OwnerId::from(crate::UserId::new(uuid::Uuid::now_v7()));
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/ledger_vectors.json"))
            .expect("parse ledger vectors");
    for row in vectors["Proxiima.Embeddings.exactRevision"]
        .as_array()
        .expect("exactRevision vectors")
    {
        let answered = match row["in"][0].as_str().expect("answered") {
            "below" => 1,
            "at" => 2,
            "above" => 3,
            unknown => panic!("unknown Answered vector: {unknown}"),
        };
        let floor = row["in"][1].as_bool().expect("minimumAbove").then_some(3);
        for call in ["fence", "reconcile", "coverage", "purge"] {
            let store = Arc::new(MoveStore::default());
            *store.floor.lock().expect("floor lock") = floor;
            let engine = move_engine(
                &store,
                EmbeddingRoute::current(client.clone()).with_revision(answered),
            );
            let actual = match move_call_at_two(&engine, &owner, call).await {
                Ok(true) => "acts",
                Ok(false) => "routeMoved",
                Err(crate::StorageError::RouteRevisionStale(_)) => "stale",
                Err(err) => panic!("{call}: {err:?}"),
            };
            assert_eq!(row["out"], actual, "{call}: {row}");
            if actual != "acts" {
                assert_eq!(
                    *store.floor.lock().expect("floor lock"),
                    floor,
                    "{call} records no minimum: {row}"
                );
            }
            if answered != 2 {
                assert_eq!(store.calls(), 0, "{call} reaches no store: {row}");
            }
        }
    }
}

/// A reconcile sweep reads the minimum route revisions of an owner page once,
/// not once per Owner. When the minimum rises after that read, storage
/// refuses each grouped reconcile as stale, and every Owner routed again
/// alone reads its minimum afresh and reconciles at the raised revision.
#[tokio::test]
async fn reconcile_embeddings_until_batches_floor_reads_per_page_and_refreshes_on_stale_retry() {
    use std::sync::Arc;

    use crate::embedding::{BoundEmbeddingClient, EmbeddingRoute};
    use crate::test_fixtures::ConstantEmbedding;

    let client =
        BoundEmbeddingClient::bind(Arc::new(ConstantEmbedding::zero("model-x"))).expect("bind");
    let at = |revision| EmbeddingRoute::current(client.clone()).with_revision(revision);
    let owners: Vec<crate::OwnerId> = (0..20)
        .map(|n| crate::OwnerId::new(uuid::Uuid::from_u128(80_000 + n)))
        .collect();
    let sweep = |raised: Option<u64>| {
        let owners = owners.clone();
        let at = &at;
        async move {
            let store = Arc::new(MoveStore {
                owners,
                raised_after_read: std::sync::Mutex::new(raised),
                ..MoveStore::default()
            });
            let engine = crate::Engine::new_or_panic_for_tests(
                crate::SpiiceRegistry::new().try_freeze().expect("freeze"),
                crate::StoragePorts::rejecting_with_embedding_maintenance(store.clone()),
            )
            .with_embedding_router(Arc::new(LaggingRouter {
                cached: std::sync::Mutex::new(at(1)),
                fresh: std::sync::Mutex::new(at(2)),
            }));
            let outcome = engine
                .reconcile_embeddings_until(
                    crate::EmbeddingReconcileScope::MissingOnly,
                    Some(100),
                    std::future::pending(),
                    None,
                    &crate::storage_ports::ReconcileCursor::default(),
                    &crate::storage_ports::UnsettledBackends::default(),
                )
                .await
                .expect("sweep");
            assert_eq!(outcome.counts().enqueued, 20, "{outcome:?}");
            store
        }
    };

    let steady = sweep(None).await;
    assert_eq!(*steady.floor_reads.lock().unwrap(), vec![20]);

    let raised = sweep(Some(2)).await;
    let mut reads = vec![20];
    reads.extend(std::iter::repeat_n(1, 20));
    assert_eq!(*raised.floor_reads.lock().unwrap(), reads);
    let mut settled: Vec<crate::OwnerId> = raised
        .reconciled
        .lock()
        .unwrap()
        .iter()
        .filter(|(revision, _)| *revision == Some(2))
        .flat_map(|(_, owners)| owners.clone())
        .collect();
    settled.sort_by_key(|owner| owner.into_inner());
    assert_eq!(settled, owners);
}

#[derive(Debug)]
enum FloorReadBehavior {
    Pending(std::sync::Arc<tokio::sync::Notify>),
    Unsettled,
}

#[derive(Debug)]
struct FloorBehaviorStore {
    owner: crate::OwnerId,
    behavior: FloorReadBehavior,
}

#[async_trait::async_trait]
impl crate::storage_ports::EmbeddingMaintenancePort for FloorBehaviorStore {
    async fn embedding_ann_observability(
        &self,
        _policy: crate::EmbeddingRuntimePolicy,
        _proof: crate::storage_ports::OperatorMaintenanceProof,
    ) -> Result<crate::storage_ports::EmbeddingAnnObservability, crate::StorageError> {
        Err(crate::StorageError::Internal("unused".into()))
    }
    async fn sweep_orphan_embedding_rows(
        &self,
        _proof: crate::storage_ports::OperatorMaintenanceProof,
    ) -> Result<crate::EmbeddingOrphanSweepOutcome, crate::StorageError> {
        Ok(crate::EmbeddingOrphanSweepOutcome::default())
    }
    async fn reconcile_embeddings(
        &self,
        _options: crate::EmbeddingReconcileOptions<'_>,
        _policy: crate::EmbeddingRuntimePolicy,
        _proof: crate::storage_ports::OperatorMaintenanceProof,
    ) -> Result<crate::EmbeddingReconcileOutcome, crate::StorageError> {
        Ok(crate::EmbeddingReconcileOutcome::default())
    }
    async fn reconcile_embeddings_until(
        &self,
        _options: crate::EmbeddingReconcileOptions<'_>,
        _policy: crate::EmbeddingRuntimePolicy,
        _stop: &crate::storage_ports::ReconcileStop,
        _cursor: &crate::storage_ports::ReconcileCursor,
        _proof: crate::storage_ports::OperatorMaintenanceProof,
    ) -> Result<crate::storage_ports::ReconcileUntilOutcome, crate::StorageError> {
        unreachable!("floor read stops before space reconcile runs")
    }
    async fn end_reconcile_backend(
        &self,
        _backend: &crate::storage_ports::ReconcileBackend,
        _proof: crate::storage_ports::OperatorMaintenanceProof,
    ) -> Result<crate::storage_ports::ReconcileBackendProbe, crate::StorageError> {
        Ok(crate::storage_ports::ReconcileBackendProbe::Gone)
    }
    async fn embedding_owner_page(
        &self,
        _after: Option<crate::OwnerId>,
        _limit: i64,
        _proof: crate::storage_ports::OperatorMaintenanceProof,
    ) -> Result<Vec<crate::OwnerId>, crate::StorageError> {
        Ok(Vec::new())
    }
    async fn embedding_owner_page_until(
        &self,
        after: Option<crate::OwnerId>,
        _limit: i64,
        _stop: &crate::storage_ports::ReconcileStop,
        _proof: crate::storage_ports::OperatorMaintenanceProof,
    ) -> Result<crate::storage_ports::OwnerPageUntilOutcome, crate::StorageError> {
        Ok(crate::storage_ports::OwnerPageUntilOutcome::Settled(
            if after.is_none() {
                vec![self.owner]
            } else {
                Vec::new()
            },
        ))
    }
    async fn embedding_coverage(
        &self,
        _owner: &crate::OwnerId,
        _spaces: &[crate::EmbeddingSpace],
        _non_embeddable_schemas: &[String],
        _route_revision: Option<u64>,
        _proof: crate::storage_ports::OperatorMaintenanceProof,
    ) -> Result<Vec<(crate::EmbeddingSpace, crate::EmbeddingSpaceCounts)>, crate::StorageError>
    {
        Ok(Vec::new())
    }
    async fn reconcile_owner_embeddings(
        &self,
        _options: crate::OwnerReconcileOptions<'_>,
        _policy: crate::EmbeddingRuntimePolicy,
        _proof: crate::storage_ports::OperatorMaintenanceProof,
    ) -> Result<crate::EmbeddingReconcileOutcome, crate::StorageError> {
        Ok(crate::EmbeddingReconcileOutcome::default())
    }
    async fn purge_embedding_spaces(
        &self,
        _owner: &crate::OwnerId,
        _keep: &[crate::EmbeddingSpace],
        _limit: i64,
        _route_revision: Option<u64>,
        _proof: crate::storage_ports::OperatorMaintenanceProof,
    ) -> Result<crate::EmbeddingPurgeOutcome, crate::StorageError> {
        Ok(crate::EmbeddingPurgeOutcome::default())
    }
    async fn embedding_catch_ups(
        &self,
        _cursor: Option<crate::CatchUpCursor>,
        _limit: i64,
        _proof: crate::storage_ports::OperatorMaintenanceProof,
    ) -> Result<crate::EmbeddingCatchUps, crate::StorageError> {
        Ok(crate::EmbeddingCatchUps::default())
    }
    async fn settle_embedding_catch_up(
        &self,
        _catch_up: &crate::EmbeddingCatchUp,
        _proof: crate::storage_ports::OperatorMaintenanceProof,
    ) -> Result<(), crate::StorageError> {
        Ok(())
    }
    async fn advance_embedding_route_revision(
        &self,
        _owner: &crate::OwnerId,
        min_revision: u64,
        _routed: &[crate::EmbeddingSpace],
        _proof: crate::storage_ports::OperatorMaintenanceProof,
    ) -> Result<u64, crate::StorageError> {
        Ok(min_revision)
    }
    async fn embedding_route_min_revisions(
        &self,
        _owners: &[crate::OwnerId],
        _proof: crate::storage_ports::OperatorMaintenanceProof,
    ) -> Result<std::collections::HashMap<crate::OwnerId, u64>, crate::StorageError> {
        match &self.behavior {
            FloorReadBehavior::Pending(entered) => {
                entered.notify_one();
                std::future::pending().await
            }
            FloorReadBehavior::Unsettled => Ok(std::collections::HashMap::new()),
        }
    }
    async fn embedding_route_min_revisions_until(
        &self,
        owners: &[crate::OwnerId],
        stop: &crate::storage_ports::ReconcileStop,
        proof: crate::storage_ports::OperatorMaintenanceProof,
    ) -> Result<crate::storage_ports::RouteFloorsUntilOutcome, crate::StorageError> {
        match &self.behavior {
            FloorReadBehavior::Pending(_) => {
                tokio::select! {
                    biased;
                    () = stop.wait() => Ok(crate::storage_ports::RouteFloorsUntilOutcome::Stopped),
                    res = self.embedding_route_min_revisions(owners, proof) => {
                        res.map(crate::storage_ports::RouteFloorsUntilOutcome::Settled)
                    }
                }
            }
            FloorReadBehavior::Unsettled => {
                Ok(crate::storage_ports::RouteFloorsUntilOutcome::Unsettled)
            }
        }
    }
}

/// A stop signal arriving while the batched page floor read is pending ends
/// the sweep as `Stopped` immediately, and an `Unsettled` floor read
/// propagates as `ReconcileUntilOutcome::Unsettled` so quiescence is not
/// acknowledged while PostgreSQL may still hold transaction state.
#[tokio::test]
async fn reconcile_embeddings_until_stops_during_pending_floor_read_and_propagates_unsettled() {
    use std::sync::Arc;
    use std::time::Duration;

    use crate::embedding::{BoundEmbeddingClient, EmbeddingRoute};
    use crate::storage_ports::ReconcileUntilOutcome;
    use crate::test_fixtures::ConstantEmbedding;
    use crate::{EmbeddingReconcileOutcome, OwnerId};

    let owner = OwnerId::new(uuid::Uuid::from_u128(90_001));
    let client =
        BoundEmbeddingClient::bind(Arc::new(ConstantEmbedding::zero("model-x"))).expect("bind");
    let route = EmbeddingRoute::current(client);

    // 1. Stop arriving while floor read is pending settles as `Stopped`.
    let entered = Arc::new(tokio::sync::Notify::new());
    let stop_tx = Arc::new(tokio::sync::Notify::new());
    let store = Arc::new(FloorBehaviorStore {
        owner,
        behavior: FloorReadBehavior::Pending(Arc::clone(&entered)),
    });
    let engine = crate::Engine::new_or_panic_for_tests(
        crate::SpiiceRegistry::new().try_freeze().expect("freeze"),
        crate::StoragePorts::rejecting_with_embedding_maintenance(store),
    )
    .with_embedding_router(Arc::new(LaggingRouter {
        cached: std::sync::Mutex::new(route.clone()),
        fresh: std::sync::Mutex::new(route.clone()),
    }));
    let stop_wait = Arc::clone(&stop_tx);
    let stopper = tokio::spawn(async move {
        entered.notified().await;
        stop_wait.notify_one();
    });
    let outcome = tokio::time::timeout(
        Duration::from_secs(2),
        engine.reconcile_embeddings_until(
            crate::EmbeddingReconcileScope::MissingOnly,
            Some(100),
            async move { stop_tx.notified().await },
            None,
            &crate::storage_ports::ReconcileCursor::default(),
            &crate::storage_ports::UnsettledBackends::default(),
        ),
    )
    .await
    .expect("stop ends pending floor read promptly")
    .expect("reconcile_embeddings_until");
    stopper.await.expect("stopper");
    assert_eq!(
        outcome,
        ReconcileUntilOutcome::Stopped(EmbeddingReconcileOutcome::default())
    );

    // 2. Unsettled floor read propagates as `Unsettled`.
    let unsettled_store = Arc::new(FloorBehaviorStore {
        owner,
        behavior: FloorReadBehavior::Unsettled,
    });
    let unsettled_engine = crate::Engine::new_or_panic_for_tests(
        crate::SpiiceRegistry::new().try_freeze().expect("freeze"),
        crate::StoragePorts::rejecting_with_embedding_maintenance(unsettled_store),
    )
    .with_embedding_router(Arc::new(LaggingRouter {
        cached: std::sync::Mutex::new(route.clone()),
        fresh: std::sync::Mutex::new(route),
    }));
    let outcome = unsettled_engine
        .reconcile_embeddings_until(
            crate::EmbeddingReconcileScope::MissingOnly,
            Some(100),
            std::future::pending(),
            None,
            &crate::storage_ports::ReconcileCursor::default(),
            &crate::storage_ports::UnsettledBackends::default(),
        )
        .await
        .expect("reconcile_embeddings_until");
    assert_eq!(
        outcome,
        ReconcileUntilOutcome::Unsettled(EmbeddingReconcileOutcome::default())
    );
}

/// Replays `Proxiima.Embeddings.catchUpOwed` through the drain's catch-up of
/// one Owner that owes one: the writes it read are cleared only once the
/// route names no space or the reconcile queued everything, and a write
/// recorded since keeps the Owner owed
/// (`Proxiima.Embeddings.a_write_recorded_since_keeps_the_catch_up`).
#[tokio::test]
async fn the_catch_up_clears_only_what_it_covered() {
    use std::sync::Arc;

    use crate::embedding::{BoundEmbeddingClient, EmbeddingRoute};
    use crate::test_fixtures::ConstantEmbedding;

    let client =
        BoundEmbeddingClient::bind(Arc::new(ConstantEmbedding::zero("model-x"))).expect("bind");
    let at = |revision| EmbeddingRoute::current(client.clone()).with_revision(revision);
    let owner = crate::OwnerId::from(crate::UserId::new(uuid::Uuid::now_v7()));
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/ledger_vectors.json"))
            .expect("parse ledger vectors");
    for row in vectors["Proxiima.Embeddings.catchUpOwed"]
        .as_array()
        .expect("catchUpOwed vectors")
    {
        let limit = crate::EMBEDDING_RECONCILE_DEFAULT_LIMIT.unsigned_abs();
        let (route, scanned, floor) = match row["in"][0].as_str().expect("catch-up pass") {
            "namesNothing" => (EmbeddingRoute::none(), 0, None),
            "queuedAll" => (at(2), limit - 1, None),
            "moreLeft" => (at(2), limit, None),
            "routeMoved" => (at(2), 0, Some(3)),
            unknown => panic!("unknown CatchUpPass vector: {unknown}"),
        };
        let store = Arc::new(MoveStore {
            floor: std::sync::Mutex::new(floor),
            scanned,
            owed: std::sync::Mutex::new(vec![(owner, uuid::Uuid::now_v7())]),
            recorded_since: row["in"][1].as_bool().expect("recordedSince"),
            ..MoveStore::default()
        });
        let engine = move_engine(&store, route);
        let mut running = std::pin::pin!(std::future::pending::<()>());
        let stop = super::DrainStop::new(running.as_mut());
        engine.catch_up_owed_owners(&stop).await.expect("catch up");
        let owed = !store.owed.lock().expect("catch-up lock").is_empty();
        assert_eq!(row["out"], owed, "{row}");
    }
}

/// An Owner whose open writes keep the drain's first catch-up of it out is
/// reached again within the next traversal, while a page of catch-ups is
/// recorded after every pass: a traversal is bounded by the newest catch-up
/// stored when it began, so those fall past it, and it wraps on its first
/// short page.
#[tokio::test]
async fn a_catch_up_skipped_once_is_reached_within_the_next_traversal() {
    use std::sync::Arc;

    use crate::embedding::{BoundEmbeddingClient, EmbeddingRoute};
    use crate::test_fixtures::ConstantEmbedding;

    const PAGE: usize = 256;
    let client =
        BoundEmbeddingClient::bind(Arc::new(ConstantEmbedding::zero("model-x"))).expect("bind");
    let owner = |n: u128| crate::OwnerId::from(crate::UserId::new(uuid::Uuid::from_u128(n)));
    let skipped = owner(1);
    let mut next = 2_u128;
    let mut record = |owed: &mut Vec<(crate::OwnerId, uuid::Uuid)>, writes: usize| {
        for _ in 0..writes {
            owed.push((owner(next), uuid::Uuid::now_v7()));
            next += 1;
        }
    };
    let mut owed = vec![(skipped, uuid::Uuid::now_v7())];
    record(&mut owed, 2 * PAGE);
    let store = Arc::new(MoveStore {
        owed: std::sync::Mutex::new(owed),
        busy: std::sync::Mutex::new(std::iter::once(skipped).collect()),
        ..MoveStore::default()
    });
    let engine = move_engine(&store, EmbeddingRoute::current(client).with_revision(2));
    let mut running = std::pin::pin!(std::future::pending::<()>());
    let stop = super::DrainStop::new(running.as_mut());
    let still_owed = |owner| {
        store
            .owed
            .lock()
            .expect("catch-up lock")
            .iter()
            .any(|(owed, _)| *owed == owner)
    };

    // The first traversal reads 2 * PAGE + 1 catch-ups in three pages, the
    // next one reaches the skipped Owner on its first page.
    for pass in 1..=4 {
        engine.catch_up_owed_owners(&stop).await.expect("catch up");
        assert_eq!(still_owed(skipped), pass < 4, "pass {pass}");
        record(&mut store.owed.lock().expect("catch-up lock"), PAGE);
    }
}

/// Replays `Proxiima.Embeddings.storedWithoutRoute`: a route that names no
/// space and carries no revision, as a gateway answers while its provider is
/// off, admits an ingest without embedding work whatever the Owner's minimum,
/// while a revisioned route below the minimum still refuses it.
#[tokio::test]
async fn a_write_through_a_route_that_names_nothing_is_stored_without_jobs() {
    use std::sync::Arc;

    use crate::embedding::{BoundEmbeddingClient, EmbeddingRoute};
    use crate::test_fixtures::ConstantEmbedding;

    let client =
        BoundEmbeddingClient::bind(Arc::new(ConstantEmbedding::zero("model-x"))).expect("bind");
    let owner = crate::OwnerId::from(crate::UserId::new(uuid::Uuid::now_v7()));
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/ledger_vectors.json"))
            .expect("parse ledger vectors");
    for row in vectors["Proxiima.Embeddings.storedWithoutRoute"]
        .as_array()
        .expect("storedWithoutRoute vectors")
    {
        let route = match row["in"][0].as_str().expect("write route") {
            "namesNothing" => EmbeddingRoute::none(),
            "meetsMinimum" => EmbeddingRoute::current(client.clone()).with_revision(5),
            "lagsMinimum" => EmbeddingRoute::current(client.clone()).with_revision(4),
            unknown => panic!("unknown WriteRoute vector: {unknown}"),
        };
        let store = Arc::new(MoveStore::default());
        *store.floor.lock().expect("floor lock") = Some(5);
        let engine = move_engine(&store, route);
        let actual = match engine.ingest_route_in(&owner, None).await {
            Ok((spaces, _guard)) if spaces.is_unrouted() => "storedWithoutJobs",
            Ok((spaces, _guard)) if !spaces.is_empty() => "storedWithJobs",
            Ok((spaces, _guard)) => panic!("a routed write with no space: {spaces:?}"),
            Err(_) => "refused",
        };
        assert_eq!(row["out"], actual, "{row}");
    }

    // With no minimum read, as when a fence commits after the read and
    // before the write's transaction, such a route is unrouted all the same.
    let store = Arc::new(MoveStore::default());
    let engine = move_engine(&store, EmbeddingRoute::none());
    let (spaces, _guard) = engine
        .ingest_route_in(&owner, None)
        .await
        .expect("a route that names nothing stores the memory");
    assert_eq!(spaces, crate::WriteSpaces::unrouted(owner));

    // A cached route below the minimum is looked up past the cache; an
    // authoritative answer that names nothing stores the memory too.
    let store = Arc::new(MoveStore::default());
    *store.floor.lock().expect("floor lock") = Some(5);
    let engine = crate::Engine::new_or_panic_for_tests(
        crate::SpiiceRegistry::new().try_freeze().expect("freeze"),
        crate::StoragePorts::rejecting_with_embedding_maintenance(store.clone()),
    )
    .with_embedding_router(Arc::new(LaggingRouter {
        cached: std::sync::Mutex::new(EmbeddingRoute::current(client.clone()).with_revision(4)),
        fresh: std::sync::Mutex::new(EmbeddingRoute::none()),
    }));
    let (spaces, _guard) = engine
        .ingest_route_in(&owner, None)
        .await
        .expect("an authoritative route that names nothing stores the memory");
    assert_eq!(spaces, crate::WriteSpaces::unrouted(owner));
    // Any other write through that route still refuses: it may drop vectors.
    assert!(engine.write_route(&owner).await.is_err());
}

/// One purge call deletes one batch and says whether another may delete
/// more, so cleanup never holds a host's other work for an Owner.
#[tokio::test]
async fn a_purge_deletes_one_batch_and_says_whether_more_is_left() {
    use std::sync::Arc;

    use crate::embedding::EmbeddingRoute;

    let owner = crate::OwnerId::from(crate::UserId::new(uuid::Uuid::now_v7()));
    for (vectors, more) in [(1_000, true), (999, false)] {
        let store = Arc::new(MoveStore {
            purged: crate::EmbeddingPurgeOutcome {
                vectors,
                heads: 1,
                jobs: 0,
            },
            ..MoveStore::default()
        });
        let engine = move_engine(&store, EmbeddingRoute::none().with_revision(2));
        let batch = engine
            .purge_embedding_spaces_at_revision(&owner, 2)
            .await
            .expect("purge")
            .done()
            .expect("the route is at 2");
        assert_eq!(batch.deleted.vectors, vectors);
        assert_eq!(batch.more, more, "{batch:?}");
        assert_eq!(store.calls(), 1, "one call, one batch");
    }
}
