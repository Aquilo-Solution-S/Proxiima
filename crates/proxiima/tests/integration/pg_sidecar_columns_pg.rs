//! `pg_sidecar!`'s `field => column` with two different names: what the
//! engine writes, the engine reads back.

use std::borrow::Cow;

use proxiima::spiice::{
    DurablePayload, DurablePayloadBuilder, FactPayload, KeyField, PayloadDisplay,
    PayloadKeyBuilder, PayloadProjection, StorageError,
};
use proxiima::{Proxiima, ServedSurface};
use proxiima_core::spiice::{
    EmbeddingRecipe, ProjectionDecl, Provenance, SchemaContract, SchemaRef, SearchProjectionDecl,
    SpiiceContract, TransferRule,
};
use proxiima_core::storage_ports::other_stores::ReadAt;
use proxiima_core::verbs::schema::PayloadKind;
use proxiima_core::{
    AuthPath, AuthzContext, GetMemoryReadRequest, MemoryId, NeighborEdges, OwnerId, SqlText, UserId,
};
use proxiima_pg_testkit::SplitRoleDb;
use sqlx::SqlSafeStr;
use sqlx::migrate::{Migration, MigrationType, Migrator};
use uuid::Uuid;

use crate::migrated_app;
use crate::split_core_db::clone_split_core_db;

/// The trait impls a Fact needs besides its `pg_sidecar!`.
macro_rules! fact {
    ($payload:ident, $name:literal, $table:literal) => {
        impl FactPayload for $payload {
            const SCHEMA_ID: &'static str = concat!("sidecar-columns/", $name, "-v1");
            const SCHEMA_VERSION: u32 = 1;

            fn receipt_key(&self) -> Vec<u8> {
                PayloadKeyBuilder::new(Self::SCHEMA_ID, Self::SCHEMA_VERSION).finish()
            }

            fn render(&self) -> String {
                $name.to_owned()
            }

            fn sidecar_table() -> Option<&'static str> {
                Some($table)
            }
        }

        impl PayloadProjection for $payload {
            const KEY_FIELDS: &'static [KeyField<Self>] = &[];

            fn display(&self) -> PayloadDisplay {
                PayloadDisplay {
                    body: Some(self.render()),
                    ..PayloadDisplay::default()
                }
            }

            fn durable(&self) -> Result<DurablePayload, String> {
                Ok(DurablePayloadBuilder::new().finish())
            }
        }
    };
}

/// `title` has a column of another name. `note` spells its column in another
/// case, which PostgreSQL folds to the same column.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct RenamedV1 {
    title: String,
    note: String,
}

fact!(RenamedV1, "renamed", "sidecar_columns.renamed_v1");

proxiima::spiice::pg_sidecar! {
    payload: RenamedV1,
    row: RenamedRow,
    kinds: [Fact],
    table: "sidecar_columns.renamed_v1",
    key: t,
    fields: {
        title => heading: (text),
        note => Note: (text),
    },
}

/// Each field has the column that carries the other field's name.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct SwappedV1 {
    debtor: String,
    creditor: String,
}

fact!(SwappedV1, "swapped", "sidecar_columns.swapped_v1");

proxiima::spiice::pg_sidecar! {
    payload: SwappedV1,
    row: SwappedRow,
    kinds: [Fact],
    table: "sidecar_columns.swapped_v1",
    key: t,
    fields: {
        debtor => creditor: (text),
        creditor => debtor: (text),
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum State {
    Open,
    Done,
}

impl State {
    const fn label(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Done => "done",
        }
    }

    fn parse(label: &str) -> Result<Self, StorageError> {
        match label {
            "open" => Ok(Self::Open),
            "done" => Ok(Self::Done),
            other => Err(StorageError::Internal(format!("unknown state {other}"))),
        }
    }
}

/// An enum column is selected through a cast, which has to keep its name.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct RenamedEnumV1 {
    status: State,
}

fact!(
    RenamedEnumV1,
    "renamed-enum",
    "sidecar_columns.renamed_enum_v1"
);

proxiima::spiice::pg_sidecar! {
    payload: RenamedEnumV1,
    row: RenamedEnumRow,
    kinds: [Fact],
    table: "sidecar_columns.renamed_enum_v1",
    key: t,
    fields: {
        status => state: (enum_copy {
            to_str: State::label,
            pg_type: "sidecar_columns.state",
            from_str: State::parse
        }),
    },
}

const fn schema(name: &'static str, table: &'static str) -> SchemaContract {
    SchemaContract {
        id: SchemaRef::new("sidecar-columns", name, 1),
        kind: PayloadKind::Fact,
        sidecar_table: Some(table),
        search: SearchProjectionDecl::None {
            why: "the fixture tests the sidecar read",
            tag_column: None,
        },
        embedding: EmbeddingRecipe::Never {
            why: "the fixture has no semantic retrieval",
        },
        transfer: TransferRule::StaysOnKey,
        provenance: Provenance::None,
        surfaces: &[],
        natural_key_columns: proxiima_core::NaturalKeyDeclaration::EMPTY,
    }
}

static CONTRACT: SpiiceContract = SpiiceContract {
    retired_facts: &[],
    spiice_id: "sidecar-columns",
    ordinal: 12,
    schemas: &[
        schema("renamed", "sidecar_columns.renamed_v1"),
        schema("swapped", "sidecar_columns.swapped_v1"),
        schema("renamed-enum", "sidecar_columns.renamed_enum_v1"),
    ],
    state_surfaces: &[],
    scopes: &[],
    kernel_surfaces: &[],
    tools: &[],
    resources: &[],
    bespoke_erase_legs: &[],
    bespoke_transfer_legs: &[],
    projection: ProjectionDecl::None {
        why: "the fixture registers no search surface",
    },
    evolutions: &[],
};

fn migrator() -> Migrator {
    let statements = SqlText::new(
        "CREATE SCHEMA sidecar_columns;
         CREATE TYPE sidecar_columns.state AS ENUM ('open', 'done');
         CREATE TABLE sidecar_columns.renamed_v1 (
             t uuid PRIMARY KEY, heading text NOT NULL, note text NOT NULL);
         CREATE TABLE sidecar_columns.swapped_v1 (
             t uuid PRIMARY KEY, debtor text NOT NULL, creditor text NOT NULL);
         CREATE TABLE sidecar_columns.renamed_enum_v1 (
             t uuid PRIMARY KEY, state sidecar_columns.state NOT NULL);
         SELECT proxiima_core.install_sidecar('sidecar_columns', 'renamed_v1', 'sidecar-columns');
         SELECT proxiima_core.install_sidecar('sidecar_columns', 'swapped_v1', 'sidecar-columns');
         SELECT proxiima_core.install_sidecar(
             'sidecar_columns', 'renamed_enum_v1', 'sidecar-columns')",
    );
    Migrator {
        migrations: Cow::Owned(vec![Migration::new(
            20_260_824_000_012,
            Cow::Borrowed("sidecar column fixtures"),
            MigrationType::Simple,
            statements.into_sql_str(),
            false,
        )]),
        ..Migrator::DEFAULT
    }
}

proxiima::spiice::spiice_bundle! {
    bundle = SidecarColumnsSpiice,
    name = "sidecar-columns",
    fact_schemas = [RenamedV1, SwappedV1, RenamedEnumV1],
    contract = &CONTRACT,
    migrations = migrator(),
}

proxiima::spiice_app! {
    bundle = SidecarColumnsSpiice,
    id = "sidecar-columns-test",
    title = "Sidecar columns",
}

/// One Fact written through a started host's engine and read back through it.
struct RoundTrip<P> {
    read: P,
    memory_id: MemoryId,
    db: SplitRoleDb,
}

async fn round_trip<P: FactPayload + Clone>(
    database: &str,
    payload: &P,
) -> Result<RoundTrip<P>, Box<dyn std::error::Error>> {
    let db = clone_split_core_db(database).await?;
    migrated_app::migrate_app::<SidecarColumnsSpiice>(db.platform_url()).await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let built = Proxiima::<SidecarColumnsSpiice>::app()
        .configure(|b| {
            b.database_url(db.runtime_url())
                .store_number(0)
                .platform_database_url(db.platform_url())
                .owner(owner)
                .served_surface(ServedSurface::All)
        })
        .build()
        .await?;
    let authz = proxiima_core::test_fixtures::authenticated_context(AuthzContext::single_owner(
        &owner,
        AuthPath::HostBearer,
    ));
    let engine = built.host().engine();
    let memory_id = engine
        .ingest_fact(
            &authz,
            proxiima::FactWrite::new(owner, "test/sidecar-columns", payload),
        )
        .await?
        .memory_id;
    let read = engine
        .get_memory(
            &authz,
            &GetMemoryReadRequest {
                memory_id,
                neighbor_edges: NeighborEdges::None,
                at: ReadAt::Version,
            },
        )
        .await?
        .memory
        .and_then(|memory| memory.payload)
        .and_then(|read| read.downcast_ref::<P>().cloned())
        .ok_or("the memory has its payload")?;
    Ok(RoundTrip {
        read,
        memory_id,
        db,
    })
}

#[tokio::test]
async fn a_renamed_column_is_read_back() -> Result<(), Box<dyn std::error::Error>> {
    let written = RenamedV1 {
        title: "a title".to_owned(),
        note: "a note".to_owned(),
    };
    let trip = round_trip("proxiima_sidecar_renamed", &written).await?;
    assert_eq!(trip.read, written);
    Ok(())
}

#[tokio::test]
async fn swapped_columns_keep_their_values() -> Result<(), Box<dyn std::error::Error>> {
    let written = SwappedV1 {
        debtor: "alice".to_owned(),
        creditor: "bob".to_owned(),
    };
    let trip = round_trip("proxiima_sidecar_swapped", &written).await?;
    assert_eq!(trip.read, written);

    // A swap on the write and the read alike would cancel out above.
    let admin = sqlx::PgPool::connect(&trip.db.admin_url()).await?;
    let (creditor_column, debtor_column): (String, String) =
        sqlx::query_as("SELECT creditor, debtor FROM sidecar_columns.swapped_v1 WHERE t = $1")
            .bind(trip.memory_id.into_inner())
            .fetch_one(&admin)
            .await?;
    assert_eq!(
        (creditor_column, debtor_column),
        (written.debtor, written.creditor)
    );
    Ok(())
}

#[tokio::test]
async fn a_renamed_enum_column_is_read_back() -> Result<(), Box<dyn std::error::Error>> {
    let written = RenamedEnumV1 {
        status: State::Done,
    };
    let trip = round_trip("proxiima_sidecar_renamed_enum", &written).await?;
    assert_eq!(trip.read, written);
    Ok(())
}
