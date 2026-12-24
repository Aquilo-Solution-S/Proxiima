//! After an evolution a memory has the projection of its schema and no other.

use super::*;

use super::without_table::{TABLELESS_V2, Tableless, drop_table};
use proxiima::spiice::SchemaMigrationFn;
use proxiima_core::payload::SearchProjectionColumnKind;
use proxiima_core::spiice::{
    BandComparability, LanguagePolicy, ProjectionSpec, RankSource, RecallSearch, SubstringArm,
    WEIGHT_UNIFORM, WeightedField,
};

const PROJECTION_ANCHOR: i64 = ANCHOR + 1;

/// A second searchable schema. It keeps the spiice's search functions
/// declared after the first one gave up its search.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct NoteV1 {
    task_id: Uuid,
    ended_at: i64,
    text: String,
}
fact_impl!(
    NoteV1,
    "evolution-test/note-v1",
    1,
    "evolution_test.note_v1"
);
proxiima::spiice::pg_sidecar! { payload: NoteV1, row: NoteV1Row, kinds: [Fact], table: "evolution_test.note_v1", key: t, fields: { task_id => task_id: (uuid), ended_at => ended_at: (i64), text => text: (text), } }

const SEARCHED: SearchProjectionDecl = SearchProjectionDecl::Projected {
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
};
static SEARCHED_V1: SchemaContract = SchemaContract {
    search: SEARCHED,
    ..V1
};
static SEARCHED_V2: SchemaContract = SchemaContract {
    search: SEARCHED,
    ..V2
};
static NOTE: SchemaContract = SchemaContract {
    id: SchemaRef::new(SPIICE, "note", 1),
    sidecar_table: Some("evolution_test.note_v1"),
    search: SEARCHED,
    surfaces: &[Surface {
        table: "evolution_test.note_v1",
        completeness: Some(DbConstraint {
            relation: "evolution_test.note_v1",
            name: "note_v1_t_fkey",
        }),
        ..FACT_V1_SURFACE
    }],
    ..V1
};
static SEARCHABLE: SpiiceContract = SpiiceContract {
    schemas: &[SEARCHED_V1, NOTE],
    projection: ProjectionDecl::Table(ProjectionSpec {
        table: "evolution_test.projection",
        index: "evolution_test_projection_owner_tsv_gin",
        overfetch_k: 1000,
        band_comparability: BandComparability::CoreBands,
        rank_source: RankSource::Projection,
    }),
    ..CONTRACT_V1
};

const fn step_of(
    id: &'static str,
    sources: &'static [SchemaContract],
    targets: &'static [SchemaContract],
) -> SchemaEvolution {
    SchemaEvolution::new(
        id,
        sources,
        targets,
        PROJECTION_ANCHOR,
        &[],
        "changed",
        "none",
    )
}
static TO_SEARCHED: SchemaEvolution =
    step_of("searched-to-searched", &[SEARCHED_V1], &[SEARCHED_V2]);
static TO_UNSEARCHED: SchemaEvolution = step_of("searched-to-unsearched", &[SEARCHED_V1], &[V2]);
static TO_TABLELESS: SchemaEvolution =
    step_of("searched-to-tableless", &[SEARCHED_V1], &[TABLELESS_V2]);
static SEARCHED_CONTRACT: SpiiceContract = SpiiceContract {
    schemas: &[SEARCHED_V2, NOTE],
    evolutions: &[TO_SEARCHED],
    ..SEARCHABLE
};
static UNSEARCHED_CONTRACT: SpiiceContract = SpiiceContract {
    schemas: &[V2, NOTE],
    evolutions: &[TO_UNSEARCHED],
    ..SEARCHABLE
};
static TABLELESS_CONTRACT: SpiiceContract = SpiiceContract {
    schemas: &[TABLELESS_V2, NOTE],
    evolutions: &[TO_TABLELESS],
    ..SEARCHABLE
};

/// `contract` over the Note and the Fact schema `P`, frozen.
fn registry_of<P: FactPayload>(
    contract: &'static SpiiceContract,
) -> proxiima_core::SpiiceRegistryFrozen {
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
    registry.try_add_fact_schema::<NoteV1>().unwrap();
    registry.try_add_contract(contract).unwrap();
    registry.try_freeze().unwrap()
}

fn sidecars_with_the_note() -> PgSidecarRegistry {
    let mut sidecars = PgSidecarRegistry::new();
    register_core_pg_sidecars(&mut sidecars);
    sidecars.add_fact::<NoteV1>();
    sidecars
}

async fn migrate(
    platform_url: &str,
    registry: &proxiima_core::SpiiceRegistryFrozen,
    sidecars: PgSidecarRegistry,
) {
    let mut migrator = migrator(evolve_retain);
    let mut sql = proxiima::spiice::projection_artifacts(&SEARCHABLE)
        .unwrap()
        .unwrap()
        .render();
    sql.push(
        "CREATE TABLE evolution_test.note_v1 (
             t uuid PRIMARY KEY REFERENCES proxiima_core.memory(t) ON DELETE CASCADE,
             task_id uuid NOT NULL, ended_at bigint NOT NULL, text text NOT NULL
         );
         SELECT proxiima_core.install_sidecar('evolution_test', 'note_v1', 'evolution-test');
         SELECT proxiima_core.install_owner_rls_table('evolution_test', 'projection', 'owner_id');",
    );
    migrator.migrations.to_mut().push(Migration::new(
        PROJECTION_ANCHOR,
        Cow::Borrowed("a searchable note"),
        MigrationType::Simple,
        sql.into_sql_str(),
        false,
    ));
    let pg = PgMigrationStorage::connect_with_config(
        platform_url,
        PgPoolConfig::default(),
        PgTuning::default(),
    )
    .await
    .unwrap();
    proxiima::run_core_and_spiice_migrations(
        &pg,
        vec![NamedMigrator::new(SPIICE, migrator)],
        &sidecars.freeze_against(registry).unwrap(),
    )
    .await
    .expect("the migration runs");
    pg.initialize_store_number(0).await.unwrap();
}

/// Every projection row as `(memory, schema, text)`, in memory order.
async fn projections(admin: &sqlx::PgPool) -> Vec<(Uuid, String, String)> {
    sqlx::query_as(
        "SELECT memory_id, schema_id, search_tsv::text FROM evolution_test.projection
          ORDER BY memory_id",
    )
    .fetch_all(admin)
    .await
    .unwrap()
}

/// Evolve a stored searchable Fact by `step` to `P`, the schema `contract`
/// composes, and answer the schema of the projection row it is left with.
/// A Note beside it keeps its own row.
async fn projected_schemas_after<P: FactPayload>(
    contract: &'static SpiiceContract,
    step: PgSchemaEvolution,
    register: fn(&mut PgSidecarRegistry),
) -> Vec<String> {
    let db = split_core_db::clone_split_core_db("proxiima_evolution_projection")
        .await
        .expect("PG required");
    let admin = sqlx::PgPool::connect(&db.admin_url()).await.unwrap();
    let registry = registry_of::<FactV1>(&SEARCHABLE);
    let mut sidecars = sidecars_with_the_note();
    sidecars.add_fact::<FactV1>();
    migrate(db.platform_url(), &registry, sidecars.clone()).await;

    let owner = OwnerId::new(Uuid::now_v7());
    let user = UserId::new(owner.into_inner());
    proxiima_storage_pg::test_fixtures::create_user(&admin, user)
        .await
        .unwrap();
    let store = storage(db.runtime_url(), db.platform_url(), &registry, sidecars).await;
    let engine = evolution_engine(registry, store);
    let authz = authenticated_context(AuthzContext::for_subject(user, AuthPath::HostBearer));
    let fact = FactV1 {
        task_id: Uuid::now_v7(),
        ended_at: 7,
        text: "confidential zanzibar".into(),
    };
    let fact = engine
        .ingest_fact(&authz, FactWrite::new(owner, SOURCE_FEED, &fact))
        .await
        .unwrap()
        .memory_id
        .into_inner();
    let note = NoteV1 {
        task_id: Uuid::now_v7(),
        ended_at: 8,
        text: "unrelated".into(),
    };
    let note = engine
        .ingest_fact(&authz, FactWrite::new(owner, SOURCE_FEED, &note))
        .await
        .unwrap()
        .memory_id
        .into_inner();
    let words = "'confidential':1 'zanzibar':2".to_owned();
    let note_row = (note, NoteV1::SCHEMA_ID.to_owned(), "'unrelated':1".into());
    assert_eq!(
        projections(&admin).await,
        [
            (fact, FactV1::SCHEMA_ID.to_owned(), words.clone()),
            note_row.clone()
        ]
    );

    let mut sidecars = sidecars_with_the_note();
    register(&mut sidecars);
    sidecars.add_evolution(step);
    migrate(db.platform_url(), &registry_of::<P>(contract), sidecars).await;

    let schema: String =
        sqlx::query_scalar("SELECT schema_id FROM proxiima_core.memory WHERE t=$1")
            .bind(fact)
            .fetch_one(&admin)
            .await
            .unwrap();
    assert_eq!(schema, P::SCHEMA_ID);
    let (of_the_fact, others): (Vec<_>, Vec<_>) = projections(&admin)
        .await
        .into_iter()
        .partition(|(memory, ..)| *memory == fact);
    assert_eq!(others, [note_row]);
    assert!(of_the_fact.iter().all(|(_, _, row)| *row == words));
    of_the_fact
        .into_iter()
        .map(|(_, schema, _)| schema)
        .collect()
}

/// A step out of `FactV1` with the codecs `register` adds.
fn step(
    declaration: &'static SchemaEvolution,
    register: fn(&mut PgMigrationSchemas),
    transform: SchemaMigrationFn,
) -> PgSchemaEvolution {
    let mut schemas = PgMigrationSchemas::new();
    schemas.add_fact::<FactV1>();
    register(&mut schemas);
    PgSchemaEvolution::new(declaration, schemas, transform)
}

#[tokio::test]
async fn an_evolution_to_a_searched_schema_leaves_only_the_new_projection() {
    let schemas = projected_schemas_after::<FactV2>(
        &SEARCHED_CONTRACT,
        step(
            &TO_SEARCHED,
            PgMigrationSchemas::add_fact::<FactV2>,
            evolve_retain,
        ),
        PgSidecarRegistry::add_fact::<FactV2>,
    )
    .await;
    assert_eq!(schemas, [FactV2::SCHEMA_ID]);
}

#[tokio::test]
async fn an_evolution_to_an_unsearched_schema_leaves_no_projection() {
    let schemas = projected_schemas_after::<FactV2>(
        &UNSEARCHED_CONTRACT,
        step(
            &TO_UNSEARCHED,
            PgMigrationSchemas::add_fact::<FactV2>,
            evolve_retain,
        ),
        PgSidecarRegistry::add_fact::<FactV2>,
    )
    .await;
    assert_eq!(schemas, Vec::<String>::new());
}

#[tokio::test]
async fn an_evolution_to_a_schema_without_a_table_leaves_no_projection() {
    let schemas = projected_schemas_after::<Tableless<2>>(
        &TABLELESS_CONTRACT,
        step(&TO_TABLELESS, |_| {}, drop_table),
        |_| {},
    )
    .await;
    assert_eq!(schemas, Vec::<String>::new());
}

/// The step runs before the migration that creates the projection table, as in
/// a store that takes both in one release.
static BEFORE_THE_PROJECTION: SchemaEvolution = SchemaEvolution::new(
    "unsearched-before-the-projection",
    &[V1],
    &[V2],
    ANCHOR,
    &[],
    "changed",
    "none",
);
static LATER_SEARCHABLE: SpiiceContract = SpiiceContract {
    schemas: &[V2, NOTE],
    evolutions: &[BEFORE_THE_PROJECTION],
    ..SEARCHABLE
};

#[tokio::test]
async fn an_evolution_runs_before_the_projection_table_exists() {
    let seeded = seed_v1_facts(vec![FactV1 {
        task_id: Uuid::now_v7(),
        ended_at: 7,
        text: "stored before any search".into(),
    }])
    .await;
    let mut sidecars = sidecars_with_the_note();
    sidecars.add_fact::<FactV2>();
    sidecars.add_evolution(step(
        &BEFORE_THE_PROJECTION,
        PgMigrationSchemas::add_fact::<FactV2>,
        evolve_retain,
    ));
    migrate(
        seeded.db.platform_url(),
        &registry_of::<FactV2>(&LATER_SEARCHABLE),
        sidecars,
    )
    .await;
    let admin = sqlx::PgPool::connect(&seeded.db.admin_url()).await.unwrap();
    assert_eq!(projections(&admin).await, []);
}
