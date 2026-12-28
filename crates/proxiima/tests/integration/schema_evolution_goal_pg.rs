//! End-to-end Goal representation evolution receipt.

#[path = "schema_evolution_goal_pg/replacement.rs"]
mod replacement;
use crate::split_core_db;

use proxiima::GoalModifyRequest;
use proxiima::spiice::{
    GoalPayload, GoalPayloadWrite, MigrationPlacement, NamedMigrator, PayloadKeyBuilder,
    PgGoalSidecar, PgMigrationGoalPayload, PgMigrationSchemas, PgSchemaEvolution, PgSidecarReadCtx,
    SpiiceBundle, SpiiceDescriptor, SpiiceProvenance, SpiiceRegistry, SpiiceRegistryError,
};
use proxiima_core::spiice::{
    CounterRule, DbConstraint, EmbeddingRecipe, EraseRule, ExportRule, ForgetRule, KeyShape,
    ProjectionDecl, Provenance, SchemaContract, SchemaEvolution, SchemaRef, SearchProjectionDecl,
    SpiiceContract, Surface, TransferRule,
};
use proxiima_core::test_fixtures::authenticated_context;
use proxiima_core::verbs::goal_write::{
    ChildGoalDraft, DecomposeGoalOutcome, GoalAuthorship, GoalCreateRequest, GoalEvidenceRef,
    GoalTopologyWrite, GoalTransitionKind, GoalWriteOutcome, IdempotencyKey,
};
use proxiima_core::{
    AuthPath, AuthzContext, GoalDecomposeRequest, GoalId, OwnerId, PendingWork, UserId,
};
use proxiima_storage_pg::{
    PgMigrationStorage, PgPlatformScope, PgPoolConfig, PgSidecarRegistry, PgStorage, PgTuning,
    register_core_pg_sidecars,
};
use sqlx::SqlSafeStr;
use sqlx::migrate::{Migration, MigrationType, Migrator};
use sqlx::{FromRow, Postgres, Row};
use std::borrow::Cow;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use uuid::Uuid;

const SPIICE: &str = "evolution-goal-test";
const V1_ID: &str = "evolution-goal-test/goal-v1";
const V2_ID: &str = "evolution-goal-test/goal-v2";
const V1_TABLE: &str = "evolution_goal_test.goal_v1";
const V2_TABLE: &str = "evolution_goal_test.goal_v2";
const V4_ID: &str = "evolution-goal-test/later-v1";
const V4_TABLE: &str = "evolution_goal_test.goal_v4";
const ANCHOR: i64 = 2_026_110_600_101;
const ANCHOR_STEP: i64 = 2_026_110_600_103;
/// After `ANCHOR`, whose owner-RLS installer classifies only the Goal
/// sidecars: the sidecars of the evidence Facts, and the anchor of `EV_BASIS`.
const ANCHOR_BASIS: i64 = 2_026_110_600_102;
const BASIS_V1_TABLE: &str = "evolution_goal_test.basis_v1";
const BASIS_V2_TABLE: &str = "evolution_goal_test.basis_v2";
/// The source the Goal spiice ingests its evidence Facts from; one source
/// lets two of them merge (`validate_fact_merges`).
const BASIS_FEED: &str = "evolution-goal-test/basis-feed";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
struct GoalV1 {
    key: String,
}
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
struct GoalV2 {
    key: String,
    label: String,
}
/// What a later step moves `GoalV2` to.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
struct GoalV4 {
    key: String,
}

macro_rules! goal_payload {
    ($ty:ty, $id:expr, $version:expr, $table:literal) => {
        impl GoalPayload for $ty {
            const SCHEMA_ID: &'static str = $id;
            const SCHEMA_VERSION: u32 = $version;
            fn sidecar_table() -> Option<&'static str> {
                Some($table)
            }
            fn goal_key(&self) -> Vec<u8> {
                let mut b = PayloadKeyBuilder::new(Self::SCHEMA_ID, Self::SCHEMA_VERSION);
                b.field_str("key", &self.key);
                b.finish()
            }
        }
        impl proxiima::spiice::PayloadProjection for $ty {
            const KEY_FIELDS: &'static [proxiima::spiice::KeyField<Self>] = &[];
            fn display(&self) -> proxiima::spiice::PayloadDisplay {
                proxiima::spiice::PayloadDisplay {
                    body: Some(self.key.clone()),
                    ..Default::default()
                }
            }
            fn durable(&self) -> Result<proxiima::spiice::DurablePayload, String> {
                let mut b = proxiima::spiice::DurablePayloadBuilder::new();
                b.field("key", &self.key)?;
                Ok(b.finish())
            }
        }
    };
}
goal_payload!(GoalV1, V1_ID, 1, "evolution_goal_test.goal_v1");
goal_payload!(GoalV2, V2_ID, 2, "evolution_goal_test.goal_v2");
goal_payload!(GoalV4, V4_ID, 1, "evolution_goal_test.goal_v4");

/// An evidence Fact the Goal spiice writes (#847). `fate` says what the
/// evidence evolution (`EV_BASIS`) does with it: `stay` keeps its id,
/// `readmit` gives it a new one and `merge` merges every such Fact into one.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct BasisV1 {
    key: String,
    fate: String,
}
/// `BasisV1` after the evidence evolution.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct BasisV2 {
    key: String,
    fate: String,
}

macro_rules! basis_payload {
    ($ty:ty, $id:literal, $version:literal, $table:literal) => {
        impl proxiima::spiice::FactPayload for $ty {
            const SCHEMA_ID: &'static str = $id;
            const SCHEMA_VERSION: u32 = $version;
            const LISTENABLE: bool = true;
            fn receipt_key(&self) -> Vec<u8> {
                let mut key = PayloadKeyBuilder::new(Self::SCHEMA_ID, Self::SCHEMA_VERSION);
                key.field_str("key", &self.key);
                key.finish()
            }
            fn render(&self) -> String {
                self.key.clone()
            }
            fn sidecar_table() -> Option<&'static str> {
                Some($table)
            }
            fn json_schema() -> Option<serde_json::Value> {
                Some(serde_json::json!({
                    "type": "object",
                    "required": ["key", "fate"],
                    "properties": {"key": {"type": "string"}, "fate": {"type": "string"}}
                }))
            }
        }
        impl proxiima::spiice::PayloadProjection for $ty {
            const KEY_FIELDS: &'static [proxiima::spiice::KeyField<Self>] = &[];
            fn display(&self) -> proxiima::spiice::PayloadDisplay {
                proxiima::spiice::PayloadDisplay {
                    body: Some(self.key.clone()),
                    ..Default::default()
                }
            }
            fn durable(&self) -> Result<proxiima::spiice::DurablePayload, String> {
                let mut b = proxiima::spiice::DurablePayloadBuilder::new();
                b.field("key", &self.key)?.field("fate", &self.fate)?;
                Ok(b.finish())
            }
        }
    };
}
basis_payload!(
    BasisV1,
    "evolution-goal-test/basis-v1",
    1,
    "evolution_goal_test.basis_v1"
);
basis_payload!(
    BasisV2,
    "evolution-goal-test/basis-v2",
    2,
    "evolution_goal_test.basis_v2"
);
proxiima::spiice::pg_sidecar! { payload: BasisV1, row: BasisV1Row, kinds: [Fact], table: "evolution_goal_test.basis_v1", key: t, fields: { key => key: (text), fate => fate: (text), } }
proxiima::spiice::pg_sidecar! { payload: BasisV2, row: BasisV2Row, kinds: [Fact], table: "evolution_goal_test.basis_v2", key: t, fields: { key => key: (text), fate => fate: (text), } }

#[derive(Debug)]
struct GoalRow {
    key: String,
}
impl<'r> FromRow<'r, sqlx::postgres::PgRow> for GoalRow {
    fn from_row(row: &'r sqlx::postgres::PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            key: row.try_get("key")?,
        })
    }
}

macro_rules! goal_sidecar {
    ($ty:ty, $table:literal) => {
        impl PgGoalSidecar for $ty {
            fn insert_goal_sidecar<'t>(
                &'t self,
                tx: &'t mut sqlx::Transaction<'_, Postgres>,
                id: GoalId,
            ) -> proxiima::spiice::PgSidecarFuture<'t> {
                Box::pin(async move {
                    sqlx::query(concat!("INSERT INTO ", $table, " (t,key) VALUES ($1,$2)"))
                        .bind(id.into_inner())
                        .bind(&self.key)
                        .execute(tx.as_mut())
                        .await
                        .map_err(proxiima_storage_pg::map_err)?;
                    Ok(())
                })
            }
            fn copy_goal_sidecar<'t>(
                tx: &'t mut sqlx::Transaction<'_, Postgres>,
                id: GoalId,
                source: GoalId,
            ) -> proxiima::spiice::PgSidecarFuture<'t> {
                Box::pin(async move {
                    sqlx::query(concat!(
                        "INSERT INTO ",
                        $table,
                        " (t,key) SELECT $1,key FROM ",
                        $table,
                        " WHERE t=$2"
                    ))
                    .bind(id.into_inner())
                    .bind(source.into_inner())
                    .execute(tx.as_mut())
                    .await
                    .map_err(proxiima_storage_pg::map_err)?;
                    Ok(())
                })
            }
        }
    };
}
goal_sidecar!(GoalV1, "evolution_goal_test.goal_v1");
goal_sidecar!(GoalV2, "evolution_goal_test.goal_v2");
goal_sidecar!(GoalV4, "evolution_goal_test.goal_v4");

impl PgMigrationGoalPayload for GoalV1 {
    fn load<'a>(
        mut ctx: PgSidecarReadCtx<'a>,
        ids: &'a [GoalId],
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Vec<(GoalId, GoalV1)>, proxiima_core::StorageError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let mut out = Vec::new();
            for id in ids {
                if let Some(row) = ctx
                    .reborrow()
                    .fetch_optional_by_memory_id::<GoalRow>(
                        "SELECT t,key FROM evolution_goal_test.goal_v1 WHERE t=$1",
                        proxiima_core::MemoryId::new(id.into_inner()),
                    )
                    .await?
                {
                    out.push((*id, GoalV1 { key: row.key }));
                }
            }
            Ok(out)
        })
    }
}

impl PgMigrationGoalPayload for GoalV2 {
    fn load<'a>(
        mut ctx: PgSidecarReadCtx<'a>,
        ids: &'a [GoalId],
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Vec<(GoalId, GoalV2)>, proxiima_core::StorageError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let mut out = Vec::new();
            for id in ids {
                if let Some(row) = ctx
                    .reborrow()
                    .fetch_optional_by_memory_id::<GoalRow>(
                        "SELECT t,key FROM evolution_goal_test.goal_v2 WHERE t=$1",
                        proxiima_core::MemoryId::new(id.into_inner()),
                    )
                    .await?
                {
                    out.push((
                        *id,
                        GoalV2 {
                            key: row.key,
                            label: "v2".into(),
                        },
                    ));
                }
            }
            Ok(out)
        })
    }
}

static SURFACE_V1: Surface = Surface {
    table: V1_TABLE,
    key: KeyShape::GoalT { column: "t" },
    owner_column: None,
    transfer: TransferRule::StaysOnKey,
    erase: EraseRule::ByKey,
    export: ExportRule::Rows,
    import: proxiima_core::spiice::ImportRule::Taken,
    forget: ForgetRule::DeleteWithMemory,
    lexical_language_column: None,
    counter: CounterRule::Counted("sidecar_rows"),
    completeness: Some(DbConstraint {
        relation: V1_TABLE,
        name: "goal_v1_t_fkey",
    }),
};
static SURFACE_V2: Surface = Surface {
    table: V2_TABLE,
    key: KeyShape::GoalT { column: "t" },
    owner_column: None,
    transfer: TransferRule::StaysOnKey,
    erase: EraseRule::ByKey,
    export: ExportRule::Rows,
    import: proxiima_core::spiice::ImportRule::Taken,
    forget: ForgetRule::DeleteWithMemory,
    lexical_language_column: None,
    counter: CounterRule::Counted("sidecar_rows"),
    completeness: Some(DbConstraint {
        relation: V2_TABLE,
        name: "goal_v2_t_fkey",
    }),
};
static C1: SchemaContract = SchemaContract {
    id: SchemaRef::new(SPIICE, "goal", 1),
    kind: proxiima_core::verbs::schema::PayloadKind::Goal,
    sidecar_table: Some(V1_TABLE),
    search: SearchProjectionDecl::None {
        why: "receipt",
        tag_column: None,
    },
    embedding: EmbeddingRecipe::Never { why: "receipt" },
    transfer: TransferRule::StaysOnKey,
    provenance: Provenance::None,
    surfaces: &[SURFACE_V1],
    natural_key_columns: proxiima_core::NaturalKeyDeclaration::EMPTY,
};
static C2: SchemaContract = SchemaContract {
    id: SchemaRef::new(SPIICE, "goal", 2),
    kind: proxiima_core::verbs::schema::PayloadKind::Goal,
    sidecar_table: Some(V2_TABLE),
    search: SearchProjectionDecl::None {
        why: "receipt",
        tag_column: None,
    },
    embedding: EmbeddingRecipe::Never { why: "receipt" },
    transfer: TransferRule::StaysOnKey,
    provenance: Provenance::None,
    surfaces: &[SURFACE_V2],
    natural_key_columns: proxiima_core::NaturalKeyDeclaration::EMPTY,
};
static SURFACE_V4: Surface = Surface {
    table: V4_TABLE,
    key: KeyShape::GoalT { column: "t" },
    owner_column: None,
    transfer: TransferRule::StaysOnKey,
    erase: EraseRule::ByKey,
    export: ExportRule::Rows,
    import: proxiima_core::spiice::ImportRule::Taken,
    forget: ForgetRule::DeleteWithMemory,
    lexical_language_column: None,
    counter: CounterRule::Counted("sidecar_rows"),
    completeness: Some(DbConstraint {
        relation: V4_TABLE,
        name: "goal_v4_t_fkey",
    }),
};
static C4: SchemaContract = SchemaContract {
    id: SchemaRef::new(SPIICE, "later", 1),
    kind: proxiima_core::verbs::schema::PayloadKind::Goal,
    sidecar_table: Some(V4_TABLE),
    search: SearchProjectionDecl::None {
        why: "receipt",
        tag_column: None,
    },
    embedding: EmbeddingRecipe::Never { why: "receipt" },
    transfer: TransferRule::StaysOnKey,
    provenance: Provenance::None,
    surfaces: &[SURFACE_V4],
    natural_key_columns: proxiima_core::NaturalKeyDeclaration::EMPTY,
};
/// `GoalV2` to `GoalV4`.
static EV_STEP: SchemaEvolution = SchemaEvolution::new(
    "goal-v2-to-later",
    &[C2],
    &[C4],
    ANCHOR_STEP,
    &[],
    "move goals again",
    "redeploy the later consumer",
);
static EV: SchemaEvolution = SchemaEvolution::new(
    "goal-v1-to-v2",
    &[C1],
    &[C2],
    ANCHOR,
    &[],
    "change goal representation",
    "redeploy v2",
);

macro_rules! basis_contract {
    ($surface:ident, $contract:ident, $table:expr, $constraint:literal, $version:literal) => {
        static $surface: Surface = Surface {
            table: $table,
            key: KeyShape::MemoryT { column: "t" },
            owner_column: None,
            transfer: TransferRule::StaysOnKey,
            erase: EraseRule::ByKey,
            export: ExportRule::Rows,
            import: proxiima_core::spiice::ImportRule::Taken,
            forget: ForgetRule::DumpThenDelete,
            lexical_language_column: None,
            counter: CounterRule::Counted("sidecar_rows"),
            completeness: Some(DbConstraint {
                relation: $table,
                name: $constraint,
            }),
        };
        static $contract: SchemaContract = SchemaContract {
            id: SchemaRef::new(SPIICE, "basis", $version),
            kind: proxiima_core::verbs::schema::PayloadKind::Fact,
            sidecar_table: Some($table),
            search: SearchProjectionDecl::None {
                why: "receipt",
                tag_column: None,
            },
            embedding: EmbeddingRecipe::Never { why: "receipt" },
            transfer: TransferRule::StaysOnKey,
            provenance: Provenance::None,
            surfaces: &[$surface],
            natural_key_columns: proxiima_core::NaturalKeyDeclaration::EMPTY,
        };
    };
}
basis_contract!(SURFACE_B1, B1, BASIS_V1_TABLE, "basis_v1_t_fkey", 1);
basis_contract!(SURFACE_B2, B2, BASIS_V2_TABLE, "basis_v2_t_fkey", 2);

/// #847: one evolution whose sources are the Goal and its evidence Facts, so
/// it can give an evidence memory a new id together with the Goal that pins it.
static EV_BASIS: SchemaEvolution = SchemaEvolution::new(
    "goal-and-basis-v1-to-v2",
    &[C1, B1],
    &[C2, B2],
    ANCHOR_BASIS,
    &[],
    "change goal and evidence representation",
    "redeploy v2",
);

static OLD_CONTRACT: SpiiceContract = SpiiceContract {
    spiice_id: SPIICE,
    ordinal: 41,
    schemas: &[C1],
    evolutions: &[],
    retired_facts: &[],
    state_surfaces: &[],
    scopes: &[],
    kernel_surfaces: &[],
    tools: &[],
    resources: &[],
    projection: ProjectionDecl::None { why: "receipt" },
    bespoke_erase_legs: &[],
    bespoke_transfer_legs: &[],
};
static NEW_CONTRACT: SpiiceContract = SpiiceContract {
    spiice_id: SPIICE,
    ordinal: 41,
    schemas: &[C2],
    evolutions: &[EV],
    retired_facts: &[],
    state_surfaces: &[],
    scopes: &[],
    kernel_surfaces: &[],
    tools: &[],
    resources: &[],
    projection: ProjectionDecl::None { why: "receipt" },
    bespoke_erase_legs: &[],
    bespoke_transfer_legs: &[],
};

static STEP_CONTRACT: SpiiceContract = SpiiceContract {
    spiice_id: SPIICE,
    ordinal: 41,
    schemas: &[C4],
    evolutions: &[EV, EV_STEP],
    retired_facts: &[],
    state_surfaces: &[],
    scopes: &[],
    kernel_surfaces: &[],
    tools: &[],
    resources: &[],
    projection: ProjectionDecl::None { why: "receipt" },
    bespoke_erase_legs: &[],
    bespoke_transfer_legs: &[],
};

static OLD_BASIS_CONTRACT: SpiiceContract = SpiiceContract {
    spiice_id: SPIICE,
    ordinal: 41,
    schemas: &[C1, B1],
    evolutions: &[],
    retired_facts: &[],
    state_surfaces: &[],
    scopes: &[],
    kernel_surfaces: &[],
    tools: &[],
    resources: &[],
    projection: ProjectionDecl::None { why: "receipt" },
    bespoke_erase_legs: &[],
    bespoke_transfer_legs: &[],
};
static NEW_BASIS_CONTRACT: SpiiceContract = SpiiceContract {
    spiice_id: SPIICE,
    ordinal: 41,
    schemas: &[C2, B2],
    evolutions: &[EV_BASIS],
    retired_facts: &[],
    state_surfaces: &[],
    scopes: &[],
    kernel_surfaces: &[],
    tools: &[],
    resources: &[],
    projection: ProjectionDecl::None { why: "receipt" },
    bespoke_erase_legs: &[],
    bespoke_transfer_legs: &[],
};

/// The Goal spiice with its evidence Facts, before or after `EV_BASIS`.
fn register_basis(r: &mut SpiiceRegistry, old: bool) -> Result<(), SpiiceRegistryError> {
    r.try_add_spiice(SpiiceDescriptor {
        spiice_id: SPIICE.into(),
        display_name: SPIICE.into(),
        package_version: "0".into(),
        author: None,
        provenance: SpiiceProvenance::Builtin,
    })?;
    if old {
        r.try_add_goal_schema::<GoalV1>()?;
        r.try_add_fact_schema::<BasisV1>()?;
        r.try_add_contract(&OLD_BASIS_CONTRACT)
    } else {
        r.try_add_goal_schema::<GoalV2>()?;
        r.try_add_fact_schema::<BasisV2>()?;
        r.try_add_contract(&NEW_BASIS_CONTRACT)
    }
}

/// `migrator`, then the evidence Facts' sidecars.
fn basis_migrator() -> Migrator {
    let mut base = migrator();
    base.migrations.to_mut().push(
        Migration::new(
            ANCHOR_BASIS,
            Cow::Borrowed("evidence sidecars"),
            MigrationType::Simple,
            "CREATE TABLE IF NOT EXISTS evolution_goal_test.basis_v1 (
                 t uuid PRIMARY KEY REFERENCES proxiima_core.memory(t) ON DELETE CASCADE,
                 key text NOT NULL, fate text NOT NULL
             );
             CREATE TABLE IF NOT EXISTS evolution_goal_test.basis_v2 (
                 t uuid PRIMARY KEY REFERENCES proxiima_core.memory(t) ON DELETE CASCADE,
                 key text NOT NULL, fate text NOT NULL
             );
             SELECT proxiima_core.install_sidecar('evolution_goal_test', 'basis_v1', 'evolution-goal-test');
             SELECT proxiima_core.install_sidecar('evolution_goal_test', 'basis_v2', 'evolution-goal-test');"
                .into_sql_str(),
            false,
        ),
    );
    base
}

fn register(r: &mut SpiiceRegistry, old: bool) -> Result<(), SpiiceRegistryError> {
    r.try_add_spiice(SpiiceDescriptor {
        spiice_id: SPIICE.into(),
        display_name: SPIICE.into(),
        package_version: "0".into(),
        author: None,
        provenance: SpiiceProvenance::Builtin,
    })?;
    if old {
        r.try_add_goal_schema::<GoalV1>()?;
        r.try_add_contract(&OLD_CONTRACT)
    } else {
        r.try_add_goal_schema::<GoalV2>()?;
        r.try_add_contract(&NEW_CONTRACT)
    }
}
struct AppOld;
struct AppNew;
impl SpiiceBundle for AppOld {
    fn register(r: &mut SpiiceRegistry) -> Result<(), SpiiceRegistryError> {
        register(r, true)
    }
    fn register_pg_sidecars(r: &mut PgSidecarRegistry) {
        r.add_goal::<GoalV1>();
    }
    fn migrators() -> Vec<NamedMigrator> {
        vec![NamedMigrator::new(SPIICE, migrator())]
    }
}
impl SpiiceBundle for AppNew {
    fn register(r: &mut SpiiceRegistry) -> Result<(), SpiiceRegistryError> {
        register(r, false)
    }
    fn register_pg_sidecars(r: &mut PgSidecarRegistry) {
        r.add_goal::<GoalV2>();
        let mut m = PgMigrationSchemas::new();
        m.add_goal_source::<GoalV1>();
        m.add_goal::<GoalV2>();
        r.add_evolution(PgSchemaEvolution::new(&EV, m, evolve));
    }
    fn migrators() -> Vec<NamedMigrator> {
        vec![NamedMigrator::new(SPIICE, migrator())]
    }
}
fn migrator() -> Migrator {
    let mut s = PgSidecarRegistry::new();
    register_core_pg_sidecars(&mut s);
    s.add_goal::<GoalV1>();
    s.add_goal::<GoalV2>();
    let mut m = PgMigrationSchemas::new();
    m.add_goal_source::<GoalV1>();
    m.add_goal::<GoalV2>();
    s.add_evolution(PgSchemaEvolution::new(&EV, m, evolve));
    // Raw INSERT: no installer registers a Goal sidecar (`install_sidecar` keys
    // the table to `proxiima_core.memory`).
    let sql = "CREATE SCHEMA IF NOT EXISTS evolution_goal_test;
         CREATE TABLE IF NOT EXISTS evolution_goal_test.goal_v1 (
             t uuid PRIMARY KEY REFERENCES proxiima_core.goal(t) ON DELETE CASCADE,
             key text NOT NULL
         );
         CREATE TABLE IF NOT EXISTS evolution_goal_test.goal_v2 (
             t uuid PRIMARY KEY REFERENCES proxiima_core.goal(t) ON DELETE CASCADE,
             key text NOT NULL
         );
         INSERT INTO proxiima_core.spiice_surface(table_name, spiice_id)
             VALUES ('evolution_goal_test.goal_v1','evolution-goal-test'),
                    ('evolution_goal_test.goal_v2','evolution-goal-test')
             ON CONFLICT DO NOTHING;
         SELECT proxiima_core.install_owner_rls(
             'evolution_goal_test', ARRAY[]::text[],
             ARRAY['goal_v1', 'goal_v2']::text[], ARRAY[]::text[]);";
    Migrator {
        migrations: Cow::Owned(vec![Migration::new(
            ANCHOR,
            Cow::Borrowed("goal sidecars"),
            MigrationType::Simple,
            sql.into_sql_str(),
            false,
        )]),
        ..Migrator::DEFAULT
    }
}
fn evolve(
    input: &proxiima::spiice::MigrationInput,
    plan: &mut proxiima::spiice::MigrationPlan,
) -> Result<(), proxiima_core::StorageError> {
    for source in input.goals() {
        let old = source
            .payload::<GoalV1>()
            .ok_or_else(|| proxiima_core::StorageError::Internal("missing GoalV1".into()))?;
        let payload = GoalPayloadWrite::from_payload(
            source.title(),
            source.text().unwrap_or("goal"),
            GoalV2 {
                key: old.key.clone(),
                label: "v2".into(),
            },
        )
        .map_err(|e| proxiima_core::StorageError::Internal(e.to_string()))?;
        let id = plan.goal(source, payload, MigrationPlacement::RETAIN, source.pins())?;
        plan.map_goal(source, id, &[])?;
    }
    Ok(())
}

async fn storage(
    url: &str,
    platform: &str,
    registry: &proxiima_core::SpiiceRegistryFrozen,
    sidecars: PgSidecarRegistry,
) -> PgStorage {
    let pool = sqlx::PgPool::connect(platform).await.unwrap();
    let scope = PgPlatformScope::new(pool, &["proxiima_core", "evolution_goal_test"])
        .await
        .unwrap();
    PgStorage::connect_with_config(
        url,
        PgPoolConfig {
            max_connections: 4,
            ..Default::default()
        },
        PgTuning::default(),
        scope,
        0,
    )
    .await
    .unwrap()
    .with_sidecars(sidecars.freeze_against(registry).unwrap())
    .await
    .unwrap()
    .with_spiices(registry)
}

async fn create_and_modify_old_goal(
    engine: &proxiima_core::Engine,
    authz: &AuthzContext,
    owner: OwnerId,
    topology: &GoalTopologyWrite,
    request: &IdempotencyKey,
) -> (GoalWriteOutcome, GoalWriteOutcome) {
    let first = engine
        .create_goal(
            authz,
            GoalCreateRequest {
                owner,
                topology: topology.clone(),
                title: "goal".into(),
                text: "body".into(),
                payload: GoalV1 { key: "same".into() },
                request_id: request.clone(),
                authorship: GoalAuthorship::User,
                author_self_perspective_id: None,
            },
        )
        .await
        .unwrap();
    let modified = engine
        .modify_goal(
            authz,
            &GoalModifyRequest {
                prerequisites: None,
                owner,
                prior_goal_id: first.goal_id,
                replacement: GoalPayloadWrite::from_payload(
                    "goal 2",
                    "body 2",
                    GoalV1 {
                        key: "same-2".into(),
                    },
                )
                .unwrap(),
                authorship: GoalAuthorship::User,
                request_id: IdempotencyKey::new("goal-modify-evolution").unwrap(),
                author_self_perspective_id: None,
                // `[]` clears the evidence the create declared.
                evidence: Some(Vec::new()),
                motivated_by: None,
            },
        )
        .await
        .unwrap();
    (first, modified)
}

const CHILD_KEYS: [&str; 2] = ["goal-child-evolution-a", "goal-child-evolution-b"];

/// The decomposition of `parent` under [`CHILD_KEYS`], each child built by `payload`.
fn decomposition<P: GoalPayload>(
    owner: OwnerId,
    parent: GoalId,
    topology: &GoalTopologyWrite,
    payload: impl Fn(&str) -> P,
) -> GoalDecomposeRequest {
    GoalDecomposeRequest {
        owner,
        parent_goal_id: parent,
        authorship: GoalAuthorship::User,
        topology: topology.clone(),
        children: proxiima_core::verbs::goal_write::ChildGoalDrafts::new(
            CHILD_KEYS
                .into_iter()
                .map(|key| ChildGoalDraft {
                    prerequisites: proxiima_core::GoalPrerequisites::default(),
                    payload: GoalPayloadWrite::from_payload(key, "child", payload(key)).unwrap(),
                    evidence: Vec::new(),
                    request_id: IdempotencyKey::new(key).unwrap(),
                })
                .collect(),
        )
        .expect("admitted children"),
        author_self_perspective_id: None,
    }
}

#[tokio::test]
async fn goal_schema_evolution_preserves_ids_series_sidecars_and_replay() {
    let db = split_core_db::clone_split_core_db("proxiima_goal_evolution")
        .await
        .expect("PG required");
    let platform = db.platform_url().to_owned();
    let runtime = db.runtime_url().to_owned();
    let mut ro = SpiiceRegistry::new();
    register(&mut ro, true).unwrap();
    let ro = ro.try_freeze().unwrap();
    let pg = PgMigrationStorage::connect_with_config(
        &platform,
        PgPoolConfig::default(),
        PgTuning::default(),
    )
    .await
    .unwrap();
    let so = {
        let mut s = PgSidecarRegistry::new();
        register_core_pg_sidecars(&mut s);
        s.add_goal::<GoalV1>();
        s
    };
    let fo = so.clone().freeze_against(&ro).unwrap();
    proxiima::run_core_and_spiice_migrations(&pg, AppOld::migrators(), &fo)
        .await
        .unwrap();
    pg.initialize_store_number(0).await.unwrap();
    let owner = OwnerId::new(Uuid::now_v7());
    // The Owner is a person (`insert_owner`), who writes its own Goals: a
    // role on another person's space is held through no stored membership.
    let authz = authenticated_context(AuthzContext::for_subject(
        UserId::new(owner.into_inner()),
        AuthPath::HostBearer,
    ));
    let admin = sqlx::PgPool::connect(&db.admin_url()).await.unwrap();
    insert_owner(&admin, owner).await;
    let old = storage(&runtime, &platform, &ro, so).await;
    let basis = proxiima_storage_pg::test_fixtures::TestNote::new("basis", "the goal's basis")
        .create(&old, owner)
        .await
        .unwrap()
        .memory_id;
    let engine = proxiima_core::Engine::new_or_panic_for_tests(ro, Arc::new(old).storage_ports());
    let topology = GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new()).unwrap();
    let evidenced =
        GoalTopologyWrite::new(Vec::new(), Vec::new(), vec![GoalEvidenceRef::new(basis)]).unwrap();
    let request = IdempotencyKey::new("goal-create-evolution").unwrap();
    let (first, modified) =
        create_and_modify_old_goal(&engine, &authz, owner, &evidenced, &request).await;
    let decomposed = engine
        .decompose_goal(
            &authz,
            &decomposition(owner, modified.goal_id, &topology, |key| GoalV1 {
                key: key.into(),
            }),
        )
        .await
        .unwrap();
    let evidence = created_evidence(&admin, owner, basis, &first, &modified).await;
    let mut rn = SpiiceRegistry::new();
    register(&mut rn, false).unwrap();
    let rn = rn.try_freeze().unwrap();
    let sn = {
        let mut s = PgSidecarRegistry::new();
        register_core_pg_sidecars(&mut s);
        s.add_goal::<GoalV2>();
        let mut m = PgMigrationSchemas::new();
        m.add_goal_source::<GoalV1>();
        m.add_goal::<GoalV2>();
        s.add_evolution(PgSchemaEvolution::new(&EV, m, evolve));
        s
    };
    let fn_ = sn.clone().freeze_against(&rn).unwrap();
    proxiima::run_core_and_spiice_migrations(&pg, AppNew::migrators(), &fn_)
        .await
        .unwrap();
    finish_goal_evolution(GoalEvolutionFinish {
        runtime,
        platform,
        rn,
        sn,
        owner,
        authz,
        topology,
        evidenced,
        request,
        first,
        modified,
        decomposed,
        evidence,
        admin,
    })
    .await;
}

struct GoalEvolutionFinish {
    runtime: String,
    platform: String,
    rn: proxiima_core::SpiiceRegistryFrozen,
    sn: PgSidecarRegistry,
    owner: OwnerId,
    authz: AuthzContext,
    topology: GoalTopologyWrite,
    /// The create's topology: it declares the basis as evidence.
    evidenced: GoalTopologyWrite,
    request: IdempotencyKey,
    first: GoalWriteOutcome,
    modified: GoalWriteOutcome,
    decomposed: DecomposeGoalOutcome,
    /// [`goal_evidence_rows`] before the evolution.
    evidence: Vec<GoalEvidenceRow>,
    admin: sqlx::PgPool,
}

/// One Goal version: its row's `evidence_t` and `evidence_cleared`, and the
/// evidence `proxiima_core.goal_evidence_in_force` replays at it, each handle
/// with the version that declared it.
type GoalEvidenceRow = (Uuid, Vec<Uuid>, bool, Vec<(Uuid, Uuid)>);
/// [`GoalEvidenceRow`] as the query returns it: the replay as two arrays.
type GoalEvidenceRowDb = (Uuid, Vec<Uuid>, bool, Vec<Uuid>, Vec<Uuid>);

/// The rows before the evolution: the create declares the basis and the
/// modify clears it.
async fn created_evidence(
    admin: &sqlx::PgPool,
    owner: OwnerId,
    basis: proxiima_core::MemoryId,
    first: &GoalWriteOutcome,
    modified: &GoalWriteOutcome,
) -> Vec<GoalEvidenceRow> {
    let evidence = goal_evidence_rows(admin, owner).await;
    let (basis, first) = (basis.into_inner(), first.goal_id.into_inner());
    assert_eq!(
        evidence[..2],
        [
            (first, vec![basis], false, vec![(basis, first)]),
            (modified.goal_id.into_inner(), vec![], true, vec![]),
        ],
        "the create declares the basis and the modify clears it"
    );
    evidence
}

/// `Proxiima.Goals.rowStatement`: every evolved version keeps its row's
/// declaration and cleared mark, so the series replays as before, and a
/// later pause and resume keep the cleared list in force.
async fn assert_evolved_evidence(
    admin: &sqlx::PgPool,
    owner: OwnerId,
    before: &[GoalEvidenceRow],
    resumed: GoalId,
) {
    let after = goal_evidence_rows(admin, owner).await;
    let kept: Vec<_> = after
        .iter()
        .filter(|row| before.iter().any(|old| old.0 == row.0))
        .cloned()
        .collect();
    assert_eq!(kept, before, "the evolution keeps each version's evidence");
    let resumed = after
        .iter()
        .find(|row| row.0 == resumed.into_inner())
        .expect("the resumed version");
    assert_eq!(resumed.3, Vec::new(), "the cleared list stays in force");
}

/// [`GoalEvidenceRow`] for every Goal version of `owner`, in `t` order.
async fn goal_evidence_rows(admin: &sqlx::PgPool, owner: OwnerId) -> Vec<GoalEvidenceRow> {
    let rows: Vec<GoalEvidenceRowDb> = sqlx::query_as(
        "SELECT g.t, g.evidence_t, g.evidence_cleared,
                coalesce(array_agg(e.memory_t ORDER BY e.ordinal)
                    FILTER (WHERE e.memory_t IS NOT NULL), '{}'),
                coalesce(array_agg(e.declared_by ORDER BY e.ordinal)
                    FILTER (WHERE e.memory_t IS NOT NULL), '{}')
           FROM proxiima_core.goal g
           LEFT JOIN LATERAL proxiima_core.goal_evidence_in_force(g.handle, g.t) e ON true
          WHERE g.owner_id = $1
          GROUP BY g.t, g.evidence_t, g.evidence_cleared
          ORDER BY g.t",
    )
    .bind(owner.into_inner())
    .fetch_all(admin)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(t, list, cleared, memories, declared_by)| {
            (
                t,
                list,
                cleared,
                memories.into_iter().zip(declared_by).collect(),
            )
        })
        .collect()
}

async fn insert_owner(admin: &sqlx::PgPool, owner: OwnerId) {
    proxiima_storage_pg::test_fixtures::create_user(
        admin,
        proxiima_core::UserId::new(owner.into_inner()),
    )
    .await
    .unwrap();
}

/// `Proxiima.SchemaEvolution.identityRoutes`: the decomposition's retry in
/// the migrated representation replays its whole batch.
async fn assert_migrated_batch_replays(
    engine: &proxiima_core::Engine,
    authz: &AuthzContext,
    owner: OwnerId,
    parent: GoalId,
    topology: &GoalTopologyWrite,
    decomposed: &DecomposeGoalOutcome,
) {
    let redecomposed = engine
        .decompose_goal(
            authz,
            &decomposition(owner, parent, topology, |key| GoalV2 {
                key: key.into(),
                label: "v2".into(),
            }),
        )
        .await
        .unwrap();
    assert!(redecomposed.idempotent_replay, "a migrated batch replays");
    let ids = |outcome: &DecomposeGoalOutcome| {
        outcome
            .children
            .iter()
            .map(|child| child.outcome.goal_id)
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&redecomposed), ids(decomposed));
}

async fn finish_goal_evolution(finish: GoalEvolutionFinish) {
    let GoalEvolutionFinish {
        runtime,
        platform,
        rn,
        sn,
        owner,
        authz,
        topology,
        evidenced,
        request,
        first,
        modified,
        decomposed,
        evidence,
        admin,
    } = finish;
    let new = storage(runtime.as_str(), platform.as_str(), &rn, sn).await;
    let engine2 = proxiima_core::Engine::new_or_panic_for_tests(rn, Arc::new(new).storage_ports());
    let replay = engine2
        .create_goal(
            &authz,
            GoalCreateRequest {
                owner,
                topology: evidenced,
                title: "goal".into(),
                text: "body".into(),
                payload: GoalV2 {
                    key: "same".into(),
                    label: "v2".into(),
                },
                request_id: request,
                authorship: GoalAuthorship::User,
                author_self_perspective_id: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(replay.goal_id, first.goal_id);
    assert_eq!(modified.goal_handle, first.goal_handle);
    assert_migrated_batch_replays(
        &engine2,
        &authz,
        owner,
        modified.goal_id,
        &topology,
        &decomposed,
    )
    .await;

    let paused = engine2
        .transition_goal(
            &authz,
            &proxiima_core::GoalTransitionRequest {
                owner,
                prior_goal_id: modified.goal_id,
                transition: GoalTransitionKind::Pause {
                    pending: PendingWork::Keep,
                    reason: proxiima_core::PauseReason::new("post-evolution pause")
                        .expect("valid reason"),
                },
                authorship: GoalAuthorship::User,
                request_id: IdempotencyKey::new("goal-pause-after-evolution").unwrap(),
                author_self_perspective_id: None,
            },
        )
        .await
        .unwrap();
    let resumed = engine2
        .transition_goal(
            &authz,
            &proxiima_core::GoalTransitionRequest {
                owner,
                prior_goal_id: paused.goal_id,
                transition: GoalTransitionKind::Resume,
                authorship: GoalAuthorship::User,
                request_id: IdempotencyKey::new("goal-resume-after-evolution").unwrap(),
                author_self_perspective_id: None,
            },
        )
        .await
        .unwrap();
    assert_ne!(paused.goal_id, replay.goal_id);
    assert_ne!(resumed.goal_id, paused.goal_id);
    let ids: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT t,schema_id FROM proxiima_core.goal WHERE owner_id=$1 ORDER BY t")
            .bind(owner.into_inner())
            .fetch_all(&admin)
            .await
            .unwrap();
    assert_eq!(ids.len(), 6);
    assert!(ids.iter().all(|(_, s)| s == V2_ID));
    assert_sidecar_rows(&admin, 0, 6).await;
    assert_evolved_evidence(&admin, owner, &evidence, resumed.goal_id).await;
}

/// The old and the new sidecar table hold `old` and `new` rows.
async fn assert_sidecar_rows(admin: &sqlx::PgPool, old: i64, new: i64) {
    // A Goal's search row names the schema the Goal has.
    let astray: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM proxiima_core.goal g
           LEFT JOIN proxiima_core.goal_projection p
             ON p.memory_id = g.t AND p.schema_id = g.schema_id
          WHERE p.memory_id IS NULL",
    )
    .fetch_one(admin)
    .await
    .expect("search rows");
    assert_eq!(astray, 0);
    let old_count: i64 = sqlx::query_scalar("SELECT count(*) FROM evolution_goal_test.goal_v1")
        .fetch_one(admin)
        .await
        .unwrap();
    let new_count: i64 = sqlx::query_scalar("SELECT count(*) FROM evolution_goal_test.goal_v2")
        .fetch_one(admin)
        .await
        .unwrap();
    assert_eq!(old_count, old);
    assert_eq!(new_count, new);
}
