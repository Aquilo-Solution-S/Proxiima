//! A reconcile sweep over more Owners than its route lookup concurrency, on a
//! platform pool smaller than that concurrency, which the host's router
//! shares.

use std::sync::Arc;
use std::time::{Duration, Instant};

use proxiima_core::embedding::{
    BoundEmbeddingClient, EmbeddingRoute, EmbeddingRouteError, EmbeddingRouter,
};
use proxiima_core::storage_ports::ReconcileUntilOutcome;
use proxiima_core::test_fixtures::ConstantEmbedding;
use proxiima_core::{EmbeddingReconcileScope, Engine, OwnerId, SpiiceRegistry, UserId};
use proxiima_pg_testkit::{db_url, drop_db};
use proxiima_storage_pg::test_fixtures::{TestNote, create_core_db};
use proxiima_storage_pg::{PgMigrationStorage, PgPlatformScope, PgPoolConfig, PgStorage, PgTuning};
use uuid::Uuid;

const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(2);

/// A host router that reads its routes from the store's own pool.
#[derive(Debug)]
struct PooledRouter {
    pool: sqlx::PgPool,
    route: EmbeddingRoute,
}

#[async_trait::async_trait]
impl EmbeddingRouter for PooledRouter {
    async fn route(&self, _owner: &OwnerId) -> Result<EmbeddingRoute, EmbeddingRouteError> {
        sqlx::query_scalar::<_, i32>("SELECT 1")
            .fetch_one(&self.pool)
            .await
            .map_err(|err| EmbeddingRouteError::new(err.to_string()))?;
        Ok(self.route.clone())
    }
}

/// The store over `db_name`, both of whose pools are five connections wide,
/// and its platform pool, which reconciles run on.
async fn store(db_name: &str) -> Result<(PgStorage, sqlx::PgPool), Box<dyn std::error::Error>> {
    let (runtime_url, platform_url) = proxiima_pg_testkit::split_role_urls(db_name).await?;
    let migration = PgMigrationStorage::connect_with_config(
        &platform_url,
        PgPoolConfig::default(),
        PgTuning::default(),
    )
    .await?;
    migration.run_migrations().await?;
    migration.initialize_store_number(1).await?;
    let pool_config = PgPoolConfig {
        max_connections: 5,
        acquire_timeout: ACQUIRE_TIMEOUT,
        ..PgPoolConfig::default()
    };
    let platform_pool = pool_config.connect_lazy(&platform_url)?;
    let scope = PgPlatformScope::new(platform_pool.clone(), &["proxiima_core"]).await?;
    let pg =
        PgStorage::connect_with_config(&runtime_url, pool_config, PgTuning::default(), scope, 1)
            .await?
            .with_admin_pool_for_tests(sqlx::PgPool::connect(&db_url(db_name)).await?);
    Ok((pg, platform_pool))
}

/// Every Owner's missing job is queued, well inside the pool's acquire
/// timeout: no route lookup keeps a connection the group reconcile waits for.
#[tokio::test]
async fn a_sweep_wider_than_the_pool_queues_every_owner_without_a_pool_timeout() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let (pg, platform_pool) = store(&db_name).await?;
        for _ in 0..24 {
            let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
            TestNote::new("Pooled", "a fact awaiting its embedding")
                .create(&pg, owner)
                .await?;
        }
        let client = BoundEmbeddingClient::bind(Arc::new(ConstantEmbedding::zero("pooled")))?;
        let engine = Engine::new_or_panic_for_tests(
            SpiiceRegistry::new().freeze_or_panic_for_tests(),
            Arc::new(pg.clone()).storage_ports(),
        )
        .with_embedding_router(Arc::new(PooledRouter {
            pool: platform_pool,
            route: EmbeddingRoute::current(client),
        }));

        let started = Instant::now();
        let outcome = engine
            .reconcile_embeddings_until(
                EmbeddingReconcileScope::MissingOnly,
                Some(100),
                std::future::pending(),
                None,
                &proxiima_core::storage_ports::ReconcileCursor::default(),
                &proxiima_core::storage_ports::UnsettledBackends::default(),
            )
            .await?;
        let elapsed = started.elapsed();

        let ReconcileUntilOutcome::Settled(outcome) = outcome else {
            panic!("the sweep settles: {outcome:?}");
        };
        assert_eq!(outcome.enqueued, 24, "{outcome:?}");
        assert!(
            elapsed < ACQUIRE_TIMEOUT,
            "the sweep waited for a pool timeout: {elapsed:?}"
        );
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("pool contention sweep failed");
}
