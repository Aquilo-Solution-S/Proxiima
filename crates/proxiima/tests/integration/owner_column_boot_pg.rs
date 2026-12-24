//! A host starts only when each owner column it declares is one its table has.

use crate::example_engine;

use std::sync::Arc;

use async_trait::async_trait;
use proxiima::spiice::{
    CounterRule, EraseRule, ExportRule, ForgetRule, HostStateEraseDisposition, ImportRule,
    KeyShape, NamedMigrator, ProjectionDecl, SpiiceBundle, SpiiceContract, SpiiceRegistry,
    SpiiceRegistryError, SpiiceServiceError, SpiiceServices, Surface, TransferRule,
};
use proxiima::{AppContext, AppInfo, Proxiima, ServedSurface, SpiiceApp};
use proxiima_core::storage_ports::{
    HostStateEraseReceipt, HostStateEraseRequest, HostStateExportReceipt, HostStateExportRequest,
    HostStateParticipantId, HostStateReply, HostStateRequest, HostStateWritePermit,
    StateSurfaceName,
};
use proxiima_core::{OwnerId, StorageError, UserId};
use proxiima_example::ExampleSpiice;
use proxiima_storage_pg::{
    HostStateExportSink, PgHostStateLifecyclePort, PgHostStateParticipant, PgHostStateSession,
};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

const fn surface(table: &'static str, owner_column: &'static str) -> Surface {
    Surface {
        table,
        key: KeyShape::Custom(&["id"]),
        owner_column: Some(owner_column),
        transfer: TransferRule::RetainAtSource {
            why: "the fixture rows stay with their owner",
        },
        erase: EraseRule::ByOwner,
        export: ExportRule::Rows,
        import: ImportRule::Taken,
        forget: ForgetRule::Keep {
            why: "a fixture, not a memory",
        },
        lexical_language_column: None,
        counter: CounterRule::Counted("owner_column_rows"),
        completeness: None,
    }
}

const fn contract(state_surfaces: &'static [Surface]) -> SpiiceContract {
    SpiiceContract {
        spiice_id: "owner-column",
        ordinal: 96,
        schemas: &[],
        retired_facts: &[],
        state_surfaces,
        scopes: &[],
        kernel_surfaces: &[],
        tools: &[],
        resources: &[],
        bespoke_erase_legs: &[],
        bespoke_transfer_legs: &[],
        evolutions: &[],
        projection: ProjectionDecl::None {
            why: "a fixture has no search surface",
        },
    }
}

/// A table whose statements the host writes, so the host may quote its names.
const fn host_state(table: &'static str, owner_column: &'static str) -> Surface {
    Surface {
        erase: EraseRule::HostState {
            whole_owner: HostStateEraseDisposition::Erase,
            source: HostStateEraseDisposition::Erase,
            exact_fact: HostStateEraseDisposition::Erase,
        },
        ..surface(table, owner_column)
    }
}

/// Names a host may declare: a table, a view and a partitioned table, a name
/// without a schema, a table and column that PostgreSQL folds to lower case,
/// and quoted names on a host-state table. The schema is written as stored: a
/// schema in mixed case does not start, whatever its columns are.
static RIGHT: SpiiceContract = contract(&[
    surface("owner_column.ledger", "owner_id"),
    surface("owner_column.ledger_view", "owner_id"),
    surface("owner_column.Parted", "Owner_ID"),
    surface("owner_column_unqualified", "owner_id"),
    host_state("owner_column.HostLog", "OwnerId"),
]);

/// A misspelled column, a table that does not exist, and quoted names that a
/// statement of Proxiima would miss: on a surface erased by its owner column,
/// and on a host-state surface that a transfer moves.
static TYPO: SpiiceContract = contract(&[
    surface("owner_column.ledger", "ownr_id"),
    surface("owner_column.absent", "owner_id"),
    surface("owner_column.HostLog", "OwnerId"),
    Surface {
        key: KeyShape::MemoryT { column: "id" },
        transfer: TransferRule::Follow,
        ..host_state("owner_column.follow_log", "OwnerId")
    },
]);

const PARTICIPANT: HostStateParticipantId = HostStateParticipantId::new("owner_column");
const RIGHT_HOST_TABLES: &[StateSurfaceName] = &[StateSurfaceName::new("owner_column.HostLog")];
const TYPO_HOST_TABLES: &[StateSurfaceName] = &[StateSurfaceName::new("owner_column.follow_log")];

/// The participant for the host-state surfaces a host declares.
#[derive(Clone, Copy)]
struct Participant(&'static [StateSurfaceName]);

#[async_trait]
impl PgHostStateParticipant for Participant {
    fn participant_id(&self) -> HostStateParticipantId {
        PARTICIPANT
    }
    fn declared_tables(&self) -> &'static [StateSurfaceName] {
        self.0
    }
    fn lifecycle_port(&self) -> Option<Arc<dyn PgHostStateLifecyclePort>> {
        Some(Arc::new(*self))
    }
    async fn apply(
        &self,
        _: &mut PgHostStateSession<'_, '_>,
        _: &HostStateWritePermit,
        _: HostStateRequest,
    ) -> Result<HostStateReply, StorageError> {
        unreachable!("a start writes no host state")
    }
}

#[async_trait]
impl PgHostStateLifecyclePort for Participant {
    fn participant_id(&self) -> HostStateParticipantId {
        PARTICIPANT
    }
    fn declared_tables(&self) -> &'static [StateSurfaceName] {
        self.0
    }
    async fn erase(
        &self,
        _: &mut Transaction<'_, Postgres>,
        _: HostStateEraseRequest,
    ) -> Result<HostStateEraseReceipt, StorageError> {
        unreachable!("a start erases nothing")
    }
    async fn export(
        &self,
        _: &mut Transaction<'_, Postgres>,
        _: HostStateExportRequest,
        _: &mut HostStateExportSink<'_>,
    ) -> Result<HostStateExportReceipt, StorageError> {
        unreachable!("a start exports nothing")
    }
}

/// `TYPO_HOST` picks the misspelled declaration of the same tables.
struct Host<const TYPO_HOST: bool>;

impl<const TYPO_HOST: bool> SpiiceBundle for Host<TYPO_HOST> {
    fn register(registry: &mut SpiiceRegistry) -> Result<(), SpiiceRegistryError> {
        registry.try_add_contract(if TYPO_HOST { &TYPO } else { &RIGHT })
    }
    fn migrators() -> Vec<NamedMigrator> {
        Vec::new()
    }
}

impl<const TYPO_HOST: bool> SpiiceApp for Host<TYPO_HOST> {
    fn app_info() -> AppInfo {
        AppInfo {
            id: "owner-column",
            title: "Owner column",
            version: "1",
        }
    }
    fn services(_ctx: &AppContext) -> Result<SpiiceServices, SpiiceServiceError> {
        Ok(SpiiceServices::new())
    }
}

/// The serving role gets no privilege on any of these tables, so the check
/// cannot lean on one.
const TABLES: &str = "
    CREATE SCHEMA owner_column AUTHORIZATION proxiima_test_platform;
    GRANT USAGE ON SCHEMA owner_column TO proxiima_test_runtime;
    CREATE TABLE owner_column.ledger (id uuid PRIMARY KEY, owner_id uuid NOT NULL);
    CREATE VIEW owner_column.ledger_view WITH (security_invoker = true)
        AS SELECT id, owner_id FROM owner_column.ledger;
    CREATE TABLE owner_column.\"HostLog\" (id uuid PRIMARY KEY, \"OwnerId\" uuid NOT NULL);
    CREATE TABLE owner_column.follow_log (id uuid PRIMARY KEY, \"OwnerId\" uuid NOT NULL);
    CREATE TABLE owner_column.parted (id uuid NOT NULL, owner_id uuid NOT NULL)
        PARTITION BY HASH (id);
    CREATE TABLE public.owner_column_unqualified (id uuid PRIMARY KEY, owner_id uuid NOT NULL);
    ALTER TABLE owner_column.ledger OWNER TO proxiima_test_platform;
    ALTER VIEW owner_column.ledger_view OWNER TO proxiima_test_platform;
    ALTER TABLE owner_column.\"HostLog\" OWNER TO proxiima_test_platform;
    ALTER TABLE owner_column.follow_log OWNER TO proxiima_test_platform;
    ALTER TABLE owner_column.parted OWNER TO proxiima_test_platform;";

async fn start<const TYPO_HOST: bool>(
    db: &proxiima::testkit::SplitRoleDb,
) -> Result<(), proxiima::ProxiimaError> {
    Proxiima::<(Host<TYPO_HOST>, ExampleSpiice)>::app()
        .configure(|b| {
            b.database_url(db.runtime_url())
                .platform_database_url(db.platform_url())
                .store_number(0)
                .owner(OwnerId::from(UserId::new(Uuid::now_v7())))
                .served_surface(ServedSurface::All)
                .pg_pool_config(example_engine::engine_pool_config())
                .host_state_participant(Arc::new(Participant(if TYPO_HOST {
                    TYPO_HOST_TABLES
                } else {
                    RIGHT_HOST_TABLES
                })))
        })
        .build()
        .await
        .map(drop)
}

#[tokio::test]
async fn a_host_starts_only_with_owner_columns_its_tables_have() {
    let db = example_engine::migrated_db("proxiima_owner_column").await;
    example_engine::initialize_store_number(&db).await.unwrap();
    let admin = example_engine::fixture_pool(&db.admin_url(), 1)
        .await
        .unwrap();
    sqlx::raw_sql(TABLES).execute(&admin).await.unwrap();
    let platform = example_engine::fixture_pool(db.platform_url(), 1)
        .await
        .unwrap();
    for (table, owner_column) in [
        ("ledger", "owner_id"),
        ("parted", "owner_id"),
        ("HostLog", "OwnerId"),
        ("follow_log", "OwnerId"),
    ] {
        sqlx::query(
            "SELECT proxiima_core.install_owner_rls_table('owner_column', $1, 'owner_id', $2)",
        )
        .bind(table)
        .bind(owner_column)
        .execute(&platform)
        .await
        .unwrap();
    }

    start::<false>(&db).await.expect("the right names start");

    let refused = start::<true>(&db)
        .await
        .expect_err("owner columns the database does not have must not start")
        .to_string();
    for (table, column) in [
        ("owner_column.ledger", "ownr_id"),
        ("owner_column.absent", "owner_id"),
        ("owner_column.HostLog", "OwnerId"),
        ("owner_column.follow_log", "OwnerId"),
    ] {
        let named =
            format!("spiice owner-column: table {table} is missing or has no column {column:?}");
        assert!(refused.contains(&named), "{named}: {refused}");
    }
}
