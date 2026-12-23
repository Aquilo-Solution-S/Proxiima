//! What a Fact schema says about its own table decides, once, whether the
//! registry composes and what a typed write stores.

use std::sync::Arc;

use proxiima_core::spiice::{
    EmbeddingRecipe, LanguagePolicy, ProjectionDecl, Provenance, RecallSearch, SchemaContract,
    SchemaRef, SearchProjectionDecl, SpiiceContract, SubstringArm, TransferRule,
};
use proxiima_core::verbs::schema::PayloadKind;
use proxiima_core::{
    AuthPath, AuthzContext, DurablePayload, DurablePayloadBuilder, FactPayload, FactWrite,
    KeyField, MemoryId, NaturalKeyDeclaration, OwnerId, PayloadDisplay, PayloadProjection,
    SidecarPayload, SpiiceRegistry, SpiiceRegistryFrozen, StorageError, UserId,
};
use proxiima_pg_testkit::{db_url, drop_db, unique_db_name};
use uuid::Uuid;

use super::{
    PgMemoryPayload, PgMemorySidecar, PgSidecarFuture, PgSidecarRegistry, PgSidecarRegistryFrozen,
    SidecarInsertPermit, SidecarOwnerMode, core_pg_sidecars,
};
use crate::PgStorage;
use crate::test_fixtures::create_core_db;

const SPIICE: &str = "fact-table";
const TABLE: &str = "fact_table.probe_v1";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct Probe<const TABLED: bool, const KEYED: bool> {
    id: Uuid,
}

impl<const TABLED: bool, const KEYED: bool> FactPayload for Probe<TABLED, KEYED> {
    const SCHEMA_ID: &'static str = "fact-table/probe-v1";
    const SCHEMA_VERSION: u32 = 1;

    fn receipt_key(&self) -> Vec<u8> {
        self.id.as_bytes().to_vec()
    }

    fn render(&self) -> String {
        format!("probe {}", self.id)
    }

    fn sidecar_table() -> Option<&'static str> {
        TABLED.then_some(TABLE)
    }
}

impl<const TABLED: bool, const KEYED: bool> PayloadProjection for Probe<TABLED, KEYED> {
    const KEY_FIELDS: &'static [KeyField<Self>] = if KEYED {
        &[KeyField::uuid("id", |probe| probe.id)]
    } else {
        &[]
    };

    fn display(&self) -> PayloadDisplay {
        PayloadDisplay::default()
    }

    fn durable(&self) -> Result<DurablePayload, String> {
        let mut fields = DurablePayloadBuilder::new();
        fields.field("id", &self.id)?;
        Ok(fields.finish())
    }
}

const NOT_SEARCHED: SearchProjectionDecl = SearchProjectionDecl::None {
    why: "a table fixture",
    tag_column: None,
};
const SEARCHED: SearchProjectionDecl = SearchProjectionDecl::Projected {
    fields: &[],
    tag_column: None,
    language: LanguagePolicy::Pinned("english"),
    bands: &[],
    substring: SubstringArm::Off,
    recall: RecallSearch::Searched,
};

/// The core registry of one probe type under a contract that names `table`.
fn core_registry<P: FactPayload>(
    table: Option<&'static str>,
    search: SearchProjectionDecl,
) -> SpiiceRegistryFrozen {
    let schema = SchemaContract {
        id: SchemaRef::new(SPIICE, "probe", 1),
        kind: PayloadKind::Fact,
        sidecar_table: table,
        search,
        embedding: EmbeddingRecipe::Never {
            why: "a table fixture",
        },
        transfer: TransferRule::StaysOnKey,
        provenance: Provenance::None,
        surfaces: &[],
        natural_key_columns: NaturalKeyDeclaration::of::<P>(),
    };
    let contract: &'static SpiiceContract = Box::leak(Box::new(SpiiceContract {
        retired_facts: &[],
        spiice_id: SPIICE,
        ordinal: 93,
        schemas: Box::leak(Box::new([schema])),
        state_surfaces: &[],
        scopes: &[],
        kernel_surfaces: &[],
        tools: &[],
        resources: &[],
        bespoke_erase_legs: &[],
        bespoke_transfer_legs: &[],
        projection: ProjectionDecl::None {
            why: "a table fixture",
        },
        evolutions: &[],
    }));
    let mut registry = SpiiceRegistry::new();
    registry.add_fact_schema_or_panic_for_tests::<P>();
    registry.add_contract_or_panic_for_tests(contract);
    registry.freeze_or_panic_for_tests()
}

/// Freeze the PG half with the probe itself never registered there.
fn freeze_unregistered(
    core: &SpiiceRegistryFrozen,
) -> Result<PgSidecarRegistryFrozen, StorageError> {
    let mut pg = PgSidecarRegistry::new();
    crate::register_core_pg_sidecars(&mut pg);
    pg.freeze_against(core)
}

fn payload<const TABLED: bool, const KEYED: bool>() -> SidecarPayload {
    SidecarPayload::fact(Probe::<TABLED, KEYED> { id: Uuid::now_v7() })
}

/// Every Fact without a table that declares something which reads one, and
/// what the refusal says it is.
fn needed_tables() -> [(SpiiceRegistryFrozen, &'static str); 3] {
    [
        (
            core_registry::<Probe<false, false>>(Some(TABLE), NOT_SEARCHED),
            TABLE,
        ),
        (
            core_registry::<Probe<false, true>>(None, NOT_SEARCHED),
            "natural key (id)",
        ),
        (
            core_registry::<Probe<false, false>>(None, SEARCHED),
            "search projection",
        ),
    ]
}

/// The three outcomes of `Proxiima.Payloads.factPayloadWrite`.
fn write_outcome(registry: &PgSidecarRegistryFrozen, payload: SidecarPayload) -> &'static str {
    match registry.tables_for_payloads(&[payload]) {
        Ok(tables) if tables.is_empty() => "admitWithoutRow",
        Ok(tables) => {
            assert_eq!(tables, [TABLE]);
            "writeRow"
        }
        Err(StorageError::ConstraintViolation(message)) => {
            assert!(message.contains("no PG sidecar registered"), "{message}");
            "refuse"
        }
        Err(other) => panic!("unexpected refusal: {other:?}"),
    }
}

/// `Proxiima.Payloads.composes_iff_written`: every kind of declaration gets
/// the ledger's answer from freeze and from the write.
#[test]
fn composition_and_write_answer_as_the_ledger_does() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../core/tests/ledger_vectors.json"))
            .expect("ledger vectors are valid JSON");
    let rows = |rule: &str| {
        vectors[rule]
            .as_array()
            .unwrap_or_else(|| panic!("{rule} vectors"))
            .iter()
            .map(|row| {
                (
                    row["in"][0].as_str().expect("a table state").to_owned(),
                    row["out"].clone(),
                )
            })
            .collect::<Vec<_>>()
    };

    let composes = rows("Proxiima.Payloads.composesFactSchema");
    assert_eq!(composes.len(), 4);
    for (table, expected) in composes {
        let frozen = match table.as_str() {
            "registered" => core_registry_freezes_with_its_sidecars(),
            "unregistered" => freeze_unregistered(&core_registry::<Probe<true, false>>(
                Some(TABLE),
                NOT_SEARCHED,
            ))
            .is_ok(),
            "none" => {
                freeze_unregistered(&core_registry::<Probe<false, false>>(None, NOT_SEARCHED))
                    .is_ok()
            }
            "noneButNeeded" => needed_tables()
                .iter()
                .any(|(core, _)| freeze_unregistered(core).is_ok()),
            other => panic!("unknown table state {other}"),
        };
        assert_eq!(expected, frozen, "{table}");
    }

    let writes = rows("Proxiima.Payloads.factPayloadWrite");
    assert_eq!(writes.len(), 4);
    // Freeze refuses "unregistered" and "noneButNeeded", so a frozen registry
    // holds neither an entry nor the mark for them: the state of a schema it
    // never composed, which is how those two arms build it.
    for (table, expected) in writes {
        let outcome = match table.as_str() {
            "registered" => write_outcome(
                &core_pg_sidecars().with_memory_sidecar_for_tests(
                    Probe::<true, false>::SCHEMA_ID,
                    TABLE,
                    "t",
                ),
                payload::<true, false>(),
            ),
            "unregistered" => write_outcome(&core_pg_sidecars(), payload::<true, false>()),
            "none" => write_outcome(
                &freeze_unregistered(&core_registry::<Probe<false, false>>(None, NOT_SEARCHED))
                    .expect("a Fact without a table composes"),
                payload::<false, false>(),
            ),
            "noneButNeeded" => write_outcome(&core_pg_sidecars(), payload::<false, true>()),
            other => panic!("unknown table state {other}"),
        };
        assert_eq!(expected, outcome, "{table}");
    }
}

/// Core's own Facts all declare a registered table.
fn core_registry_freezes_with_its_sidecars() -> bool {
    freeze_unregistered(&SpiiceRegistry::new().freeze_or_panic_for_tests()).is_ok()
}

/// Each would otherwise be admitted and drop what it declares: its fields, its
/// series lookup, or its place in search.
#[test]
fn freeze_refuses_a_fact_without_the_table_it_needs() {
    for (core, reason) in needed_tables() {
        let error = freeze_unregistered(&core)
            .expect_err("the Fact needs a table")
            .to_string();
        for named in [reason, Probe::<false, false>::SCHEMA_ID, "sidecar_table()"] {
            assert!(error.contains(named), "{named}: {error}");
        }
    }
}

impl<const TABLED: bool, const KEYED: bool> PgMemorySidecar for Probe<TABLED, KEYED> {
    fn insert_memory_sidecar<'t>(
        &'t self,
        _tx: &'t mut sqlx::Transaction<'_, sqlx::Postgres>,
        _memory_id: MemoryId,
        _permit: SidecarInsertPermit,
    ) -> PgSidecarFuture<'t> {
        Box::pin(async { Ok(()) })
    }
}

impl<const TABLED: bool, const KEYED: bool> PgMemoryPayload for Probe<TABLED, KEYED> {
    const OWNER: SidecarOwnerMode = SidecarOwnerMode::None;
    const MEMORY_KEY_COLUMN: &'static str = "t";
}

#[test]
#[should_panic(expected = "has a PG sidecar but its sidecar_table() is None")]
fn registering_a_sidecar_for_a_fact_without_a_table_panics() {
    PgSidecarRegistry::new().add_fact::<Probe<false, false>>();
}

#[tokio::test]
async fn a_declared_table_without_a_registration_is_refused_and_writes_nothing() {
    let db_name = unique_db_name("proxiima_fact_table");
    create_core_db(&db_name)
        .await
        .expect("PG required for tests");
    let pg = PgStorage::connect_for_tests(db_url(&db_name))
        .await
        .expect("the store connects");
    let pool = pg.pool_for_tests().clone();
    let engine = proxiima_core::Engine::new_or_panic_for_tests(
        core_registry::<Probe<true, false>>(Some(TABLE), NOT_SEARCHED),
        Arc::new(pg).storage_ports(),
    );
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let authz = proxiima_core::test_fixtures::authenticated_context(AuthzContext::single_owner(
        &owner,
        AuthPath::HostBearer,
    ));
    let refused = engine
        .ingest_fact(
            &authz,
            FactWrite::new(
                owner,
                "test/fact-table",
                &Probe::<true, false> { id: Uuid::now_v7() },
            ),
        )
        .await
        .expect_err("the declared table has no registration")
        .to_string();
    let written: i64 =
        sqlx::query_scalar("SELECT count(*) FROM proxiima_core.memory_including_forgotten")
            .fetch_one(&pool)
            .await
            .expect("count memories");
    pool.close().await;
    let _ = drop_db(&db_name).await;
    assert!(refused.contains("no PG sidecar registered"), "{refused}");
    assert_eq!(written, 0);
}
