//! An owner's export read back into a second store: every read answers the
//! same, history intact, and each refusal only a store can give is fed the
//! stream that earns it. The refusals the stream earns on its own are
//! tested beside `OwnerImport` in core.
#![allow(clippy::doc_markdown, clippy::too_many_lines)]

use std::sync::Arc;

use proxiima_core::owner_inverse::{
    EraseAuthorization, ExportAuthorization, OwnerEraseTarget, OwnerExportRecord,
    OwnerExportStream, OwnerExportTarget, OwnerImportError, OwnerImportReceipt, OwnerImportRefusal,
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
    let (engine, witness) = Engine::new_with_system_authority_or_panic_for_tests(
        registry,
        Arc::new(pg.clone()).storage_ports(),
    );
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

    /// Register `person` here, then erase them for good.
    async fn remove_person(&self, person: UserId) -> TestResult {
        create_user(self.pg.pool_for_tests(), person).await?;
        self.pg
            .erase_personal_owner(
                &EraseAuthorization::new_for_tests(OwnerEraseTarget::PersonalOwner {
                    user_id: person,
                    drop_event_id: "dropped".to_owned(),
                }),
                person,
                self.pg.surfaces(),
            )
            .await?;
        Ok(())
    }

    fn operator(&self) -> AuthzContext {
        AuthzContext::for_system(
            &self.witness,
            OwnerRoles::empty_for_subject(UserId::new(Uuid::now_v7())),
        )
    }

    async fn import(&self, stream: &[u8]) -> Result<OwnerImportReceipt, OwnerImportError> {
        self.engine
            .import_owner(&self.operator(), &mut { stream })
            .await
    }

    async fn import_for(
        &self,
        stream: &[u8],
        person: UserId,
    ) -> Result<OwnerImportReceipt, OwnerImportError> {
        let stream = OwnerExportStream::parse(stream)
            .and_then(|stream| stream.for_person(person))
            .map_err(OwnerImportError::Refused)?;
        self.engine
            .import_owner_stream(&self.operator(), stream)
            .await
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
                &SchemaId::new("core/utterance-v1".to_owned()),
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

/// The fixture's writers are strangers, so the exported person stands in the
/// stream as the owner alone: replacing that ID in what the source answers
/// gives what the receiving store must answer the other person.
#[tokio::test]
async fn a_space_given_to_another_person_reads_the_same_for_them() -> TestResult {
    let source = Store::new("owner_import_given_a").await;
    let history = History::write(&source).await?;
    let stream = source.export(history.target()).await?;

    let person = UserId::new(Uuid::now_v7());
    let receiving = Store::new("owner_import_given_b").await;
    let receipt = receiving.import_for(&stream, person).await?;
    assert_eq!(receipt.owner, OwnerId::from(person));

    let there = Reads::of(&source, &history).await?;
    let theirs = History {
        user: person,
        ..history.clone()
    };
    let here = Reads::of(&receiving, &theirs).await?;
    let [exported, given] = [history.user, person].map(|user| user.into_inner().to_string());
    assert_eq!(
        format!("{here:?}"),
        format!("{there:?}").replace(&exported, &given)
    );
    assert!(format!("{here:?}").contains(&given));
    Ok(())
}

/// The checks about an owner are about the one the import writes for: that
/// the exported owner was removed here, or is a group here, does not matter.
#[tokio::test]
async fn an_import_for_another_person_is_held_to_that_person() -> TestResult {
    let source = Store::new("owner_import_held_a").await;
    let history = History::write(&source).await?;
    let stream = source.export(history.target()).await?;

    let receiving = Store::new("owner_import_held_b").await;
    let [removed, group, person] = [(); 3].map(|()| UserId::new(Uuid::now_v7()));
    for user in [history.user, removed] {
        receiving.remove_person(user).await?;
    }
    let as_group = GroupId::new(group.into_inner());
    create_group(receiving.pg.pool_for_tests(), as_group).await?;
    for (to, refusal) in [
        (
            removed,
            OwnerImportRefusal::OwnerRemoved {
                owner: OwnerId::from(removed),
            },
        ),
        (
            group,
            OwnerImportRefusal::OwnerKindDiffers {
                owner: OwnerId::from(group),
            },
        ),
    ] {
        match receiving.import_for(&stream, to).await {
            Err(OwnerImportError::Refused(refused)) => assert_eq!(refused, refusal),
            other => panic!("the import is refused by name, not {other:?}"),
        }
    }
    let receipt = receiving.import_for(&stream, person).await?;
    assert_eq!(receipt.owner, OwnerId::from(person));
    Ok(())
}

#[tokio::test]
async fn an_import_bounds_every_mint_floor_before_it_can_date_another_owners_fact() -> TestResult {
    let source = Store::new("owner_import_clock_source").await;
    let user = UserId::new(Uuid::now_v7());
    let owner = OwnerId::from(user);
    create_user(source.pg.pool_for_tests(), user).await?;
    let before: time::OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(source.pg.pool_for_tests())
        .await?;
    let note = TestNote::new("garden", "sow beans")
        .create(&source.pg, owner)
        .await?;
    let goal = TestGoal::new("harvest").create(&source.pg, owner).await?;
    let erasure = source
        .engine
        .begin_conversation_erase(&source.witness, owner, "garden")
        .await?;
    let stream = String::from_utf8(
        source
            .export(OwnerExportTarget::PersonalOwner { user_id: user })
            .await?,
    )?;

    let receiving = Store::new("owner_import_clock_destination").await;
    let fast_clock =
        proxiima_core::MemoryUuidGenerator::with_clock_offset_for_tests(time::Duration::days(365));
    for original in [
        note.memory_id.into_inner(),
        goal.t,
        erasure.until.into_inner(),
    ] {
        // Move one ID everywhere it occurs, including its sidecars and pins.
        let id = fast_clock.new_uuid(source.engine.store_number());
        let ahead = stream.replace(&original.to_string(), &id.to_string());
        assert_eq!(
            receiving.refused(ahead.as_bytes()).await,
            OwnerImportRefusal::FutureId { id }
        );
    }

    receiving.import(stream.as_bytes()).await?;
    // A slow, isolated writer must actually take the imported version as its
    // floor. The next owner's Fact uses that same generator and no supplied time.
    let writer = receiving
        .pg
        .with_clock_offset_for_tests(time::Duration::days(-365));
    let revision = TestNote::new("garden", "sow beans after the frost")
        .handle(note.handle)
        .create(&writer, owner)
        .await?;
    assert_eq!(revision.displaced, Some(note.memory_id));
    assert!(revision.memory_id > note.memory_id);
    let other = UserId::new(Uuid::now_v7());
    create_user(writer.pool_for_tests(), other).await?;
    let fact = TestNote::new("weather", "no frost")
        .create(&writer, OwnerId::from(other))
        .await?;
    assert!(fact.memory_id > revision.memory_id);
    let (occurred, after): (time::OffsetDateTime, time::OffsetDateTime) = sqlx::query_as(
        "SELECT occurred_at, clock_timestamp() FROM proxiima_core.live_memory
          WHERE t = $1 AND owner_id = $2",
    )
    .bind(fact.memory_id.into_inner())
    .bind(other.into_inner())
    .fetch_one(writer.pool_for_tests())
    .await?;
    assert_eq!(occurred, fact.memory_id.created_at());
    // The test may cross UTC midnight.
    assert!((before.date()..=after.date()).contains(&occurred.date()));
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
    receiving.remove_person(history.user).await?;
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
            prerequisite_handles: Vec::new(),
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

/// A person's Goals that wait on one another: `b` waits on `a`, which was
/// abandoned since, so `b`'s versions keep naming an Abandoned Goal; `c`
/// waits on `b`; `p` is decomposed into `x`.
struct Waiting {
    user: UserId,
    a: proxiima_core::GoalHandle,
    b: proxiima_core::GoalHandle,
    c: proxiima_core::GoalHandle,
    p: proxiima_core::GoalHandle,
    x: proxiima_core::GoalHandle,
}

impl Waiting {
    #[allow(clippy::many_single_char_names)]
    async fn write(store: &Store) -> TestResult<Self> {
        use proxiima_core::verbs::goal_write::{
            ChildGoalDraft, ChildGoalDrafts, GoalAuthorship, GoalCreateRequest, GoalPayloadWrite,
            GoalTopologyWrite, GoalTransitionKind, IdempotencyKey,
        };
        use proxiima_core::{GoalDecomposeRequest, GoalPrerequisites, GoalTransitionRequest};
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        create_user(store.pg.pool_for_tests(), user).await?;
        let authz = reader(user);
        let set = |key: &str, waits_on: Vec<proxiima_core::GoalHandle>| GoalCreateRequest {
            owner,
            topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())
                .expect("empty topology")
                .with_prerequisites(GoalPrerequisites::new(waits_on).expect("distinct")),
            title: key.into(),
            text: key.into(),
            payload: proxiima_core::SimpleTextGoalV1 {},
            request_id: IdempotencyKey::new(key).expect("key"),
            authorship: GoalAuthorship::User,
            author_self_perspective_id: None,
        };
        let a = store
            .engine
            .create_goal(&authz, set("import-a", Vec::new()))
            .await?;
        let b = store
            .engine
            .create_goal(&authz, set("import-b", vec![a.goal_handle]))
            .await?;
        store
            .engine
            .transition_goal(
                &authz,
                &GoalTransitionRequest {
                    owner,
                    prior_goal_id: a.goal_id,
                    transition: GoalTransitionKind::Abandon { note: None },
                    authorship: GoalAuthorship::User,
                    request_id: IdempotencyKey::new("import-a-abandon").expect("key"),
                    author_self_perspective_id: None,
                },
            )
            .await?;
        let c = store
            .engine
            .create_goal(&authz, set("import-c", vec![b.goal_handle]))
            .await?;
        let p = store
            .engine
            .create_goal(&authz, set("import-p", Vec::new()))
            .await?;
        let x = store
            .engine
            .decompose_goal(
                &authz,
                &GoalDecomposeRequest {
                    owner,
                    parent_goal_id: p.goal_id,
                    authorship: GoalAuthorship::User,
                    topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())
                        .expect("empty topology"),
                    children: ChildGoalDrafts::new(vec![ChildGoalDraft {
                        payload: GoalPayloadWrite::from_payload(
                            "import-x",
                            "import-x",
                            proxiima_core::SimpleTextGoalV1 {},
                        )
                        .expect("payload"),
                        evidence: Vec::new(),
                        prerequisites: GoalPrerequisites::default(),
                        request_id: IdempotencyKey::new("import-x").expect("key"),
                    }])
                    .expect("one child"),
                    author_self_perspective_id: None,
                },
            )
            .await?
            .children[0]
            .outcome
            .goal_handle;
        Ok(Self {
            user,
            a: a.goal_handle,
            b: b.goal_handle,
            c: c.goal_handle,
            p: p.goal_handle,
            x,
        })
    }

    fn target(&self) -> OwnerExportTarget {
        OwnerExportTarget::PersonalOwner { user_id: self.user }
    }

    /// The readiness the owner reads for the head of `goal`.
    async fn readiness(
        &self,
        store: &Store,
        goal: proxiima_core::GoalHandle,
    ) -> TestResult<proxiima_core::GoalReadiness> {
        let mut req = QueryRequest::readable();
        req.entity_kind = Some(EntityKind::Goal);
        req.goal_handles = vec![goal.into_inner()];
        let page = store.engine.query(&reader(self.user), &req).await?;
        Ok(page.goals.first().ok_or("the head reads")?.readiness)
    }
}

/// `Proxiima.Goals.prerequisiteRevision` across an import: history that
/// waits on a Goal abandoned since imports as it was, and reads as blocked
/// as before.
#[tokio::test]
async fn goals_waiting_on_an_abandoned_goal_import_as_they_were() -> TestResult {
    let source = Store::new("owner_import_waiting_a").await;
    let waiting = Waiting::write(&source).await?;
    let stream = source.export(waiting.target()).await?;
    let receiving = Store::new("owner_import_waiting_b").await;
    receiving.import(&stream).await?;
    for goal in [waiting.b, waiting.c] {
        assert_eq!(
            waiting.readiness(&receiving, goal).await?,
            waiting.readiness(&source, goal).await?,
        );
    }
    assert_eq!(
        waiting.readiness(&receiving, waiting.b).await?,
        proxiima_core::GoalReadiness::Blocked
    );
    assert_eq!(
        waiting.readiness(&receiving, waiting.c).await?,
        proxiima_core::GoalReadiness::Waiting
    );
    Ok(())
}

/// `Proxiima.ForgetRestore.goalMark`: a forgotten Goal is in the export with
/// its mark, comes over forgotten and is restored there. A stream whose mark no
/// forget would leave is refused.
#[tokio::test]
async fn a_forgotten_goal_comes_over_forgotten() -> TestResult {
    use proxiima_core::verbs::goal_write::{GoalAuthorship, GoalTransitionKind, IdempotencyKey};
    use proxiima_core::{GoalId, GoalTransitionRequest};
    let source = Store::new("owner_import_forgotten_goal_a").await;
    let goals = Waiting::write(&source).await?;
    let (authz, owner) = (reader(goals.user), OwnerId::from(goals.user));
    let gone = goals.x.into_inner();
    let marks = async |store: &Store| -> TestResult<Vec<(String, i64)>> {
        Ok(sqlx::query_as(
            "SELECT coalesce(forgotten_at::text, 'live'), count(*)
               FROM (SELECT forgotten_at FROM proxiima_core.goal WHERE handle = $1
                     UNION ALL
                     SELECT forgotten_at FROM proxiima_core.goal_head WHERE handle = $1) mark
              GROUP BY 1",
        )
        .bind(gone)
        .fetch_all(store.pg.pool_for_tests())
        .await?)
    };
    let derived = async |store: &Store| -> TestResult<(i64, i64)> {
        Ok(sqlx::query_as(
            "SELECT (SELECT count(*) FROM proxiima_core.goal_projection p WHERE p.memory_id = g.t),
                    (SELECT count(*) FROM proxiima_core.sketch s WHERE s.t = g.t)
               FROM proxiima_core.goal_head g WHERE g.handle = $1",
        )
        .bind(gone)
        .fetch_one(store.pg.pool_for_tests())
        .await?)
    };
    let head: Uuid = sqlx::query_scalar("SELECT t FROM proxiima_core.goal_head WHERE handle = $1")
        .bind(gone)
        .fetch_one(source.pg.pool_for_tests())
        .await?;
    source
        .engine
        .transition_goal(
            &authz,
            &GoalTransitionRequest {
                owner,
                prior_goal_id: GoalId::new(head),
                transition: GoalTransitionKind::Abandon { note: None },
                authorship: GoalAuthorship::User,
                request_id: IdempotencyKey::new("import-x-abandon").expect("key"),
                author_self_perspective_id: None,
            },
        )
        .await?;
    let worked = source
        .engine
        .forgettable_goal(&authz, GoalId::new(gone))
        .await?
        .ok_or("the person works it")?;
    source.engine.forget_goal(&authz, &worked).await?;

    let stream = source.export(goals.target()).await?;
    let receiving = Store::new("owner_import_forgotten_goal_b").await;
    let of = |series: proxiima_core::GoalHandle| {
        move |row: &serde_json::Value| row["handle"] == serde_json::json!(series)
    };
    let awaited = edited(&stream, "proxiima_core.goal", of(goals.c), |row| {
        row["prerequisite_handles"] = serde_json::json!([gone]);
    });
    let open = edited(&stream, "proxiima_core.goal", of(goals.c), |row| {
        row["forgotten_at"] = serde_json::json!("2026-01-01T00:00:00+00:00");
    });
    for broken in [awaited, open] {
        assert_eq!(
            receiving.refused(&broken).await,
            OwnerImportRefusal::BrokenRule {
                table: "proxiima_core.goal".to_owned(),
                rule: "a forgotten Goal is open, or an open Goal waits on a forgotten one"
                    .to_owned()
            }
        );
    }

    receiving.import(&stream).await?;
    let [(mark, 3)] = &marks(&source).await?[..] else {
        panic!("two versions and the head share one mark");
    };
    assert_ne!(mark, "live");
    assert_eq!(marks(&receiving).await?, marks(&source).await?);
    assert_eq!(derived(&receiving).await?, (0, 0));
    assert!(goals.readiness(&receiving, goals.x).await.is_err());

    let worked = receiving
        .engine
        .forgettable_goal(&authz, GoalId::new(gone))
        .await?
        .ok_or("the person works it there")?;
    assert!(receiving.engine.restore_goal(&authz, &worked).await?);
    assert_eq!(derived(&receiving).await?, (1, 1));
    goals.readiness(&receiving, goals.x).await?;
    Ok(())
}

/// A stream whose Goal rows break what a declaration is admitted by is
/// refused whole: a series named twice by one version, a series the stream
/// does not carry, a head waiting on its own descendant, directly or through
/// another Goal, and a cycle through
/// prerequisites and decomposition.
#[tokio::test]
async fn goal_prerequisites_that_a_declaration_would_refuse_are_refused() -> TestResult {
    let source = Store::new("owner_import_prerequisites_a").await;
    let waiting = Waiting::write(&source).await?;
    let stream = source.export(waiting.target()).await?;
    let receiving = Store::new("owner_import_prerequisites_b").await;
    let goal = "proxiima_core.goal";
    let of = |series: proxiima_core::GoalHandle| {
        move |row: &serde_json::Value| row["handle"] == serde_json::json!(series)
    };
    let broken = |rule: &str| OwnerImportRefusal::BrokenRule {
        table: goal.to_owned(),
        rule: rule.to_owned(),
    };

    let twice = edited(&stream, goal, of(waiting.c), |row| {
        row["prerequisite_handles"] = serde_json::json!([waiting.b, waiting.b]);
    });
    assert_eq!(
        receiving.refused(&twice).await,
        broken("invalid argument prerequisites: duplicate goal prerequisite")
    );
    let unresolved = edited(&stream, goal, of(waiting.c), |row| {
        row["prerequisite_handles"] = serde_json::json!([Uuid::now_v7()]);
    });
    assert_eq!(
        receiving.refused(&unresolved).await,
        OwnerImportRefusal::UnresolvedReference {
            table: goal.to_owned(),
            column: "prerequisite_handles".to_owned()
        }
    );
    let descendant = edited(&stream, goal, of(waiting.p), |row| {
        row["prerequisite_handles"] = serde_json::json!([waiting.x]);
    });
    assert_eq!(
        receiving.refused(&descendant).await,
        broken(&proxiima_core::PrerequisiteRefusal::Descendant.to_string())
    );
    // P waits on C, which waits on P's child X: no cycle, a dependency on
    // P's own descendant through another Goal.
    let indirect = edited(&stream, goal, of(waiting.c), |row| {
        row["prerequisite_handles"] = serde_json::json!([waiting.x]);
    });
    let indirect = edited(&indirect, goal, of(waiting.p), |row| {
        row["prerequisite_handles"] = serde_json::json!([waiting.c]);
    });
    assert_eq!(
        receiving.refused(&indirect).await,
        broken(&proxiima_core::PrerequisiteRefusal::Descendant.to_string())
    );
    let cycle = edited(&stream, goal, of(waiting.x), |row| {
        row["prerequisite_handles"] = serde_json::json!([waiting.c]);
    });
    let cycle = edited(&cycle, goal, of(waiting.c), |row| {
        row["prerequisite_handles"] = serde_json::json!([waiting.p]);
    });
    assert_eq!(
        receiving.refused(&cycle).await,
        broken(&proxiima_core::PrerequisiteRefusal::Cycle.to_string())
    );
    // The untouched stream imports.
    receiving.import(&stream).await?;
    assert_eq!(
        waiting.readiness(&receiving, waiting.a).await?,
        proxiima_core::GoalReadiness::Ready
    );
    Ok(())
}

/// A person's closed Goals and a follow-up, written on a host that keeps no
/// goal-change records: `done` achieved with a note, `held` paused with a
/// reason, `dropped` abandoned with a note, `next` following up `done`
/// and edited once, and `kid`, a decomposed child of `root` edited once.
struct Following {
    user: UserId,
    done: proxiima_core::GoalHandle,
    held: proxiima_core::GoalHandle,
    dropped: proxiima_core::GoalHandle,
    next: proxiima_core::GoalHandle,
    root: proxiima_core::GoalHandle,
    kid: proxiima_core::GoalHandle,
}

impl Following {
    async fn write(store: &Store) -> TestResult<Self> {
        use proxiima_core::verbs::goal_write::{ChildGoalDraft, ChildGoalDrafts};
        use proxiima_core::verbs::goal_write::{
            GoalAuthorship, GoalCreateRequest, GoalPayloadWrite, GoalTopologyWrite,
            GoalTransitionKind, IdempotencyKey,
        };
        use proxiima_core::{
            GoalDecomposeRequest, GoalMarkAchievedRequest, GoalModifyRequest, GoalNote,
            GoalPrerequisites, GoalTransitionRequest, PauseReason, PendingWork,
        };
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        create_user(store.pg.pool_for_tests(), user).await?;
        let authz = reader(user);
        let key = |raw: &str| IdempotencyKey::new(raw).expect("key");
        let set = |raw: &str, follows: Option<proxiima_core::GoalHandle>| GoalCreateRequest {
            owner,
            topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())
                .expect("empty topology")
                .with_follows(follows),
            title: raw.into(),
            text: raw.into(),
            payload: proxiima_core::SimpleTextGoalV1 {},
            request_id: key(raw),
            authorship: GoalAuthorship::User,
            author_self_perspective_id: None,
        };
        let transition = |prior, transition, raw: &str| GoalTransitionRequest {
            owner,
            prior_goal_id: prior,
            transition,
            authorship: GoalAuthorship::User,
            request_id: key(raw),
            author_self_perspective_id: None,
        };
        let done = store
            .engine
            .create_goal(&authz, set("follow-done", None))
            .await?;
        store
            .engine
            .mark_goal_achieved(
                &authz,
                &GoalMarkAchievedRequest {
                    owner,
                    prior_goal_id: done.goal_id,
                    authorship: GoalAuthorship::User,
                    request_id: key("follow-done-achieve"),
                    evidence: Vec::new(),
                    note: Some(GoalNote::new("shipped")?),
                    author_self_perspective_id: None,
                },
            )
            .await?;
        let held = store
            .engine
            .create_goal(&authz, set("follow-held", None))
            .await?;
        let pause = GoalTransitionKind::Pause {
            pending: PendingWork::Keep,
            reason: PauseReason::new("waiting on review")?,
        };
        store
            .engine
            .transition_goal(
                &authz,
                &transition(held.goal_id, pause, "follow-held-pause"),
            )
            .await?;
        let dropped = store
            .engine
            .create_goal(&authz, set("follow-dropped", None))
            .await?;
        let abandon = GoalTransitionKind::Abandon {
            note: Some(GoalNote::new("a better plan")?),
        };
        store
            .engine
            .transition_goal(
                &authz,
                &transition(dropped.goal_id, abandon, "follow-dropped-abandon"),
            )
            .await?;
        let next = store
            .engine
            .create_goal(&authz, set("follow-next", Some(done.goal_handle)))
            .await?;
        let edit = |prior, raw: &str| -> TestResult<GoalModifyRequest> {
            Ok(GoalModifyRequest {
                prerequisites: None,
                owner,
                prior_goal_id: prior,
                replacement: GoalPayloadWrite::from_payload(
                    raw,
                    "edited",
                    proxiima_core::SimpleTextGoalV1 {},
                )?,
                authorship: GoalAuthorship::User,
                request_id: key(&format!("{raw}-edit")),
                author_self_perspective_id: None,
                evidence: None,
                motivated_by: None,
            })
        };
        store
            .engine
            .modify_goal(&authz, &edit(next.goal_id, "follow-next")?)
            .await?;
        let root = store
            .engine
            .create_goal(&authz, set("follow-root", None))
            .await?;
        let kid = store
            .engine
            .decompose_goal(
                &authz,
                &GoalDecomposeRequest {
                    owner,
                    parent_goal_id: root.goal_id,
                    authorship: GoalAuthorship::User,
                    topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())
                        .expect("empty topology"),
                    children: ChildGoalDrafts::new(vec![ChildGoalDraft {
                        payload: GoalPayloadWrite::from_payload(
                            "follow-kid",
                            "follow-kid",
                            proxiima_core::SimpleTextGoalV1 {},
                        )?,
                        evidence: Vec::new(),
                        prerequisites: GoalPrerequisites::default(),
                        request_id: key("follow-kid"),
                    }])
                    .expect("one child"),
                    author_self_perspective_id: None,
                },
            )
            .await?
            .children
            .remove(0)
            .outcome;
        store
            .engine
            .modify_goal(&authz, &edit(kid.goal_id, "follow-kid")?)
            .await?;
        Ok(Self {
            user,
            done: done.goal_handle,
            held: held.goal_handle,
            dropped: dropped.goal_handle,
            next: next.goal_handle,
            root: root.goal_handle,
            kid: kid.goal_handle,
        })
    }

    fn target(&self) -> OwnerExportTarget {
        OwnerExportTarget::PersonalOwner { user_id: self.user }
    }

    /// Each of the person's Goal versions, in `t` order: its series, its
    /// stored change and the series it follows up.
    async fn versions(&self, store: &Store) -> TestResult<Vec<FollowingRow>> {
        Ok(sqlx::query_as(
            "SELECT t, handle, change_kind::text, change_pending::text, change_reason,
                    change_note, follows_handle
               FROM proxiima_core.goal WHERE owner_id = $1 ORDER BY t",
        )
        .bind(self.user.into_inner())
        .fetch_all(store.pg.pool_for_tests())
        .await?)
    }

    /// The owner's read of the head of `goal`.
    async fn head(
        &self,
        store: &Store,
        goal: proxiima_core::GoalHandle,
    ) -> TestResult<proxiima_core::verbs::query::GoalRow> {
        let mut req = QueryRequest::readable();
        req.entity_kind = Some(EntityKind::Goal);
        req.goal_handles = vec![goal.into_inner()];
        let page = store.engine.query(&reader(self.user), &req).await?;
        Ok(page.goals.into_iter().next().ok_or("the head reads")?)
    }
}

/// A version's `t`, series, stored change columns and follow-up.
type FollowingRow = (
    Uuid,
    Uuid,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<Uuid>,
);

/// `Proxiima.Goals.changeRecord` and `Proxiima.Goals.followRevision` across
/// an import, on hosts that keep no goal-change record: every version keeps
/// the change it stored and its follow-up, the receiving reads answer the
/// same, and the link stays through a later write there.
#[tokio::test]
async fn goal_change_records_and_follow_ups_import_as_they_were() -> TestResult {
    let source = Store::new("owner_import_following_a").await;
    let following = Following::write(&source).await?;
    let rows = following.versions(&source).await?;
    let changes: Vec<(Uuid, Option<&str>)> =
        rows.iter().map(|row| (row.1, row.2.as_deref())).collect();
    assert!(changes.contains(&(following.done.into_inner(), Some("achieve"))));
    assert!(rows.iter().any(|row| row.1 == following.held.into_inner()
        && row.3.as_deref() == Some("keep")
        && row.4.as_deref() == Some("waiting on review")));
    assert!(
        rows.iter()
            .any(|row| row.1 == following.dropped.into_inner()
                && row.5.as_deref() == Some("a better plan"))
    );
    let next: Vec<&FollowingRow> = rows
        .iter()
        .filter(|row| row.1 == following.next.into_inner())
        .collect();
    assert_eq!(next.len(), 2, "the set and the edit of next");
    assert!(
        next.iter()
            .all(|row| row.6 == Some(following.done.into_inner()))
    );
    let stream = source.export(following.target()).await?;

    let receiving = Store::new("owner_import_following_b").await;
    receiving.import(&stream).await?;
    assert_eq!(following.versions(&receiving).await?, rows);
    for store in [&source, &receiving] {
        let records: i64 = sqlx::query_scalar("SELECT count(*) FROM proxiima_core.goal_change_v1")
            .fetch_one(store.pg.pool_for_tests())
            .await?;
        assert_eq!(records, 0, "no host keeps a change record");
    }
    for goal in [
        following.done,
        following.held,
        following.dropped,
        following.next,
    ] {
        let (there, here) = (
            following.head(&source, goal).await?,
            following.head(&receiving, goal).await?,
        );
        assert_eq!((&here.change, here.follows), (&there.change, there.follows));
    }
    assert_eq!(
        following.head(&receiving, following.next).await?.follows,
        Some(following.done)
    );
    // A later write on the receiving store keeps the link.
    let head = following.head(&receiving, following.next).await?;
    receiving
        .engine
        .modify_goal(
            &reader(following.user),
            &proxiima_core::GoalModifyRequest {
                prerequisites: None,
                owner: OwnerId::from(following.user),
                prior_goal_id: head.id,
                replacement: proxiima_core::verbs::goal_write::GoalPayloadWrite::from_payload(
                    "follow-next",
                    "edited there",
                    proxiima_core::SimpleTextGoalV1 {},
                )?,
                authorship: proxiima_core::verbs::goal_write::GoalAuthorship::User,
                request_id: proxiima_core::verbs::goal_write::IdempotencyKey::new(
                    "follow-next-edit-there",
                )?,
                author_self_perspective_id: None,
                evidence: None,
                motivated_by: None,
            },
        )
        .await?;
    let after = following.versions(&receiving).await?;
    assert_eq!(after.len(), rows.len() + 1);
    assert!(
        after
            .iter()
            .filter(|row| row.1 == following.next.into_inner())
            .all(|row| row.6 == Some(following.done.into_inner()))
    );
    Ok(())
}

/// A stream whose follow-ups a set would refuse is refused whole, and the
/// store is left as it was: a follow-up of a paused or an abandoned Goal,
/// of its own series, of a series the stream does not carry, and one whose
/// versions disagree on what they follow up.
#[tokio::test]
async fn follow_ups_a_set_would_refuse_are_refused() -> TestResult {
    let source = Store::new("owner_import_follow_refused_a").await;
    let following = Following::write(&source).await?;
    let stream = source.export(following.target()).await?;
    let receiving = Store::new("owner_import_follow_refused_b").await;
    let goal = "proxiima_core.goal";
    let next = following.next.into_inner();
    let every_version = |stream: &[u8], follows: serde_json::Value| {
        restream(
            records(stream)
                .into_iter()
                .map(|record| match record {
                    OwnerExportRecord::Row { table, mut row }
                        if table == goal && row["handle"] == serde_json::json!(next) =>
                    {
                        row["follows_handle"] = follows.clone();
                        OwnerExportRecord::Row { table, row }
                    }
                    other => other,
                })
                .collect(),
        )
    };
    let not_declarable = OwnerImportRefusal::BrokenRule {
        table: goal.to_owned(),
        rule: proxiima_core::verbs::goal_write::FOLLOWS_NOT_DECLARABLE.to_owned(),
    };
    for (series, what) in [(following.held, "paused"), (following.dropped, "abandoned")] {
        assert_eq!(
            receiving
                .refused(&every_version(&stream, serde_json::json!(series)))
                .await,
            not_declarable,
            "a follow-up of a {what} Goal"
        );
    }
    assert_eq!(
        receiving
            .refused(&every_version(&stream, serde_json::json!(Uuid::now_v7())))
            .await,
        OwnerImportRefusal::UnresolvedReference {
            table: goal.to_owned(),
            column: "follows_handle".to_owned()
        }
    );
    assert_eq!(
        receiving
            .refused(&every_version(&stream, serde_json::json!(next)))
            .await,
        OwnerImportRefusal::BrokenRule {
            table: goal.to_owned(),
            rule: "goal_follows_not_own_chk".to_owned()
        }
    );
    let disagreeing = edited(
        &stream,
        goal,
        |row| row["handle"] == serde_json::json!(next),
        |row| row["follows_handle"] = serde_json::Value::Null,
    );
    assert_eq!(
        receiving.refused(&disagreeing).await,
        OwnerImportRefusal::RowRefused {
            table: goal.to_owned(),
            by: proxiima_core::RowRefusal::Rule {
                rule: proxiima_core::StorageRule::SeriesIdentityFixed
            }
        }
    );
    // The untouched stream imports.
    receiving.import(&stream).await?;
    assert_eq!(
        following.head(&receiving, following.next).await?.follows,
        Some(following.done)
    );
    Ok(())
}

/// A stream whose recorded changes or child links no write could store is
/// refused whole, and the store is left as it was: a `start` recorded on an
/// Active version (`Proxiima.Goals.start_never_leaves_active`), a `modify`
/// on a Paused one and an `achieve` on an Active one
/// (`Proxiima.Goals.changeLeaves`), and a decomposed child following up an
/// Achieved Goal at every version (`Proxiima.Goals.followRevision`). The
/// control, `held` written before changes were recorded, its set and its
/// pause both blanked to unrecorded, imports and reads as unrecorded; a
/// pause blanked alone after its recorded set is refused, as no history
/// written before changes were recorded follows a recorded version.
#[tokio::test]
async fn changes_and_child_follow_ups_no_write_stores_are_refused() -> TestResult {
    let source = Store::new("owner_import_change_refused_a").await;
    let following = Following::write(&source).await?;
    let stream = source.export(following.target()).await?;
    let receiving = Store::new("owner_import_change_refused_b").await;
    let goal = "proxiima_core.goal";
    let broken = |rule: &str| OwnerImportRefusal::BrokenRule {
        table: goal.to_owned(),
        rule: rule.to_owned(),
    };
    let version = |series: proxiima_core::GoalHandle, kind: &'static str| {
        move |row: &serde_json::Value| {
            row["handle"] == serde_json::json!(series) && row["change_kind"] == kind
        }
    };
    for (series, kind, planted) in [
        (following.next, "set", "start"),
        (following.held, "pause", "modify"),
        (following.done, "set", "achieve"),
    ] {
        let tampered = edited(&stream, goal, version(series, kind), |row| {
            row["change_kind"] = serde_json::json!(planted);
            row["change_pending"] = serde_json::Value::Null;
            row["change_reason"] = serde_json::Value::Null;
        });
        assert_eq!(
            receiving.refused(&tampered).await,
            broken("goal_change_state_chk"),
            "{planted} recorded where a {kind} stood"
        );
    }
    let kid = following.kid.into_inner();
    let child_follows = restream(
        records(&stream)
            .into_iter()
            .map(|record| match record {
                OwnerExportRecord::Row { table, mut row }
                    if table == goal && row["handle"] == serde_json::json!(kid) =>
                {
                    row["follows_handle"] = serde_json::json!(following.done);
                    OwnerExportRecord::Row { table, row }
                }
                other => other,
            })
            .collect(),
    );
    assert_eq!(
        receiving.refused(&child_follows).await,
        broken("goal_follows_root_chk")
    );

    let blank = |row: &mut serde_json::Value| {
        row["change_kind"] = serde_json::Value::Null;
        row["change_pending"] = serde_json::Value::Null;
        row["change_reason"] = serde_json::Value::Null;
    };
    let pause_alone = edited(&stream, goal, version(following.held, "pause"), blank);
    assert_eq!(
        receiving.refused(&pause_alone).await,
        broken(
            "a Goal version that records no change was written before changes, prerequisites and follow-ups were recorded"
        )
    );
    let unrecorded = edited(&pause_alone, goal, version(following.held, "set"), blank);
    receiving.import(&unrecorded).await?;
    assert_eq!(
        following.head(&receiving, following.held).await?.change,
        proxiima_core::GoalRevisionChange::Unrecorded
    );
    Ok(())
}

/// A recorded change agrees with the operation it names, the first version
/// of a series included (`Proxiima.Goals.lifecycle`,
/// `Proxiima.Goals.parentRevision`). Each stream is refused whole and leaves
/// the store, its heads included, as it was: `next`'s set, which names no
/// parent and follows up the Achieved `done`, relabelled a decomposed child;
/// `kid`'s decomposition, which names its parent, relabelled a set; and
/// `next`'s edit, an Active version after an Active one, relabelled a
/// release or a resume. The untouched stream imports.
#[tokio::test]
async fn a_change_recorded_as_another_operation_is_refused() -> TestResult {
    let source = Store::new("owner_import_relabelled_a").await;
    let following = Following::write(&source).await?;
    let stream = source.export(following.target()).await?;
    let receiving = Store::new("owner_import_relabelled_b").await;
    let goal = "proxiima_core.goal";
    let broken = |rule: &str| OwnerImportRefusal::BrokenRule {
        table: goal.to_owned(),
        rule: rule.to_owned(),
    };
    let birth = broken(
        "a Goal version that records a set names no parent and a decomposed child names its parent",
    );
    let step =
        broken("a Goal version's recorded change is the lifecycle step from the version before it");
    for (series, kind, planted, refusal) in [
        (following.next, "set", "decompose_child", &birth),
        (following.kid, "decompose_child", "set", &birth),
        (following.next, "modify", "release", &step),
        (following.next, "modify", "resume", &step),
    ] {
        let relabelled = edited(
            &stream,
            goal,
            |row| row["handle"] == serde_json::json!(series) && row["change_kind"] == kind,
            |row| row["change_kind"] = serde_json::json!(planted),
        );
        assert_eq!(
            &receiving.refused(&relabelled).await,
            refusal,
            "{planted} recorded where a {kind} stood"
        );
    }
    receiving.import(&stream).await?;
    Ok(())
}

/// A Goal `w` that waits on the open `q`, paused and resumed, and `m`, which
/// waited on `q` until a modify cleared its list.
struct Carried {
    user: UserId,
    q: proxiima_core::GoalHandle,
    w: proxiima_core::GoalHandle,
    w_head: proxiima_core::GoalId,
    m: proxiima_core::GoalHandle,
    m_head: proxiima_core::GoalId,
}

impl Carried {
    async fn write(store: &Store) -> TestResult<Self> {
        use proxiima_core::verbs::goal_write::{
            GoalAuthorship, GoalCreateRequest, GoalPayloadWrite, GoalTopologyWrite,
            GoalTransitionKind, IdempotencyKey,
        };
        use proxiima_core::{
            GoalModifyRequest, GoalPrerequisites, GoalTransitionRequest, PauseReason, PendingWork,
        };
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        create_user(store.pg.pool_for_tests(), user).await?;
        let authz = reader(user);
        let key = |raw: &str| IdempotencyKey::new(raw).expect("key");
        let set = |raw: &str, waits_on: Vec<proxiima_core::GoalHandle>| GoalCreateRequest {
            owner,
            topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())
                .expect("empty topology")
                .with_prerequisites(GoalPrerequisites::new(waits_on).expect("distinct")),
            title: raw.into(),
            text: raw.into(),
            payload: proxiima_core::SimpleTextGoalV1 {},
            request_id: key(raw),
            authorship: GoalAuthorship::User,
            author_self_perspective_id: None,
        };
        let transition = |prior, transition, raw: &str| GoalTransitionRequest {
            owner,
            prior_goal_id: prior,
            transition,
            authorship: GoalAuthorship::User,
            request_id: key(raw),
            author_self_perspective_id: None,
        };
        let q = store
            .engine
            .create_goal(&authz, set("carry-q", Vec::new()))
            .await?;
        let w = store
            .engine
            .create_goal(&authz, set("carry-w", vec![q.goal_handle]))
            .await?;
        let paused = store
            .engine
            .transition_goal(
                &authz,
                &transition(
                    w.goal_id,
                    GoalTransitionKind::Pause {
                        pending: PendingWork::Keep,
                        reason: PauseReason::new("waiting on q")?,
                    },
                    "carry-w-pause",
                ),
            )
            .await?;
        let resumed = store
            .engine
            .transition_goal(
                &authz,
                &transition(paused.goal_id, GoalTransitionKind::Resume, "carry-w-resume"),
            )
            .await?;
        let m = store
            .engine
            .create_goal(&authz, set("carry-m", vec![q.goal_handle]))
            .await?;
        let cleared = store
            .engine
            .modify_goal(
                &authz,
                &GoalModifyRequest {
                    prerequisites: Some(GoalPrerequisites::default()),
                    owner,
                    prior_goal_id: m.goal_id,
                    replacement: GoalPayloadWrite::from_payload(
                        "carry-m",
                        "no longer waits",
                        proxiima_core::SimpleTextGoalV1 {},
                    )?,
                    authorship: GoalAuthorship::User,
                    request_id: key("carry-m-clear"),
                    author_self_perspective_id: None,
                    evidence: None,
                    motivated_by: None,
                },
            )
            .await?;
        Ok(Self {
            user,
            q: q.goal_handle,
            w: w.goal_handle,
            w_head: resumed.goal_id,
            m: m.goal_handle,
            m_head: cleared.goal_id,
        })
    }

    fn target(&self) -> OwnerExportTarget {
        OwnerExportTarget::PersonalOwner { user_id: self.user }
    }

    /// The owner's start of the Goal whose head is `head`.
    async fn start(
        &self,
        store: &Store,
        head: proxiima_core::GoalId,
        raw: &str,
    ) -> Result<proxiima_core::verbs::goal_write::GoalWriteOutcome, proxiima_core::ProtocolError>
    {
        store
            .engine
            .transition_goal(
                &reader(self.user),
                &proxiima_core::GoalTransitionRequest {
                    owner: OwnerId::from(self.user),
                    prior_goal_id: head,
                    transition: proxiima_core::verbs::goal_write::GoalTransitionKind::Start,
                    authorship: proxiima_core::verbs::goal_write::GoalAuthorship::User,
                    request_id: proxiima_core::verbs::goal_write::IdempotencyKey::new(raw)
                        .expect("key"),
                    author_self_perspective_id: None,
                },
            )
            .await
    }
}

/// `Proxiima.Goals.prerequisiteRevision` across an import: a recorded
/// lifecycle change carries the prerequisites of the version before it. A
/// stream whose recorded resume of `w` holds an empty list, where `w` waited
/// on the open `q`, is refused whole, so no start can skip `q`. So is the
/// same row recording no change: history written before changes were
/// recorded waits on nothing and follows no recorded version, so an
/// unrecorded version after `w`'s recorded set cannot be such history. It
/// imported before, and a start of `w` then committed with `q` still open;
/// `a_legacy_set_takes_the_prerequisites_a_later_change_records` keeps the
/// legacy history that is real. So is `w`'s set recording no change while it
/// waits on `q`. The untouched stream imports, where `w` cannot start before
/// `q` is achieved and `m`, whose modify cleared its list, starts.
#[tokio::test]
async fn a_lifecycle_change_that_drops_its_prerequisites_is_refused() -> TestResult {
    let source = Store::new("owner_import_carry_a").await;
    let carried = Carried::write(&source).await?;
    let stream = source.export(carried.target()).await?;
    let goal = "proxiima_core.goal";
    let resume = |row: &serde_json::Value| {
        row["handle"] == serde_json::json!(carried.w) && row["change_kind"] == "resume"
    };
    let dropped = edited(&stream, goal, resume, |row| {
        row["prerequisite_handles"] = serde_json::json!([]);
    });

    let receiving = Store::new("owner_import_carry_b").await;
    let before = receiving.tables().await;
    match receiving.import(&dropped).await {
        Err(OwnerImportError::Refused(OwnerImportRefusal::BrokenRule { table, .. }))
            if table == goal => {}
        other => {
            let start = carried
                .start(&receiving, carried.w_head, "carry-w-start")
                .await;
            panic!(
                "the dropped list is not refused: {other:?}; a start of w then answers {start:?}"
            );
        }
    }
    assert_eq!(
        receiving.tables().await,
        before,
        "the refusal changed nothing"
    );

    let not_legacy = OwnerImportRefusal::BrokenRule {
        table: goal.to_owned(),
        rule: "a Goal version that records no change was written before changes, prerequisites and follow-ups were recorded".to_owned(),
    };
    let unrecorded = edited(&dropped, goal, resume, |row| {
        row["change_kind"] = serde_json::Value::Null;
    });
    assert_eq!(receiving.refused(&unrecorded).await, not_legacy);
    let unrecorded_set = edited(
        &stream,
        goal,
        |row| row["handle"] == serde_json::json!(carried.w) && row["change_kind"] == "set",
        |row| row["change_kind"] = serde_json::Value::Null,
    );
    assert_eq!(receiving.refused(&unrecorded_set).await, not_legacy);

    let control = Store::new("owner_import_carry_c").await;
    control.import(&stream).await?;
    assert!(
        carried
            .start(&control, carried.w_head, "carry-w-start")
            .await
            .is_err(),
        "w waits on q"
    );
    carried
        .start(&control, carried.m_head, "carry-m-start")
        .await?;
    Ok(())
}

/// History written before changes were recorded and the history after it
/// import together under the rules a recorded change keeps: `m` set before
/// changes were recorded, waiting on nothing, then modified to wait on the
/// open `q`, keeps that list and refuses a start; the same set followed by
/// the modify that cleared its list starts (`Proxiima.Goals.prerequisiteRevision`).
#[tokio::test]
async fn a_legacy_set_takes_the_prerequisites_a_later_change_records() -> TestResult {
    let source = Store::new("owner_import_legacy_a").await;
    let carried = Carried::write(&source).await?;
    let stream = source.export(carried.target()).await?;
    let goal = "proxiima_core.goal";
    let version = |kind: &'static str| {
        move |row: &serde_json::Value| {
            row["handle"] == serde_json::json!(carried.m) && row["change_kind"] == kind
        }
    };
    let legacy = edited(&stream, goal, version("set"), |row| {
        row["change_kind"] = serde_json::Value::Null;
        row["prerequisite_handles"] = serde_json::json!([]);
    });
    let cleared = Store::new("owner_import_legacy_b").await;
    cleared.import(&legacy).await?;
    carried
        .start(&cleared, carried.m_head, "legacy-m-start")
        .await?;

    let waiting = edited(&legacy, goal, version("modify"), |row| {
        row["prerequisite_handles"] = serde_json::json!([carried.q]);
    });
    let kept = Store::new("owner_import_legacy_c").await;
    kept.import(&waiting).await?;
    assert!(
        carried
            .start(&kept, carried.m_head, "legacy-m-start")
            .await
            .is_err(),
        "m waits on q"
    );
    Ok(())
}

/// `Proxiima.Goals.lifecycle`: a set begins its series. The dropped-list
/// stream above with `w`'s resume relabelled a set, which a set's own list
/// would let hold no prerequisite, is refused whole with the store
/// unchanged, so no second set clears what `w` waits on; so is the same set
/// keeping `q`.
#[tokio::test]
async fn a_second_set_of_a_series_is_refused() -> TestResult {
    let source = Store::new("owner_import_reborn_a").await;
    let carried = Carried::write(&source).await?;
    let stream = source.export(carried.target()).await?;
    let goal = "proxiima_core.goal";
    let resume = |row: &serde_json::Value| {
        row["handle"] == serde_json::json!(carried.w) && row["change_kind"] == "resume"
    };
    let born_again = OwnerImportRefusal::BrokenRule {
        table: goal.to_owned(),
        rule: "a Goal version that records a set or a decomposed child begins its series"
            .to_owned(),
    };
    let receiving = Store::new("owner_import_reborn_b").await;

    let dropped = edited(&stream, goal, resume, |row| {
        row["change_kind"] = serde_json::json!("set");
        row["prerequisite_handles"] = serde_json::json!([]);
    });
    assert_eq!(receiving.refused(&dropped).await, born_again);
    let kept = edited(&stream, goal, resume, |row| {
        row["change_kind"] = serde_json::json!("set");
    });
    assert_eq!(receiving.refused(&kept).await, born_again);
    Ok(())
}

/// A stream whose Goals form a cycle of parent edges alone, with no
/// prerequisite on it, is refused whole: `p`, the parent `x` was decomposed
/// under, names `x` as its own parent (`Proxiima.Goals.prerequisiteRelationAdmitted`).
#[tokio::test]
async fn a_cycle_of_parents_alone_is_refused() -> TestResult {
    let source = Store::new("owner_import_parent_cycle_a").await;
    let waiting = Waiting::write(&source).await?;
    let stream = source.export(waiting.target()).await?;
    let receiving = Store::new("owner_import_parent_cycle_b").await;
    let goal = "proxiima_core.goal";
    let cycle = edited(
        &stream,
        goal,
        |row| row["handle"] == serde_json::json!(waiting.p),
        |row| row["parent_handle"] = serde_json::json!(waiting.x),
    );
    assert_eq!(
        receiving.refused(&cycle).await,
        OwnerImportRefusal::BrokenRule {
            table: goal.to_owned(),
            rule: proxiima_core::PrerequisiteRefusal::Cycle.to_string(),
        }
    );
    receiving.import(&stream).await?;
    Ok(())
}

/// `q`, achieved, and `w`, which waited on it and was started; `r`, which
/// stays Active.
struct Started {
    user: UserId,
    w: proxiima_core::GoalHandle,
    r: proxiima_core::GoalHandle,
}

impl Started {
    async fn write(store: &Store) -> TestResult<Self> {
        use proxiima_core::verbs::goal_write::{
            GoalAuthorship, GoalCreateRequest, GoalTopologyWrite, GoalTransitionKind,
            IdempotencyKey,
        };
        use proxiima_core::{GoalMarkAchievedRequest, GoalPrerequisites, GoalTransitionRequest};
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        create_user(store.pg.pool_for_tests(), user).await?;
        let authz = reader(user);
        let key = |raw: &str| IdempotencyKey::new(raw).expect("key");
        let set = |raw: &str, waits_on: Vec<proxiima_core::GoalHandle>| GoalCreateRequest {
            owner,
            topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())
                .expect("empty topology")
                .with_prerequisites(GoalPrerequisites::new(waits_on).expect("distinct")),
            title: raw.into(),
            text: raw.into(),
            payload: proxiima_core::SimpleTextGoalV1 {},
            request_id: key(raw),
            authorship: GoalAuthorship::User,
            author_self_perspective_id: None,
        };
        let q = store
            .engine
            .create_goal(&authz, set("started-q", Vec::new()))
            .await?;
        store
            .engine
            .mark_goal_achieved(
                &authz,
                &GoalMarkAchievedRequest {
                    owner,
                    prior_goal_id: q.goal_id,
                    authorship: GoalAuthorship::User,
                    request_id: key("started-q-achieve"),
                    evidence: Vec::new(),
                    note: None,
                    author_self_perspective_id: None,
                },
            )
            .await?;
        let w = store
            .engine
            .create_goal(&authz, set("started-w", vec![q.goal_handle]))
            .await?;
        store
            .engine
            .transition_goal(
                &authz,
                &GoalTransitionRequest {
                    owner,
                    prior_goal_id: w.goal_id,
                    transition: GoalTransitionKind::Start,
                    authorship: GoalAuthorship::User,
                    request_id: key("started-w-start"),
                    author_self_perspective_id: None,
                },
            )
            .await?;
        let r = store
            .engine
            .create_goal(&authz, set("started-r", Vec::new()))
            .await?;
        Ok(Self {
            user,
            w: w.goal_handle,
            r: r.goal_handle,
        })
    }

    fn target(&self) -> OwnerExportTarget {
        OwnerExportTarget::PersonalOwner { user_id: self.user }
    }

    /// The stream with every version of `w` waiting on `r` instead, its
    /// start recording `start_as` (`"start"` keeps it, null records none).
    fn retargeted(&self, stream: &[u8], start_as: &serde_json::Value) -> Vec<u8> {
        let w = serde_json::json!(self.w);
        restream(
            records(stream)
                .into_iter()
                .map(|record| match record {
                    OwnerExportRecord::Row { table, mut row }
                        if table == "proxiima_core.goal" && row["handle"] == w =>
                    {
                        row["prerequisite_handles"] = serde_json::json!([self.r]);
                        if row["change_kind"] == "start" {
                            row["change_kind"] = start_as.clone();
                        }
                        OwnerExportRecord::Row { table, row }
                    }
                    other => other,
                })
                .collect(),
        )
    }
}

/// `Proxiima.Goals.startAdmitted` across an import: a recorded start names
/// prerequisites that were Achieved when it committed, and Achieved is
/// terminal, so each is Achieved at its head now. A stream whose recorded
/// set and start of `w` both wait on `r`, which was never achieved, is
/// refused whole. So is the same start recording no change: history written
/// before changes were recorded waits on nothing and follows no recorded
/// version, and this one imported before with a start never admitted. The
/// untouched stream imports.
#[tokio::test]
async fn a_recorded_start_on_a_prerequisite_never_achieved_is_refused() -> TestResult {
    let source = Store::new("owner_import_started_a").await;
    let started = Started::write(&source).await?;
    let stream = source.export(started.target()).await?;
    let receiving = Store::new("owner_import_started_b").await;
    let refusal = receiving
        .refused(&started.retargeted(&stream, &serde_json::json!("start")))
        .await;
    assert!(
        matches!(
            &refusal,
            OwnerImportRefusal::BrokenRule { table, .. } if table == "proxiima_core.goal"
        ),
        "{refusal:?}"
    );
    assert_eq!(
        receiving
            .refused(&started.retargeted(&stream, &serde_json::Value::Null))
            .await,
        OwnerImportRefusal::BrokenRule {
            table: "proxiima_core.goal".to_owned(),
            rule: "a Goal version that records no change was written before changes, prerequisites and follow-ups were recorded".to_owned(),
        }
    );
    let control = Store::new("owner_import_started_c").await;
    control.import(&stream).await?;
    Ok(())
}

/// `Proxiima.Goals.lifecycle` across an import: a recorded change is the
/// lifecycle step from the version before it in its series. The stream above
/// whose `w` waits on the never-achieved `r`, its start relabelled a modify,
/// which keeps its state, now stands `InProgress` after an Active version: it
/// is refused whole, with the store, its heads included, as it was, so no
/// label lets a start skip its prerequisites.
#[tokio::test]
async fn a_start_recorded_as_a_modify_is_refused() -> TestResult {
    let source = Store::new("owner_import_start_modify_a").await;
    let started = Started::write(&source).await?;
    let stream = source.export(started.target()).await?;
    let receiving = Store::new("owner_import_start_modify_b").await;
    assert_eq!(
        receiving
            .refused(&started.retargeted(&stream, &serde_json::json!("modify")))
            .await,
        OwnerImportRefusal::BrokenRule {
            table: "proxiima_core.goal".to_owned(),
            rule:
                "a Goal version's recorded change is the lifecycle step from the version before it"
                    .to_owned(),
        }
    );
    Ok(())
}

/// `Causa.GoalStep` across an import: a series enters only by a birth, a set
/// or a decomposed child in `Proxiima.Goals.birthState`, so the first
/// version of a series that records its change records one of those. The
/// stream above whose `w` waits on the never-achieved `r`, its set and its
/// start both relabelled an `InProgress` modify, would stand started with no
/// start ever admitted; it is refused whole, with the store as it was.
#[tokio::test]
async fn a_series_first_recorded_as_a_modify_is_refused() -> TestResult {
    let source = Store::new("owner_import_born_modify_a").await;
    let started = Started::write(&source).await?;
    let stream = source.export(started.target()).await?;
    let w = serde_json::json!(started.w);
    let unborn = restream(
        records(&started.retargeted(&stream, &serde_json::json!("modify")))
            .into_iter()
            .map(|record| match record {
                OwnerExportRecord::Row { table, mut row }
                    if table == "proxiima_core.goal"
                        && row["handle"] == w
                        && row["change_kind"] == "set" =>
                {
                    row["change_kind"] = serde_json::json!("modify");
                    row["state"] = serde_json::json!("InProgress");
                    OwnerExportRecord::Row { table, row }
                }
                other => other,
            })
            .collect(),
    );
    let receiving = Store::new("owner_import_born_modify_b").await;
    assert_eq!(
        receiving.refused(&unborn).await,
        OwnerImportRefusal::BrokenRule {
            table: "proxiima_core.goal".to_owned(),
            rule: "a Goal series begins with a version that records a set or a decomposed child"
                .to_owned(),
        }
    );
    Ok(())
}

/// The rule a history no order of writes leaves breaks.
const ORDER: &str = "a Goal version comes after every version its relations required before it";
const OPEN_UNDER_CLOSED: &str = "an open Goal stands under an Achieved or Abandoned parent";

/// The person's stream with `edit` applied to every version of `series` that
/// `pick` chooses.
fn edited_versions(
    stream: &[u8],
    series: proxiima_core::GoalHandle,
    pick: impl Fn(&serde_json::Value) -> bool,
    edit: impl Fn(&mut serde_json::Value),
) -> Vec<u8> {
    let series = serde_json::json!(series);
    restream(
        records(stream)
            .into_iter()
            .map(|record| match record {
                OwnerExportRecord::Row { table, mut row }
                    if table == "proxiima_core.goal" && row["handle"] == series && pick(&row) =>
                {
                    edit(&mut row);
                    OwnerExportRecord::Row { table, row }
                }
                other => other,
            })
            .collect(),
    )
}

/// Whether `row` is the version that began its series.
fn is_birth(row: &serde_json::Value) -> bool {
    row["change_kind"] == "set" || row["change_kind"] == "decompose_child"
}

/// A refusal of the Goal table by `rule`.
fn goal_rule(rule: &str) -> OwnerImportRefusal {
    OwnerImportRefusal::BrokenRule {
        table: "proxiima_core.goal".to_owned(),
        rule: rule.to_owned(),
    }
}

/// `Proxiima.Goals.prerequisiteRelationAdmitted` over a whole history: `kid`
/// born waiting on its own parent, its edit then clearing the list, leaves
/// heads no declaration rule refuses, but its parent reached it through its
/// children from its birth on, so no write declared it. The stream is
/// refused whole, the store left as it was; the untouched stream imports.
#[tokio::test]
async fn a_child_born_waiting_on_its_parent_is_refused_though_its_edit_cleared_it() -> TestResult {
    let source = Store::new("owner_import_born_on_parent_a").await;
    let following = Following::write(&source).await?;
    let stream = source.export(following.target()).await?;
    let parent = records(&stream)
        .into_iter()
        .find_map(|record| match record {
            OwnerExportRecord::Row { table, row }
                if table == "proxiima_core.goal"
                    && row["handle"] == serde_json::json!(following.kid) =>
            {
                Some(row["parent_handle"].clone())
            }
            _ => None,
        })
        .ok_or("the kid's rows")?;
    let waiting = edited_versions(&stream, following.kid, is_birth, |row| {
        row["prerequisite_handles"] = serde_json::json!([parent]);
    });
    let receiving = Store::new("owner_import_born_on_parent_b").await;
    assert_eq!(
        receiving.refused(&waiting).await,
        goal_rule(&proxiima_core::PrerequisiteRefusal::Cycle.to_string())
    );
    receiving.import(&stream).await?;
    Ok(())
}

/// `root`, its decomposed child `kid` and `kid`'s own child `grandkid`,
/// each edited once after its birth.
struct Lineage {
    user: UserId,
    root: proxiima_core::GoalHandle,
    grandkid: proxiima_core::GoalHandle,
}

impl Lineage {
    async fn write(store: &Store) -> TestResult<Self> {
        use proxiima_core::verbs::goal_write::{
            ChildGoalDraft, ChildGoalDrafts, GoalAuthorship, GoalCreateRequest, GoalPayloadWrite,
            GoalTopologyWrite, IdempotencyKey,
        };
        use proxiima_core::{GoalDecomposeRequest, GoalModifyRequest, GoalPrerequisites};
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        create_user(store.pg.pool_for_tests(), user).await?;
        let authz = reader(user);
        let key = |raw: &str| IdempotencyKey::new(raw).expect("key");
        let topology =
            || GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new()).expect("empty topology");
        let payload = |raw: &str| {
            GoalPayloadWrite::from_payload(raw, raw, proxiima_core::SimpleTextGoalV1 {})
        };
        let root = store
            .engine
            .create_goal(
                &authz,
                GoalCreateRequest {
                    owner,
                    topology: topology(),
                    title: "lineage-root".into(),
                    text: "lineage-root".into(),
                    payload: proxiima_core::SimpleTextGoalV1 {},
                    request_id: key("lineage-root"),
                    authorship: GoalAuthorship::User,
                    author_self_perspective_id: None,
                },
            )
            .await?;
        let mut born = vec![root.clone()];
        for raw in ["lineage-kid", "lineage-grandkid"] {
            let parent = born.last().ok_or("a parent")?.goal_id;
            let child = store
                .engine
                .decompose_goal(
                    &authz,
                    &GoalDecomposeRequest {
                        owner,
                        parent_goal_id: parent,
                        authorship: GoalAuthorship::User,
                        topology: topology(),
                        children: ChildGoalDrafts::new(vec![ChildGoalDraft {
                            payload: payload(raw)?,
                            evidence: Vec::new(),
                            prerequisites: GoalPrerequisites::default(),
                            request_id: key(raw),
                        }])
                        .expect("one child"),
                        author_self_perspective_id: None,
                    },
                )
                .await?
                .children
                .remove(0)
                .outcome;
            born.push(child);
        }
        for (version, raw) in born
            .iter()
            .zip(["lineage-root", "lineage-kid", "lineage-grandkid"])
        {
            store
                .engine
                .modify_goal(
                    &authz,
                    &GoalModifyRequest {
                        prerequisites: None,
                        owner,
                        prior_goal_id: version.goal_id,
                        replacement: payload(raw)?,
                        authorship: GoalAuthorship::User,
                        request_id: key(&format!("{raw}-edit")),
                        author_self_perspective_id: None,
                        evidence: None,
                        motivated_by: None,
                    },
                )
                .await?;
        }
        Ok(Self {
            user,
            root: root.goal_handle,
            grandkid: born.last().ok_or("a grandkid")?.goal_handle,
        })
    }

    fn target(&self) -> OwnerExportTarget {
        OwnerExportTarget::PersonalOwner { user_id: self.user }
    }
}

/// A relation that no version of a series could have stood in, whatever
/// other series wrote in between, is refused however deep the lineage, its
/// edits clearing it or not, and the store is left as it was:
/// `grandkid` born waiting on its grandparent `root`, and `root` born
/// waiting on its own grandchild (`Proxiima.Goals.prerequisiteRelationAdmitted`).
/// `root` following up `grandkid`, never Achieved, is refused by its head
/// (`Proxiima.Goals.followDeclarable`). The untouched stream imports.
#[tokio::test]
async fn relations_no_version_of_a_lineage_could_stand_in_are_refused() -> TestResult {
    let source = Store::new("owner_import_lineage_a").await;
    let lineage = Lineage::write(&source).await?;
    let stream = source.export(lineage.target()).await?;
    let receiving = Store::new("owner_import_lineage_b").await;
    let waits_on = |on: proxiima_core::GoalHandle| {
        move |row: &mut serde_json::Value| row["prerequisite_handles"] = serde_json::json!([on])
    };
    assert_eq!(
        receiving
            .refused(&edited_versions(
                &stream,
                lineage.grandkid,
                is_birth,
                waits_on(lineage.root)
            ))
            .await,
        goal_rule(&proxiima_core::PrerequisiteRefusal::Cycle.to_string()),
        "a grandchild born waiting on its grandparent"
    );
    assert_eq!(
        receiving
            .refused(&edited_versions(
                &stream,
                lineage.root,
                is_birth,
                waits_on(lineage.grandkid)
            ))
            .await,
        goal_rule(&proxiima_core::PrerequisiteRefusal::Descendant.to_string()),
        "a root that once waited on its grandchild"
    );
    assert_eq!(
        receiving
            .refused(&edited_versions(
                &stream,
                lineage.root,
                |_| true,
                |row| {
                    row["follows_handle"] = serde_json::json!(lineage.grandkid);
                }
            ))
            .await,
        goal_rule(proxiima_core::verbs::goal_write::FOLLOWS_NOT_DECLARABLE),
        "a root following up its own grandchild"
    );
    receiving.import(&stream).await?;
    Ok(())
}

/// `a`, `b` and `c`, three roots, each set, edited and achieved.
struct Peers {
    user: UserId,
    a: proxiima_core::GoalHandle,
    b: proxiima_core::GoalHandle,
    c: proxiima_core::GoalHandle,
}

impl Peers {
    async fn write(store: &Store) -> TestResult<Self> {
        use proxiima_core::verbs::goal_write::{
            GoalAuthorship, GoalCreateRequest, GoalPayloadWrite, GoalTopologyWrite, IdempotencyKey,
        };
        use proxiima_core::{GoalMarkAchievedRequest, GoalModifyRequest};
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        create_user(store.pg.pool_for_tests(), user).await?;
        let authz = reader(user);
        let key = |raw: &str| IdempotencyKey::new(raw).expect("key");
        let mut peers = Vec::new();
        for raw in ["peer-a", "peer-b", "peer-c"] {
            let set = store
                .engine
                .create_goal(
                    &authz,
                    GoalCreateRequest {
                        owner,
                        topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())
                            .expect("empty topology"),
                        title: raw.into(),
                        text: raw.into(),
                        payload: proxiima_core::SimpleTextGoalV1 {},
                        request_id: key(raw),
                        authorship: GoalAuthorship::User,
                        author_self_perspective_id: None,
                    },
                )
                .await?;
            let edit = store
                .engine
                .modify_goal(
                    &authz,
                    &GoalModifyRequest {
                        prerequisites: None,
                        owner,
                        prior_goal_id: set.goal_id,
                        replacement: GoalPayloadWrite::from_payload(
                            raw,
                            "edited",
                            proxiima_core::SimpleTextGoalV1 {},
                        )?,
                        authorship: GoalAuthorship::User,
                        request_id: key(&format!("{raw}-edit")),
                        author_self_perspective_id: None,
                        evidence: None,
                        motivated_by: None,
                    },
                )
                .await?;
            store
                .engine
                .mark_goal_achieved(
                    &authz,
                    &GoalMarkAchievedRequest {
                        owner,
                        prior_goal_id: edit.goal_id,
                        authorship: GoalAuthorship::User,
                        request_id: key(&format!("{raw}-achieve")),
                        evidence: Vec::new(),
                        note: None,
                        author_self_perspective_id: None,
                    },
                )
                .await?;
            peers.push(set.goal_handle);
        }
        Ok(Self {
            user,
            a: peers[0],
            b: peers[1],
            c: peers[2],
        })
    }

    fn target(&self) -> OwnerExportTarget {
        OwnerExportTarget::PersonalOwner { user_id: self.user }
    }
}

/// A set follows up a series Achieved before it
/// (`Proxiima.Goals.followDeclarable`), and a version waits on a series that
/// existed before it (`Proxiima.Goals.prerequisiteDeclarable`), so no order
/// of writes leaves, though every head is admitted: two Achieved Goals that
/// follow each other up on every version; a follow-up chain back to its
/// start; and two sets each born waiting on the other, both edits then
/// clearing the lists. Each is refused whole. Read without an order the rows
/// do not record, a chain of follow-ups imports; so does `b` following up
/// `a` and waiting on it since its edit, and a Goal that waited at its birth
/// on one that waits on it now, its own edit having cleared the list before.
#[tokio::test]
async fn follow_ups_and_births_no_order_admits_are_refused() -> TestResult {
    let source = Store::new("owner_import_peers_a").await;
    let peers = Peers::write(&source).await?;
    let stream = source.export(peers.target()).await?;
    let receiving = Store::new("owner_import_peers_b").await;
    let follows = |stream: &[u8], from, to| {
        edited_versions(
            stream,
            from,
            |_| true,
            |row| {
                row["follows_handle"] = serde_json::json!(to);
            },
        )
    };
    let waits = |stream: &[u8], from, kind: &'static str, on: proxiima_core::GoalHandle| {
        edited_versions(
            stream,
            from,
            move |row| row["change_kind"] == kind,
            |row| row["prerequisite_handles"] = serde_json::json!([on]),
        )
    };
    let unordered = goal_rule(ORDER);
    let two = follows(&follows(&stream, peers.a, peers.b), peers.b, peers.a);
    assert_eq!(
        receiving.refused(&two).await,
        unordered,
        "two follow each other"
    );
    let three = follows(
        &follows(&follows(&stream, peers.a, peers.b), peers.b, peers.c),
        peers.c,
        peers.a,
    );
    assert_eq!(
        receiving.refused(&three).await,
        unordered,
        "a chain of three"
    );
    let born_waiting = waits(
        &waits(&stream, peers.a, "set", peers.b),
        peers.b,
        "set",
        peers.a,
    );
    assert_eq!(
        receiving.refused(&born_waiting).await,
        unordered,
        "two born waiting on each other"
    );
    let chain = follows(&follows(&stream, peers.b, peers.a), peers.c, peers.b);
    Store::new("owner_import_peers_chain")
        .await
        .import(&chain)
        .await?;
    let follower_waiting = waits(
        &waits(
            &follows(&stream, peers.b, peers.a),
            peers.b,
            "modify",
            peers.a,
        ),
        peers.b,
        "achieve",
        peers.a,
    );
    Store::new("owner_import_peers_follower_waiting")
        .await
        .import(&follower_waiting)
        .await?;
    let superseded = waits(
        &waits(
            &waits(&stream, peers.a, "set", peers.b),
            peers.b,
            "modify",
            peers.a,
        ),
        peers.b,
        "achieve",
        peers.a,
    );
    Store::new("owner_import_peers_superseded")
        .await
        .import(&superseded)
        .await?;
    receiving.import(&stream).await?;
    Ok(())
}

/// A version waits on a series that existed before it
/// (`Proxiima.Goals.prerequisiteDeclarable`), and a set follows up a series
/// Achieved before it (`Proxiima.Goals.followDeclarable`), so no order of
/// writes leaves `b` following up `a` whose edit and achieve wait on `b`:
/// `b` existed before `a` was Achieved and was set after. Nor `c` following
/// up `b`, which follows up `a`, whose edit and achieve wait on `c`. No birth
/// waits on anything and every head is admitted; each stream is refused
/// whole, the store left as it was.
#[tokio::test]
async fn a_goal_achieved_waiting_on_its_own_follow_up_is_refused() -> TestResult {
    let source = Store::new("owner_import_waited_follower_a").await;
    let peers = Peers::write(&source).await?;
    let stream = source.export(peers.target()).await?;
    let receiving = Store::new("owner_import_waited_follower_b").await;
    let follows = |stream: &[u8], from, to| {
        edited_versions(
            stream,
            from,
            |_| true,
            |row| {
                row["follows_handle"] = serde_json::json!(to);
            },
        )
    };
    let waits = |stream: &[u8], from, kind: &'static str, on: proxiima_core::GoalHandle| {
        edited_versions(
            stream,
            from,
            move |row| row["change_kind"] == kind,
            |row| row["prerequisite_handles"] = serde_json::json!([on]),
        )
    };
    let unordered = goal_rule(ORDER);
    let waited_on_follower = waits(
        &waits(
            &follows(&stream, peers.b, peers.a),
            peers.a,
            "modify",
            peers.b,
        ),
        peers.a,
        "achieve",
        peers.b,
    );
    assert_eq!(
        receiving.refused(&waited_on_follower).await,
        unordered,
        "a Goal achieved waiting on its own follow-up"
    );
    let two_hops = follows(&follows(&stream, peers.b, peers.a), peers.c, peers.b);
    let two_hops = waits(
        &waits(&two_hops, peers.a, "modify", peers.c),
        peers.a,
        "achieve",
        peers.c,
    );
    assert_eq!(
        receiving.refused(&two_hops).await,
        unordered,
        "a Goal achieved waiting on the follow-up of its follow-up"
    );

    receiving.import(&stream).await?;
    Ok(())
}

/// `Causa.GoalForestInv.noOpenUnderClosed` across an import: a parent closes
/// only with every child closed, and a closed child stays closed, so a version
/// that records an achieve or an abandon comes after a close of each child,
/// and an open child leaves no order of writes. `kid`,
/// open, moved on every version under the achieved `done` or the abandoned
/// `dropped`, is refused whole. Under the paused `held` it imports: a child is
/// born only under an open parent, but the rows do not record whether `kid`
/// was born before the pause. A parent whose versions record no change leaves
/// no order to judge, yet its head is closed: `kid` under the unrecorded
/// `done` or `dropped` is refused by the heads, and under the unrecorded
/// `held` or `root` it imports, as do those unrecorded series alone.
#[tokio::test]
async fn an_open_child_under_a_recorded_close_is_refused() -> TestResult {
    let source = Store::new("owner_import_open_child_a").await;
    let following = Following::write(&source).await?;
    let stream = source.export(following.target()).await?;
    let receiving = Store::new("owner_import_open_child_b").await;
    let under = |parent: proxiima_core::GoalHandle| {
        edited_versions(
            &stream,
            following.kid,
            |_| true,
            |row| {
                row["parent_handle"] = serde_json::json!(parent);
            },
        )
    };
    for (parent, what) in [
        (following.done, "achieved"),
        (following.dropped, "abandoned"),
    ] {
        assert_eq!(
            receiving.refused(&under(parent)).await,
            goal_rule(ORDER),
            "an open child under an {what} parent"
        );
    }
    Store::new("owner_import_open_child_paused")
        .await
        .import(&under(following.held))
        .await?;

    let unrecorded = |stream: &[u8], parent: proxiima_core::GoalHandle| {
        edited_versions(
            stream,
            parent,
            |_| true,
            |row| {
                row["change_kind"] = serde_json::Value::Null;
                row["change_note"] = serde_json::Value::Null;
                row["change_pending"] = serde_json::Value::Null;
                row["change_reason"] = serde_json::Value::Null;
            },
        )
    };
    for (parent, what) in [
        (following.done, "achieved"),
        (following.dropped, "abandoned"),
    ] {
        assert_eq!(
            receiving.refused(&unrecorded(&under(parent), parent)).await,
            goal_rule(OPEN_UNDER_CLOSED),
            "an open child under an unrecorded {what} parent"
        );
    }
    for (parent, what) in [(following.held, "paused"), (following.root, "active")] {
        Store::new(&format!("owner_import_open_child_unrecorded_{what}"))
            .await
            .import(&unrecorded(&under(parent), parent))
            .await?;
    }
    let legacy = [following.done, following.dropped, following.held]
        .into_iter()
        .fold(stream.clone(), |stream, parent| unrecorded(&stream, parent));
    Store::new("owner_import_open_child_unrecorded_alone")
        .await
        .import(&legacy)
        .await?;
    receiving.import(&stream).await?;
    Ok(())
}

/// `root` decomposed into `first` and `second` in one request, each edited
/// once since.
struct Siblings {
    user: UserId,
    first: proxiima_core::GoalHandle,
    second: proxiima_core::GoalHandle,
}

impl Siblings {
    async fn write(store: &Store) -> TestResult<Self> {
        use proxiima_core::verbs::goal_write::{
            ChildGoalDraft, ChildGoalDrafts, GoalAuthorship, GoalCreateRequest, GoalPayloadWrite,
            GoalTopologyWrite, IdempotencyKey,
        };
        use proxiima_core::{GoalDecomposeRequest, GoalModifyRequest, GoalPrerequisites};
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        create_user(store.pg.pool_for_tests(), user).await?;
        let authz = reader(user);
        let key = |raw: &str| IdempotencyKey::new(raw).expect("key");
        let topology =
            || GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new()).expect("empty topology");
        let payload = |raw: &str| {
            GoalPayloadWrite::from_payload(raw, raw, proxiima_core::SimpleTextGoalV1 {})
        };
        let root = store
            .engine
            .create_goal(
                &authz,
                GoalCreateRequest {
                    owner,
                    topology: topology(),
                    title: "siblings-root".into(),
                    text: "siblings-root".into(),
                    payload: proxiima_core::SimpleTextGoalV1 {},
                    request_id: key("siblings-root"),
                    authorship: GoalAuthorship::User,
                    author_self_perspective_id: None,
                },
            )
            .await?;
        let names = ["siblings-first", "siblings-second"];
        let drafts = names
            .into_iter()
            .map(|raw| -> TestResult<ChildGoalDraft> {
                Ok(ChildGoalDraft {
                    payload: payload(raw)?,
                    evidence: Vec::new(),
                    prerequisites: GoalPrerequisites::default(),
                    request_id: key(raw),
                })
            })
            .collect::<TestResult<Vec<_>>>()?;
        let children = store
            .engine
            .decompose_goal(
                &authz,
                &GoalDecomposeRequest {
                    owner,
                    parent_goal_id: root.goal_id,
                    authorship: GoalAuthorship::User,
                    topology: topology(),
                    children: ChildGoalDrafts::new(drafts).expect("two children"),
                    author_self_perspective_id: None,
                },
            )
            .await?
            .children;
        for (child, raw) in children.iter().zip(names) {
            store
                .engine
                .modify_goal(
                    &authz,
                    &GoalModifyRequest {
                        prerequisites: None,
                        owner,
                        prior_goal_id: child.outcome.goal_id,
                        replacement: payload(raw)?,
                        authorship: GoalAuthorship::User,
                        request_id: key(&format!("{raw}-edit")),
                        author_self_perspective_id: None,
                        evidence: None,
                        motivated_by: None,
                    },
                )
                .await?;
        }
        Ok(Self {
            user,
            first: children[0].outcome.goal_handle,
            second: children[1].outcome.goal_handle,
        })
    }

    fn target(&self) -> OwnerExportTarget {
        OwnerExportTarget::PersonalOwner { user_id: self.user }
    }
}

/// `Proxiima.Goals.prerequisiteDeclarable` across a decomposition: its
/// children's declarations are admitted against the owner's heads before any
/// child is written, so no child is born waiting on a sibling of its own
/// request. `first` and `second`, born in one decomposition each waiting on
/// the other, both edits since clearing the lists, leave heads every rule
/// admits but no order of writes: the stream is refused whole and the store
/// left as it was. `second` edited to wait on `first` imports, as a writer
/// admits it, and so does the untouched stream.
#[tokio::test]
async fn siblings_born_waiting_on_each_other_are_refused() -> TestResult {
    let source = Store::new("owner_import_siblings_a").await;
    let siblings = Siblings::write(&source).await?;
    let stream = source.export(siblings.target()).await?;
    let receiving = Store::new("owner_import_siblings_b").await;
    let waits_on = |on: proxiima_core::GoalHandle| {
        move |row: &mut serde_json::Value| row["prerequisite_handles"] = serde_json::json!([on])
    };
    let born_waiting = edited_versions(
        &edited_versions(&stream, siblings.first, is_birth, waits_on(siblings.second)),
        siblings.second,
        is_birth,
        waits_on(siblings.first),
    );
    assert_eq!(receiving.refused(&born_waiting).await, goal_rule(ORDER));
    let edited = edited_versions(
        &stream,
        siblings.second,
        |row| row["change_kind"] == "modify",
        waits_on(siblings.first),
    );
    Store::new("owner_import_siblings_edited")
        .await
        .import(&edited)
        .await?;
    receiving.import(&stream).await?;
    Ok(())
}

/// A set admits the series it follows up and the ones it waits on at one
/// read (`Proxiima.Goals.followDeclarable`,
/// `Proxiima.Goals.prerequisiteDeclarable`). `follower`, set following up
/// `closer` after `closer`'s child `dropped` was abandoned and `closer`
/// achieved, cannot have been born waiting on `dropped`: `closer` was
/// Achieved only once `dropped` had closed. That stream is refused whole,
/// the store left as it was. `waiter`, set waiting on `dropped` before both
/// closes and edited since with its list carried, imports and reads
/// blocked.
#[tokio::test]
async fn a_set_waiting_on_a_goal_closed_before_its_follow_up_is_refused() -> TestResult {
    use proxiima_core::verbs::goal_write::{
        ChildGoalDraft, ChildGoalDrafts, GoalAuthorship, GoalCreateRequest, GoalPayloadWrite,
        GoalTopologyWrite, GoalTransitionKind, IdempotencyKey,
    };
    use proxiima_core::{
        GoalDecomposeRequest, GoalMarkAchievedRequest, GoalModifyRequest, GoalPrerequisites,
        GoalTransitionRequest,
    };
    let source = Store::new("owner_import_closed_wait_a").await;
    let user = UserId::new(Uuid::now_v7());
    let owner = OwnerId::from(user);
    create_user(source.pg.pool_for_tests(), user).await?;
    let authz = reader(user);
    let key = |raw: &str| IdempotencyKey::new(raw).expect("key");
    let set = |raw: &str, follows| GoalCreateRequest {
        owner,
        topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())
            .expect("empty topology")
            .with_follows(follows),
        title: raw.into(),
        text: raw.into(),
        payload: proxiima_core::SimpleTextGoalV1 {},
        request_id: key(raw),
        authorship: GoalAuthorship::User,
        author_self_perspective_id: None,
    };
    let closer = source
        .engine
        .create_goal(&authz, set("race-closer", None))
        .await?;
    let dropped = source
        .engine
        .decompose_goal(
            &authz,
            &GoalDecomposeRequest {
                owner,
                parent_goal_id: closer.goal_id,
                authorship: GoalAuthorship::User,
                topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())
                    .expect("empty topology"),
                children: ChildGoalDrafts::new(vec![ChildGoalDraft {
                    payload: GoalPayloadWrite::from_payload(
                        "race-dropped",
                        "race-dropped",
                        proxiima_core::SimpleTextGoalV1 {},
                    )?,
                    evidence: Vec::new(),
                    prerequisites: GoalPrerequisites::default(),
                    request_id: key("race-dropped"),
                }])
                .expect("one child"),
                author_self_perspective_id: None,
            },
        )
        .await?
        .children
        .remove(0)
        .outcome;
    let waits_on_dropped = GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())
        .expect("empty topology")
        .with_prerequisites(GoalPrerequisites::new(vec![dropped.goal_handle]).expect("one"));
    let waiter = source
        .engine
        .create_goal(
            &authz,
            GoalCreateRequest {
                topology: waits_on_dropped,
                ..set("race-waiter", None)
            },
        )
        .await?;
    source
        .engine
        .transition_goal(
            &authz,
            &GoalTransitionRequest {
                owner,
                prior_goal_id: dropped.goal_id,
                transition: GoalTransitionKind::Abandon { note: None },
                authorship: GoalAuthorship::User,
                request_id: key("race-dropped-abandon"),
                author_self_perspective_id: None,
            },
        )
        .await?;
    source
        .engine
        .mark_goal_achieved(
            &authz,
            &GoalMarkAchievedRequest {
                owner,
                prior_goal_id: closer.goal_id,
                authorship: GoalAuthorship::User,
                request_id: key("race-closer-achieve"),
                evidence: Vec::new(),
                note: None,
                author_self_perspective_id: None,
            },
        )
        .await?;
    source
        .engine
        .modify_goal(
            &authz,
            &GoalModifyRequest {
                prerequisites: None,
                owner,
                prior_goal_id: waiter.goal_id,
                replacement: GoalPayloadWrite::from_payload(
                    "race-waiter",
                    "edited",
                    proxiima_core::SimpleTextGoalV1 {},
                )?,
                authorship: GoalAuthorship::User,
                request_id: key("race-waiter-edit"),
                author_self_perspective_id: None,
                evidence: None,
                motivated_by: None,
            },
        )
        .await?;
    let follower = source
        .engine
        .create_goal(&authz, set("race-follower", Some(closer.goal_handle)))
        .await?;
    let stream = source
        .export(OwnerExportTarget::PersonalOwner { user_id: user })
        .await?;
    let waiting = edited_versions(&stream, follower.goal_handle, is_birth, |row| {
        row["prerequisite_handles"] = serde_json::json!([dropped.goal_handle]);
    });
    let receiving = Store::new("owner_import_closed_wait_b").await;
    assert_eq!(receiving.refused(&waiting).await, goal_rule(ORDER));
    receiving.import(&stream).await?;
    let mut req = QueryRequest::readable();
    req.entity_kind = Some(EntityKind::Goal);
    req.goal_handles = vec![waiter.goal_handle.into_inner()];
    let page = receiving.engine.query(&reader(user), &req).await?;
    assert_eq!(
        page.goals.first().ok_or("the head reads")?.readiness,
        proxiima_core::GoalReadiness::Blocked
    );
    Ok(())
}

/// One person's Goal writes through the engine, for the histories below.
struct Writes<'a> {
    store: &'a Store,
    user: UserId,
}

impl<'a> Writes<'a> {
    async fn new(store: &'a Store) -> TestResult<Self> {
        let user = UserId::new(Uuid::now_v7());
        create_user(store.pg.pool_for_tests(), user).await?;
        Ok(Self { store, user })
    }

    fn owner(&self) -> OwnerId {
        OwnerId::from(self.user)
    }

    fn target(&self) -> OwnerExportTarget {
        OwnerExportTarget::PersonalOwner { user_id: self.user }
    }

    async fn set(
        &self,
        raw: &str,
        follows: Option<proxiima_core::GoalHandle>,
        waits_on: &[proxiima_core::GoalHandle],
    ) -> TestResult<proxiima_core::verbs::goal_write::GoalWriteOutcome> {
        let topology = proxiima_core::verbs::goal_write::GoalTopologyWrite::new(
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )
        .expect("empty topology")
        .with_follows(follows)
        .with_prerequisites(proxiima_core::GoalPrerequisites::new(waits_on.to_vec())?);
        self.set_with(raw, topology).await
    }

    /// A set whose dependencies pin each version of `pins`.
    async fn set_pinning(
        &self,
        raw: &str,
        pins: &[proxiima_core::GoalId],
    ) -> TestResult<proxiima_core::verbs::goal_write::GoalWriteOutcome> {
        use proxiima_core::verbs::goal_write::{GoalDependencyRef, GoalTopologyWrite};
        let pins = pins.iter().copied().map(GoalDependencyRef::new).collect();
        let topology = GoalTopologyWrite::new(Vec::new(), pins, Vec::new()).expect("distinct pins");
        self.set_with(raw, topology).await
    }

    async fn set_with(
        &self,
        raw: &str,
        topology: proxiima_core::verbs::goal_write::GoalTopologyWrite,
    ) -> TestResult<proxiima_core::verbs::goal_write::GoalWriteOutcome> {
        use proxiima_core::verbs::goal_write::{GoalAuthorship, GoalCreateRequest, IdempotencyKey};
        Ok(self
            .store
            .engine
            .create_goal(
                &reader(self.user),
                GoalCreateRequest {
                    owner: self.owner(),
                    topology,
                    title: raw.into(),
                    text: raw.into(),
                    payload: proxiima_core::SimpleTextGoalV1 {},
                    request_id: IdempotencyKey::new(raw).expect("key"),
                    authorship: GoalAuthorship::User,
                    author_self_perspective_id: None,
                },
            )
            .await?)
    }

    async fn decompose(
        &self,
        parent: proxiima_core::GoalId,
        raw: &str,
    ) -> TestResult<proxiima_core::verbs::goal_write::GoalWriteOutcome> {
        use proxiima_core::verbs::goal_write::{
            ChildGoalDraft, ChildGoalDrafts, GoalAuthorship, GoalPayloadWrite, GoalTopologyWrite,
            IdempotencyKey,
        };
        Ok(self
            .store
            .engine
            .decompose_goal(
                &reader(self.user),
                &proxiima_core::GoalDecomposeRequest {
                    owner: self.owner(),
                    parent_goal_id: parent,
                    authorship: GoalAuthorship::User,
                    topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())
                        .expect("empty topology"),
                    children: ChildGoalDrafts::new(vec![ChildGoalDraft {
                        payload: GoalPayloadWrite::from_payload(
                            raw,
                            raw,
                            proxiima_core::SimpleTextGoalV1 {},
                        )?,
                        evidence: Vec::new(),
                        prerequisites: proxiima_core::GoalPrerequisites::default(),
                        request_id: IdempotencyKey::new(raw).expect("key"),
                    }])
                    .expect("one child"),
                    author_self_perspective_id: None,
                },
            )
            .await?
            .children
            .remove(0)
            .outcome)
    }

    /// An edit of `prior` that declares `waits_on`, or carries its list.
    async fn modify(
        &self,
        prior: proxiima_core::GoalId,
        raw: &str,
        waits_on: Option<&[proxiima_core::GoalHandle]>,
    ) -> TestResult<proxiima_core::verbs::goal_write::GoalWriteOutcome> {
        use proxiima_core::verbs::goal_write::{GoalAuthorship, GoalPayloadWrite, IdempotencyKey};
        Ok(self
            .store
            .engine
            .modify_goal(
                &reader(self.user),
                &proxiima_core::GoalModifyRequest {
                    prerequisites: waits_on
                        .map(|handles| proxiima_core::GoalPrerequisites::new(handles.to_vec()))
                        .transpose()?,
                    owner: self.owner(),
                    prior_goal_id: prior,
                    replacement: GoalPayloadWrite::from_payload(
                        raw,
                        "edited",
                        proxiima_core::SimpleTextGoalV1 {},
                    )?,
                    authorship: GoalAuthorship::User,
                    request_id: IdempotencyKey::new(raw).expect("key"),
                    author_self_perspective_id: None,
                    evidence: None,
                    motivated_by: None,
                },
            )
            .await?)
    }

    async fn achieve(
        &self,
        prior: proxiima_core::GoalId,
        raw: &str,
    ) -> TestResult<proxiima_core::verbs::goal_write::GoalWriteOutcome> {
        use proxiima_core::verbs::goal_write::{GoalAuthorship, IdempotencyKey};
        Ok(self
            .store
            .engine
            .mark_goal_achieved(
                &reader(self.user),
                &proxiima_core::GoalMarkAchievedRequest {
                    owner: self.owner(),
                    prior_goal_id: prior,
                    authorship: GoalAuthorship::User,
                    request_id: IdempotencyKey::new(raw).expect("key"),
                    evidence: Vec::new(),
                    note: None,
                    author_self_perspective_id: None,
                },
            )
            .await?)
    }

    async fn abandon(&self, prior: proxiima_core::GoalId, raw: &str) -> TestResult {
        use proxiima_core::verbs::goal_write::{
            GoalAuthorship, GoalTransitionKind, IdempotencyKey,
        };
        self.store
            .engine
            .transition_goal(
                &reader(self.user),
                &proxiima_core::GoalTransitionRequest {
                    owner: self.owner(),
                    prior_goal_id: prior,
                    transition: GoalTransitionKind::Abandon { note: None },
                    authorship: GoalAuthorship::User,
                    request_id: IdempotencyKey::new(raw).expect("key"),
                    author_self_perspective_id: None,
                },
            )
            .await?;
        Ok(())
    }
}

/// An edit reads what it declares after the version it revises committed
/// (`Proxiima.Goals.prerequisiteDeclarable`). `follower` was set following
/// up `closer`, achieved only once its child `dropped` was abandoned, so no
/// edit of `follower` read `dropped` open: the stream whose edit of
/// `follower` waits on `dropped` is refused whole, the store left as it was.
/// The same edit waiting on `open`, never closed, imports.
#[tokio::test]
async fn an_edit_waiting_on_a_goal_closed_before_its_series_was_set_is_refused() -> TestResult {
    let source = Store::new("owner_import_edit_wait_a").await;
    let w = Writes::new(&source).await?;
    let closer = w.set("edit-wait-closer", None, &[]).await?;
    let dropped = w.decompose(closer.goal_id, "edit-wait-dropped").await?;
    let open = w.set("edit-wait-open", None, &[]).await?;
    w.abandon(dropped.goal_id, "edit-wait-abandon").await?;
    w.achieve(closer.goal_id, "edit-wait-achieve").await?;
    let follower = w
        .set("edit-wait-follower", Some(closer.goal_handle), &[])
        .await?;
    w.modify(follower.goal_id, "edit-wait-edit", None).await?;
    let stream = source.export(w.target()).await?;
    let edit_waiting_on = |series: proxiima_core::GoalHandle| {
        edited_versions(
            &stream,
            follower.goal_handle,
            |row| row["change_kind"] == "modify",
            |row| row["prerequisite_handles"] = serde_json::json!([series]),
        )
    };
    let receiving = Store::new("owner_import_edit_wait_b").await;
    assert_eq!(
        receiving
            .refused(&edit_waiting_on(dropped.goal_handle))
            .await,
        goal_rule(ORDER)
    );
    receiving.import(&edit_waiting_on(open.goal_handle)).await?;
    Ok(())
}

/// `a` born waiting on `b`; `b` edited and achieved; `c` set following up
/// `b`; `a` edited to wait on `c`. With `cleared`, `a` was edited to wait on
/// nothing before `b`'s edit, which then waits on `a`; otherwise `b`'s edit
/// carries its list.
async fn swapped_wait(
    store: &Store,
    cleared: bool,
) -> TestResult<(
    Writes<'_>,
    proxiima_core::GoalHandle,
    proxiima_core::GoalHandle,
)> {
    let w = Writes::new(store).await?;
    let b = w.set("swap-b", None, &[]).await?;
    let mut a = w.set("swap-a", None, &[b.goal_handle]).await?;
    if cleared {
        a = w.modify(a.goal_id, "swap-a-clear", Some(&[])).await?;
    }
    let waits_on_a = [a.goal_handle];
    let b_edit = w
        .modify(b.goal_id, "swap-b-edit", cleared.then_some(&waits_on_a[..]))
        .await?;
    w.achieve(b_edit.goal_id, "swap-b-achieve").await?;
    let c = w.set("swap-c", Some(b.goal_handle), &[]).await?;
    w.modify(a.goal_id, "swap-a-edit", Some(&[c.goal_handle]))
        .await?;
    Ok((w, a.goal_handle, b.goal_handle))
}

/// A declaration that adds an edge into existing Goals is admitted against
/// the lists in force where it reads (`Proxiima.Goals.prerequisiteRelationAdmitted`).
/// `b`'s edit waiting on `a` was read after `a` was born waiting on `b`, and
/// before `a`'s edit swapped that wait for `c`, which follows up `b`,
/// Achieved after the edit: it closed a cycle where it read. The stream is
/// refused whole, though no head waits on `b`. Had `a` cleared its wait
/// before, the same final lists import.
#[tokio::test]
async fn an_edit_closing_a_cycle_with_a_wait_in_force_is_refused() -> TestResult {
    let source = Store::new("owner_import_swap_a").await;
    let (w, a, b) = swapped_wait(&source, false).await?;
    let stream = source.export(w.target()).await?;
    let cycle = edited_versions(
        &stream,
        b,
        |row| !is_birth(row),
        |row| row["prerequisite_handles"] = serde_json::json!([a]),
    );
    let receiving = Store::new("owner_import_swap_b").await;
    assert_eq!(receiving.refused(&cycle).await, goal_rule(ORDER));

    let cleared = Store::new("owner_import_swap_cleared_a").await;
    let (w, _, _) = swapped_wait(&cleared, true).await?;
    receiving.import(&cleared.export(w.target()).await?).await?;
    Ok(())
}

/// `a` and `b`, each edited (`a1`, `b1`); with `cleared`, `b` edited again;
/// `c` set pinning `a1` and `b`'s last edit when `pinned`; then `a` and `b`
/// edited to wait on `c`. Every edit before `c` carries its list.
async fn pinned_edits(
    store: &Store,
    pinned: bool,
    cleared: bool,
) -> TestResult<(
    Writes<'_>,
    [proxiima_core::verbs::goal_write::GoalWriteOutcome; 2],
)> {
    let w = Writes::new(store).await?;
    let a = w.set("pin-a", None, &[]).await?;
    let b = w.set("pin-b", None, &[]).await?;
    let a1 = w.modify(a.goal_id, "pin-a1", None).await?;
    let b1 = w.modify(b.goal_id, "pin-b1", None).await?;
    let b_last = if cleared {
        w.modify(b1.goal_id, "pin-b1-again", None).await?
    } else {
        b1.clone()
    };
    let pins = [a1.goal_id, b_last.goal_id];
    let c = w
        .set_pinning("pin-c", if pinned { &pins[..] } else { &[] })
        .await?;
    w.modify(a1.goal_id, "pin-a2", Some(&[c.goal_handle]))
        .await?;
    w.modify(b_last.goal_id, "pin-b2", Some(&[c.goal_handle]))
        .await?;
    Ok((w, [a1, b1]))
}

/// `stream` with the edit `a1` waiting on `b1`'s series and `b1` on `a1`'s.
fn edits_waiting_on_each_other(
    stream: &[u8],
    [a1, b1]: &[proxiima_core::verbs::goal_write::GoalWriteOutcome; 2],
) -> Vec<u8> {
    let at = |version: proxiima_core::GoalId| {
        move |row: &serde_json::Value| row["t"] == serde_json::json!(version.into_inner())
    };
    let a_waits = edited_versions(stream, a1.goal_handle, at(a1.goal_id), |row| {
        row["prerequisite_handles"] = serde_json::json!([b1.goal_handle]);
    });
    edited_versions(&a_waits, b1.goal_handle, at(b1.goal_id), |row| {
        row["prerequisite_handles"] = serde_json::json!([a1.goal_handle]);
    })
}

/// Every committed state keeps the heads rule
/// (`Proxiima.Goals.prerequisiteRelationAdmitted`). `a`'s edit waiting on
/// `b` and `b`'s on `a` both stood when `c`, pinning both, was set, and
/// until each was edited to wait on `c`, whichever of them came first: the
/// stream is refused whole, though every head is admitted and every
/// version comes after what it required. The same lists import where `c`
/// pins neither, and where `b`'s wait was edited away before `c`.
#[tokio::test]
async fn waits_that_stood_together_in_a_cycle_are_refused() -> TestResult {
    let receiving = Store::new("owner_import_pinned_b").await;
    let source = Store::new("owner_import_pinned_a").await;
    let (w, edits) = pinned_edits(&source, true, false).await?;
    let stream = source.export(w.target()).await?;
    assert_eq!(
        receiving
            .refused(&edits_waiting_on_each_other(&stream, &edits))
            .await,
        goal_rule(ORDER)
    );
    for (name, pinned, cleared) in [
        ("owner_import_unpinned_a", false, false),
        ("owner_import_cleared_a", true, true),
    ] {
        let source = Store::new(name).await;
        let (w, edits) = pinned_edits(&source, pinned, cleared).await?;
        let stream = source.export(w.target()).await?;
        receiving
            .import(&edits_waiting_on_each_other(&stream, &edits))
            .await?;
    }
    Ok(())
}

/// What [`crossed_pins`] wrote.
struct Crossed<'a> {
    w: Writes<'a>,
    edits: [proxiima_core::verbs::goal_write::GoalWriteOutcome; 2],
    a: proxiima_core::GoalHandle,
    c: proxiima_core::verbs::goal_write::GoalWriteOutcome,
    d: proxiima_core::verbs::goal_write::GoalWriteOutcome,
}

/// `a` and `b` edited (`a1`, `b1`, lists carried); `c` set pinning `a1` and
/// `d` pinning `b1`; `a` edited to wait on `d`, and `b` on `c` when `cross`,
/// else on nothing.
async fn crossed_pins(store: &Store, cross: bool) -> TestResult<Crossed<'_>> {
    let writes = Writes::new(store).await?;
    let first = writes.set("cross-a", None, &[]).await?;
    let second = writes.set("cross-b", None, &[]).await?;
    let a1 = writes.modify(first.goal_id, "cross-a1", None).await?;
    let b1 = writes.modify(second.goal_id, "cross-b1", None).await?;
    let left_pin = writes.set_pinning("cross-c", &[a1.goal_id]).await?;
    let right_pin = writes.set_pinning("cross-d", &[b1.goal_id]).await?;
    writes
        .modify(a1.goal_id, "cross-a2", Some(&[right_pin.goal_handle]))
        .await?;
    let b_waits = if cross {
        vec![left_pin.goal_handle]
    } else {
        Vec::new()
    };
    writes
        .modify(b1.goal_id, "cross-b2", Some(&b_waits))
        .await?;
    Ok(Crossed {
        w: writes,
        edits: [a1, b1],
        a: first.goal_handle,
        c: left_pin,
        d: right_pin,
    })
}

/// The Goal rows of `stream`, in `t` order.
fn goal_rows(stream: &[u8]) -> Vec<serde_json::Value> {
    let mut rows: Vec<serde_json::Value> = records(stream)
        .into_iter()
        .filter_map(|record| match record {
            OwnerExportRecord::Row { table, row } if table == "proxiima_core.goal" => Some(row),
            _ => None,
        })
        .collect();
    rows.sort_by_key(|row| row["t"].to_string());
    rows
}

/// A carried history is refused when some waits ended and none could have
/// ended first (`Proxiima.Goals.carriedHistory`). `a`'s edit waiting on `b`
/// and `b`'s on `a` each came before the other's replacement: `c` pins `a`'s
/// edit and `b`'s replacement waits on `c`, `d` likewise the other way. No
/// version stood inside both waits, yet the stream is refused whole, the
/// store left as it was. Without the second cross it imports, re-exports
/// the same Goal rows, and the live rule holds on it: `d` cannot then wait
/// on `a`, which waits on `d`, while an unrelated edit is admitted.
#[tokio::test]
async fn waits_crossed_past_each_others_ends_are_refused() -> TestResult {
    let receiving = Store::new("owner_import_crossed_b").await;
    let source = Store::new("owner_import_crossed_a").await;
    let crossed = crossed_pins(&source, true).await?;
    let stream = source.export(crossed.w.target()).await?;
    assert_eq!(
        receiving
            .refused(&edits_waiting_on_each_other(&stream, &crossed.edits))
            .await,
        goal_rule(ORDER)
    );

    let source = Store::new("owner_import_uncrossed_a").await;
    let uncrossed = crossed_pins(&source, false).await?;
    let stream = source.export(uncrossed.w.target()).await?;
    let planted = edits_waiting_on_each_other(&stream, &uncrossed.edits);
    receiving.import(&planted).await?;
    let again = receiving.export(uncrossed.w.target()).await?;
    assert_eq!(goal_rows(&again), goal_rows(&planted), "the same Goal rows");
    let live = Writes {
        store: &receiving,
        user: uncrossed.w.user,
    };
    assert!(
        live.modify(uncrossed.d.goal_id, "cross-d-waits", Some(&[uncrossed.a]))
            .await
            .is_err(),
        "d waiting on a, which waits on d"
    );
    live.modify(uncrossed.c.goal_id, "cross-c-edit", None)
        .await?;
    Ok(())
}

/// Erasing a conversation with `PersonDeleted`, exporting the owner, and
/// importing into a fresh store preserves both `erased_conversation` and
/// `erased_utterance_key`: in the imported store, re-sending the erased
/// request key without a time and sending a new key said before `said_until`
/// both answer `StorageRule::UtteranceErased`, while a message said after
/// `said_until` is stored above `until`.
#[tokio::test]
async fn erased_conversation_and_keys_survive_export_and_import() -> TestResult {
    use proxiima_core::storage_ports::FactIngestPort as _;
    use proxiima_core::verbs::fact_ingest::{AuthorizedFactWrite, FactWriteCommand};
    use proxiima_core::verbs::idempotency::{
        ContentFingerprint, IdempotencyKey, KeyScope, RequestKey,
    };
    use proxiima_core::verbs::own_erase::{EraseCause, EraseMode, GivenWords, SeriesSelection};
    use proxiima_core::{
        FactPayload as _, SidecarPayload, Speaker, StorageError, StorageRule, UtteranceV1,
        WriteSpaces,
    };

    const CONV: &str = "codex/imported-harbour";
    let make_write =
        |owner: OwnerId, key: &str, text: &str, occurred_at: Option<time::OffsetDateTime>| {
            let payload = UtteranceV1 {
                speaker: Speaker::User,
                conversation_id: CONV.into(),
                text: text.into(),
            };
            let fp = ContentFingerprint::builder(KeyScope::Utterance)
                .text("body", text)
                .bytes("speaker", Speaker::User.as_str().as_bytes())
                .text("conversation_id", CONV)
                .tags(std::iter::empty::<&str>())
                .build();
            let req = RequestKey::new(
                KeyScope::Utterance,
                IdempotencyKey::new(key).expect("valid key"),
                fp,
            );
            let mut draft = FactWriteCommand::from_payload("core/conversation/1", &payload)
                .with_lexical_language(Some("english".into()))
                .request_key(req);
            if let Some(at) = occurred_at {
                draft = draft.occurred_at(at);
            }
            AuthorizedFactWrite::new_for_tests(
                OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact),
                draft,
                UtteranceV1::sidecar_table().map(str::to_owned),
                Vec::new(),
            )
            .with_sidecar_payloads_for_tests(vec![SidecarPayload::fact(payload)])
        };

    let source = Store::new("owner_import_erased_src").await;
    let user = UserId::new(Uuid::now_v7());
    let owner = OwnerId::from(user);
    create_user(source.pg.pool_for_tests(), user).await?;
    source
        .pg
        .ingest_authorized_fact(
            &make_write(owner, "imp-erased-k1", "erased before export", None),
            &WriteSpaces::declined(),
        )
        .await?;
    let erasure = source
        .engine
        .begin_conversation_erase(&source.witness, owner, CONV)
        .await?;
    let selection = SeriesSelection::ConversationTurnsUntil {
        conversation_id: CONV.into(),
        erasure,
    };
    let mut unit = source.engine.system_unit_of_work(&source.witness)?;
    unit.erase_conversation_turns(
        owner,
        selection,
        EraseCause::PersonDeleted {
            given: GivenWords::Leave,
        },
        EraseMode::Erase,
    )
    .await?;
    unit.commit().await?;

    let stream = source
        .export(OwnerExportTarget::PersonalOwner { user_id: user })
        .await?;
    let receiving = Store::new("owner_import_erased_dst").await;
    receiving.import(&stream).await?;

    // 1. Erased request key without a time -> refused as UtteranceErased.
    let err_key = receiving
        .pg
        .ingest_authorized_fact(
            &make_write(owner, "imp-erased-k1", "erased before export", None),
            &WriteSpaces::declined(),
        )
        .await
        .expect_err("imported erased key must be refused");
    assert!(matches!(
        err_key,
        StorageError::Refused {
            rule: StorageRule::UtteranceErased,
            ..
        }
    ));

    // 2. New key said before `said_until` -> refused as UtteranceErased.
    let err_pre = receiving
        .pg
        .ingest_authorized_fact(
            &make_write(
                owner,
                "imp-new-pre",
                "said before the yes",
                Some(erasure.said_until - time::Duration::seconds(30)),
            ),
            &WriteSpaces::declined(),
        )
        .await
        .expect_err("imported pre-yes message must be refused");
    assert!(matches!(
        err_pre,
        StorageError::Refused {
            rule: StorageRule::UtteranceErased,
            ..
        }
    ));

    // 3. New key said after `said_until` -> stored with id > `until`.
    let stored = receiving
        .pg
        .ingest_authorized_fact(
            &make_write(
                owner,
                "imp-new-post",
                "said after the yes",
                Some(erasure.said_until + time::Duration::seconds(30)),
            ),
            &WriteSpaces::declined(),
        )
        .await?;
    assert!(stored.memory_id.into_inner() > erasure.until.into_inner());
    Ok(())
}
