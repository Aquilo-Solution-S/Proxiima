use super::*;

use proxiima_core::MemoryId;
use proxiima_core::storage_ports::other_stores::ReadAt;

/// The Fact after it gave up its table: version 2, and version 3 behind it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct Tableless<const VERSION: u32> {
    task_id: Uuid,
}

impl<const VERSION: u32> FactPayload for Tableless<VERSION> {
    const SCHEMA_ID: &'static str = if VERSION == 2 {
        TARGET_ID
    } else {
        "evolution-test/fact-v3"
    };
    const SCHEMA_VERSION: u32 = VERSION;

    fn receipt_key(&self) -> Vec<u8> {
        self.task_id.as_bytes().to_vec()
    }

    fn render(&self) -> String {
        format!("task {} ended", self.task_id)
    }
}

impl<const VERSION: u32> proxiima::spiice::PayloadProjection for Tableless<VERSION> {
    const KEY_FIELDS: &'static [proxiima::spiice::KeyField<Self>] = &[];

    fn display(&self) -> proxiima::spiice::PayloadDisplay {
        proxiima::spiice::PayloadDisplay {
            body: Some(self.render()),
            ..Default::default()
        }
    }

    fn durable(&self) -> Result<proxiima::spiice::DurablePayload, String> {
        let mut fields = proxiima::spiice::DurablePayloadBuilder::new();
        fields.field("task_id", &self.task_id)?;
        Ok(fields.finish())
    }
}

pub(super) static TABLELESS_V2: SchemaContract = SchemaContract {
    sidecar_table: None,
    surfaces: &[],
    ..V2
};
static TABLELESS_V3: SchemaContract = SchemaContract {
    sidecar_table: None,
    surfaces: &[],
    ..V3
};
static DROP_TABLE: SchemaEvolution = SchemaEvolution::new(
    "fact-v1-to-tableless-v2",
    &[V1],
    &[TABLELESS_V2],
    ANCHOR,
    &[],
    "stop storing the fields",
    "read the event",
);
static KEEP_TABLELESS: SchemaEvolution = SchemaEvolution::new(
    "fact-tableless-v2-to-v3",
    &[TABLELESS_V2],
    &[TABLELESS_V3],
    ANCHOR_V3,
    &[],
    "a second step without a table",
    "none",
);
static CONTRACT_TO_V2: SpiiceContract = SpiiceContract {
    schemas: &[TABLELESS_V2],
    evolutions: &[DROP_TABLE],
    ..CONTRACT_V2
};
static CONTRACT_TO_V3: SpiiceContract = SpiiceContract {
    schemas: &[TABLELESS_V3],
    evolutions: &[DROP_TABLE, KEEP_TABLELESS],
    ..CONTRACT_V3
};

pub(super) fn drop_table(
    input: &proxiima::spiice::MigrationInput,
    plan: &mut proxiima::spiice::MigrationPlan,
) -> Result<(), proxiima_core::StorageError> {
    for source in input.memories() {
        if let Some(old) = source.payload::<FactV1>() {
            plan.retain_fact(
                source,
                Tableless::<2> {
                    task_id: old.task_id,
                },
            )?;
        }
    }
    Ok(())
}

/// The second step gets no payload: version 2 stored none.
fn keep_tableless(
    input: &proxiima::spiice::MigrationInput,
    plan: &mut proxiima::spiice::MigrationPlan,
) -> Result<(), proxiima_core::StorageError> {
    for source in input.memories() {
        assert!(source.payload::<Tableless<2>>().is_none());
        plan.retain_fact(
            source,
            Tableless::<3> {
                task_id: source.id().into_inner(),
            },
        )?;
    }
    Ok(())
}

/// Run the migrations of the composition that serves `P` under `contract`.
async fn migrate_to<P: FactPayload>(
    platform_url: &str,
    contract: &'static SpiiceContract,
) -> (proxiima_core::SpiiceRegistryFrozen, PgSidecarRegistry) {
    let mut registry = SpiiceRegistry::new();
    registry
        .try_add_spiice(SpiiceDescriptor {
            spiice_id: SPIICE.into(),
            display_name: SPIICE.into(),
            package_version: "0".into(),
            author: None,
            provenance: SpiiceProvenance::Builtin,
        })
        .unwrap();
    registry.try_add_fact_schema::<P>().unwrap();
    registry.try_add_contract(contract).unwrap();
    let registry = registry.try_freeze().unwrap();
    let mut sidecars = PgSidecarRegistry::new();
    register_core_pg_sidecars(&mut sidecars);
    let mut source = PgMigrationSchemas::new();
    source.add_fact::<FactV1>();
    sidecars.add_evolution(PgSchemaEvolution::new(&DROP_TABLE, source, drop_table));
    let mut migrator = migrator(evolve_retain);
    if contract.evolutions.len() == 2 {
        sidecars.add_evolution(PgSchemaEvolution::new(
            &KEEP_TABLELESS,
            PgMigrationSchemas::new(),
            keep_tableless,
        ));
        migrator.migrations.to_mut().push(Migration::new(
            ANCHOR_V3,
            Cow::Borrowed("a step without a table"),
            MigrationType::Simple,
            "SELECT 1;".into_sql_str(),
            false,
        ));
    }

    let pg = PgMigrationStorage::connect_with_config(
        platform_url,
        PgPoolConfig::default(),
        PgTuning::default(),
    )
    .await
    .unwrap();
    let frozen = sidecars.clone().freeze_against(&registry).unwrap();
    proxiima::run_core_and_spiice_migrations(
        &pg,
        vec![NamedMigrator::new(SPIICE, migrator)],
        &frozen,
    )
    .await
    .expect("the stored Fact evolves to a schema without a table");
    (registry, sidecars)
}

/// Evolve a stored `FactV1` to `P`, the one schema `contract` composes, which
/// has no table, then read it back and write a new `P`.
async fn evolves_to<P: FactPayload + Clone>(contract: &'static SpiiceContract, new: P) {
    let seeded = seed_v1_facts(vec![FactV1 {
        task_id: Uuid::now_v7(),
        ended_at: 7,
        text: "stored with a table".into(),
    }])
    .await;
    let stored = seeded.ids[0];
    let admin = sqlx::PgPool::connect(&seeded.db.admin_url()).await.unwrap();
    let old_rows = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM evolution_test.fact_v1 WHERE t=$1")
            .bind(stored)
            .fetch_one(&admin)
            .await
            .unwrap()
    };
    assert_eq!(old_rows().await, 1);

    let (registry, sidecars) = migrate_to::<P>(seeded.db.platform_url(), contract).await;

    let evolved: (String, Vec<String>) =
        sqlx::query_as("SELECT schema_id, sidecar_tables FROM proxiima_core.memory WHERE t=$1")
            .bind(stored)
            .fetch_one(&admin)
            .await
            .unwrap();
    assert_eq!(evolved, (P::SCHEMA_ID.to_owned(), Vec::new()));
    assert_eq!(old_rows().await, 0);

    let store = storage(
        seeded.db.runtime_url(),
        seeded.db.platform_url(),
        &registry,
        sidecars,
    )
    .await;
    let engine = evolution_engine(registry, store);
    let authz = authenticated_context(AuthzContext::for_subject(
        UserId::new(seeded.owner.into_inner()),
        AuthPath::HostBearer,
    ));
    let written = engine
        .ingest_fact(&authz, FactWrite::new(seeded.owner, SOURCE_FEED, &new))
        .await
        .expect("a new Fact of the evolved schema is admitted");
    for memory_id in [MemoryId::new(stored), written.memory_id] {
        let memory = engine
            .get_memory(
                &authz,
                &proxiima_core::GetMemoryReadRequest {
                    memory_id,
                    neighbor_edges: proxiima_core::NeighborEdges::None,
                    at: ReadAt::Version,
                },
            )
            .await
            .expect("the read runs")
            .memory
            .expect("the memory reads back");
        assert_eq!(memory.schema_id, P::schema_id());
        assert!(memory.text.is_some_and(|text| text.starts_with("task ")));
        assert!(memory.payload.is_none());
    }
}

#[tokio::test]
async fn a_stored_fact_evolves_to_a_schema_without_a_table() {
    evolves_to(
        &CONTRACT_TO_V2,
        Tableless::<2> {
            task_id: Uuid::now_v7(),
        },
    )
    .await;
}

/// Version 2 is a target no serving composition registers.
#[tokio::test]
async fn a_stored_fact_evolves_through_a_version_without_a_table() {
    evolves_to(
        &CONTRACT_TO_V3,
        Tableless::<3> {
            task_id: Uuid::now_v7(),
        },
    )
    .await;
}

/// The second step of a chain whose first one declares no table for version 2.
static STORE_AGAIN: SchemaEvolution = SchemaEvolution::new(
    "fact-tableless-v2-to-stored-v3",
    &[TABLELESS_V2],
    &[V3],
    ANCHOR_V3,
    &[],
    "store the fields again",
    "none",
);
static CONTRACT_OVER_TABLELESS_V2: SpiiceContract = SpiiceContract {
    evolutions: &[DROP_TABLE, STORE_AGAIN],
    ..CONTRACT_V3
};

fn store_again(
    input: &proxiima::spiice::MigrationInput,
    plan: &mut proxiima::spiice::MigrationPlan,
) -> Result<(), proxiima_core::StorageError> {
    for source in input.memories() {
        plan.retain_fact(
            source,
            FactV3 {
                task_id: source.id().into_inner(),
                ended_at: 0,
                text: source
                    .payload::<FactV2>()
                    .map_or("lost".into(), |old| old.text.clone()),
            },
        )?;
    }
    Ok(())
}

/// The stored Fact, its typed row and the completed steps.
async fn stored_v1(admin: &sqlx::PgPool) -> Vec<(Uuid, String, Vec<String>, String, i64)> {
    sqlx::query_as(
        "SELECT m.t, m.schema_id, m.sidecar_tables, f.text,
                (SELECT count(*) FROM proxiima_core.schema_evolution)
           FROM proxiima_core.memory m JOIN evolution_test.fact_v1 f USING (t)",
    )
    .fetch_all(admin)
    .await
    .unwrap()
}

/// `FactV2` stores its fields in a table, and its step declares none. The
/// next step would read version 2 without a payload.
#[tokio::test]
async fn a_step_that_declares_no_table_for_a_type_with_one_is_refused() {
    let seeded = seed_v1_facts(vec![FactV1 {
        task_id: Uuid::now_v7(),
        ended_at: 7,
        text: "stored with a table".into(),
    }])
    .await;
    let admin = sqlx::PgPool::connect(&seeded.db.admin_url()).await.unwrap();
    let before = stored_v1(&admin).await;
    assert_eq!(before.len(), 1);

    let mut registry = SpiiceRegistry::new();
    registry
        .try_add_spiice(SpiiceDescriptor {
            spiice_id: SPIICE.into(),
            display_name: SPIICE.into(),
            package_version: "0".into(),
            author: None,
            provenance: SpiiceProvenance::Builtin,
        })
        .unwrap();
    registry.try_add_fact_schema::<FactV3>().unwrap();
    registry
        .try_add_contract(&CONTRACT_OVER_TABLELESS_V2)
        .unwrap();
    let registry = registry.try_freeze().unwrap();
    let mut sidecars = PgSidecarRegistry::new();
    register_core_pg_sidecars(&mut sidecars);
    sidecars.add_fact::<FactV3>();
    let mut first = PgMigrationSchemas::new();
    first.add_fact::<FactV1>();
    sidecars.add_evolution(PgSchemaEvolution::new(&DROP_TABLE, first, evolve_retain));
    let mut second = PgMigrationSchemas::new();
    second.add_fact::<FactV3>();
    sidecars.add_evolution(PgSchemaEvolution::new(&STORE_AGAIN, second, store_again));
    let pg = PgMigrationStorage::connect_with_config(
        seeded.db.platform_url(),
        PgPoolConfig::default(),
        PgTuning::default(),
    )
    .await
    .unwrap();
    let migrated = proxiima::run_core_and_spiice_migrations(
        &pg,
        vec![NamedMigrator::new(SPIICE, chain_migrator())],
        &sidecars.freeze_against(&registry).unwrap(),
    )
    .await;
    if migrated.is_ok() {
        let text: String = sqlx::query_scalar("SELECT text FROM evolution_test.fact_v3")
            .fetch_one(&admin)
            .await
            .unwrap();
        panic!("the chain ran and the stored text is now {text:?}");
    }
    let refused = migrated.unwrap_err().to_string();
    for named in [DROP_TABLE.id, TARGET_ID, TABLE_V2] {
        assert!(refused.contains(named), "{named} is missing in: {refused}");
    }
    assert_eq!(stored_v1(&admin).await, before);
}

/// The host after its Fact gave up `fact_v1`. `CLEANED` adds the migration
/// that drops the table it left.
struct TablelessHost<const CLEANED: bool>;

impl<const CLEANED: bool> SpiiceBundle for TablelessHost<CLEANED> {
    fn register(r: &mut SpiiceRegistry) -> Result<(), SpiiceRegistryError> {
        r.try_add_spiice(SpiiceDescriptor {
            spiice_id: SPIICE.into(),
            display_name: SPIICE.into(),
            package_version: "0".into(),
            author: None,
            provenance: SpiiceProvenance::Builtin,
        })?;
        r.try_add_fact_schema::<Tableless<2>>()?;
        r.try_add_contract(&CONTRACT_TO_V2)
    }

    fn register_pg_sidecars(r: &mut PgSidecarRegistry) {
        let mut source = PgMigrationSchemas::new();
        source.add_fact::<FactV1>();
        r.add_evolution(PgSchemaEvolution::new(&DROP_TABLE, source, drop_table));
    }

    fn migrators() -> Vec<NamedMigrator> {
        let mut migrator = migrator(evolve_retain);
        let mut add = |version, description, sql: &'static str| {
            migrator.migrations.to_mut().push(Migration::new(
                version,
                Cow::Borrowed(description),
                MigrationType::Simple,
                sql.into_sql_str(),
                false,
            ));
        };
        add(
            ANCHOR_V3,
            "drop the table no schema here ever used",
            "DROP TRIGGER memory_declares_evolution_test_fact_v2 ON proxiima_core.memory;
             DROP TABLE evolution_test.fact_v2;
             DELETE FROM proxiima_core.spiice_surface WHERE table_name = 'evolution_test.fact_v2';",
        );
        if CLEANED {
            add(
                CLEANUP_ANCHOR,
                "drop the table the evolution left",
                "DROP TRIGGER memory_declares_evolution_test_fact_v1 ON proxiima_core.memory;
                 DROP TABLE evolution_test.fact_v1;
                 DELETE FROM proxiima_core.spiice_surface WHERE table_name = 'evolution_test.fact_v1';",
            );
        }
        vec![NamedMigrator::new(SPIICE, migrator)]
    }
}

impl<const CLEANED: bool> proxiima::SpiiceApp for TablelessHost<CLEANED> {
    fn app_info() -> proxiima::AppInfo {
        proxiima::AppInfo {
            id: SPIICE,
            title: "A Fact that gave up its table",
            version: "2",
        }
    }
}

/// Migrate `seeded` to `TablelessHost<CLEANED>` and start it.
async fn start<const CLEANED: bool>(
    seeded: &SeededFacts,
) -> Result<proxiima::BuiltProxiima, proxiima::ProxiimaError> {
    crate::migrated_app::migrate_app::<TablelessHost<CLEANED>>(seeded.db.platform_url()).await;
    proxiima::Proxiima::<TablelessHost<CLEANED>>::app()
        .configure(|b| {
            b.database_url(seeded.db.runtime_url())
                .store_number(0)
                .platform_database_url(seeded.db.platform_url())
                .owner(seeded.owner)
                .served_surface(proxiima::ServedSurface::All)
        })
        .build()
        .await
}

async fn seed_one() -> SeededFacts {
    seed_v1_facts(vec![FactV1 {
        task_id: Uuid::now_v7(),
        ended_at: 7,
        text: "stored with a table".into(),
    }])
    .await
}

/// One run evolves the Fact and drops its table, in the order of "Evolve a
/// persisted schema" in the guide.
#[tokio::test]
async fn a_host_starts_when_one_run_evolves_and_drops_the_table() {
    start::<true>(&seed_one().await)
        .await
        .expect("the host starts")
        .shutdown()
        .await;
}

/// A release that forgot the drop is repaired by the next one.
#[tokio::test]
async fn a_host_starts_once_the_table_its_evolution_left_is_dropped() {
    let seeded = seed_one().await;
    let Err(refused) = start::<false>(&seeded).await else {
        panic!("the host started beside the table its evolution left");
    };
    let refused = refused.to_string();
    for named in [
        "memory_declares_evolution_test_fact_v1",
        "drop the table",
        "Otherwise keep the table",
    ] {
        assert!(refused.contains(named), "{named} is missing in: {refused}");
    }
    let retired = refused.find("do not drop it while it holds rows");
    let evolved = refused.find("If a schema evolution left it");
    assert!(retired.is_some() && retired < evolved, "{refused}");
    start::<true>(&seeded)
        .await
        .expect("the host starts")
        .shutdown()
        .await;
}
