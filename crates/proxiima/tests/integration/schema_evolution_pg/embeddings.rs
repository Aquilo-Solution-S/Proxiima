use super::*;

use proxiima::spiice::SpiiceBundle;
use proxiima_core::Role;
use proxiima_core::payload::SearchProjectionColumnKind;
use proxiima_core::spiice::{BandComparability, ProjectionSpec, RankSource};
use proxiima_core::spiice::{EmbedUnit, EmbeddingRecipe, SLOT_DEFAULT};
use proxiima_core::spiice::{
    LanguagePolicy, RecallSearch, SubstringArm, WEIGHT_UNIFORM, WeightedField,
};
use sqlx::migrate::{Migration, MigrationType, Migrator};
use std::borrow::Cow;

const EMBEDDED_PROJECTION: ProjectionSpec = ProjectionSpec {
    table: "evolution_test.projection",
    index: "evolution_test_projection_owner_tsv_gin",
    overfetch_k: 1000,
    band_comparability: BandComparability::CoreBands,
    rank_source: RankSource::Projection,
};
const EMBEDDED_ANCHOR: i64 = ANCHOR + 1;

static V2_EMBEDDED: SchemaContract = SchemaContract {
    id: SchemaRef::new(SPIICE, "fact", 2),
    kind: PayloadKind::Fact,
    sidecar_table: Some(TABLE_V2),
    search: SearchProjectionDecl::Projected {
        fields: &[WeightedField {
            column: "text",
            kind: SearchProjectionColumnKind::Text,
            weight: WEIGHT_UNIFORM,
        }],
        tag_column: None,
        language: LanguagePolicy::Pinned("simple"),
        bands: &[
            proxiima_core::spiice0::BAND_EXACT,
            proxiima_core::spiice0::BAND_RESCUE,
            proxiima_core::spiice0::BAND_SUBSTRING,
        ],
        substring: SubstringArm::MemoryFirstNestedLoop,
        recall: RecallSearch::Searched,
    },
    embedding: EmbeddingRecipe::Units(&[EmbedUnit::stored("text", SLOT_DEFAULT)]),
    transfer: TransferRule::StaysOnKey,
    provenance: Provenance::None,
    surfaces: &[FACT_V2_SURFACE],
    natural_key_columns: proxiima_core::NaturalKeyDeclaration::EMPTY,
};

static EVOLUTION_EMBEDDED: SchemaEvolution = SchemaEvolution::new(
    "fact-v1-to-v2-embedded",
    &[V1],
    &[V2_EMBEDDED],
    EMBEDDED_ANCHOR,
    &[],
    "change fact representation with embeddings",
    "redeploy the v2 consumer",
);
static CONTRACT_V2_EMBEDDED: SpiiceContract = SpiiceContract {
    spiice_id: SPIICE,
    ordinal: 42,
    schemas: &[V2_EMBEDDED],
    evolutions: &[EVOLUTION_EMBEDDED],
    retired_facts: &[],
    state_surfaces: &[],
    scopes: &[],
    kernel_surfaces: &[],
    tools: &[],
    resources: &[],
    projection: ProjectionDecl::Table(EMBEDDED_PROJECTION),
    bespoke_erase_legs: &[],
    bespoke_transfer_legs: &[],
};

struct AppV2Embedded;

impl SpiiceBundle for AppV2Embedded {
    fn register(r: &mut SpiiceRegistry) -> Result<(), SpiiceRegistryError> {
        r.try_add_spiice(SpiiceDescriptor {
            spiice_id: SPIICE.into(),
            display_name: SPIICE.into(),
            package_version: "0".into(),
            author: None,
            provenance: SpiiceProvenance::Builtin,
        })?;
        r.try_add_fact_schema::<FactV2>()?;
        r.try_add_contract(&CONTRACT_V2_EMBEDDED)
    }

    fn register_pg_sidecars(r: &mut PgSidecarRegistry) {
        r.add_fact::<FactV2>();
    }

    fn migrators() -> Vec<NamedMigrator> {
        vec![NamedMigrator::new(SPIICE, embedded_migrator())]
    }
}

fn embedded_migrator() -> Migrator {
    let mut migrations = migrator(embedded_transform);
    let projection = proxiima::spiice::projection_artifacts(&CONTRACT_V2_EMBEDDED)
        .unwrap()
        .unwrap();
    migrations.migrations.to_mut().push(Migration::new(
        EMBEDDED_ANCHOR,
        Cow::Borrowed("evolution test projection"),
        MigrationType::Simple,
        projection.render().into_sql_str(),
        false,
    ));
    migrations
}

fn embedded_transform(
    input: &proxiima::spiice::MigrationInput,
    plan: &mut proxiima::spiice::MigrationPlan,
) -> Result<(), proxiima_core::StorageError> {
    for source in input.memories() {
        if let Some(old) = source.payload::<FactV1>() {
            let target = plan.fact(
                source,
                FactV2 {
                    task_id: old.task_id,
                    ended_at: old.ended_at,
                    text: old.text.clone(),
                },
                MigrationPlacement::RETAIN,
                source.pins(),
            )?;
            plan.map_memory(source, target, &[])?;
        }
    }
    Ok(())
}

fn embedded_sidecars() -> PgSidecarRegistry {
    let mut sidecars = PgSidecarRegistry::new();
    register_core_pg_sidecars(&mut sidecars);
    sidecars.add_fact::<FactV2>();
    let mut schemas = PgMigrationSchemas::new();
    schemas.add_fact::<FactV1>();
    schemas.add_fact::<FactV2>();
    sidecars.add_evolution(PgSchemaEvolution::new(
        &EVOLUTION_EMBEDDED,
        schemas,
        embedded_transform,
    ));
    sidecars
}

async fn seed_derived_rows(
    pool: &sqlx::PgPool,
    owner: OwnerId,
    memory_id: Uuid,
    status: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    proxiima_storage_pg::test_fixtures::create_embedding_of(
        pool,
        owner,
        proxiima_core::MemoryId::new(memory_id),
        "test-embed",
        vec![vec![0.0; 1024]],
    )
    .await?;
    let claim = Uuid::now_v7();
    // Raw INSERT on purpose: a job in a named status, including one claimed mid-flight.
    sqlx::query(
        "INSERT INTO proxiima_core.embedding_jobs
         (entity_id, model_id, dim, owner_id, status, claimed_at, claim_token)
         VALUES ($1, 'test-embed', 1024, $2, $3::proxiima_core.embedding_job_status,
                 CASE WHEN $3 = 'processing' THEN now() END, CASE WHEN $3 = 'processing' THEN $4 END)",
    )
    .bind(memory_id)
    .bind(owner.into_inner())
    .bind(status)
    .bind(claim)
    .execute(pool)
    .await?;
    Ok(())
}

async fn migrate_embedded(seeded: &SeededFacts) -> Result<(), Box<dyn std::error::Error>> {
    let pg = PgMigrationStorage::connect_with_config(
        seeded.db.platform_url(),
        PgPoolConfig::default(),
        PgTuning::default(),
    )
    .await?;
    let mut registry = SpiiceRegistry::new();
    AppV2Embedded::register(&mut registry)?;
    let registry = registry.try_freeze()?;
    let sidecars = embedded_sidecars().freeze_against(&registry)?;
    proxiima::run_core_and_spiice_migrations(&pg, AppV2Embedded::migrators(), &sidecars).await?;
    Ok(())
}

#[tokio::test]
async fn embedded_migration_invalidates_sources_and_requeues_each_space_once() {
    let seeded = seed_v1_facts(vec![FactV1 {
        task_id: Uuid::now_v7(),
        ended_at: 11,
        text: "embedding source".into(),
    }])
    .await;
    let admin = sqlx::PgPool::connect(&seeded.db.admin_url()).await.unwrap();
    seed_derived_rows(&admin, seeded.owner, seeded.ids[0], "processing")
        .await
        .unwrap();
    migrate_embedded(&seeded).await.unwrap();
    let target: Uuid = sqlx::query_scalar("SELECT t FROM proxiima_core.memory WHERE schema_id=$1")
        .bind(TARGET_ID)
        .fetch_one(&admin)
        .await
        .unwrap();
    let source_counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT
           (SELECT count(*) FROM proxiima_core.embeddings WHERE entity_id=$1),
           (SELECT count(*) FROM proxiima_core.embedding_heads WHERE entity_id=$1),
           (SELECT count(*) FROM proxiima_core.embedding_jobs WHERE entity_id=$1)",
    )
    .bind(seeded.ids[0])
    .fetch_one(&admin)
    .await
    .unwrap();
    assert_eq!(source_counts, (0, 0, 1));
    let target_jobs: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM proxiima_core.embedding_jobs WHERE entity_id=$1 AND model_id='test-embed'",
    )
    .bind(target)
    .fetch_one(&admin)
    .await
    .unwrap();
    assert_eq!(target_jobs, 1);
    let target_projection: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM evolution_test.projection WHERE memory_id=$1 AND schema_id=$2",
    )
    .bind(target)
    .bind(TARGET_ID)
    .fetch_one(&admin)
    .await
    .unwrap();
    assert_eq!(target_projection, 1, "live migrated target is projected");
    let status: String = sqlx::query_scalar(
        "SELECT status::text FROM proxiima_core.embedding_jobs
         WHERE entity_id=$1 AND model_id='test-embed'",
    )
    .bind(target)
    .fetch_one(&admin)
    .await
    .unwrap();
    assert_eq!(status, "pending");
}

#[tokio::test]
async fn forgotten_embedded_target_is_not_requeued() {
    let seeded = seed_v1_facts(vec![FactV1 {
        task_id: Uuid::now_v7(),
        ended_at: 12,
        text: "forgotten embedding".into(),
    }])
    .await;
    let admin = sqlx::PgPool::connect(&seeded.db.admin_url()).await.unwrap();
    sqlx::query("UPDATE proxiima_core.memory SET forgotten_at=now() WHERE t=$1")
        .bind(seeded.ids[0])
        .execute(&admin)
        .await
        .unwrap();
    seed_derived_rows(&admin, seeded.owner, seeded.ids[0], "pending")
        .await
        .unwrap();
    migrate_embedded(&seeded).await.unwrap();
    let target: Uuid = sqlx::query_scalar("SELECT t FROM proxiima_core.memory WHERE schema_id=$1")
        .bind(TARGET_ID)
        .fetch_one(&admin)
        .await
        .unwrap();
    let target_forgotten: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM proxiima_core.memory WHERE t=$1 AND forgotten_at IS NOT NULL",
    )
    .bind(target)
    .fetch_one(&admin)
    .await
    .unwrap();
    assert_eq!(target_forgotten, 1);
    let target_projection: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM evolution_test.projection WHERE memory_id=$1 AND schema_id=$2",
    )
    .bind(target)
    .bind(TARGET_ID)
    .fetch_one(&admin)
    .await
    .unwrap();
    assert_eq!(
        target_projection, 0,
        "forgotten migrated target has no projection"
    );
    let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM proxiima_core.embedding_jobs")
        .fetch_one(&admin)
        .await
        .unwrap();
    assert_eq!(jobs, 0);
}

#[tokio::test]
async fn never_target_is_not_requeued_after_source_invalidation() {
    let seeded = seed_v1_facts(vec![FactV1 {
        task_id: Uuid::now_v7(),
        ended_at: 13,
        text: "never embedding".into(),
    }])
    .await;
    let admin = sqlx::PgPool::connect(&seeded.db.admin_url()).await.unwrap();
    seed_derived_rows(&admin, seeded.owner, seeded.ids[0], "processing")
        .await
        .unwrap();
    let pg = PgMigrationStorage::connect_with_config(
        seeded.db.platform_url(),
        PgPoolConfig::default(),
        PgTuning::default(),
    )
    .await
    .unwrap();
    let mut registry = SpiiceRegistry::new();
    AppV2::register(&mut registry).unwrap();
    let registry = registry.try_freeze().unwrap();
    let sidecars = sidecars_v2().freeze_against(&registry).unwrap();
    proxiima::run_core_and_spiice_migrations(&pg, AppV2::migrators(), &sidecars)
        .await
        .unwrap();
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT
           (SELECT count(*) FROM proxiima_core.embeddings WHERE entity_id=$1),
           (SELECT count(*) FROM proxiima_core.embedding_heads WHERE entity_id=$1),
           (SELECT count(*) FROM proxiima_core.embedding_jobs WHERE entity_id=$1)",
    )
    .bind(seeded.ids[0])
    .fetch_one(&admin)
    .await
    .unwrap();
    assert_eq!(counts, (0, 0, 0));
}

type PurgeTask = tokio::task::JoinHandle<
    Result<proxiima_core::EmbeddingPurgeBatch, proxiima_core::StorageError>,
>;

/// A transfer from the seeded Owner, between its owner fences and its write
/// to `memory`, and a purge of the Owner through a route naming no space,
/// holding the Owner's route revision lock while it waits on the transfer.
async fn purge_behind_transfer(
    seeded: &SeededFacts,
    admin: &sqlx::PgPool,
) -> (sqlx::Transaction<'static, sqlx::Postgres>, PurgeTask) {
    let mut registry = SpiiceRegistry::new();
    register_v1(&mut registry).unwrap();
    let registry = registry.try_freeze().unwrap();
    let old = storage(
        seeded.db.runtime_url(),
        seeded.db.platform_url(),
        &registry,
        sidecars_v1(),
    )
    .await;
    // The route names no space, so every space the Owner has is retired.
    let engine = evolution_engine(registry, old).with_embedding_router(Arc::new(
        proxiima_core::test_fixtures::TestEmbeddingRouter::default(),
    ));
    let mut transfer = admin.begin().await.unwrap();
    sqlx::query("SELECT proxiima_core.lock_owner_fences($1, true)")
        .bind(vec![seeded.owner.into_inner(), Uuid::now_v7()])
        .execute(&mut *transfer)
        .await
        .unwrap();
    let owner = seeded.owner;
    let purge = tokio::spawn(async move { engine.purge_embedding_spaces(&owner).await });
    proxiima_storage_pg::test_fixtures::wait_for_lock_waiters(admin, 1).await;
    (transfer, purge)
}

/// Owner's embeddings, heads and jobs in `test-embed`, which the purge retires.
async fn retired_rows(admin: &sqlx::PgPool, owner: OwnerId) -> (i64, i64, i64) {
    sqlx::query_as(
        "SELECT
           (SELECT count(*) FROM proxiima_core.embeddings
             WHERE owner_id=$1 AND model_id='test-embed'),
           (SELECT count(*) FROM proxiima_core.embedding_heads
             WHERE owner_id=$1 AND model_id='test-embed'),
           (SELECT count(*) FROM proxiima_core.embedding_jobs
             WHERE owner_id=$1 AND model_id='test-embed')",
    )
    .bind(owner.into_inner())
    .fetch_one(admin)
    .await
    .unwrap()
}

/// Wait until a backend waits on the schema evolution lock with `key`, which
/// an evolution takes exclusively for each source schema before it tries its
/// source Owners' route revision locks.
async fn wait_for_evolution_lock_waiter(admin: &sqlx::PgPool, key: i64) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM pg_locks l
                  WHERE l.locktype = 'advisory'
                    AND l.objsubid = 1
                    AND NOT l.granted
                    AND l.database = (SELECT oid FROM pg_database
                                       WHERE datname = current_database())
                    AND l.classid::bigint = (($1::bigint >> 32) & x'ffffffff'::bigint)
                    AND l.objid::bigint = ($1::bigint & x'ffffffff'::bigint))",
        )
        .bind(key)
        .fetch_one(admin)
        .await
        .unwrap();
        if waiting {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected a waiter on the schema evolution lock"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// A schema evolution reads a source's embedding spaces under the Owner's
/// route revision lock, taken without waiting. Below, a transfer from the
/// source Owner holds both owner fences, a purge of the Owner holds its route
/// lock and waits on the transfer's fence, and the evolution arrives. Waiting
/// on the purge while it holds the table locks, the evolution would leave the
/// transfer's write to `memory` waiting on it, a deadlock. Refused instead,
/// the runner rolls the whole transaction back, the transfer and the purge
/// finish, and the next run queues nothing in the space the purge retired.
#[tokio::test]
async fn an_evolution_never_waits_on_a_purge_that_waits_on_a_transfer() {
    let seeded = seed_v1_facts(vec![FactV1 {
        task_id: Uuid::now_v7(),
        ended_at: 14,
        text: "retired embedding".into(),
    }])
    .await;
    let admin = sqlx::PgPool::connect(&seeded.db.admin_url()).await.unwrap();
    seed_derived_rows(&admin, seeded.owner, seeded.ids[0], "pending")
        .await
        .unwrap();
    let (mut transfer, purge) = purge_behind_transfer(&seeded, &admin).await;
    let owner = seeded.owner;

    let mut migration = std::pin::pin!(migrate_embedded(&seeded));
    let waits = tokio::select! {
        refused = &mut migration => {
            let error = refused.expect_err("the purge holds the source Owner's route lock");
            assert!(
                matches!(
                    error.downcast_ref::<proxiima::MigrationError>(),
                    Some(proxiima::MigrationError::SchemaEvolution(
                        proxiima_core::StorageError::Retryable(_)
                    ))
                ),
                "{error}"
            );
            false
        }
        () = proxiima_storage_pg::test_fixtures::wait_for_route_lock_waiter(&admin, owner) => true,
    };
    let write = "LOCK TABLE proxiima_core.memory IN ROW EXCLUSIVE MODE";
    if waits {
        // The evolution waits on the purge while it holds the table locks.
        // Keep every session moving, so PostgreSQL breaks the cycle and the
        // test reports it instead of hanging.
        let transfer_side = async {
            let written = sqlx::query(write).execute(&mut *transfer).await;
            transfer.rollback().await.unwrap();
            written
        };
        let (written, migrated) = tokio::join!(transfer_side, &mut migration);
        let purged = purge.await.unwrap();
        panic!(
            "the evolution waited on a purge that waits on a transfer: \
             transfer {written:?}, evolution {migrated:?}, purge {purged:?}"
        );
    }
    sqlx::query(write)
        .execute(&mut *transfer)
        .await
        .expect("the transfer's write never waits on the evolution");
    transfer.commit().await.unwrap();
    purge
        .await
        .unwrap()
        .expect("the purge finishes once the transfer commits");
    migrate_embedded(&seeded).await.unwrap();

    assert_eq!(
        retired_rows(&admin, seeded.owner).await,
        (0, 0, 0),
        "nothing is queued in the retired space"
    );
    let migrated: i64 =
        sqlx::query_scalar("SELECT count(*) FROM proxiima_core.memory WHERE schema_id=$1")
            .bind(TARGET_ID)
            .fetch_one(&admin)
            .await
            .unwrap();
    assert_eq!(migrated, 1, "the next run migrates the source");
}

/// The migration invocation that met the purge's route lock retries on its
/// own: a probe holds the source schema's evolution lock shared, so each
/// attempt queues on it before it tries the route lock. The probe's release
/// grants the first attempt, and the probe's renewed request, in the same
/// statement, is granted only once that attempt rolled back. The transfer
/// and the purge then finish while the invocation backs off, and its next
/// attempt, released by the probe, migrates the source and commits.
#[tokio::test]
async fn an_evolution_retries_and_commits_once_the_purge_finishes() {
    let seeded = seed_v1_facts(vec![FactV1 {
        task_id: Uuid::now_v7(),
        ended_at: 16,
        text: "retried evolution".into(),
    }])
    .await;
    let admin = sqlx::PgPool::connect(&seeded.db.admin_url()).await.unwrap();
    seed_derived_rows(&admin, seeded.owner, seeded.ids[0], "pending")
        .await
        .unwrap();
    let key: i64 = sqlx::query_scalar("SELECT proxiima_core.schema_evolution_lock_key($1)")
        .bind(V1.id.render())
        .fetch_one(&admin)
        .await
        .unwrap();
    let mut probe = admin.acquire().await.unwrap();
    sqlx::query("SELECT pg_advisory_lock_shared($1)")
        .bind(key)
        .execute(&mut *probe)
        .await
        .unwrap();
    let (transfer, purge) = purge_behind_transfer(&seeded, &admin).await;

    let migration = migrate_embedded(&seeded);
    let drive = async {
        wait_for_evolution_lock_waiter(&admin, key).await;
        // One statement: the release in the subquery grants the first
        // attempt the lock before the renewed request queues behind it.
        let _: String = sqlx::query_scalar(
            "SELECT pg_advisory_lock_shared($1)::text
               FROM (SELECT pg_advisory_unlock_shared($1) AS released OFFSET 0) r
              WHERE r.released",
        )
        .bind(key)
        .fetch_one(&mut *probe)
        .await
        .unwrap();
        // The first attempt rolled back: the purge still holds the route lock.
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM proxiima_core.memory WHERE schema_id=$1"
            )
            .bind(TARGET_ID)
            .fetch_one(&admin)
            .await
            .unwrap(),
            0
        );
        transfer.commit().await.unwrap();
        purge
            .await
            .unwrap()
            .expect("the purge finishes once the transfer commits");
        // The same invocation's next attempt queues on the probe.
        wait_for_evolution_lock_waiter(&admin, key).await;
        sqlx::query("SELECT pg_advisory_unlock_shared($1)")
            .bind(key)
            .execute(&mut *probe)
            .await
            .unwrap();
    };
    let (migrated, ()) = tokio::join!(migration, drive);
    migrated.expect("the retried invocation migrates the source");

    let migrated: i64 =
        sqlx::query_scalar("SELECT count(*) FROM proxiima_core.memory WHERE schema_id=$1")
            .bind(TARGET_ID)
            .fetch_one(&admin)
            .await
            .unwrap();
    assert_eq!(migrated, 1);
    assert_eq!(
        retired_rows(&admin, seeded.owner).await,
        (0, 0, 0),
        "nothing is queued in the retired space"
    );
}

/// The route the seeded Owner's spaces are purged through, and what follows.
#[derive(Clone, Copy)]
enum PurgeRoute {
    /// The route names `test-embed`: the purge keeps it.
    Routed,
    /// The route names no space: the purge retires `test-embed`.
    Retired,
    /// The purge retires `test-embed`, then a route naming it again is
    /// published at revision 1 and the Owner's writes are fenced at it.
    RolledBack,
    /// A route at revision 2 moves the Owner to `other-embed` and the purge
    /// retires `test-embed`; a route at revision 3 moves it back, and a
    /// reconcile at revision 3 writes before any fence.
    MovedBackUnfenced,
    /// The purge retires `test-embed` through an unrevisioned route; an
    /// unrevisioned route names it again, and a reconcile writes through it.
    RoutedAgainUnrevisioned,
}

/// A client of `model_id`'s 1024-wide space that embeds every input as zeros.
fn constant_client(model_id: &str) -> proxiima_core::embedding::BoundEmbeddingClient {
    proxiima_core::embedding::BoundEmbeddingClient::bind(Arc::new(
        proxiima_core::test_fixtures::ConstantEmbedding::zero(model_id),
    ))
    .unwrap()
}

/// What follows the purge of `owner`'s spaces through `route`.
async fn route_after_purge(
    route: PurgeRoute,
    router: &proxiima_core::test_fixtures::TestEmbeddingRouter,
    engine: &proxiima_core::Engine,
    owner: OwnerId,
) {
    let (client, other) = (
        || constant_client("test-embed"),
        || constant_client("other-embed"),
    );
    match route {
        PurgeRoute::RolledBack => {
            router.set_route(
                owner,
                proxiima_core::embedding::EmbeddingRoute::current(client()).with_revision(1),
            );
            engine
                .fence_embedding_writes_at_revision(&owner, 1)
                .await
                .unwrap()
                .done()
                .expect("the route is at the revision the test names");
        }
        PurgeRoute::MovedBackUnfenced => {
            router.set_route(
                owner,
                proxiima_core::embedding::EmbeddingRoute::moving(Some(other()), client())
                    .unwrap()
                    .with_revision(3),
            );
            engine
                .reconcile_embeddings_for_owner_at_revision(
                    &owner,
                    proxiima_core::EmbeddingReconcileScope::MissingOnly,
                    None,
                    3,
                )
                .await
                .unwrap()
                .done()
                .expect("the route is at the revision the test names");
        }
        PurgeRoute::RoutedAgainUnrevisioned => {
            router.set_default(client());
            engine
                .reconcile_embeddings_for_owner(
                    &owner,
                    proxiima_core::EmbeddingReconcileScope::MissingOnly,
                    None,
                )
                .await
                .unwrap();
        }
        PurgeRoute::Routed | PurgeRoute::Retired => {}
    }
}

/// Purge the seeded Owner's spaces through `route`, with the source's claim
/// in `test-embed` still `processing`, then evolve the source: the spaces
/// its successor is queued in.
async fn successor_spaces_after_purge(route: PurgeRoute) -> Vec<String> {
    let seeded = seed_v1_facts(vec![FactV1 {
        task_id: Uuid::now_v7(),
        ended_at: 15,
        text: "claimed embedding".into(),
    }])
    .await;
    let admin = sqlx::PgPool::connect(&seeded.db.admin_url()).await.unwrap();
    seed_derived_rows(&admin, seeded.owner, seeded.ids[0], "processing")
        .await
        .unwrap();
    let mut registry = SpiiceRegistry::new();
    register_v1(&mut registry).unwrap();
    let registry = registry.try_freeze().unwrap();
    let old = storage(
        seeded.db.runtime_url(),
        seeded.db.platform_url(),
        &registry,
        sidecars_v1(),
    )
    .await;
    let (client, other) = (
        || constant_client("test-embed"),
        || constant_client("other-embed"),
    );
    let router = Arc::new(proxiima_core::test_fixtures::TestEmbeddingRouter::default());
    let engine = evolution_engine(registry, old).with_embedding_router(router.clone());
    match route {
        PurgeRoute::Routed => {
            router.set_default(client());
            engine.purge_embedding_spaces(&seeded.owner).await.unwrap();
        }
        PurgeRoute::MovedBackUnfenced => {
            router.set_route(
                seeded.owner,
                proxiima_core::embedding::EmbeddingRoute::current(other()).with_revision(2),
            );
            engine
                .purge_embedding_spaces_at_revision(&seeded.owner, 2)
                .await
                .unwrap()
                .done()
                .expect("the route is at the revision the test names");
        }
        PurgeRoute::Retired | PurgeRoute::RolledBack | PurgeRoute::RoutedAgainUnrevisioned => {
            engine.purge_embedding_spaces(&seeded.owner).await.unwrap();
        }
    }
    let kept: Vec<String> = sqlx::query_scalar(
        "SELECT status::text FROM proxiima_core.embedding_jobs WHERE entity_id=$1",
    )
    .bind(seeded.ids[0])
    .fetch_all(&admin)
    .await
    .unwrap();
    assert_eq!(kept, ["processing"], "the purge keeps the claim");
    route_after_purge(route, &router, &engine, seeded.owner).await;

    migrate_embedded(&seeded).await.unwrap();
    let target: Uuid = sqlx::query_scalar("SELECT t FROM proxiima_core.memory WHERE schema_id=$1")
        .bind(TARGET_ID)
        .fetch_one(&admin)
        .await
        .unwrap();
    sqlx::query_scalar(
        "SELECT model_id FROM proxiima_core.embedding_jobs WHERE entity_id=$1 ORDER BY model_id",
    )
    .bind(target)
    .fetch_all(&admin)
    .await
    .unwrap()
}

/// A claim the purge kept settles in the space the purge retired; the
/// evolution of its memory queues the successor in no retired space.
#[tokio::test]
async fn a_kept_claim_in_a_retired_space_queues_no_successor_there() {
    assert_eq!(
        successor_spaces_after_purge(PurgeRoute::Retired).await,
        Vec::<String>::new()
    );
}

/// A claim in a space the route still names queues the successor there.
#[tokio::test]
async fn a_claim_in_a_routed_space_queues_its_successor_there() {
    assert_eq!(
        successor_spaces_after_purge(PurgeRoute::Routed).await,
        ["test-embed"]
    );
}

/// A space a purge retired and a fenced route names again is routed: the
/// evolution queues the successor there.
#[tokio::test]
async fn a_claim_in_a_space_routed_again_queues_its_successor_there() {
    assert_eq!(
        successor_spaces_after_purge(PurgeRoute::RolledBack).await,
        ["test-embed"]
    );
}

/// A route moved back to a space a purge retired is routed again by the
/// first write admitted at its revision, a reconcile here, before any fence:
/// the evolution queues the successor there.
#[tokio::test]
async fn a_claim_in_a_space_moved_back_before_a_fence_queues_its_successor_there() {
    assert_eq!(
        successor_spaces_after_purge(PurgeRoute::MovedBackUnfenced).await,
        ["test-embed"]
    );
}

/// A space a purge through an unrevisioned route retired is routed again by
/// a write through an unrevisioned route naming it: the evolution queues
/// the successor there.
#[tokio::test]
async fn a_claim_in_a_space_routed_again_without_revisions_queues_its_successor_there() {
    assert_eq!(
        successor_spaces_after_purge(PurgeRoute::RoutedAgainUnrevisioned).await,
        ["test-embed"]
    );
}

/// A purge batch whose limit leaves a head in a space outside its route,
/// with no job left there, retires the space: an evolution before the next
/// batch queues the head's successor in no such space.
#[tokio::test]
async fn an_evolution_between_purge_batches_queues_nothing_where_a_head_is_left() {
    let seeded = seed_v1_facts(vec![
        FactV1 {
            task_id: Uuid::now_v7(),
            ended_at: 17,
            text: "purged in the first batch".into(),
        },
        FactV1 {
            task_id: Uuid::now_v7(),
            ended_at: 18,
            text: "left for the next batch".into(),
        },
    ])
    .await;
    let admin = sqlx::PgPool::connect(&seeded.db.admin_url()).await.unwrap();
    for id in &seeded.ids {
        proxiima_storage_pg::test_fixtures::create_embedding_of(
            &admin,
            seeded.owner,
            proxiima_core::MemoryId::new(*id),
            "test-embed",
            vec![vec![0.0; 1024]],
        )
        .await
        .unwrap();
    }
    let mut registry = SpiiceRegistry::new();
    register_v1(&mut registry).unwrap();
    let registry = registry.try_freeze().unwrap();
    let old = storage(
        seeded.db.runtime_url(),
        seeded.db.platform_url(),
        &registry,
        sidecars_v1(),
    )
    .await;
    let batch =
        proxiima_storage_pg::test_fixtures::purge_embedding_batch(&old, seeded.owner, &[], 1, None)
            .await
            .unwrap();
    assert_eq!((batch.jobs, batch.heads), (0, 1));

    migrate_embedded(&seeded).await.unwrap();
    assert_eq!(
        retired_rows(&admin, seeded.owner).await.2,
        0,
        "nothing is queued in the retired space"
    );
}

/// A migration transaction reads under READ COMMITTED whatever the
/// database's default isolation. Here the default is `REPEATABLE READ`, a
/// probe holds the source schema's evolution lock, so the evolution waits on
/// it after the transaction's first read, and a purge retires the space of
/// the source's `processing` claim and commits meanwhile. The evolution then
/// takes the route locks and reads the retirement: it queues the source's
/// successor in no retired space.
#[tokio::test]
async fn an_evolution_reads_a_purge_that_committed_after_its_first_read() {
    let seeded = seed_v1_facts(vec![FactV1 {
        task_id: Uuid::now_v7(),
        ended_at: 19,
        text: "claimed before the purge".into(),
    }])
    .await;
    let admin = sqlx::PgPool::connect(&seeded.db.admin_url()).await.unwrap();
    // Raw INSERT on purpose: a claim mid-flight and no head, so the purge
    // keeps the claim and changes no row the evolution then deletes.
    sqlx::query(
        "INSERT INTO proxiima_core.embedding_jobs
         (entity_id, model_id, dim, owner_id, status, claimed_at, claim_token)
         VALUES ($1, 'test-embed', 1024, $2, 'processing', now(), $3)",
    )
    .bind(seeded.ids[0])
    .bind(seeded.owner.into_inner())
    .bind(Uuid::now_v7())
    .execute(&admin)
    .await
    .unwrap();
    sqlx::query(
        "DO $$ BEGIN EXECUTE format(
             'ALTER DATABASE %I SET default_transaction_isolation = %L',
             current_database(), 'repeatable read'); END $$",
    )
    .execute(&admin)
    .await
    .unwrap();
    let mut registry = SpiiceRegistry::new();
    register_v1(&mut registry).unwrap();
    let registry = registry.try_freeze().unwrap();
    let old = storage(
        seeded.db.runtime_url(),
        seeded.db.platform_url(),
        &registry,
        sidecars_v1(),
    )
    .await;
    // The route names no space, so the purge retires `test-embed`.
    let engine = evolution_engine(registry, old).with_embedding_router(Arc::new(
        proxiima_core::test_fixtures::TestEmbeddingRouter::default(),
    ));
    let key: i64 = sqlx::query_scalar("SELECT proxiima_core.schema_evolution_lock_key($1)")
        .bind(V1.id.render())
        .fetch_one(&admin)
        .await
        .unwrap();
    let mut probe = admin.acquire().await.unwrap();
    sqlx::query("SELECT pg_advisory_lock_shared($1)")
        .bind(key)
        .execute(&mut *probe)
        .await
        .unwrap();

    let migration = migrate_embedded(&seeded);
    let drive = async {
        wait_for_evolution_lock_waiter(&admin, key).await;
        engine.purge_embedding_spaces(&seeded.owner).await.unwrap();
        sqlx::query("SELECT pg_advisory_unlock_shared($1)")
            .bind(key)
            .execute(&mut *probe)
            .await
            .unwrap();
    };
    let (migrated, ()) = tokio::join!(migration, drive);
    migrated.unwrap();

    assert_eq!(
        retired_rows(&admin, seeded.owner).await,
        (0, 0, 0),
        "nothing is queued in the retired space"
    );
}

/// A destination whose purge of `test-embed` left it no retired space takes
/// a series by transfer while the source's claim in `test-embed` is still
/// `processing`, through a route that names only `other-embed`. The transfer
/// drops the claim with the rest of the series' state outside that route,
/// so the destination's evolution of the series queues no successor in the
/// space the destination purged.
#[tokio::test]
async fn a_transfer_drops_a_claim_outside_the_destinations_route() {
    let seeded = seed_v1_facts(vec![FactV1 {
        task_id: Uuid::now_v7(),
        ended_at: 17,
        text: "claimed then transferred".into(),
    }])
    .await;
    let admin = sqlx::PgPool::connect(&seeded.db.admin_url()).await.unwrap();
    seed_derived_rows(&admin, seeded.owner, seeded.ids[0], "processing")
        .await
        .unwrap();
    // A Group the caller administers through stored membership.
    let destination = OwnerId::from(proxiima_core::GroupId::new(Uuid::now_v7()));
    proxiima_storage_pg::test_fixtures::create_group(&admin, destination.as_group())
        .await
        .unwrap();
    let mut registry = SpiiceRegistry::new();
    register_v1(&mut registry).unwrap();
    let registry = registry.try_freeze().unwrap();
    let old = storage(
        seeded.db.runtime_url(),
        seeded.db.platform_url(),
        &registry,
        sidecars_v1(),
    )
    .await;
    let router = Arc::new(proxiima_core::test_fixtures::TestEmbeddingRouter::default());
    let engine = evolution_engine(registry, old).with_embedding_router(router.clone());
    router.set_owner(destination, Some(constant_client("other-embed")));
    engine.purge_embedding_spaces(&destination).await.unwrap();
    let retired: Vec<Vec<String>> = sqlx::query_scalar(
        "SELECT retired_model_ids FROM proxiima_core.embedding_route_revisions
          WHERE owner_id = $1",
    )
    .bind(destination.into_inner())
    .fetch_all(&admin)
    .await
    .unwrap();
    assert!(
        retired.iter().all(Vec::is_empty),
        "the destination retires no space: {retired:?}"
    );

    // The source's own caller: the subject holds the personal role.
    let authz = authenticated_context(AuthzContext::for_subject_with_role(
        UserId::new(seeded.owner.into_inner()),
        [(destination, Role::admin())],
        AuthPath::HostBearer,
    ));
    proxiima::testkit::store_sealed_memberships(&admin, &authz)
        .await
        .expect("the caller is stored as the Group's admin");
    engine
        .transfer_to_owner(
            &authz,
            proxiima_core::EntityId::Memory(proxiima_core::MemoryId::new(seeded.ids[0])),
            destination,
        )
        .await
        .unwrap();
    assert_eq!(
        retired_rows(&admin, destination).await,
        (0, 0, 0),
        "the claim outside the destination's route goes with the transfer"
    );

    migrate_embedded(&seeded).await.unwrap();
    let target: Uuid = sqlx::query_scalar("SELECT t FROM proxiima_core.memory WHERE schema_id=$1")
        .bind(TARGET_ID)
        .fetch_one(&admin)
        .await
        .unwrap();
    let successor: Vec<String> = sqlx::query_scalar(
        "SELECT model_id FROM proxiima_core.embedding_jobs WHERE entity_id=$1 ORDER BY model_id",
    )
    .bind(target)
    .fetch_all(&admin)
    .await
    .unwrap();
    assert!(
        !successor.iter().any(|model| model == "test-embed"),
        "{successor:?}"
    );
}
