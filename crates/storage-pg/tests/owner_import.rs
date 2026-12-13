//! An owner's export read back into a second store: every read answers the
//! same, history intact, and each refusal only a store can give is fed the
//! stream that earns it. The refusals the stream earns on its own are
//! tested beside `OwnerImport` in core.
#![allow(clippy::doc_markdown, clippy::too_many_lines)]

use std::sync::Arc;

use proxiima_core::owner_inverse::{
    EraseAuthorization, ExportAuthorization, OwnerEraseTarget, OwnerExportRecord,
    OwnerExportTarget, OwnerImportError, OwnerImportReceipt, OwnerImportRefusal,
};
use proxiima_core::storage_ports::other_stores::ReadAt;
use proxiima_core::storage_ports::{MemoryAuthoringPort, OwnerInversePort, OwnerWritePermit};
use proxiima_core::test_fixtures::authenticated_context;
use proxiima_core::verbs::query::{
    MemoryLineageDirection, MemoryLineageRequest, QueryRequest, SupersessionStatus,
};
use proxiima_core::{
    AuthPath, AuthzContext, Engine, EntityKind, GetMemoryReadRequest, GroupId, KeepDays, MemoryId,
    MemoryKind, OwnerId, OwnerRoles, Relation, SchemaId, SpiiceRegistry, SpiiceRegistryFrozen,
    SystemAuthority, UserId,
};
use proxiima_pg_testkit::DbGuard;
use proxiima_storage_pg::PgStorage;
use proxiima_storage_pg::test_fixtures::{
    ParsedOwnerExport, TestDerived, TestGoal, TestNote, add_member, create_group, create_user,
    fresh_pg,
};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// One store, the engine over it and that engine's System witness.
struct Store {
    pg: PgStorage,
    engine: Arc<Engine>,
    witness: SystemAuthority,
    _db: DbGuard,
}

/// An engine over `pg` with `registry`, and that engine's System witness:
/// a store changes the two together.
fn engine_over(pg: &PgStorage, registry: SpiiceRegistryFrozen) -> (Arc<Engine>, SystemAuthority) {
    let (engine, witness) =
        Engine::new_or_panic_for_tests(registry, Arc::new(pg.clone()).storage_ports())
            .into_system_authority();
    (Arc::new(engine), witness)
}

impl Store {
    async fn new(prefix: &str) -> Self {
        let (pg, db) = fresh_pg(prefix).await;
        let (engine, witness) = engine_over(&pg, SpiiceRegistry::new().freeze_or_panic_for_tests());
        Self {
            pg,
            engine,
            witness,
            _db: db,
        }
    }

    async fn export(&self, target: OwnerExportTarget) -> TestResult<Vec<u8>> {
        let mut bytes = Vec::new();
        self.pg
            .export_owner(
                &ExportAuthorization::new_for_tests(target),
                self.pg.surfaces(),
                &mut bytes,
            )
            .await?;
        Ok(bytes)
    }

    async fn import(&self, stream: &[u8]) -> Result<OwnerImportReceipt, OwnerImportError> {
        let operator = AuthzContext::for_system(
            &self.witness,
            OwnerRoles::empty_for_subject(UserId::new(Uuid::now_v7())),
        );
        self.engine.import_owner(&operator, &mut { stream }).await
    }

    /// Import `stream`, which must be refused by name and leave every table
    /// of this store as it was.
    async fn refused(&self, stream: &[u8]) -> OwnerImportRefusal {
        let before = self.tables().await;
        let refusal = match self.import(stream).await {
            Err(OwnerImportError::Refused(refusal)) => refusal,
            other => panic!("the import is refused by name, not {other:?}"),
        };
        assert_eq!(self.tables().await, before, "{refusal:?} changed the store");
        refusal
    }

    /// Every core table's row count and a digest of its rows.
    async fn tables(&self) -> std::collections::BTreeMap<String, (i64, String)> {
        let pool = self.pg.pool_for_tests();
        let names: Vec<String> = sqlx::query_scalar(
            "SELECT schemaname || '.' || tablename FROM pg_catalog.pg_tables
              WHERE schemaname = 'proxiima_core' ORDER BY 1",
        )
        .fetch_all(pool)
        .await
        .expect("the catalog answers");
        let mut tables = std::collections::BTreeMap::new();
        for name in names {
            let mut sql = proxiima_core::SqlText::new(
                "SELECT count(*)::bigint, coalesce(md5(string_agg(r::text, '|' ORDER BY r::text)), '') FROM ",
            );
            sql.push_ident(&proxiima_core::PgIdent::table(&name).expect("a core table"))
                .push(" r");
            let digest: (i64, String) = sqlx::query_as(sql)
                .fetch_one(pool)
                .await
                .expect("a core table reads");
            tables.insert(name, digest);
        }
        tables
    }
}

/// The person the fixture writes for, reading as themself.
fn reader(user: UserId) -> AuthzContext {
    authenticated_context(AuthzContext::for_subject(user, AuthPath::HostBearer))
}

/// A person's history in the first store: a superseded note Fact, an
/// Abstraction on its exact first version, a Perspective over that, a goal
/// it motivates, a forgotten Fact, a retention, and an Abstraction whose only
/// origin is a team's Fact, which the person's stream does not hold.
#[derive(Clone)]
struct History {
    user: UserId,
    group: GroupId,
    first: MemoryId,
    second: MemoryId,
    abstraction: MemoryId,
    perspective: MemoryId,
    forgotten: MemoryId,
    on_the_team: MemoryId,
    team_fact: MemoryId,
}

impl History {
    fn owner(&self) -> OwnerId {
        OwnerId::from(self.user)
    }

    fn target(&self) -> OwnerExportTarget {
        OwnerExportTarget::PersonalOwner { user_id: self.user }
    }

    async fn write(store: &Store) -> TestResult<Self> {
        let pg = &store.pg;
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        let group = GroupId::new(Uuid::now_v7());
        create_user(pg.pool_for_tests(), user).await?;
        create_group(pg.pool_for_tests(), group).await?;
        add_member(pg.pool_for_tests(), group, user, Relation::Viewer).await?;
        let team_fact = TestNote::new("team kitchen", "the oven runs hot")
            .create(pg, OwnerId::from(group))
            .await?
            .memory_id;

        let first = TestNote::new("oven plan", "bake at two hundred")
            .create(pg, owner)
            .await?;
        let second = TestNote::new("oven plan", "bake at one hundred eighty")
            .handle(first.handle)
            .create(pg, owner)
            .await?
            .memory_id;
        let abstraction = TestDerived::abstraction(first.memory_id)
            .create(pg, owner)
            .await?
            .memory_id;
        let perspective = TestDerived::perspective(abstraction)
            .create(pg, owner)
            .await?
            .memory_id;
        TestGoal::new("bake-the-bread")
            .title("bake the bread")
            .motivated_by(perspective)
            .create(pg, owner)
            .await?;
        let forgotten = TestNote::new("old recipe", "too salty")
            .create(pg, owner)
            .await?
            .memory_id;
        MemoryAuthoringPort::forget_memory(
            pg,
            &OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact),
            forgotten,
        )
        .await?;
        let on_the_team = TestDerived::abstraction(team_fact)
            .create(pg, owner)
            .await?
            .memory_id;
        store
            .engine
            .set_retention(
                &reader(user),
                &owner,
                &SchemaId::new("core/agent-note-v1".to_owned()),
                Some(KeepDays::new(30)?),
            )
            .await?;
        Ok(Self {
            user,
            group,
            first: first.memory_id,
            second,
            abstraction,
            perspective,
            forgotten,
            on_the_team,
            team_fact,
        })
    }

    fn versions(&self) -> [MemoryId; 6] {
        [
            self.first,
            self.second,
            self.abstraction,
            self.perspective,
            self.forgotten,
            self.on_the_team,
        ]
    }
}

/// Every read the engine answers this person, in one comparable value.
#[derive(Debug, PartialEq)]
struct Reads {
    versions: Vec<String>,
    heads: Vec<String>,
    listing: String,
    counts: String,
    sketches: String,
    search: String,
    goals: String,
    retention: String,
    lineage: Vec<String>,
}

impl Reads {
    async fn of(store: &Store, history: &History) -> TestResult<Self> {
        let engine = &store.engine;
        let authz = reader(history.user);
        let mut versions = Vec::new();
        let mut heads = Vec::new();
        for memory_id in history.versions() {
            for (at, into) in [
                (ReadAt::Version, &mut versions),
                (ReadAt::SeriesHead, &mut heads),
            ] {
                // A forgotten version answers "not found" on both sides.
                let read = engine
                    .get_memory(
                        &authz,
                        &GetMemoryReadRequest {
                            memory_id,
                            neighbor_edges: proxiima_core::NeighborEdges::All,
                            at,
                        },
                    )
                    .await;
                into.push(format!("{read:?}"));
            }
        }
        let listing = engine
            .query(
                &authz,
                &QueryRequest {
                    supersession: SupersessionStatus::IncludeSuperseded,
                    limit: 100,
                    ..QueryRequest::readable()
                },
            )
            .await?;
        let goals = engine
            .query(
                &authz,
                &QueryRequest {
                    entity_kind: Some(EntityKind::Goal),
                    limit: 100,
                    ..QueryRequest::readable()
                },
            )
            .await?;
        let counts = engine.memory_counts(&authz).await?;
        let sketches = engine.load_sketches(&authz, &history.versions()).await?;
        let search = engine
            .search(&authz, &lexical(history.owner(), "bake"))
            .await?;
        let retention = engine.read_retention(&authz).await?;
        let mut lineage = Vec::new();
        for (start, direction) in [
            (history.on_the_team, MemoryLineageDirection::Ancestors),
            (history.perspective, MemoryLineageDirection::Ancestors),
            (history.first, MemoryLineageDirection::Descendants),
        ] {
            let walk = engine
                .walk_memory_lineage(
                    &authz,
                    &MemoryLineageRequest {
                        owner: history.owner(),
                        start_memory_id: start,
                        direction,
                        edges: proxiima_core::EdgeScope::All,
                        depth: 4,
                        limit: 50,
                        after: None,
                    },
                )
                .await?;
            lineage.push(format!("{walk:?}"));
        }
        Ok(Self {
            versions,
            heads,
            listing: format!("{listing:?}"),
            counts: format!("{counts:?}"),
            sketches: format!("{sketches:?}"),
            search: format!("{search:?}"),
            goals: format!("{goals:?}"),
            retention: format!("{retention:?}"),
            lineage,
        })
    }
}

fn lexical(owner: OwnerId, query: &str) -> proxiima_core::SearchReadRequest {
    use proxiima_core::verbs::query::{MemorySearchRequest, MemorySearchScope, SearchMode};
    proxiima_core::SearchReadRequest {
        search: MemorySearchRequest {
            read_owners: vec![owner],
            supersession: SupersessionStatus::IncludeSuperseded,
            ..MemorySearchRequest::matching(
                MemorySearchScope::Owner(owner),
                query.to_owned(),
                SearchMode::Lexical,
                20,
            )
        },
        include_body: true,
        neighbor_edges: proxiima_core::NeighborEdges::All,
    }
}

/// The parsed stream without the header's per-run fields.
fn portable(stream: &[u8]) -> TestResult<ParsedOwnerExport> {
    let mut parsed = ParsedOwnerExport::parse(stream)?;
    parsed.header.operation_id = Uuid::nil();
    parsed.header.exported_at = time::OffsetDateTime::UNIX_EPOCH;
    Ok(parsed)
}

/// A stream rebuilt from records, with the trailer it then needs.
fn restream(records: Vec<OwnerExportRecord>) -> Vec<u8> {
    let mut counts = std::collections::BTreeMap::<String, usize>::new();
    let mut out = Vec::new();
    for record in records {
        match &record {
            OwnerExportRecord::Row { table, .. } => *counts.entry(table.clone()).or_default() += 1,
            OwnerExportRecord::EmptySurface { table } => {
                counts.entry(table.clone()).or_default();
            }
            OwnerExportRecord::Pin(_) => *counts.entry("edges".to_owned()).or_default() += 1,
            OwnerExportRecord::Trailer(_) => continue,
            OwnerExportRecord::Header(_) => {}
        }
        out.extend(record.to_jsonl_line().expect("a record encodes"));
    }
    counts.entry("edges".to_owned()).or_default();
    out.extend(
        OwnerExportRecord::Trailer(proxiima_core::owner_inverse::OwnerExportTrailer { counts })
            .to_jsonl_line()
            .expect("a trailer encodes"),
    );
    out
}

fn records(stream: &[u8]) -> Vec<OwnerExportRecord> {
    stream
        .split_inclusive(|byte| *byte == b'\n')
        .map(|line| serde_json::from_slice(line).expect("a record"))
        .collect()
}

#[tokio::test]
async fn every_read_answers_the_same_in_both_stores() -> TestResult {
    let source = Store::new("owner_import_source").await;
    let history = History::write(&source).await?;
    let stream = source.export(history.target()).await?;

    let receiving = Store::new("owner_import_receiving").await;
    let receipt = receiving.import(&stream).await?;
    assert_eq!(receipt.owner, history.owner());
    assert_eq!(receipt.endpoints, 1, "the team's Fact stays an endpoint");

    let there = Reads::of(&source, &history).await?;
    let here = Reads::of(&receiving, &history).await?;
    assert_eq!(here, there);
    // The reads answered, rather than failing alike on both sides.
    for memory_id in [history.first, history.second, history.abstraction] {
        let id = memory_id.into_inner().to_string();
        assert!(here.listing.contains(&id), "the listing holds {id}");
        assert!(
            here.versions
                .iter()
                .any(|read| read.contains(&id) && read.starts_with("Ok"))
        );
    }
    assert!(here.goals.contains("bake the bread"), "{}", here.goals);
    assert!(
        here.search
            .contains(&history.second.into_inner().to_string()),
        "{}",
        here.search
    );
    assert!(here.retention.contains("30"), "{}", here.retention);
    assert!(
        here.lineage[0].contains("target: Redacted"),
        "the team's Fact is a leaf with no content: {}",
        here.lineage[0]
    );
    assert!(
        here.lineage[0].contains(&format!("{}", history.on_the_team.into_inner())),
        "the walk from the team-citing Abstraction answers"
    );
    assert!(
        !here.lineage[0].contains(&format!("{}", history.team_fact.into_inner())),
        "the team's Fact is an unavailable leaf, never named"
    );
    Ok(())
}

#[tokio::test]
async fn a_reexport_gives_the_same_rows_and_pins() -> TestResult {
    let source = Store::new("owner_import_reexport_a").await;
    let history = History::write(&source).await?;
    let stream = source.export(history.target()).await?;
    let receiving = Store::new("owner_import_reexport_b").await;
    receiving.import(&stream).await?;

    let again = receiving.export(history.target()).await?;
    assert_eq!(portable(&again)?, portable(&stream)?);
    Ok(())
}

#[tokio::test]
async fn a_forgotten_memory_is_hidden_until_restored() -> TestResult {
    let source = Store::new("owner_import_forgotten_a").await;
    let history = History::write(&source).await?;
    let stream = source.export(history.target()).await?;
    let receiving = Store::new("owner_import_forgotten_b").await;
    receiving.import(&stream).await?;

    let read = |store: &Store| {
        let engine = store.engine.clone();
        let authz = reader(history.user);
        let memory_id = history.forgotten;
        async move {
            engine
                .get_memory(
                    &authz,
                    &GetMemoryReadRequest {
                        memory_id,
                        neighbor_edges: proxiima_core::NeighborEdges::None,
                        at: ReadAt::Version,
                    },
                )
                .await
                .is_ok_and(|read| read.memory.is_some())
        }
    };
    assert!(!read(&receiving).await, "hidden after the import");
    let restored = MemoryAuthoringPort::restore_memory(
        &receiving.pg,
        &OwnerWritePermit::new_for_tests(history.owner(), MemoryKind::Fact),
        history.forgotten,
        &proxiima_core::WriteSpaces::declined(),
    )
    .await?;
    assert!(restored);
    assert!(read(&receiving).await, "readable after a restore");
    let found = receiving
        .engine
        .search(&reader(history.user), &lexical(history.owner(), "salty"))
        .await?;
    assert!(
        format!("{found:?}").contains(&history.forgotten.into_inner().to_string()),
        "the restore rebuilt its search projection"
    );
    Ok(())
}

#[tokio::test]
async fn an_ownerless_series_head_only_refuses_an_import_on_a_handle_collision() -> TestResult {
    use proxiima_core::spiice::{
        CounterRule, EraseRule, ExportRule, ForgetRule, ImportRule, KeyShape, Rebuild,
        SpiiceContract, Surface, TransferRule,
    };
    use proxiima_core::test_fixtures::SCHEMALESS_PROBE_SPIICE;

    static CONTRACT: SpiiceContract = SpiiceContract {
        schemas: &[],
        state_surfaces: &[Surface {
            table: "proxiima_core.ownerless_head_fixture",
            owner_column: None,
            key: KeyShape::Custom(&["handle"]),
            transfer: TransferRule::StaysOnKey,
            erase: EraseRule::Never {
                why: "synthetic handle bookkeeping",
            },
            export: ExportRule::DerivedFrom {
                source: "proxiima_core.memory",
                why: "the head is derived from the memory series",
            },
            import: ImportRule::Rebuilt(Rebuild::SeriesHead),
            forget: ForgetRule::Keep {
                why: "the fixture holds only handles",
            },
            lexical_language_column: None,
            counter: CounterRule::Uncounted {
                why: "a head counts no separate memory",
            },
            completeness: None,
        }],
        ..SCHEMALESS_PROBE_SPIICE
    };
    let source = Store::new("ownerless_head_source").await;
    let user = UserId::new(Uuid::now_v7());
    create_user(source.pg.pool_for_tests(), user).await?;
    let note = TestNote::new("garden", "sow beans after the frost")
        .create(&source.pg, OwnerId::from(user))
        .await?;
    let stream = source
        .export(OwnerExportTarget::PersonalOwner { user_id: user })
        .await?;

    let mut receiving = Store::new("ownerless_head_destination").await;
    let mut registry = SpiiceRegistry::new();
    registry.try_add_contract(&CONTRACT)?;
    (receiving.engine, receiving.witness) = engine_over(&receiving.pg, registry.try_freeze()?);
    let mut tx = receiving.pg.platform_scope_for_host().begin().await?;
    sqlx::query("CREATE TABLE proxiima_core.ownerless_head_fixture (handle uuid PRIMARY KEY)")
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO proxiima_core.ownerless_head_fixture (handle) VALUES ($1)")
        .bind(note.handle)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    assert_eq!(
        receiving.refused(&stream).await,
        OwnerImportRefusal::SeriesHeld {
            handle: note.handle,
            owner: None,
        }
    );

    sqlx::query("UPDATE proxiima_core.ownerless_head_fixture SET handle = $1 WHERE handle = $2")
        .bind(Uuid::now_v7())
        .bind(note.handle)
        .execute(receiving.pg.pool_for_tests())
        .await?;
    let receipt = receiving.import(&stream).await?;
    assert_eq!(receipt.written.get("proxiima_core.memory"), Some(&1));
    Ok(())
}

#[tokio::test]
async fn a_second_import_and_two_at_once_are_refused_by_handle() -> TestResult {
    let source = Store::new("owner_import_twice_a").await;
    let history = History::write(&source).await?;
    let stream = source.export(history.target()).await?;

    let receiving = Store::new("owner_import_twice_b").await;
    let (left, right) = tokio::join!(receiving.import(&stream), receiving.import(&stream));
    let outcomes = [left, right];
    let alone = Store::new("owner_import_twice_c").await;
    alone.import(&stream).await?;
    assert_eq!(
        receiving.tables().await,
        alone.tables().await,
        "the race left what the winner alone leaves"
    );
    assert_eq!(
        outcomes.iter().filter(|outcome| outcome.is_ok()).count(),
        1,
        "{outcomes:?}"
    );
    assert!(
        outcomes.iter().any(|outcome| matches!(
            outcome,
            Err(OwnerImportError::Refused(
                OwnerImportRefusal::SeriesHeld { .. }
            ))
        )),
        "{outcomes:?}"
    );
    let again = receiving.refused(&stream).await;
    assert!(
        matches!(again, OwnerImportRefusal::SeriesHeld { .. }),
        "{again:?}"
    );
    assert_eq!(
        portable(&receiving.export(history.target()).await?)?,
        portable(&stream)?,
        "the history is intact"
    );
    Ok(())
}

#[tokio::test]
async fn another_owners_reads_are_the_same_before_and_after() -> TestResult {
    let source = Store::new("owner_import_bystander_a").await;
    let history = History::write(&source).await?;
    let stream = source.export(history.target()).await?;

    let receiving = Store::new("owner_import_bystander_b").await;
    let bystander = History::write(&receiving).await?;
    let before = Reads::of(&receiving, &bystander).await?;
    receiving.import(&stream).await?;
    assert_eq!(Reads::of(&receiving, &bystander).await?, before);
    Ok(())
}

#[tokio::test]
async fn an_empty_export_imports() -> TestResult {
    let source = Store::new("owner_import_empty_a").await;
    let user = UserId::new(Uuid::now_v7());
    let stream = source
        .export(OwnerExportTarget::PersonalOwner { user_id: user })
        .await?;
    let receiving = Store::new("owner_import_empty_b").await;
    let receipt = receiving.import(&stream).await?;
    assert_eq!(receipt.owner, OwnerId::from(user));
    assert!(
        receipt.written.values().all(|count| *count == 0),
        "{receipt:?}"
    );
    Ok(())
}

#[tokio::test]
async fn an_owner_this_store_removed_is_refused() -> TestResult {
    let source = Store::new("owner_import_removed_a").await;
    let history = History::write(&source).await?;
    let stream = source.export(history.target()).await?;

    let receiving = Store::new("owner_import_removed_b").await;
    create_user(receiving.pg.pool_for_tests(), history.user).await?;
    receiving
        .pg
        .erase_personal_owner(
            &EraseAuthorization::new_for_tests(OwnerEraseTarget::PersonalOwner {
                user_id: history.user,
                drop_event_id: "dropped".to_owned(),
            }),
            history.user,
            receiving.pg.surfaces(),
        )
        .await?;
    assert_eq!(
        receiving.refused(&stream).await,
        OwnerImportRefusal::OwnerRemoved {
            owner: history.owner()
        }
    );
    Ok(())
}

#[tokio::test]
async fn an_owner_held_as_the_other_kind_is_refused() -> TestResult {
    let source = Store::new("owner_import_kind_a").await;
    let history = History::write(&source).await?;
    let stream = source.export(history.target()).await?;

    let receiving = Store::new("owner_import_kind_b").await;
    create_group(
        receiving.pg.pool_for_tests(),
        GroupId::new(history.user.into_inner()),
    )
    .await?;
    assert_eq!(
        receiving.refused(&stream).await,
        OwnerImportRefusal::OwnerKindDiffers {
            owner: history.owner()
        }
    );
    Ok(())
}

#[tokio::test]
async fn a_pin_to_a_memory_this_store_holds_is_refused() -> TestResult {
    let source = Store::new("owner_import_held_a").await;
    let history = History::write(&source).await?;
    let person = source.export(history.target()).await?;
    let team = source
        .export(OwnerExportTarget::GroupOwner {
            group_id: history.group,
        })
        .await?;

    // The team's history arrives first; the person's pin to its Fact would
    // then be an edge into a memory the person's stream does not carry.
    let receiving = Store::new("owner_import_held_b").await;
    create_group(receiving.pg.pool_for_tests(), history.group).await?;
    receiving.import(&team).await?;
    assert_eq!(
        receiving.refused(&person).await,
        OwnerImportRefusal::PinTargetHeld {
            target: history.team_fact.into_inner()
        }
    );
    Ok(())
}

#[tokio::test]
async fn a_pin_to_a_memory_this_store_erased_is_refused() -> TestResult {
    let source = Store::new("owner_import_erased_a").await;
    let history = History::write(&source).await?;
    let person = source.export(history.target()).await?;

    // A memory this store erased while another owner's Abstraction pinned
    // it, so only its erase witness answers to its id.
    let receiving = Store::new("owner_import_erased_b").await;
    let pg = &receiving.pg;
    let (gone, keeper) = (UserId::new(Uuid::now_v7()), UserId::new(Uuid::now_v7()));
    create_user(pg.pool_for_tests(), gone).await?;
    create_user(pg.pool_for_tests(), keeper).await?;
    let erased = TestNote::new("left behind", "gone")
        .create(pg, OwnerId::from(gone))
        .await?
        .memory_id;
    TestDerived::abstraction(erased)
        .create(pg, OwnerId::from(keeper))
        .await?;
    pg.erase_personal_owner(
        &EraseAuthorization::new_for_tests(OwnerEraseTarget::PersonalOwner {
            user_id: gone,
            drop_event_id: "dropped".to_owned(),
        }),
        gone,
        pg.surfaces(),
    )
    .await?;

    // The person's stream with its endpoint pointed at that id.
    let pointed = String::from_utf8(person)?.replace(
        &history.team_fact.into_inner().to_string(),
        &erased.into_inner().to_string(),
    );
    assert_eq!(
        receiving.refused(pointed.as_bytes()).await,
        OwnerImportRefusal::PinTargetHeld {
            target: erased.into_inner()
        }
    );
    Ok(())
}

#[tokio::test]
async fn a_memory_an_earlier_import_left_as_an_endpoint_is_refused() -> TestResult {
    let source = Store::new("owner_import_endpoint_a").await;
    let history = History::write(&source).await?;
    let person = source.export(history.target()).await?;
    let team = source
        .export(OwnerExportTarget::GroupOwner {
            group_id: history.group,
        })
        .await?;

    // The person's history arrives first and keeps its pin to the team's
    // Fact as an endpoint; the team's Fact arriving would make it an edge.
    let receiving = Store::new("owner_import_endpoint_b").await;
    create_group(receiving.pg.pool_for_tests(), history.group).await?;
    receiving.import(&person).await?;
    assert_eq!(
        receiving.refused(&team).await,
        OwnerImportRefusal::PinnedAsEndpoint {
            target: history.team_fact.into_inner()
        }
    );
    Ok(())
}

#[tokio::test]
async fn two_owners_sharing_an_endpoint_imported_at_once_forge_no_edge() -> TestResult {
    let source = Store::new("owner_import_overlap_a").await;
    let history = History::write(&source).await?;
    let person = source.export(history.target()).await?;
    let team = source
        .export(OwnerExportTarget::GroupOwner {
            group_id: history.group,
        })
        .await?;

    let receiving = Store::new("owner_import_overlap_b").await;
    create_group(receiving.pg.pool_for_tests(), history.group).await?;
    let (left, right) = tokio::join!(receiving.import(&person), receiving.import(&team));
    let winner = if left.is_ok() { &person } else { &team };
    let outcomes = [left, right];
    let alone = Store::new("owner_import_overlap_c").await;
    create_group(alone.pg.pool_for_tests(), history.group).await?;
    alone.import(winner).await?;
    assert_eq!(
        receiving.tables().await,
        alone.tables().await,
        "the race left what the winner alone leaves"
    );
    let target = history.team_fact.into_inner();
    assert_eq!(
        outcomes.iter().filter(|outcome| outcome.is_ok()).count(),
        1,
        "{outcomes:?}"
    );
    assert!(
        outcomes.iter().any(|outcome| matches!(
            outcome,
            Err(OwnerImportError::Refused(
                OwnerImportRefusal::PinTargetHeld { target: held }
                    | OwnerImportRefusal::PinnedAsEndpoint { target: held }
            )) if *held == target
        )),
        "{outcomes:?}"
    );
    Ok(())
}

#[tokio::test]
async fn goal_evidence_naming_a_memory_this_store_holds_is_refused() -> TestResult {
    let source = Store::new("owner_import_evidence_a").await;
    let history = History::write(&source).await?;
    let person = source.export(history.target()).await?;
    let team = source
        .export(OwnerExportTarget::GroupOwner {
            group_id: history.group,
        })
        .await?;
    let team_fact = history.team_fact.into_inner();
    let mut goal_t = None;
    let mut tampered = records(&person)
        .into_iter()
        .map(|record| match record {
            OwnerExportRecord::Row { table, mut row } if table == "proxiima_core.goal" => {
                goal_t = row["t"].as_str().map(str::to_owned);
                row["evidence_t"] = serde_json::json!([team_fact]);
                OwnerExportRecord::Row { table, row }
            }
            other => other,
        })
        .collect::<Vec<_>>();
    let goal_t: Uuid = goal_t.expect("the person's goal is streamed").parse()?;
    tampered.push(OwnerExportRecord::Pin(
        proxiima_core::owner_inverse::OwnerExportPin {
            source_t: goal_t,
            target_t: team_fact,
            kind: proxiima_core::owner_inverse::OwnerExportPinKind::Read,
        },
    ));

    let receiving = Store::new("owner_import_evidence_b").await;
    create_group(receiving.pg.pool_for_tests(), history.group).await?;
    receiving.import(&team).await?;
    assert_eq!(
        receiving.refused(&restream(tampered)).await,
        OwnerImportRefusal::PinTargetHeld { target: team_fact }
    );
    Ok(())
}

#[tokio::test]
async fn an_endpoint_is_admitted_only_for_the_exact_pin_its_import_declared() -> TestResult {
    use sqlx::Connection as _;
    let store = Store::new("owner_import_declared_pin").await;
    let (source, other, target) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    let permits = "SELECT proxiima_core.import_endpoint_permits('platform', $1, $2)";
    // One physical connection throughout, as a pool hands it back.
    let mut conn = store.pg.pool_for_tests().acquire().await?;
    let mut tx = conn.begin().await?;
    sqlx::query("SELECT set_config('proxiima_core.import_endpoints', $1, true)")
        .bind(format!("{source}:{target}"))
        .execute(&mut *tx)
        .await?;
    let declared: bool = sqlx::query_scalar(permits)
        .bind(source)
        .bind(target)
        .fetch_one(&mut *tx)
        .await?;
    let from_another: bool = sqlx::query_scalar(permits)
        .bind(other)
        .bind(target)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    let afterwards: bool = sqlx::query_scalar(permits)
        .bind(source)
        .bind(target)
        .fetch_one(&mut *conn)
        .await?;
    assert!(declared);
    assert!(!from_another, "another source's pin to the same target");
    assert!(!afterwards, "the declaration ends with its transaction");
    Ok(())
}

#[tokio::test]
async fn an_ordinary_write_after_an_import_pins_no_absent_target() -> TestResult {
    let source = Store::new("owner_import_after_a").await;
    let history = History::write(&source).await?;
    let person = source.export(history.target()).await?;
    let receiving = Store::new("owner_import_after_b").await;
    receiving.import(&person).await?;

    // The team Fact the person's stream left as an endpoint is still absent.
    let writer = UserId::new(Uuid::now_v7());
    create_user(receiving.pg.pool_for_tests(), writer).await?;
    let pinned = TestDerived::abstraction(history.team_fact)
        .create(&receiving.pg, OwnerId::from(writer))
        .await;
    assert!(
        matches!(
            pinned,
            Err(proxiima_core::StorageError::Refused {
                rule: proxiima_core::StorageRule::OriginPinMissing
                    | proxiima_core::StorageRule::DerivedMemoryPinsNothing,
                ..
            })
        ),
        "{pinned:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_stream_whose_pins_the_rows_do_not_project_is_refused() -> TestResult {
    let source = Store::new("owner_import_pins_a").await;
    let history = History::write(&source).await?;
    let stream = source.export(history.target()).await?;
    let mut dropped = false;
    let tampered = restream(
        records(&stream)
            .into_iter()
            .filter(|record| {
                let first_pin = matches!(record, OwnerExportRecord::Pin(_)) && !dropped;
                dropped |= first_pin;
                !first_pin
            })
            .collect(),
    );
    let receiving = Store::new("owner_import_pins_b").await;
    assert_eq!(
        receiving.refused(&tampered).await,
        OwnerImportRefusal::PinsDisagree
    );
    Ok(())
}

#[tokio::test]
async fn a_row_naming_a_column_this_store_lacks_is_refused() -> TestResult {
    let source = Store::new("owner_import_column_a").await;
    let history = History::write(&source).await?;
    let stream = source.export(history.target()).await?;
    let tampered = restream(
        records(&stream)
            .into_iter()
            .map(|record| match record {
                OwnerExportRecord::Row { table, mut row } if table == "proxiima_core.memory" => {
                    row["colour"] = serde_json::json!("red");
                    OwnerExportRecord::Row { table, row }
                }
                other => other,
            })
            .collect(),
    );
    let receiving = Store::new("owner_import_column_b").await;
    assert_eq!(
        receiving.refused(&tampered).await,
        OwnerImportRefusal::UnknownColumn {
            table: "proxiima_core.memory".to_owned(),
            column: "colour".to_owned()
        }
    );
    Ok(())
}

/// The person's stream with `edit` applied to the first row of `table` it
/// carries that `pick` chooses.
fn edited(
    stream: &[u8],
    table: &str,
    pick: impl Fn(&serde_json::Value) -> bool,
    edit: impl Fn(&mut serde_json::Value),
) -> Vec<u8> {
    let mut done = false;
    restream(
        records(stream)
            .into_iter()
            .map(|record| match record {
                OwnerExportRecord::Row {
                    table: name,
                    mut row,
                } if !done && name == table && pick(&row) => {
                    done = true;
                    edit(&mut row);
                    OwnerExportRecord::Row { table: name, row }
                }
                other => other,
            })
            .collect(),
    )
}

#[tokio::test]
async fn a_row_without_a_column_its_export_carries_is_refused() -> TestResult {
    let source = Store::new("owner_import_missing_a").await;
    let history = History::write(&source).await?;
    let stream = source.export(history.target()).await?;
    let tampered = edited(
        &stream,
        "proxiima_core.memory",
        |_| true,
        |row| {
            row.as_object_mut().expect("a row").remove("forgotten_at");
        },
    );
    let receiving = Store::new("owner_import_missing_b").await;
    assert_eq!(
        receiving.refused(&tampered).await,
        OwnerImportRefusal::MissingColumn {
            table: "proxiima_core.memory".to_owned(),
            column: "forgotten_at".to_owned()
        }
    );
    Ok(())
}

#[tokio::test]
async fn a_value_its_column_does_not_take_is_refused() -> TestResult {
    let source = Store::new("owner_import_value_a").await;
    let history = History::write(&source).await?;
    let stream = source.export(history.target()).await?;
    let tampered = edited(
        &stream,
        "proxiima_core.memory",
        |_| true,
        |row| {
            row["occurred_at"] = serde_json::json!("not a time");
        },
    );
    let receiving = Store::new("owner_import_value_b").await;
    assert_eq!(
        receiving.refused(&tampered).await,
        OwnerImportRefusal::BadValue {
            table: "proxiima_core.memory".to_owned(),
            column: "occurred_at".to_owned()
        }
    );
    Ok(())
}

#[tokio::test]
async fn a_reference_to_a_row_the_stream_does_not_carry_is_refused() -> TestResult {
    let source = Store::new("owner_import_reference_a").await;
    let history = History::write(&source).await?;
    let stream = source.export(history.target()).await?;
    let receiving = Store::new("owner_import_reference_b").await;

    let content = edited(
        &stream,
        "proxiima_core.memory",
        |row| !row["content_id"].is_null(),
        |row| row["content_id"] = serde_json::json!(Uuid::now_v7()),
    );
    assert_eq!(
        receiving.refused(&content).await,
        OwnerImportRefusal::UnresolvedReference {
            table: "proxiima_core.memory".to_owned(),
            column: "content_id".to_owned()
        }
    );
    let parent = edited(
        &stream,
        "proxiima_core.goal",
        |_| true,
        |row| {
            row["parent_handle"] = serde_json::json!(Uuid::now_v7());
        },
    );
    assert_eq!(
        receiving.refused(&parent).await,
        OwnerImportRefusal::UnresolvedReference {
            table: "proxiima_core.goal".to_owned(),
            column: "parent_handle".to_owned()
        }
    );
    Ok(())
}

/// The person's stream with every row of `table` replaced by `rows`, in the
/// place the surface was streamed.
fn with_surface(stream: &[u8], table: &str, rows: &[serde_json::Value]) -> Vec<u8> {
    let mut placed = false;
    let mut out = Vec::new();
    for record in records(stream) {
        let named = match &record {
            OwnerExportRecord::Row { table: name, .. }
            | OwnerExportRecord::EmptySurface { table: name } => name == table,
            _ => false,
        };
        if !named {
            out.push(record);
        } else if !placed {
            placed = true;
            if rows.is_empty() {
                out.push(OwnerExportRecord::EmptySurface {
                    table: table.to_owned(),
                });
            }
            for row in rows {
                out.push(OwnerExportRecord::Row {
                    table: table.to_owned(),
                    row: row.clone(),
                });
            }
        }
    }
    restream(out)
}

#[tokio::test]
async fn a_reference_into_a_surface_the_stream_carries_empty_is_refused() -> TestResult {
    let source = Store::new("owner_import_empty_ref_a").await;
    let history = History::write(&source).await?;
    let stream = source.export(history.target()).await?;
    let tampered = with_surface(&stream, "proxiima_core.content", &[]);
    let receiving = Store::new("owner_import_empty_ref_b").await;
    assert_eq!(
        receiving.refused(&tampered).await,
        OwnerImportRefusal::UnresolvedReference {
            table: "proxiima_core.memory".to_owned(),
            column: "content_id".to_owned()
        }
    );
    Ok(())
}

#[tokio::test]
async fn a_left_row_that_breaks_its_table_is_refused() -> TestResult {
    let source = Store::new("owner_import_left_a").await;
    let history = History::write(&source).await?;
    let stream = source.export(history.target()).await?;
    let goal = records(&stream)
        .into_iter()
        .find_map(|record| match record {
            OwnerExportRecord::Row { table, row } if table == "proxiima_core.goal" => Some(row),
            _ => None,
        })
        .expect("the person's goal is streamed");
    let binding = serde_json::json!({
        "goal_handle": goal["handle"],
        "memory_handle": Uuid::now_v7(),
        "source_owner": history.owner().into_inner(),
        "source_generation": -1,
        "controller_generation": 0,
        "bound_by": history.user.into_inner(),
    });
    let tampered = with_surface(&stream, "proxiima_core.goal_work_binding", &[binding]);
    let receiving = Store::new("owner_import_left_b").await;
    assert_eq!(
        receiving.refused(&tampered).await,
        OwnerImportRefusal::BrokenRule {
            table: "proxiima_core.goal_work_binding".to_owned(),
            rule: "goal_work_binding_source_generation_check".to_owned()
        }
    );
    Ok(())
}

#[tokio::test]
async fn an_upload_receipt_that_never_completed_is_read_through_its_table() -> TestResult {
    let source = Store::new("owner_import_aborted_a").await;
    let history = History::write(&source).await?;
    let stream = source.export(history.target()).await?;
    // An aborted receipt carries no bytes and is left out, but it is read
    // like every other row.
    let aborted = serde_json::json!({
        "upload_id": Uuid::now_v7(), "blob_id": null, "filename": "oven.pdf",
        "mime": "application/pdf", "expected_byte_len": 7, "status": "aborted",
        "sha256": null, "content_hash": null, "expires_at": "not a time",
        "completed_at": null, "aborted_at": "2026-12-09T00:00:00Z",
        "mounted_from_upload_id": null,
    });
    let tampered = with_surface(&stream, "proxiima_core.blob_uploads", &[aborted]);
    let receiving = Store::new("owner_import_aborted_b").await;
    assert_eq!(
        receiving.refused(&tampered).await,
        OwnerImportRefusal::BadValue {
            table: "proxiima_core.blob_uploads".to_owned(),
            column: "expires_at".to_owned()
        }
    );
    Ok(())
}

#[tokio::test]
async fn a_goal_title_its_table_refuses_is_refused_before_any_write() -> TestResult {
    let source = Store::new("owner_import_title_a").await;
    let history = History::write(&source).await?;
    let stream = source.export(history.target()).await?;
    let receiving = Store::new("owner_import_title_b").await;

    let missing = edited(
        &stream,
        "proxiima_core.goal",
        |_| true,
        |row| {
            row["title"] = serde_json::Value::Null;
        },
    );
    assert_eq!(
        receiving.refused(&missing).await,
        OwnerImportRefusal::BadValue {
            table: "proxiima_core.goal".to_owned(),
            column: "title".to_owned()
        }
    );
    let blank = edited(
        &stream,
        "proxiima_core.goal",
        |_| true,
        |row| {
            row["title"] = serde_json::json!("   ");
        },
    );
    assert_eq!(
        receiving.refused(&blank).await,
        OwnerImportRefusal::BrokenRule {
            table: "proxiima_core.goal".to_owned(),
            rule: "goal_title_nonblank_chk".to_owned()
        }
    );
    Ok(())
}

#[tokio::test]
async fn a_goal_motivated_by_a_later_minted_perspective_round_trips() -> TestResult {
    let source = Store::new("owner_import_later_a").await;
    let history = History::write(&source).await?;
    let stream = source.export(history.target()).await?;
    let goal_t: Uuid = records(&stream)
        .into_iter()
        .find_map(|record| match record {
            OwnerExportRecord::Row { table, row } if table == "proxiima_core.goal" => {
                row["t"].as_str().map(str::to_owned)
            }
            _ => None,
        })
        .expect("the person's goal is streamed")
        .parse()?;
    // The Perspective as a process whose clock ran ahead would have minted
    // it: its id is now above the goal's, which it motivates.
    let old = history.perspective.into_inner();
    let raised = proxiima_core::new_memory_uuid(proxiima_core::memory_store_number(old));
    assert!(goal_t < raised);
    let moved = String::from_utf8(stream)?.replace(&old.to_string(), &raised.to_string());
    let history = History {
        perspective: MemoryId::new(raised),
        ..history
    };

    let first = Store::new("owner_import_later_b").await;
    first.import(moved.as_bytes()).await?;
    let again = first.export(history.target()).await?;
    let second = Store::new("owner_import_later_c").await;
    second.import(&again).await?;
    let reads = Reads::of(&second, &history).await?;
    assert_eq!(Reads::of(&first, &history).await?, reads);
    assert!(
        reads.goals.contains(&raised.to_string()),
        "the goal names its motivation: {}",
        reads.goals
    );
    Ok(())
}

#[tokio::test]
async fn a_goal_request_resent_after_an_import_answers_a_conflict() -> TestResult {
    use proxiima_core::verbs::goal_write::{
        GoalAuthorship, GoalPayloadWrite, GoalTopologyWrite, IdempotencyKey,
    };
    let source = Store::new("owner_import_request_a").await;
    let user = UserId::new(Uuid::now_v7());
    create_user(source.pg.pool_for_tests(), user).await?;
    let request = proxiima_core::GoalCreatePayloadWriteRequest {
        owner: OwnerId::from(user),
        topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())?,
        payload: GoalPayloadWrite::from_payload(
            "bake the bread",
            "Test goal",
            proxiima_core::SimpleTextGoalV1 {},
        )?,
        request_id: IdempotencyKey::new("bake-the-bread")?,
        authorship: GoalAuthorship::User,
        author_self_perspective_id: None,
    };
    // The Goal verb writes the source goal, and answers its own resend.
    let created = source
        .engine
        .create_goal_from_payload_write(&reader(user), &request)
        .await?;
    let replayed = source
        .engine
        .create_goal_from_payload_write(&reader(user), &request)
        .await?;
    assert!(replayed.idempotent_replay);
    assert_eq!(replayed.goal_id, created.goal_id);
    let stream = source
        .export(OwnerExportTarget::PersonalOwner { user_id: user })
        .await?;

    let receiving = Store::new("owner_import_request_b").await;
    receiving.import(&stream).await?;
    let resent = receiving
        .engine
        .create_goal_from_payload_write(&reader(user), &request)
        .await;
    let err = resent.expect_err("the key belongs to the imported goal");
    assert_eq!(
        err.code,
        proxiima_core::ErrorCode::IdempotencyConflict,
        "{err:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_row_carried_twice_is_refused_by_its_key() -> TestResult {
    let source = Store::new("owner_import_twice_row_a").await;
    let history = History::write(&source).await?;
    let stream = source.export(history.target()).await?;
    let mut content = records(&stream)
        .into_iter()
        .filter_map(|record| match record {
            OwnerExportRecord::Row { table, row } if table == "proxiima_core.content" => Some(row),
            _ => None,
        })
        .collect::<Vec<_>>();
    content.push(content[0].clone());
    let tampered = with_surface(&stream, "proxiima_core.content", &content);
    let receiving = Store::new("owner_import_twice_row_b").await;
    let refusal = receiving.refused(&tampered).await;
    assert!(
        matches!(
            &refusal,
            OwnerImportRefusal::RowRefused {
                table,
                by: proxiima_core::RowRefusal::Duplicate { .. },
            } if table == "proxiima_core.content"
        ),
        "{refusal:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_goal_motivated_by_a_fact_is_refused_by_the_store() -> TestResult {
    let source = Store::new("owner_import_motive_a").await;
    let history = History::write(&source).await?;
    let stream = source.export(history.target()).await?;
    let (perspective, fact) = (history.perspective.into_inner(), history.first.into_inner());
    // The goal's motivation and its pin record both name a Fact, so the
    // stream agrees with itself and only the store's rule refuses it.
    let tampered = restream(
        records(&stream)
            .into_iter()
            .map(|record| match record {
                OwnerExportRecord::Row { table, mut row } if table == "proxiima_core.goal" => {
                    row["motivated_by"] = serde_json::json!([fact]);
                    OwnerExportRecord::Row { table, row }
                }
                OwnerExportRecord::Pin(mut pin)
                    if pin.target_t == perspective
                        && !history
                            .versions()
                            .iter()
                            .any(|v| v.into_inner() == pin.source_t) =>
                {
                    pin.target_t = fact;
                    OwnerExportRecord::Pin(pin)
                }
                other => other,
            })
            .collect(),
    );
    let receiving = Store::new("owner_import_motive_b").await;
    assert_eq!(
        receiving.refused(&tampered).await,
        OwnerImportRefusal::RowRefused {
            table: "proxiima_core.goal".to_owned(),
            by: proxiima_core::RowRefusal::Rule {
                rule: proxiima_core::StorageRule::GoalMotivationNotPerspective
            }
        }
    );
    Ok(())
}

#[tokio::test]
async fn a_store_fault_while_importing_stays_a_storage_fault() -> TestResult {
    let source = Store::new("owner_import_fault_a").await;
    let history = History::write(&source).await?;
    let stream = source.export(history.target()).await?;
    let receiving = Store::new("owner_import_fault_b").await;
    // A backstop of the store fires on a valid stream: the internal code, not
    // a rule a person can run into.
    sqlx::raw_sql(
        "CREATE FUNCTION public.import_backstop() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'backstop' USING ERRCODE = 'PX002'; END $$;
         CREATE TRIGGER import_backstop BEFORE INSERT ON proxiima_core.content
             FOR EACH ROW EXECUTE FUNCTION public.import_backstop();",
    )
    .execute(receiving.pg.pool_for_tests())
    .await?;
    let before = receiving.tables().await;
    let fault = receiving.import(&stream).await;
    assert!(
        matches!(fault, Err(OwnerImportError::Storage(_))),
        "{fault:?}"
    );
    assert_eq!(receiving.tables().await, before);
    Ok(())
}

#[tokio::test]
async fn a_perspective_with_a_fact_for_origin_is_refused_by_the_store() -> TestResult {
    let source = Store::new("owner_import_origin_a").await;
    let history = History::write(&source).await?;
    let stream = source.export(history.target()).await?;
    let (perspective, abstraction, fact) = (
        history.perspective.into_inner(),
        history.abstraction.into_inner(),
        history.first.into_inner(),
    );
    // The Perspective's origin and its pin record both name a Fact the
    // stream carries, so the stream agrees with itself and only the store's
    // rule refuses it.
    let tampered = restream(
        records(&stream)
            .into_iter()
            .map(|record| match record {
                OwnerExportRecord::Row { table, mut row }
                    if table == "proxiima_core.memory"
                        && row["t"] == serde_json::json!(perspective) =>
                {
                    row["origins"] = serde_json::json!([fact]);
                    OwnerExportRecord::Row { table, row }
                }
                OwnerExportRecord::Pin(mut pin)
                    if pin.source_t == perspective && pin.target_t == abstraction =>
                {
                    pin.target_t = fact;
                    OwnerExportRecord::Pin(pin)
                }
                other => other,
            })
            .collect(),
    );
    let receiving = Store::new("owner_import_origin_b").await;
    assert_eq!(
        receiving.refused(&tampered).await,
        OwnerImportRefusal::RowRefused {
            table: "proxiima_core.memory".to_owned(),
            by: proxiima_core::RowRefusal::Rule {
                rule: proxiima_core::StorageRule::OriginKindNotAdmitted
            }
        }
    );
    Ok(())
}

/// The stream's rows of the note sidecar, and the stamp its memories carry.
fn note_sidecar(stream: &[u8]) -> (String, Vec<serde_json::Value>) {
    let mut table = None;
    let mut rows = Vec::new();
    for record in records(stream) {
        if let OwnerExportRecord::Row { table: name, row } = record
            && name.ends_with("agent_note_v1")
        {
            table = Some(name);
            rows.push(row);
        }
    }
    (table.expect("the stream carries note sidecar rows"), rows)
}

/// Whether a sidecar row belongs to the memory `t`.
fn names(row: &serde_json::Value, t: Uuid) -> bool {
    row.as_object()
        .is_some_and(|row| row.values().any(|value| *value == serde_json::json!(t)))
}

#[tokio::test]
async fn a_stamp_without_its_sidecar_row_is_refused_by_the_store() -> TestResult {
    let source = Store::new("owner_import_stamp_a").await;
    let history = History::write(&source).await?;
    let stream = source.export(history.target()).await?;
    let first = history.first.into_inner();
    let (table, rows) = note_sidecar(&stream);
    let kept = rows
        .into_iter()
        .filter(|row| !names(row, first))
        .collect::<Vec<_>>();
    let tampered = with_surface(&stream, &table, &kept);
    let receiving = Store::new("owner_import_stamp_b").await;
    assert_eq!(
        receiving.refused(&tampered).await,
        OwnerImportRefusal::RowRefused {
            table: "proxiima_core.memory".to_owned(),
            by: proxiima_core::RowRefusal::Rule {
                rule: proxiima_core::StorageRule::SidecarStampWithoutRow
            }
        }
    );
    Ok(())
}

#[tokio::test]
async fn a_sidecar_row_without_its_stamp_is_refused_by_the_store() -> TestResult {
    let source = Store::new("owner_import_unstamped_a").await;
    let history = History::write(&source).await?;
    let stream = source.export(history.target()).await?;
    let first = history.first.into_inner();
    let (table, _) = note_sidecar(&stream);
    let tampered = restream(
        records(&stream)
            .into_iter()
            .map(|record| match record {
                OwnerExportRecord::Row {
                    table: name,
                    mut row,
                } if name == "proxiima_core.memory" && row["t"] == serde_json::json!(first) => {
                    row["sidecar_tables"] = serde_json::json!([]);
                    OwnerExportRecord::Row { table: name, row }
                }
                other => other,
            })
            .collect(),
    );
    let receiving = Store::new("owner_import_unstamped_b").await;
    assert_eq!(
        receiving.refused(&tampered).await,
        OwnerImportRefusal::RowRefused {
            table,
            by: proxiima_core::RowRefusal::Rule {
                rule: proxiima_core::StorageRule::SidecarRowUnstamped
            }
        }
    );
    Ok(())
}

#[tokio::test]
async fn a_blob_under_a_blank_schema_is_refused_by_the_store() -> TestResult {
    let source = Store::new("owner_import_blank_schema_a").await;
    let history = History::write(&source).await?;
    let stream = source.export(history.target()).await?;
    let blob = serde_json::json!({
        "blob_id": Uuid::now_v7(),
        "schema_id": " ",
        "content_hash": format!("\\x{}", "00".repeat(32)),
    });
    let tampered = with_surface(&stream, "proxiima_core.blob", &[blob]);
    let receiving = Store::new("owner_import_blank_schema_b").await;
    assert_eq!(
        receiving.refused(&tampered).await,
        OwnerImportRefusal::RowRefused {
            table: "proxiima_core.blob".to_owned(),
            by: proxiima_core::RowRefusal::Rule {
                rule: proxiima_core::StorageRule::SchemaIdBlank
            }
        }
    );
    Ok(())
}

/// One version of a Goal series as the store writes it: its state, the
/// evidence its own row declares and the cleared mark.
async fn write_goal_version(
    pg: &PgStorage,
    owner: OwnerId,
    handle: Option<Uuid>,
    key: &str,
    state: proxiima_core::verbs::goal_write::GoalState,
    evidence: &[MemoryId],
    cleared: bool,
) -> TestResult<proxiima_storage_pg::verbs::goal_timeseries::GoalWriteOutcome> {
    use proxiima_core::verbs::goal_write::GoalState;
    let close_fact_t = if matches!(state, GoalState::Achieved | GoalState::Abandoned) {
        Some(
            TestNote::new(key, "closed")
                .create(pg, owner)
                .await?
                .memory_id
                .into_inner(),
        )
    } else {
        None
    };
    let mut tx = pg.pool_for_tests().begin().await?;
    let outcome = proxiima_storage_pg::verbs::goal_timeseries::write_goal(
        &mut tx,
        &owner,
        proxiima_storage_pg::test_fixtures::writer(),
        &proxiima_storage_pg::verbs::goal_timeseries::GoalWriteCommand {
            handle,
            schema_id: "core/task-v1".into(),
            title: key.into(),
            text: None,
            state,
            request_id: proxiima_storage_pg::test_fixtures::goal_request_key(key),
            close_fact_t,
            motivated_by: Vec::new(),
            dependency_t: Vec::new(),
            evidence_t: evidence.iter().map(|id| id.into_inner()).collect(),
            evidence_cleared: cleared,
            mint_write_act: false,
            write_act_t: None,
            parent_handle: None,
        },
        pg.store_number(),
    )
    .await?;
    tx.commit().await?;
    Ok(outcome)
}

/// Each version's row (`evidence_t`, `evidence_cleared`) and the evidence a
/// read of it shows, with the version that declared each handle.
async fn goal_versions(
    store: &Store,
    user: UserId,
    versions: &[Uuid],
) -> TestResult<Vec<(Vec<Uuid>, bool, Vec<(Uuid, Uuid)>)>> {
    let mut out = Vec::new();
    for t in versions {
        let (list, cleared): (Vec<Uuid>, bool) = sqlx::query_as(
            "SELECT evidence_t, evidence_cleared FROM proxiima_core.goal WHERE t = $1",
        )
        .bind(t)
        .fetch_one(store.pg.pool_for_tests())
        .await?;
        let read = store
            .engine
            .query(
                &reader(user),
                &QueryRequest {
                    entity_kind: Some(EntityKind::Goal),
                    goal_ids: vec![proxiima_core::GoalId::new(*t)],
                    supersession: SupersessionStatus::IncludeSuperseded,
                    limit: 1,
                    ..QueryRequest::readable()
                },
            )
            .await?;
        let row = read.goals.first().ok_or("the version reads")?;
        let replay = row
            .evidence
            .iter()
            .map(|e| (e.memory.into_inner(), e.declared_by.into_inner()))
            .collect();
        out.push((list, cleared, replay));
    }
    Ok(out)
}

/// `Proxiima.Goals.rowStatement`: the bundle carries each Goal version's own
/// row with its cleared mark, so the series replays alike in the receiving
/// store: set, start, a modify that cleared, an achieve that appends.
#[tokio::test]
async fn goal_evidence_replays_the_same_after_an_import() -> TestResult {
    use proxiima_core::verbs::goal_write::GoalState;
    let source = Store::new("owner_import_goal_replay_a").await;
    let pg = &source.pg;
    let user = UserId::new(Uuid::now_v7());
    let owner = OwnerId::from(user);
    create_user(pg.pool_for_tests(), user).await?;
    let note = |title: &'static str| TestNote::new(title, "evidence").create(pg, owner);
    let (a, b, c) = (
        note("a").await?.memory_id,
        note("b").await?.memory_id,
        note("c").await?.memory_id,
    );
    let set = write_goal_version(
        pg,
        owner,
        None,
        "replay-set",
        GoalState::Active,
        &[a, b],
        false,
    )
    .await?;
    let handle = Some(set.handle);
    let start = write_goal_version(
        pg,
        owner,
        handle,
        "replay-start",
        GoalState::InProgress,
        &[],
        false,
    )
    .await?;
    let clear = write_goal_version(
        pg,
        owner,
        handle,
        "replay-clear",
        GoalState::InProgress,
        &[],
        true,
    )
    .await?;
    let achieve = write_goal_version(
        pg,
        owner,
        handle,
        "replay-achieve",
        GoalState::Achieved,
        &[c],
        false,
    )
    .await?;
    let versions = [set.t, start.t, clear.t, achieve.t];
    let there = goal_versions(&source, user, &versions).await?;
    let (a, b, c) = (a.into_inner(), b.into_inner(), c.into_inner());
    assert_eq!(
        there,
        vec![
            (vec![a, b], false, vec![(a, set.t), (b, set.t)]),
            (vec![], false, vec![(a, set.t), (b, set.t)]),
            (vec![], true, vec![]),
            (vec![c], false, vec![(c, achieve.t)]),
        ]
    );

    let stream = source
        .export(OwnerExportTarget::PersonalOwner { user_id: user })
        .await?;
    let receiving = Store::new("owner_import_goal_replay_b").await;
    receiving.import(&stream).await?;
    assert_eq!(goal_versions(&receiving, user, &versions).await?, there);
    Ok(())
}
