//! The host erases a person's conversation turns, by age and by conversation,
//! through `Engine::system_unit_of_work` and
//! `UnitOfWork::erase_conversation_turns` (`Proxiima.ErasureExport.admitTurnErase`, `docs/data-and-erasure.md`).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use crate::example_engine;

use proxiima::spiice::{
    EraseMode, MAX_ERASE_SERIES_PER_CALL, SeriesEraseError, SeriesEraseReceipt,
    SeriesEraseRefusalKind, SeriesSelection, SidecarAtom, SpiiceBundle,
};
use proxiima_core::storage_ports::{EmbeddingWrite, EmbeddingWritePort, EmbeddingWriteProof};
use proxiima_core::{
    AgentNoteV1, AuthPath, AuthzContext, DerivationIdentity, DerivedMemory, EmbeddableEntityRef,
    EmbeddingDim, EmbeddingSpace, Engine, EraseCause, ErrorCode, FactPayload, FactWrite, GroupId,
    InputContractId, MemoryId, MemoryKind, MemoryTarget, OperatorId, OwnerId, OwnerRoles, PgIdent,
    Role, SchemaId, SeriesHandle, SpaceVector, Speaker, SqlText, SystemAuthority, UserId,
    UtteranceV1,
};
use proxiima_example::{DigestV1, ExampleSpiice, SPIICE_ID, StampV1};
use proxiima_storage_pg::PgStorage;
use time::OffsetDateTime;
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const CORE: &str = "core";
const WITNESS: &str = "proxiima_core.erased_pin_target";
const PATIENCE: Duration = Duration::from_secs(4);

struct Home {
    engine: Arc<Engine>,
    system: SystemAuthority,
    storage: Arc<PgStorage>,
    /// The admin connection, which reads past owner RLS.
    pool: sqlx::PgPool,
    _db: proxiima::testkit::SplitRoleDb,
}

impl Home {
    async fn new() -> Self {
        let db = example_engine::migrated_db("proxiima_erase_turns").await;
        example_engine::initialize_store_number(&db)
            .await
            .unwrap_or_else(|why| panic!("{why}"));
        let mut registry = proxiima_core::SpiiceRegistry::new();
        ExampleSpiice::register(&mut registry).expect("the example spiice registers");
        let registry = registry.freeze_or_panic_for_tests();
        let storage = Arc::new(
            example_engine::storage_over(db.runtime_url(), db.platform_url(), &registry).await,
        );
        let (engine, system) = Engine::new_with_system_authority_or_panic_for_tests(
            registry,
            storage.clone().storage_ports(),
        );
        let pool = example_engine::fixture_pool(&db.admin_url(), 2)
            .await
            .expect("admin connection");
        Self {
            engine: Arc::new(engine),
            system,
            storage,
            pool,
            _db: db,
        }
    }

    /// Store one turn as the capture tool does, with an embedding beside it.
    async fn say(&self, person: &Person, turn: Turn<'_>) -> MemoryId {
        let payload = UtteranceV1 {
            speaker: Speaker::User,
            conversation_id: turn.conversation.to_owned(),
            text: turn.text.to_owned(),
        };
        let source = format!("core/conversation/{}", Uuid::now_v7());
        let mut write = FactWrite::new(person.owner, &source, &payload).observed_at(turn.at);
        if let Some(series) = turn.series {
            write = write.handle(series);
        }
        let memory_id = self
            .engine
            .ingest_fact(&person.authz, write)
            .await
            .expect("the turn is stored")
            .memory_id;
        let mut values = vec![0.0_f32; 384];
        values[0] = 1.0;
        let vectors = [SpaceVector::new(
            EmbeddingSpace::new("erase-turns", EmbeddingDim::D384),
            values,
        )
        .expect("a vector of its space")];
        self.storage
            .insert_embeddings(&[EmbeddingWrite {
                owner: &person.owner,
                entity: EmbeddableEntityRef::Memory {
                    kind: MemoryKind::Fact,
                    memory_id,
                },
                vectors: &vectors,
                route_revision: None,
                proof: EmbeddingWriteProof::for_direct_write_for_tests(),
            }])
            .await
            .expect("the turn is embedded");
        memory_id
    }

    async fn note(&self, person: &Person, body: &str) -> MemoryId {
        let payload = AgentNoteV1 {
            note_id: Uuid::now_v7(),
            title: "a note".into(),
            body: body.to_owned(),
            tags: Vec::new(),
            idempotency_key: None,
        };
        self.engine
            .ingest_fact(
                &person.authz,
                FactWrite::new(person.owner, "erase-turns", &payload).observed_at(long_ago()),
            )
            .await
            .expect("the note is stored")
            .memory_id
    }

    async fn forget(&self, person: &Person, memory: MemoryId) {
        self.engine
            .forget_memory(&person.authz, person.owner, memory)
            .await
            .expect("the turn is forgotten");
    }

    async fn series_of(&self, memory: MemoryId) -> SeriesHandle {
        let handle = sqlx::query_scalar("SELECT handle FROM proxiima_core.memory WHERE t = $1")
            .bind(memory.into_inner())
            .fetch_one(&self.pool)
            .await
            .expect("the turn stands");
        SeriesHandle::new(handle)
    }

    /// Aged turns of one conversation, more than a hand would write.
    async fn say_many(&self, person: &Person, conversation: &str, count: usize) {
        let mut unit = self
            .engine
            .unit_of_work(&person.authz)
            .await
            .expect("a unit opens");
        for number in 0..count {
            let payload = UtteranceV1 {
                speaker: Speaker::Agent,
                conversation_id: conversation.into(),
                text: format!("quay11x {number}"),
            };
            unit.ingest_fact(
                FactWrite::new(person.owner, "erase-turns", &payload).observed_at(long_ago()),
            )
            .await
            .expect("the turn is written");
        }
        unit.commit().await.expect("the turns are stored");
    }

    /// Queue `turn` for delivery with its text in the envelope, as a store
    /// that publishes turns would hold it.
    async fn queue_event(&self, person: &Person, turn: MemoryId, text: &str) {
        // Raw INSERT: the stock contract publishes no turn, so no write path
        // captures one.
        sqlx::query(
            "INSERT INTO proxiima_core.publication_outbox
                 (t, owner_id, schema_id, schema_version, event_type, event_id,
                  envelope, envelope_digest)
             VALUES ($1, $2, $3, 1, 'com.proxiima.test.turn', $1::text, $4, sha256($4))",
        )
        .bind(turn.into_inner())
        .bind(person.owner.into_inner())
        .bind(UtteranceV1::SCHEMA_ID)
        .bind(text.as_bytes())
        .execute(&self.pool)
        .await
        .expect("the event is queued");
    }

    /// A stamp whose row references `turn` through a foreign key, as the
    /// schema of a spiice that keeps something about a turn would.
    async fn stamp(&self, person: &Person, turn: MemoryId) -> MemoryId {
        sqlx::query(
            "ALTER TABLE proxiima_example.stamp_v1
             ADD COLUMN IF NOT EXISTS parent_t uuid REFERENCES proxiima_core.memory (t)",
        )
        .execute(&self.pool)
        .await
        .expect("the stamp references another memory");
        let payload = StampV1 {
            mark: format!("stamp of {}", turn.into_inner()),
        };
        let stamp = self
            .engine
            .ingest_fact(
                &person.authz,
                FactWrite::new(person.owner, "erase-turns", &payload),
            )
            .await
            .expect("the stamp is stored")
            .memory_id;
        sqlx::query("UPDATE proxiima_example.stamp_v1 SET parent_t = $1 WHERE t = $2")
            .bind(turn.into_inner())
            .bind(stamp.into_inner())
            .execute(&self.pool)
            .await
            .expect("the stamp names the turn");
        stamp
    }

    /// The home's own call: one page under its system authority.
    async fn erase(
        &self,
        owner: OwnerId,
        selection: SeriesSelection,
    ) -> Result<SeriesEraseReceipt, SeriesEraseError> {
        let mut unit = self.engine.system_unit_of_work(&self.system)?;
        let receipt = unit
            .erase_conversation_turns(owner, selection, EraseCause::Aged, EraseMode::Erase)
            .await?;
        unit.commit().await?;
        Ok(receipt)
    }

    async fn erase_as(
        &self,
        spiice: &str,
        owner: OwnerId,
        selection: SeriesSelection,
    ) -> Result<SeriesEraseReceipt, SeriesEraseError> {
        let mut unit = self.engine.system_unit_of_work(&self.system)?;
        let receipt = unit
            .erase_own_series(spiice, owner, selection, EraseMode::Erase)
            .await?;
        unit.commit().await?;
        Ok(receipt)
    }

    /// How many rows of each table contain `needle` in any column, as text or
    /// as the bytes of a `bytea`, which prints in hex. The tables come from the
    /// catalog, so a copy in a place nobody listed is found.
    async fn rows_with(&self, needle: &str) -> BTreeMap<String, i64> {
        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT n.nspname || '.' || c.relname
               FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
              WHERE n.nspname IN ('proxiima_core', 'proxiima_example') AND c.relkind = 'r'
              ORDER BY 1",
        )
        .fetch_all(&self.pool)
        .await
        .expect("the store's tables");
        let mut found = BTreeMap::new();
        for table in tables {
            let mut sql = SqlText::new("SELECT count(*) FROM ");
            sql.push_ident(&PgIdent::table(&table).expect("a table of the catalog"))
                .push(
                    " AS stored WHERE strpos(stored::text, $1) > 0
                         OR strpos(stored::text, encode(convert_to($1, 'UTF8'), 'hex')) > 0",
                );
            let rows: i64 = sqlx::query_scalar(sql)
                .bind(needle)
                .fetch_one(&self.pool)
                .await
                .unwrap_or_else(|error| panic!("{table}: {error}"));
            if rows > 0 {
                found.insert(table, rows);
            }
        }
        found
    }

    async fn rows_of(&self, memory: MemoryId) -> BTreeMap<String, i64> {
        self.rows_with(&memory.into_inner().to_string()).await
    }

    /// Every row that names one of `memories`, to compare before and after.
    async fn standing(&self, memories: &[MemoryId]) -> Vec<BTreeMap<String, i64>> {
        let mut standing = Vec::new();
        for memory in memories {
            standing.push(self.rows_of(*memory).await);
        }
        standing
    }

    /// Whether `turn` is stored whole: the row, its text, its search entry,
    /// its sketch and its embedding.
    async fn assert_whole(&self, memory: MemoryId, text: &str) {
        let rows = self.rows_of(memory).await;
        for table in [
            "proxiima_core.memory",
            "proxiima_core.utterance_v1",
            "proxiima_core.projection",
            "proxiima_core.sketch",
            "proxiima_core.embedding_heads",
        ] {
            assert_eq!(rows.get(table), Some(&1), "{table}: {rows:?}");
        }
        let stored: String =
            sqlx::query_scalar("SELECT text FROM proxiima_core.utterance_v1 WHERE t = $1")
                .bind(memory.into_inner())
                .fetch_one(&self.pool)
                .await
                .expect("the turn's text");
        assert_eq!(stored, text);
    }

    /// No table holds `text`, and only the payload-free witness names a turn.
    async fn assert_erased(&self, text: &str, turns: &[MemoryId]) {
        assert_eq!(
            self.rows_with(text).await,
            BTreeMap::new(),
            "the text is gone"
        );
        for turn in turns {
            assert_eq!(
                self.rows_of(*turn).await,
                BTreeMap::from([(WITNESS.to_owned(), 1)]),
                "only the witness names {turn:?}"
            );
        }
    }
}

struct Person {
    owner: OwnerId,
    authz: AuthzContext,
}

impl Person {
    fn new() -> Self {
        let user = UserId::new(Uuid::now_v7());
        Self {
            owner: OwnerId::from(user),
            authz: proxiima::testkit::personal_authz(user),
        }
    }
}

#[derive(Clone, Copy)]
struct Turn<'a> {
    conversation: &'a str,
    text: &'a str,
    at: OffsetDateTime,
    series: Option<SeriesHandle>,
}

fn turn<'a>(conversation: &'a str, text: &'a str, at: OffsetDateTime) -> Turn<'a> {
    Turn {
        conversation,
        text,
        at,
        series: None,
    }
}

fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

/// Before every cutoff these tests use, in whole seconds.
fn long_ago() -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(1_600_000_000).expect("a time")
}

fn schema(id: &str) -> SchemaId {
    SchemaId::new(id.to_owned())
}

fn said_before(cutoff: OffsetDateTime, kept: &[&str]) -> SeriesSelection {
    SeriesSelection::ConversationTurnsBefore {
        cutoff,
        kept_conversations: kept.iter().map(|id| (*id).to_owned()).collect(),
    }
}

fn conversation(id: &str) -> SeriesSelection {
    SeriesSelection::SidecarEquals {
        schema: schema(UtteranceV1::SCHEMA_ID),
        predicates: vec![("conversation_id".into(), SidecarAtom::Text(id.into()))],
    }
}

fn sorted(mut memories: Vec<MemoryId>) -> Vec<MemoryId> {
    memories.sort_unstable_by_key(|memory| memory.into_inner());
    memories
}

fn assert_foreign_schema(result: Result<SeriesEraseReceipt, SeriesEraseError>, named: &str) {
    match result {
        Err(SeriesEraseError::Refused(refusal)) => {
            assert_eq!(refusal.kind, SeriesEraseRefusalKind::ForeignSchema);
            assert!(refusal.to_string().contains(named), "{refusal}");
        }
        other => panic!("the erase reaches {named}: {other:?}"),
    }
}

fn assert_forbidden(result: Result<SeriesEraseReceipt, SeriesEraseError>, who: &str) {
    match result {
        Err(SeriesEraseError::Protocol(error)) => {
            assert_eq!(error.code, ErrorCode::Forbidden, "{who}: {error}");
        }
        other => panic!("{who} erases no turn: {other:?}"),
    }
}

/// By age: a turn goes when it was said before the cutoff, whenever it was
/// stored. Every version goes, a forgotten turn too, and each part of an
/// answer that took several writes. Text queued for delivery goes too. A
/// memory derived from a turn stays and counts its missing ground. A second
/// call after the first finds nothing.
#[tokio::test]
async fn the_host_erases_what_was_said_before_a_cutoff() -> TestResult {
    let home = Home::new().await;
    let (ada, ben) = (Person::new(), Person::new());
    let cutoff = now() - time::Duration::days(30);

    let first = home
        .say(&ada, turn("harbour", "quay11x opens", long_ago()))
        .await;
    let second = home
        .say(
            &ada,
            Turn {
                series: Some(home.series_of(first).await),
                ..turn("harbour", "quay11x opens at six", long_ago())
            },
        )
        .await;
    home.forget(&ada, first).await;
    let forgotten = home
        .say(&ada, turn("harbour", "quay11x closes", long_ago()))
        .await;
    home.forget(&ada, forgotten).await;
    let mut parts = Vec::new();
    for part in ["quay11x part one", "quay11x part two", "quay11x part three"] {
        parts.push(home.say(&ada, turn("mill", part, long_ago())).await);
    }
    let recent = home
        .say(&ada, turn("harbour", "quay22x opens", now()))
        .await;
    let note = home.note(&ada, "an old note").await;
    let notebook_id = proxiima_example::testkit::register_notebook(
        &home.pool,
        &proxiima_core::test_fixtures::owner_scope_for_tests(&[ada.owner]),
        ada.owner,
        "harbour",
    )
    .await
    .expect("the notebook registers");
    let digest = home
        .engine
        .derive_memory(
            &ada.authz,
            DerivedMemory::abstraction(
                MemoryTarget::Series(SeriesHandle::new(Uuid::now_v7())),
                ada.owner,
                "opening hours",
                DigestV1 {
                    notebook_id,
                    summary: "opening hours".into(),
                },
                [second],
                DerivationIdentity::new(
                    OperatorId::new(Uuid::now_v7()),
                    InputContractId::new(Uuid::now_v7()),
                ),
            )?,
        )
        .await?
        .memory_id;
    let theirs = home
        .say(&ben, turn("harbour", "quay33x opens", long_ago()))
        .await;
    home.queue_event(&ada, second, "quay11x opens at six").await;
    assert_eq!(
        home.rows_with("quay11x")
            .await
            .get("proxiima_core.publication_outbox"),
        Some(&1),
        "the search reads bytes"
    );
    let kept = [recent, note, digest, theirs];
    let before = home.standing(&kept).await;

    let receipt = home.erase(ada.owner, said_before(cutoff, &[])).await?;

    let erased = sorted([vec![first, second, forgotten], parts].concat());
    assert_eq!(receipt.versions, erased);
    assert_eq!((receipt.series_erased, receipt.dangling_pins), (5, 1));
    assert!(!receipt.more_remaining);
    assert_eq!(home.rows_with("quay11x").await, BTreeMap::new());
    let named = home.rows_of(second).await;
    assert_eq!(
        named,
        BTreeMap::from([
            (WITNESS.to_owned(), 1),
            ("proxiima_core.memory".to_owned(), 1)
        ]),
        "the derived memory keeps the id of its ground"
    );
    let unpinned: Vec<MemoryId> = erased.into_iter().filter(|turn| *turn != second).collect();
    home.assert_erased("quay11x", &unpinned).await;
    assert_eq!(home.standing(&kept).await, before);

    let again = home.erase(ada.owner, said_before(cutoff, &[])).await?;
    assert_eq!((again.versions_erased, again.more_remaining), (0, false));
    Ok(())
}

/// By conversation: every turn of it in one owner's space goes, forgotten ones
/// and the parts of a long answer included. The other conversations stay, and
/// so does the same `conversation_id` in another owner's space. A turn that
/// was stored as a pointer to an erased answer is a turn of its own
/// conversation: it stays, and it never held the answer's text.
#[tokio::test]
async fn the_host_erases_one_conversation_and_nothing_beside_it() -> TestResult {
    const POINTER: &str = "[copy of an answer in harbour] thanks";
    let home = Home::new().await;
    let (ada, ben) = (Person::new(), Person::new());
    let answer = home
        .say(&ada, turn("harbour", "quay11x opens", long_ago()))
        .await;
    let forgotten = home
        .say(&ada, turn("harbour", "quay11x closes", now()))
        .await;
    home.forget(&ada, forgotten).await;
    let mut parts = Vec::new();
    for part in ["quay11x part one", "quay11x part two"] {
        parts.push(home.say(&ada, turn("harbour", part, now())).await);
    }
    let pointer = home.say(&ada, turn("mill", POINTER, now())).await;
    let theirs = home
        .say(&ben, turn("harbour", "quay33x opens", long_ago()))
        .await;
    let before = home.standing(&[pointer, theirs]).await;

    let receipt = home.erase(ada.owner, conversation("harbour")).await?;

    let erased = sorted([vec![answer, forgotten], parts].concat());
    assert_eq!(receipt.versions, erased);
    assert!(!receipt.more_remaining);
    home.assert_erased("quay11x", &erased).await;
    assert_eq!(home.standing(&[pointer, theirs]).await, before);
    home.assert_whole(pointer, POINTER).await;
    home.assert_whole(theirs, "quay33x opens").await;

    let again = home.erase(ada.owner, conversation("harbour")).await?;
    assert_eq!((again.versions_erased, again.more_remaining), (0, false));

    // Erasing the pointer's conversation takes only the pointer.
    let receipt = home.erase(ada.owner, conversation("mill")).await?;
    assert_eq!(receipt.versions, [pointer]);
    Ok(())
}

/// A conversation larger than one call goes page by page, and a page that was
/// committed before a lost reply is not counted again.
#[tokio::test]
async fn a_long_conversation_is_erased_in_pages() -> TestResult {
    let home = Home::new().await;
    let ada = Person::new();
    home.say_many(&ada, "harbour", MAX_ERASE_SERIES_PER_CALL + 1)
        .await;

    let page = home.erase(ada.owner, conversation("harbour")).await?;
    assert_eq!(page.versions.len(), MAX_ERASE_SERIES_PER_CALL);
    assert!(page.more_remaining);
    let page = home.erase(ada.owner, conversation("harbour")).await?;
    assert_eq!((page.versions.len(), page.more_remaining), (1, false));
    assert_eq!(home.rows_with("quay11x").await, BTreeMap::new());
    Ok(())
}

/// Nobody but the host erases a turn: not the person themselves, not a
/// group's admin, and not a System context handed to an ordinary unit. The
/// host reaches turns only as core's, never as another spiice's.
#[tokio::test]
async fn no_caller_but_the_host_erases_a_turn() -> TestResult {
    let home = Home::new().await;
    let ada = Person::new();
    let said = home
        .say(&ada, turn("harbour", "quay11x opens", long_ago()))
        .await;
    let before = home.standing(&[said]).await;
    let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
    let admin =
        proxiima_core::test_fixtures::authenticated_context(AuthzContext::for_subject_with_role(
            UserId::new(Uuid::now_v7()),
            [(group, Role::admin())],
            AuthPath::HostBearer,
        ));
    let system = AuthzContext::for_system(
        &home.system,
        OwnerRoles::for_subject(UserId::new(Uuid::now_v7()), [(ada.owner, Role::admin())])?,
    );
    for (who, authz, owner) in [
        ("the person", &ada.authz, ada.owner),
        ("a group's admin", &admin, group),
        ("a System context in an ordinary unit", &system, ada.owner),
    ] {
        for selection in [
            SeriesSelection::Ids(vec![said]),
            said_before(now(), &[]),
            conversation("harbour"),
        ] {
            let mut unit = home.engine.unit_of_work(authz).await?;
            let result = unit
                .erase_conversation_turns(owner, selection, EraseCause::Aged, EraseMode::Erase)
                .await;
            if result.is_ok() {
                unit.commit().await?;
            }
            assert_forbidden(result, who);
        }
    }
    let as_core = home
        .erase_as(CORE, ada.owner, SeriesSelection::Ids(vec![said]))
        .await;
    assert_forbidden(as_core, "the host, without a cause");
    let as_a_spiice = home
        .erase_as(SPIICE_ID, ada.owner, said_before(now(), &[]))
        .await;
    assert_foreign_schema(as_a_spiice, UtteranceV1::SCHEMA_ID);
    assert_eq!(home.standing(&[said]).await, before);
    Ok(())
}

/// By age beside what the host keeps: over several pages, no page takes a turn
/// of a kept conversation, however old, live or forgotten, nor a turn whose
/// earlier version stands in one. An aged turn of another conversation goes, a
/// forgotten one too, and the same `conversation_id` in another owner's space
/// stays.
#[tokio::test]
async fn a_kept_conversation_stays_whole_while_the_others_age_out() -> TestResult {
    let home = Home::new().await;
    let (ada, ben) = (Person::new(), Person::new());
    let older = long_ago() - time::Duration::days(1);
    let kept = home.say(&ada, turn("office", "quay22x opens", older)).await;
    let forgotten = home
        .say(&ada, turn("office", "quay22x closes", older))
        .await;
    home.forget(&ada, forgotten).await;
    let begun = home.say(&ada, turn("office", "quay22x moves", older)).await;
    let moved = home
        .say(
            &ada,
            Turn {
                series: Some(home.series_of(begun).await),
                ..turn("harbour", "quay22x moved", older)
            },
        )
        .await;
    let theirs = home
        .say(&ben, turn("harbour", "quay33x opens", older))
        .await;
    let gone = home.say(&ada, turn("mill", "quay11x closes", older)).await;
    home.forget(&ada, gone).await;
    home.say_many(&ada, "harbour", 2 * MAX_ERASE_SERIES_PER_CALL)
        .await;
    let staying = [kept, forgotten, begun, moved, theirs];
    let before = home.standing(&staying).await;

    let mut pages = Vec::new();
    loop {
        let sweep = said_before(now(), &["office", "no such conversation"]);
        let page = home.erase(ada.owner, sweep).await?;
        assert_eq!(home.standing(&staying).await, before);
        pages.push(page.versions.len());
        if !page.more_remaining {
            break;
        }
    }

    assert_eq!(
        pages,
        [MAX_ERASE_SERIES_PER_CALL, MAX_ERASE_SERIES_PER_CALL, 1]
    );
    home.assert_erased("quay11x", &[gone]).await;
    home.assert_whole(kept, "quay22x opens").await;
    home.assert_whole(theirs, "quay33x opens").await;
    Ok(())
}

/// A store that moves to this version erases no turn by itself: the age
/// selections a retention sweep makes for every schema stay refused for core's
/// turns, and so does any value but the conversation. No other core schema is
/// erased, named as a schema or reached through an id, and a turn listed
/// beside such an id stays too.
#[tokio::test]
async fn the_host_erases_no_turn_by_age_alone_and_no_other_core_schema() -> TestResult {
    let home = Home::new().await;
    let ada = Person::new();
    let said = home
        .say(&ada, turn("harbour", "quay11x opens", long_ago()))
        .await;
    let note = home.note(&ada, "quay11x note").await;
    let before = home.standing(&[said, note]).await;
    for named in [UtteranceV1::SCHEMA_ID, AgentNoteV1::SCHEMA_ID] {
        let (schema, cutoff) = (schema(named), now());
        for selection in [
            SeriesSelection::OccurredBefore {
                schema: schema.clone(),
                cutoff,
            },
            SeriesSelection::AdmittedBefore {
                schema: schema.clone(),
                cutoff,
            },
            SeriesSelection::DeclaredBefore {
                schema: schema.clone(),
                column: "said_at".into(),
                cutoff,
            },
            SeriesSelection::SidecarEquals {
                schema,
                predicates: vec![("speaker".into(), SidecarAtom::Text("user".into()))],
            },
        ] {
            let who = format!("a sweep over {selection:?}");
            assert_forbidden(home.erase(ada.owner, selection).await, &who);
        }
    }
    let beside = home
        .erase(ada.owner, SeriesSelection::Ids(vec![said, note]))
        .await;
    assert_foreign_schema(beside, AgentNoteV1::SCHEMA_ID);
    assert_eq!(home.standing(&[said, note]).await, before);
    Ok(())
}

/// A turn that a row of another schema references by foreign key is not
/// erased, and the row is not taken along. A paged erase first commits the
/// turns before it and then refuses at every call, so the turns after it stay
/// too. Once the referring memory is erased under its own spiice, both go.
#[tokio::test]
async fn a_referenced_turn_holds_itself_and_the_turns_after_it() -> TestResult {
    let home = Home::new().await;
    for selection in [said_before(now(), &[]), conversation("harbour")] {
        let ada = Person::new();
        let mut said = Vec::new();
        for day in 0..3 {
            let at = long_ago() + time::Duration::days(day);
            said.push(home.say(&ada, turn("harbour", "quay11x", at)).await);
        }
        let stamp = home.stamp(&ada, said[1]).await;
        let held = [said[1], said[2], stamp];
        let before = home.standing(&held).await;

        let page = home.erase(ada.owner, selection.clone()).await?;
        assert_eq!(page.versions, said[..1]);
        assert!(page.more_remaining, "{selection:?}");
        let by_id = SeriesSelection::Ids(vec![said[2], said[1]]);
        for refused in [selection.clone(), selection.clone(), by_id] {
            assert_foreign_schema(home.erase(ada.owner, refused).await, StampV1::SCHEMA_ID);
            assert_eq!(home.standing(&held).await, before);
        }

        home.erase_as(SPIICE_ID, ada.owner, SeriesSelection::Ids(vec![stamp]))
            .await?;
        let page = home.erase(ada.owner, selection).await?;
        assert_eq!(page.versions, said[1..]);
        assert!(!page.more_remaining);
        assert_eq!(home.rows_with("quay11x").await, BTreeMap::new());
    }
    Ok(())
}

/// A turn that arrives while its conversation is being erased waits for the
/// erase's owner fence and is then stored whole. The next erase takes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_that_arrives_during_the_erase_is_stored_whole() -> TestResult {
    let home = Arc::new(Home::new().await);
    let ada = Arc::new(Person::new());
    let old = home
        .say(&ada, turn("harbour", "quay11x opens", long_ago()))
        .await;
    let mut unit = home.engine.system_unit_of_work(&home.system)?;
    let receipt = unit
        .erase_conversation_turns(
            ada.owner,
            conversation("harbour"),
            EraseCause::Aged,
            EraseMode::Erase,
        )
        .await?;
    assert_eq!(receipt.versions, [old]);

    let arriving = tokio::spawn({
        let (home, ada) = (home.clone(), ada.clone());
        async move {
            home.say(&ada, turn("harbour", "quay22x opens", now()))
                .await
        }
    });
    tokio::time::timeout(PATIENCE, async {
        loop {
            let waits: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                     SELECT 1 FROM pg_locks waiting JOIN pg_locks held
                       USING (locktype, database, classid, objid, objsubid)
                      WHERE waiting.locktype = 'advisory' AND NOT waiting.granted
                        AND waiting.mode = 'ShareLock' AND held.granted
                        AND held.mode = 'ExclusiveLock'
                        AND waiting.database =
                            (SELECT oid FROM pg_database WHERE datname = current_database()))",
            )
            .fetch_one(&home.pool)
            .await
            .expect("the lock table");
            if waits {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the arriving turn waits for the erase");
    unit.commit().await?;

    let arrived = arriving.await?;
    home.assert_erased("quay11x", &[old]).await;
    home.assert_whole(arrived, "quay22x opens").await;
    let receipt = home.erase(ada.owner, conversation("harbour")).await?;
    assert_eq!(receipt.versions, [arrived]);
    Ok(())
}
