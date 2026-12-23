use super::*;

use proxiima_core::MemoryId;
use proxiima_core::storage_ports::other_stores::ReadAt;

/// The Fact after it gave up its table: version 2, and version 3 behind it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct Tableless<const VERSION: u32> {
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

static TABLELESS_V2: SchemaContract = SchemaContract {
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

fn drop_table(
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
