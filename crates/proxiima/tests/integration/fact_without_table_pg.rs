//! A Fact schema that declares no table, from `spiice_bundle!` to the erase
//! of its owner: composed, started, written, read, forgotten, erased. And
//! retired by its schema alone.

use std::sync::Arc;

use proxiima::spiice::{
    DurablePayload, DurablePayloadBuilder, FactPayload, KeyField, PayloadDisplay, PayloadProjection,
};
use proxiima::{
    AccessError, BuiltProxiima, OwnerDropProofPort, OwnerEraseOutcome, Proxiima, ServedSurface,
    SpiiceApp,
};
use proxiima_core::publication::{PublicationConfig, PublicationSource};
use proxiima_core::read_models::MemorySnapshot;
use proxiima_core::spiice::{
    EmbeddingRecipe, ProjectionDecl, Provenance, RetiredFactContract, SchemaContract, SchemaRef,
    SearchProjectionDecl, SpiiceContract, TransferRule,
};
use proxiima_core::storage_ports::other_stores::ReadAt;
use proxiima_core::test_fixtures::tool_ctx_on;
use proxiima_core::verbs::schema::PayloadKind;
use proxiima_core::{
    AuthPath, AuthzContext, Engine, ErrorCode, GetMemoryReadRequest, MemoryId, NeighborEdges,
    OwnerId, OwnerRoles, SpiiceServices, ToolCaller, UserId,
};
use proxiima_pg_testkit::SplitRoleDb;
use uuid::Uuid;

use crate::migrated_app;
use crate::split_core_db::clone_split_core_db;

/// A run that started: nobody reads a column of it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RunStarted<const LISTENABLE: bool> {
    run_id: Uuid,
}

type AnnouncedV1 = RunStarted<true>;
type QuietV1 = RunStarted<false>;

impl<const LISTENABLE: bool> FactPayload for RunStarted<LISTENABLE> {
    const SCHEMA_ID: &'static str = if LISTENABLE {
        "tableless/announced-v1"
    } else {
        "tableless/quiet-v1"
    };
    const SCHEMA_VERSION: u32 = 1;
    const LISTENABLE: bool = LISTENABLE;

    fn receipt_key(&self) -> Vec<u8> {
        self.run_id.as_bytes().to_vec()
    }

    fn render(&self) -> String {
        format!("run {} started", self.run_id)
    }

    fn json_schema() -> Option<serde_json::Value> {
        Some(serde_json::json!({
            "type": "object",
            "required": ["run_id"],
            "properties": { "run_id": { "type": "string", "format": "uuid" } }
        }))
    }
}

impl<const LISTENABLE: bool> PayloadProjection for RunStarted<LISTENABLE> {
    const KEY_FIELDS: &'static [KeyField<Self>] = &[];

    fn display(&self) -> PayloadDisplay {
        PayloadDisplay {
            body: Some(self.render()),
            ..PayloadDisplay::default()
        }
    }

    fn durable(&self) -> Result<DurablePayload, String> {
        let mut fields = DurablePayloadBuilder::new();
        fields.field("run_id", &self.run_id)?;
        Ok(fields.finish())
    }
}

const fn tableless(name: &'static str) -> SchemaContract {
    SchemaContract {
        id: SchemaRef::new("tableless", name, 1),
        kind: PayloadKind::Fact,
        sidecar_table: None,
        search: SearchProjectionDecl::None {
            why: "nobody searches for a run",
            tag_column: None,
        },
        embedding: EmbeddingRecipe::Never {
            why: "a run id has no meaning to embed",
        },
        transfer: TransferRule::StaysOnKey,
        provenance: Provenance::None,
        surfaces: &[],
        natural_key_columns: proxiima_core::NaturalKeyDeclaration::EMPTY,
    }
}

static CONTRACT: SpiiceContract = SpiiceContract {
    retired_facts: &[],
    spiice_id: "tableless",
    ordinal: 11,
    schemas: &[tableless("announced"), tableless("quiet")],
    state_surfaces: &[],
    scopes: &[],
    kernel_surfaces: &[],
    tools: &[],
    resources: &[],
    bespoke_erase_legs: &[],
    bespoke_transfer_legs: &[],
    projection: ProjectionDecl::None {
        why: "nobody searches for a run",
    },
    evolutions: &[],
};

proxiima::spiice::spiice_bundle! {
    bundle = TablelessSpiice,
    name = "tableless",
    facts_without_table = [AnnouncedV1, QuietV1],
    contract = &CONTRACT,
}

proxiima::spiice_app! {
    bundle = TablelessSpiice,
    id = "tableless-test",
    title = "Fact without a table",
}

/// The next release of the spiice: `announced` is retired and `quiet` stays.
mod retiring {
    use super::*;

    static CONTRACT: SpiiceContract = SpiiceContract {
        retired_facts: &[RetiredFactContract {
            id: SchemaRef::new("tableless", "announced", 1),
            sidecar: None,
        }],
        schemas: &[tableless("quiet")],
        ..super::CONTRACT
    };

    proxiima::spiice::spiice_bundle! {
        bundle = RetiringSpiice,
        name = "tableless",
        facts_without_table = [QuietV1],
        contract = &CONTRACT,
    }

    proxiima::spiice_app! {
        bundle = RetiringSpiice,
        id = "tableless-test",
        title = "Fact without a table",
    }
}

/// The erased person of a test left the installation.
#[derive(Debug)]
struct Dropped(UserId);

#[async_trait::async_trait]
impl OwnerDropProofPort for Dropped {
    async fn verify_personal_owner_dropped(
        &self,
        user_id: UserId,
        _drop_event_id: &str,
    ) -> Result<bool, AccessError> {
        Ok(user_id == self.0)
    }
}

/// Rows of `owner` in the core tables one Fact admission reaches.
async fn rows_of(pool: &sqlx::PgPool, owner: OwnerId) -> (i64, i64, i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM proxiima_core.memory WHERE owner_id = $1),
                (SELECT count(*) FROM proxiima_core.content WHERE owner_id = $1),
                (SELECT count(*) FROM proxiima_core.sketch WHERE owner_id = $1),
                (SELECT count(*) FROM proxiima_core.publication_outbox WHERE owner_id = $1)",
    )
    .bind(owner.into_inner())
    .fetch_one(pool)
    .await
    .expect("count the owner's rows")
}

/// The host of `owner`, started on the migrated `db`.
async fn start<A: SpiiceApp + 'static>(
    db: &SplitRoleDb,
    user: UserId,
    owner: OwnerId,
) -> BuiltProxiima {
    Proxiima::<A>::app()
        .configure(|b| {
            b.database_url(db.runtime_url())
                .store_number(0)
                .platform_database_url(db.platform_url())
                .owner(owner)
                .served_surface(ServedSurface::All)
                .owner_drop_proof(Arc::new(Dropped(user)))
                .publication(PublicationConfig::new(
                    PublicationSource::new("urn:proxiima:tableless-test").expect("a valid source"),
                ))
        })
        .build()
        .await
        .expect("the host starts")
}

/// The memory as its owner reads it, or `None` when the read hides it.
async fn read_back(
    engine: &Engine,
    authz: &AuthzContext,
    memory_id: MemoryId,
) -> Option<MemorySnapshot> {
    let read = GetMemoryReadRequest {
        memory_id,
        neighbor_edges: NeighborEdges::None,
        at: ReadAt::Version,
    };
    match engine.get_memory(authz, &read).await {
        Ok(read) => read.memory,
        Err(error) if error.code == ErrorCode::NotFound => None,
        Err(error) => panic!("the read runs: {error}"),
    }
}

/// The payload the event of memory `t` carries.
async fn published(pool: &sqlx::PgPool, memory_id: MemoryId) -> serde_json::Value {
    let envelope: Vec<u8> =
        sqlx::query_scalar("SELECT envelope FROM proxiima_core.publication_outbox WHERE t = $1")
            .bind(memory_id.into_inner())
            .fetch_one(pool)
            .await
            .expect("the publication exists");
    let envelope: serde_json::Value = serde_json::from_slice(&envelope).expect("a JSON envelope");
    envelope["data"].clone()
}

async fn lives_without_a_table<const LISTENABLE: bool>(database: &str) {
    let db = clone_split_core_db(database).await.expect("PG required");
    migrated_app::migrate_app::<TablelessSpiice>(db.platform_url()).await;
    let admin = sqlx::PgPool::connect(&db.admin_url())
        .await
        .expect("admin pool");

    let user = UserId::new(Uuid::now_v7());
    let owner = OwnerId::from(user);
    let built = start::<TablelessSpiice>(&db, user, owner).await;
    let authz = proxiima_core::test_fixtures::authenticated_context(AuthzContext::single_owner(
        &owner,
        AuthPath::HostBearer,
    ));
    let ctx = tool_ctx_on(
        owner,
        authz.clone(),
        Arc::clone(built.host().engine()),
        SpiiceServices::default(),
        ToolCaller::new("test", "test", "0"),
    );

    let run = RunStarted::<LISTENABLE> {
        run_id: Uuid::now_v7(),
    };
    let write = || proxiima::FactWrite::new(owner, "test/runs", &run);
    let written = ctx
        .engine()
        .ingest_fact(&authz, write())
        .await
        .expect("a Fact without a table is written");
    assert!(!written.idempotent_replay);
    let replayed = ctx
        .engine()
        .ingest_fact(&authz, write())
        .await
        .expect("the same run replays");
    assert!(replayed.idempotent_replay);
    assert_eq!(replayed.memory_id, written.memory_id);

    let stamped: Vec<String> =
        sqlx::query_scalar("SELECT sidecar_tables FROM proxiima_core.memory WHERE t = $1")
            .bind(written.memory_id.into_inner())
            .fetch_one(&admin)
            .await
            .expect("the memory row");
    assert_eq!(stamped, Vec::<String>::new());
    assert_eq!(
        rows_of(&admin, owner).await,
        (1, 1, 1, i64::from(LISTENABLE))
    );

    let memory = read_back(ctx.engine(), &authz, written.memory_id)
        .await
        .expect("the memory is read back");
    assert_eq!(memory.schema_id, RunStarted::<LISTENABLE>::schema_id());
    assert_eq!(memory.text, Some(run.render()));
    // The typed fields live in the schema's own table, and there is none.
    assert!(memory.payload.is_none());

    if LISTENABLE {
        assert_eq!(
            published(&admin, written.memory_id).await,
            serde_json::to_value(&run).expect("payload")
        );
    }

    ctx.engine()
        .forget_memory(&authz, owner, written.memory_id)
        .await
        .expect("the memory is forgotten");
    let forgotten = read_back(ctx.engine(), &authz, written.memory_id).await;
    assert!(
        forgotten.is_none(),
        "a forgotten memory is not read: {forgotten:?}"
    );
    ctx.engine()
        .restore_memory(&authz, owner, written.memory_id)
        .await
        .expect("the memory is restored");
    let restored = read_back(ctx.engine(), &authz, written.memory_id)
        .await
        .expect("the restored memory is read back");
    assert_eq!(restored.text, memory.text);

    let system = AuthzContext::for_system(
        built.system_authority(),
        OwnerRoles::empty_for_subject(UserId::new(Uuid::now_v7())),
    );
    let outcome = ctx
        .engine()
        .erase_personal_owner(&system, user, "dropped".into())
        .await
        .expect("the owner is erased");
    assert!(
        matches!(outcome, OwnerEraseOutcome::Completed { .. }),
        "{outcome:?}"
    );
    assert_eq!(rows_of(&admin, owner).await, (0, 0, 0, 0));
    built.shutdown().await;
}

#[tokio::test]
async fn a_listenable_fact_without_a_table_is_written_read_and_erased() {
    lives_without_a_table::<true>("proxiima_tableless_loud").await;
}

#[tokio::test]
async fn a_plain_fact_without_a_table_is_written_read_and_erased() {
    lives_without_a_table::<false>("proxiima_tableless_quiet").await;
}

/// `Proxiima.SchemaEvolution.retiredFactStart`, `neverHadOne`.
#[tokio::test]
async fn a_fact_without_a_table_is_retired_by_its_schema_alone() {
    let db = clone_split_core_db("proxiima_tableless_retired")
        .await
        .expect("PG required");
    migrated_app::migrate_app::<TablelessSpiice>(db.platform_url()).await;
    let admin = sqlx::PgPool::connect(&db.admin_url())
        .await
        .expect("admin pool");

    let user = UserId::new(Uuid::now_v7());
    let owner = OwnerId::from(user);
    let built = start::<TablelessSpiice>(&db, user, owner).await;
    let authz = proxiima_core::test_fixtures::authenticated_context(AuthzContext::single_owner(
        &owner,
        AuthPath::HostBearer,
    ));
    let engine = built.host().engine();
    let mut announced = Vec::new();
    for _ in 0..2 {
        let run = AnnouncedV1 {
            run_id: Uuid::now_v7(),
        };
        let written = engine
            .ingest_fact(&authz, proxiima::FactWrite::new(owner, "test/runs", &run))
            .await
            .expect("an announced run is written");
        announced.push(written.memory_id);
    }
    let run = QuietV1 {
        run_id: Uuid::now_v7(),
    };
    let quiet = engine
        .ingest_fact(&authz, proxiima::FactWrite::new(owner, "test/runs", &run))
        .await
        .expect("a quiet run is written")
        .memory_id;
    engine
        .forget_memory(&authz, owner, announced[1])
        .await
        .expect("one announced run is forgotten");
    let (memories, content, _, events) = rows_of(&admin, owner).await;
    assert_eq!((memories, content), (3, 3));
    assert!(events > 0, "an announced run has an event to erase");
    built.shutdown().await;

    let built = start::<retiring::RetiringSpiice>(&db, user, owner).await;
    let (memories, content, _, events) = rows_of(&admin, owner).await;
    assert_eq!((memories, content, events), (1, 1, 0));
    let kept = read_back(built.host().engine(), &authz, quiet)
        .await
        .expect("the other schema's Fact stays");
    assert_eq!(kept.schema_id, QuietV1::schema_id());
    built.shutdown().await;
}
