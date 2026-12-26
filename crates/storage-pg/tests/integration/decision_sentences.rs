//! The rows a decision's sentences are kept in.

use proxiima_core::owner_inverse::{
    EraseAuthorization, OwnerEraseOutcome, OwnerEraseTarget, OwnerSurfaces,
};
use proxiima_core::storage_ports::{
    FactIngestPort, MemoryAuthoringPort, MemoryReadPort, OwnerInversePort, OwnerTransferPort,
    OwnerWritePermit,
};
use proxiima_core::test_fixtures::owner_scope_for_tests;
use proxiima_core::verbs::decision::{
    GiveOutcome, GiveRefusal, GiveRefused, Given, GivenChange, PreviousVersion, ShareOutcome,
};
use proxiima_core::verbs::fact_ingest::{AuthorizedFactWrite, FactWriteCommand};
use proxiima_core::{
    ConversationTool, DecisionBasis, DecisionV1, EntityId, FactPayload, GroupId, MemoryId,
    MemoryKind, NewSentence, OwnerId, Sentence, SentencePlace, SentenceProof, SentenceSpeaker,
    SidecarPayload, Speaker, SpiiceRegistry, StorageError, UserId, UtteranceV1, WriteSpaces,
};
use proxiima_pg_testkit::{db_url, drop_db};
use proxiima_storage_pg::test_fixtures::{create_core_db, create_group, create_user};
use proxiima_storage_pg::verbs::forget::{erase_memory, erase_memory_series};
use proxiima_storage_pg::{
    PgHostStateEraseContext, PgMigrationStorage, PgPoolConfig, PgStorage, PgTuning,
    core_pg_sidecars,
};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

mod beside;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const WORDS: &str = "At nine there were forty people outside.";

fn surfaces() -> OwnerSurfaces {
    OwnerSurfaces::for_registry(&SpiiceRegistry::new().freeze_or_panic_for_tests())
}

async fn owner(pool: &sqlx::PgPool, kind: &str) -> TestResult<OwnerId> {
    Ok(match kind {
        "personal" => {
            let user = UserId::new(Uuid::now_v7());
            create_user(pool, user).await?;
            user.into()
        }
        "group" => {
            let group = GroupId::new(Uuid::now_v7());
            create_group(pool, group).await?;
            group.into()
        }
        other => panic!("unknown owner {other}"),
    })
}

/// The sentence that is said as number `nth`.
fn sentence(words: &str, nth: usize, answers: Option<Uuid>) -> NewSentence {
    NewSentence {
        slot: Uuid::new_v4(),
        place: SentencePlace::new(OffsetDateTime::UNIX_EPOCH, None, nth),
        sentence: Sentence {
            words: words.into(),
            speaker: SentenceSpeaker::Person,
            proof: SentenceProof::Noted,
            said_at: None,
            tool: ConversationTool::Unknown,
            answers,
            recorded_apart: false,
        },
        turn: None,
        conversation_id: Some("codex/7f3a".into()),
    }
}

/// A decision of `owner` with one sentence.
async fn decide(pg: &PgStorage, owner: OwnerId) -> TestResult<MemoryId> {
    decide_on(pg, owner, vec![sentence(WORDS, 1, None)], None).await
}

/// A version that rests on `new` and keeps every sentence of `earlier`.
async fn decide_on(
    pg: &PgStorage,
    owner: OwnerId,
    new: Vec<NewSentence>,
    earlier: Option<MemoryId>,
) -> TestResult<MemoryId> {
    let (handle, kept) = match earlier {
        None => (None, Vec::new()),
        Some(earlier) => {
            sqlx::query_as::<_, (Option<Uuid>, Vec<Uuid>)>(
                "SELECT m.handle, d.sentences
               FROM proxiima_core.memory m JOIN proxiima_core.decision_statement d USING (t)
              WHERE t = $1",
            )
            .bind(earlier.into_inner())
            .fetch_one(pg.pool_for_tests())
            .await?
        }
    };
    let basis = DecisionBasis {
        corrects: None,
        kept,
        new,
    };
    write(pg, owner, "core/decide", basis, handle).await
}

/// One version, in the series `handle` or in one of its own. Each owner writes
/// what it holds.
async fn write(
    pg: &PgStorage,
    owner: OwnerId,
    source: &str,
    basis: DecisionBasis,
    handle: Option<Uuid>,
) -> TestResult<MemoryId> {
    let payload = DecisionV1 {
        // A repeated statement would be the same write again.
        statement: format!("Pickup slots are 15 minutes ({})", Uuid::new_v4()),
        basis,
    };
    let draft = FactWriteCommand::from_payload(source, &payload)
        .with_lexical_language(Some("english".into()))
        .with_handle(handle);
    let write = AuthorizedFactWrite::new_for_tests(
        OwnerWritePermit::written_by_for_tests(owner, MemoryKind::Fact, owner.as_user()),
        draft,
        DecisionV1::sidecar_table().map(str::to_owned),
        Vec::new(),
    )
    .with_sidecar_payloads_for_tests(vec![SidecarPayload::fact(payload)]);
    Ok(pg
        .ingest_authorized_fact(&write, &WriteSpaces::declined())
        .await?
        .memory_id)
}

async fn move_to(pg: &PgStorage, decision: MemoryId, from: OwnerId, to: OwnerId) -> TestResult {
    let moved = pg
        .transfer_to_owner(
            &OwnerWritePermit::transfer_for_tests(from, MemoryKind::Fact, to),
            EntityId::Memory(decision),
            to,
            &surfaces(),
            &WriteSpaces::declined(),
        )
        .await?;
    assert!(moved);
    Ok(())
}

/// Give the group that holds them the words of `slots`, search text included.
/// The rows count over every version.
async fn give(pool: &sqlx::PgPool, slots: &[Uuid]) -> TestResult {
    for statement in [
        "UPDATE proxiima_core.decision_sentence s
            SET words = o.words, speaker = o.speaker, proof = o.proof, said_at = o.said_at,
                tool = o.tool, answers = o.answers, recorded_apart = o.recorded_apart,
                \"position\" = (SELECT count(*) FROM proxiima_core.decision_sentence_original e
                                WHERE e.place <= o.place)
           FROM proxiima_core.decision_sentence_original o
          WHERE o.t = s.t AND o.slot = s.slot AND s.slot = ANY($1)",
        "UPDATE proxiima_core.decision_sentence_original SET given = true WHERE slot = ANY($1)",
        "UPDATE proxiima_core.decision_v1 d SET given_text = (
                SELECT string_agg(s.words, E'\n' ORDER BY s.\"position\")
                  FROM proxiima_core.decision_sentence s
                 WHERE s.slot = ANY(listing.sentences))
           FROM proxiima_core.decision_statement listing
          WHERE listing.t = d.t AND listing.sentences && $1",
        "UPDATE proxiima_core.projection p
            SET search_tsv = proxiima_core.lexical_tsv(p.lexical_language,
                    proxiima_core.lexical_join(VARIADIC ARRAY[d.statement, d.given_text]))
           FROM proxiima_core.decision_v1 d JOIN proxiima_core.decision_statement listing USING (t)
          WHERE d.t = p.memory_id AND listing.sentences && $1",
    ] {
        sqlx::query(statement).bind(slots).execute(pool).await?;
    }
    Ok(())
}

/// Every place outside the originals that can hold a word, as text.
async fn words_left(pool: &sqlx::PgPool) -> TestResult<String> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT to_jsonb(s)::text FROM proxiima_core.decision_sentence s
         UNION ALL SELECT to_jsonb(d)::text FROM proxiima_core.decision_v1 d
         UNION ALL SELECT to_jsonb(p)::text FROM proxiima_core.projection p",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.join("\n"))
}

/// Delete the words of `slot` from its original and leave them where they
/// were given, as a deletion of its conversation leaves the row.
async fn delete_original(pool: &sqlx::PgPool, slot: Uuid) -> TestResult {
    sqlx::query(
        "UPDATE proxiima_core.decision_sentence_original
            SET words = NULL, speaker = NULL, proof = NULL, said_at = NULL, tool = NULL,
                answers = NULL, recorded_apart = NULL, turn = NULL, conversation_id = NULL,
                noted_by = NULL, noted_via = NULL
          WHERE slot = $1 AND given",
    )
    .bind(slot)
    .execute(pool)
    .await?;
    Ok(())
}

/// The place of the original of `slot`, which it has as
/// `Proxiima.Decisions.keepsPlace` says.
async fn place_of(pool: &sqlx::PgPool, slot: Uuid) -> TestResult<Option<String>> {
    let (held, given, place): (bool, bool, Option<String>) = sqlx::query_as(
        "SELECT words IS NOT NULL, given, encode(place, 'hex')
           FROM proxiima_core.decision_sentence_original WHERE slot = $1",
    )
    .bind(slot)
    .fetch_one(pool)
    .await?;
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../core/tests/ledger_vectors.json"))?;
    let original = if held { "held" } else { "deleted" };
    let row = vectors["Proxiima.Decisions.keepsPlace"]
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .find(|row| row["in"] == serde_json::json!([original, given]))
        })
        .ok_or("no vector of keepsPlace")?;
    assert_eq!(row["out"], place.is_some(), "{row}");
    Ok(place)
}

/// Store a turn the person `sayer` said long before now.
async fn store_turn(pg: &PgStorage, sayer: OwnerId, text: String) -> TestResult {
    let turn = UtteranceV1 {
        speaker: Speaker::User,
        conversation_id: "codex/7f3a".into(),
        text,
    };
    let mut draft = FactWriteCommand::from_payload("core/conversation", &turn)
        .with_lexical_language(Some("english".into()));
    draft.occurred_at = Some(OffsetDateTime::UNIX_EPOCH);
    let write = AuthorizedFactWrite::new_for_tests(
        OwnerWritePermit::written_by_for_tests(sayer, MemoryKind::Fact, sayer.as_user()),
        draft,
        UtteranceV1::sidecar_table().map(str::to_owned),
        Vec::new(),
    )
    .with_sidecar_payloads_for_tests(vec![SidecarPayload::fact(turn)]);
    pg.ingest_authorized_fact(&write, &WriteSpaces::declined())
        .await?;
    Ok(())
}

fn sayer_permit(sayer: OwnerId) -> OwnerWritePermit {
    OwnerWritePermit::new_for_tests(sayer, MemoryKind::Fact)
}

async fn fresh() -> TestResult<(String, PgStorage)> {
    let name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_core_db(&name).await?;
    Ok((
        name.clone(),
        PgStorage::connect_for_tests(db_url(&name)).await?,
    ))
}

#[tokio::test]
async fn decision_moves_match_ledger_vectors() -> TestResult {
    let (name, pg) = fresh().await?;
    let pool = pg.pool_for_tests();
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../core/tests/ledger_vectors.json"))?;
    for row in vectors["Proxiima.Decisions.afterMove"].as_array().unwrap() {
        let from = owner(pool, row["in"][0].as_str().unwrap()).await?;
        let to = owner(pool, "group").await?;
        let decision = decide(&pg, from).await?;
        if row["in"][1] == "blank" {
            sqlx::query(
                "UPDATE proxiima_core.decision_sentence
                    SET words = NULL, speaker = NULL, proof = NULL, said_at = NULL, tool = NULL,
                        answers = NULL, recorded_apart = NULL, \"position\" = NULL
                  WHERE t = $1",
            )
            .bind(decision.into_inner())
            .execute(pool)
            .await?;
        }
        move_to(&pg, decision, from, to).await?;
        let (words, holder, sayer): (Option<String>, Uuid, Uuid) = sqlx::query_as(
            "SELECT s.words, s.owner_id, o.owner_id
               FROM proxiima_core.decision_sentence s
               JOIN proxiima_core.decision_sentence_original o USING (t, slot)
              WHERE s.t = $1 AND o.words = $2",
        )
        .bind(decision.into_inner())
        .bind(WORDS)
        .fetch_one(pool)
        .await?;
        let left = match words.as_deref() {
            Some(WORDS) => "filled",
            None => "blank",
            Some(other) => panic!("{other}"),
        };
        assert_eq!(row["out"], left, "{row}");
        assert_eq!(
            (holder, sayer),
            (to.into_inner(), from.into_inner()),
            "the row follows the decision and the original stays"
        );
    }
    drop_db(&name).await?;
    Ok(())
}

/// Either row holds a whole sentence or nothing of it. An emptied original
/// still says where the sentence was noted, and keeps its place only while a
/// group has the words.
#[tokio::test]
async fn decision_sentence_is_whole_or_blank() -> TestResult {
    const BLANK: &str = "words = NULL, speaker = NULL, proof = NULL, said_at = NULL, tool = NULL,
        answers = NULL, recorded_apart = NULL";
    let (name, pg) = fresh().await?;
    let pool = pg.pool_for_tests();
    let person = owner(pool, "personal").await?;
    let decision = decide(&pg, person).await?;
    let update = async |table: &'static str, set: &[&'static str]| {
        let mut sql = proxiima_core::SqlText::new("UPDATE proxiima_core.");
        sql.push(table).push(" SET ");
        for part in set {
            sql.push(part);
        }
        sql.push(" WHERE t = $1");
        let done = sqlx::query(sql)
            .bind(decision.into_inner())
            .execute(pool)
            .await;
        match done {
            Ok(done) => done.rows_affected().to_string(),
            Err(error) => error
                .as_database_error()
                .and_then(sqlx::error::DatabaseError::code)
                .map_or_else(|| error.to_string(), std::borrow::Cow::into_owned),
        }
    };
    for (table, place, turn) in [
        ("decision_sentence", "\"position\" = NULL", ""),
        (
            "decision_sentence_original",
            "place = NULL",
            ", turn = NULL, conversation_id = NULL, noted_by = NULL, noted_via = NULL",
        ),
    ] {
        for part in [
            "words = NULL",
            "speaker = NULL",
            "proof = NULL",
            "recorded_apart = NULL",
            place,
        ] {
            assert_eq!(update(table, &[part]).await, "23514", "{table}: {part}");
        }
        assert_eq!(
            update(table, &[place, ", ", BLANK, turn]).await,
            "1",
            "{table}"
        );
        assert_eq!(update(table, &["tool = 'codex'"]).await, "23514", "{table}");
    }
    let original = "decision_sentence_original";
    for (given, place) in [("given = false", "23514"), ("given = true", "1")] {
        assert_eq!(update(original, &[given]).await, "1");
        for left in [
            "words = 'Make it 15.'",
            "speaker = 'person'",
            "proof = 'noted'",
            "said_at = now()",
            "tool = 'codex'",
            "answers = uuidv7()",
            "recorded_apart = false",
            "turn = uuidv7()",
            "conversation_id = 'codex/7f3a'",
        ] {
            assert_eq!(update(original, &[left]).await, "23514", "{given}: {left}");
        }
        let left = update(original, &["place = '\\x01'"]).await;
        assert_eq!(left, place, "{given}");
    }
    assert_eq!(update(original, &["given = false"]).await, "23514");
    assert_eq!(update(original, &["noted_in = NULL"]).await, "23502");
    // A session belongs to a writer.
    assert_eq!(
        update(original, &["noted_by = NULL, noted_via = uuidv7()"]).await,
        "23514"
    );
    drop_db(&name).await?;
    Ok(())
}

/// Migration 0102 gives an original the writer of its version, a forgotten one
/// included. One whose version is erased, as by the share of a correction, has
/// none, and a deleted one gets none. The next turn proves the sentences of
/// known writers and leaves the others
/// (`Proxiima.Decisions.NotedWith.writerUnknown`).
#[tokio::test]
async fn decision_sentences_get_their_writer_from_its_migration() -> TestResult {
    let (name, pg) = fresh().await?;
    let pool = pg.pool_for_tests();
    let person = owner(pool, "personal").await?;
    let [living, forgotten, erased, deleted] = [
        decide(&pg, person).await?,
        decide(&pg, person).await?,
        decide(&pg, person).await?,
        decide(&pg, person).await?,
    ];
    let session = Uuid::now_v7();
    // The store as 0102 finds it.
    let mut before = pool.begin().await?;
    sqlx::query("SET LOCAL session_replication_role = replica")
        .execute(&mut *before)
        .await?;
    for (statement, t) in [
        (
            "UPDATE proxiima_core.memory SET via = $2 WHERE t = $1",
            living,
        ),
        (
            "UPDATE proxiima_core.memory SET forgotten_at = now(), via = $2 WHERE t = $1",
            forgotten,
        ),
        (
            "UPDATE proxiima_core.decision_sentence_original SET noted_in = $2 WHERE t = $1",
            erased,
        ),
        (
            "UPDATE proxiima_core.decision_sentence_original
                SET words = NULL, speaker = NULL, proof = NULL, said_at = NULL, tool = NULL,
                    answers = NULL, recorded_apart = NULL, turn = NULL, conversation_id = NULL,
                    place = NULL, noted_by = NULL, noted_via = NULL
              WHERE t = $1 AND $2::uuid IS NOT NULL",
            deleted,
        ),
    ] {
        let done = sqlx::query(statement)
            .bind(t.into_inner())
            .bind(session)
            .execute(&mut *before)
            .await?;
        assert_eq!(done.rows_affected(), 1, "{statement}");
    }
    sqlx::raw_sql(
        "ALTER TABLE proxiima_core.decision_sentence_original
             DROP COLUMN noted_by, DROP COLUMN noted_via;
         DELETE FROM public._sqlx_migrations WHERE version = 102;",
    )
    .execute(&mut *before)
    .await?;
    before.commit().await?;

    // The role a host migrates with, under its row security.
    let (_, platform_url) = proxiima_pg_testkit::split_role_urls(&name).await?;
    PgMigrationStorage::connect_with_config(
        &platform_url,
        PgPoolConfig::default(),
        PgTuning::default(),
    )
    .await?
    .run_migrations()
    .await?;

    store_turn(&pg, person, WORDS.into()).await?;
    let writer = Some(person.into_inner());
    for (t, expected) in [
        (living, (writer, Some(session), Some("proven".to_owned()))),
        (forgotten, (writer, Some(session), Some("proven".into()))),
        (erased, (None, None, Some("noted".into()))),
        (deleted, (None, None, None)),
    ] {
        let kept: (Option<Uuid>, Option<Uuid>, Option<String>) = sqlx::query_as(
            "SELECT noted_by, noted_via, proof FROM proxiima_core.decision_sentence_original
              WHERE t = $1",
        )
        .bind(t.into_inner())
        .fetch_one(pool)
        .await?;
        assert_eq!(kept, expected);
    }
    drop_db(&name).await?;
    Ok(())
}

/// PostgreSQL sorts places as Rust does, the longer ones of answers included.
#[tokio::test]
async fn decision_places_sort_alike_in_postgres() -> TestResult {
    let (name, pg) = fresh().await?;
    let now = OffsetDateTime::now_utc();
    let mut places = Vec::new();
    for moment in [
        OffsetDateTime::from_unix_timestamp(-210_866_803_200)?,
        OffsetDateTime::UNIX_EPOCH,
        now,
        now + Duration::microseconds(1),
    ] {
        for turn in [None, Some(Uuid::now_v7()), Some(Uuid::max())] {
            for start in [0, 200, 70_000] {
                places.push(SentencePlace::new(moment, turn.map(MemoryId::new), start));
            }
        }
    }
    let answers: Vec<_> = places
        .iter()
        .zip(places.iter().skip(4))
        .map(|(own, question)| own.clone().answering(question))
        .collect();
    let deeper = places[0].clone().answering(&answers[2]);
    places.extend(answers);
    places.push(deeper);
    let sent: Vec<&[u8]> = places.iter().map(SentencePlace::as_bytes).collect();
    let sorted: Vec<Vec<u8>> =
        sqlx::query_scalar("SELECT place FROM unnest($1::bytea[]) AS s(place) ORDER BY place")
            .bind(sent)
            .fetch_all(pg.pool_for_tests())
            .await?;
    places.sort();
    let expected: Vec<&[u8]> = places.iter().map(SentencePlace::as_bytes).collect();
    assert_eq!(sorted, expected);
    drop_db(&name).await?;
    Ok(())
}

/// How many rows of the four decision tables belong to `versions`.
async fn rows_of(pool: &sqlx::PgPool, versions: &[Uuid]) -> TestResult<Vec<i64>> {
    Ok(sqlx::query_as::<_, (i64, i64, i64, i64)>(
        "SELECT (SELECT count(*) FROM proxiima_core.decision_statement WHERE t = ANY($1)),
                (SELECT count(*) FROM proxiima_core.decision_v1 WHERE t = ANY($1)),
                (SELECT count(*) FROM proxiima_core.decision_sentence WHERE t = ANY($1)),
                (SELECT count(*) FROM proxiima_core.decision_sentence_original WHERE t = ANY($1))",
    )
    .bind(versions)
    .fetch_one(pool)
    .await
    .map(|(statement, search, sentence, original)| vec![statement, search, sentence, original])?)
}

// `Proxiima.ErasureExport.versionEraseDeletesKept`.
#[tokio::test]
async fn decision_erase_leaves_no_row() -> TestResult {
    let (name, pg) = fresh().await?;
    let pool = pg.pool_for_tests();
    let person = owner(pool, "personal").await?;
    let context = PgHostStateEraseContext::for_surfaces_for_tests(surfaces())?;
    for forgotten in [false, true] {
        for whole_series in [false, true] {
            let case = format!("forgotten {forgotten}, whole series {whole_series}");
            let first = decide(&pg, person).await?;
            let new = vec![sentence(WORDS, 2, None)];
            let second = decide_on(&pg, person, new, Some(first)).await?;
            let first = first.into_inner();
            if forgotten {
                let permit = OwnerWritePermit::new_for_tests(person, MemoryKind::Fact);
                for version in [second, MemoryId::new(first)] {
                    MemoryAuthoringPort::forget_memory(&pg, &permit, version).await?;
                }
            }
            let second = second.into_inner();
            assert_eq!(rows_of(pool, &[first, second]).await?, [2; 4], "{case}");

            let mut tx = pool.begin().await?;
            if whole_series {
                let (erased, _) =
                    erase_memory_series(&mut tx, &core_pg_sidecars(), &context, &person, &[first])
                        .await
                        .map_err(|error| format!("{case}: {error}"))?;
                assert_eq!(erased, 2, "{case}");
            } else {
                erase_memory(&mut tx, &core_pg_sidecars(), &context, &person, second)
                    .await
                    .map_err(|error| format!("{case}: {error}"))?;
            }
            tx.commit().await?;
            let left = if whole_series { [0; 4] } else { [1; 4] };
            assert_eq!(rows_of(pool, &[second]).await?, [0; 4], "{case}");
            assert_eq!(rows_of(pool, &[first]).await?, left, "{case}");
        }
    }
    drop_db(&name).await?;
    Ok(())
}

/// The version that followed a forgotten one still names it and the home of
/// the sentence it introduced; the forgotten one itself is no decision.
#[tokio::test]
async fn decision_why_of_a_forgotten_version_shows_no_decision() -> TestResult {
    let (name, pg) = fresh().await?;
    let person = owner(pg.pool_for_tests(), "personal").await?;
    let first = decide(&pg, person).await?;
    let second = decide_on(&pg, person, Vec::new(), Some(first)).await?;
    let permit = OwnerWritePermit::new_for_tests(person, MemoryKind::Fact);
    MemoryAuthoringPort::forget_memory(&pg, &permit, first).await?;
    let scope = owner_scope_for_tests(&[person]);

    let standing = MemoryReadPort::why_rows(&pg, Some(&scope), &[person], second).await?;
    assert_eq!(standing.previous, Some(PreviousVersion::Forgotten));
    let sentences = standing.decision.expect("a live decision").sentences;
    assert_eq!(sentences.len(), 1);
    assert!(sentences[0].home.is_some());

    let forgotten = MemoryReadPort::why_rows(&pg, Some(&scope), &[person], first).await?;
    assert!(forgotten.space.is_some());
    assert!(forgotten.decision.is_none());
    drop_db(&name).await?;
    Ok(())
}

async fn erase(pg: &PgStorage, owner: OwnerId, decision: MemoryId) -> TestResult {
    let context = PgHostStateEraseContext::for_surfaces_for_tests(surfaces())?;
    let mut tx = pg.pool_for_tests().begin().await?;
    let series = [decision.into_inner()];
    let (erased, _) =
        erase_memory_series(&mut tx, &core_pg_sidecars(), &context, &owner, &series).await?;
    assert_eq!(erased, 1);
    tx.commit().await?;
    Ok(())
}

/// Replays `Proxiima.Decisions.readSentenceEnd` for a turn that proves the
/// words and for one that does not. A refused call leaves no row, and only a
/// proving turn is stored.
#[tokio::test]
async fn decision_turn_at_commit_matches_ledger_vectors() -> TestResult {
    let (name, pg) = fresh().await?;
    let pool = pg.pool_for_tests();
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../core/tests/ledger_vectors.json"))?;
    let cases = vectors["Proxiima.Decisions.readSentenceEnd"]
        .as_array()
        .ok_or("no vectors of readSentenceEnd")?;
    assert_eq!(cases.len(), 3);
    for case in cases {
        for proof in [SentenceProof::Proven, SentenceProof::Noted] {
            let person = owner(pool, "personal").await?;
            // Another memory of the space takes the turn's part.
            let turn = decide(&pg, person).await?;
            match case["in"][0].as_str() {
                Some("stands") => {}
                Some("forgotten") => pg.forget_memory(&sayer_permit(person), turn).await?,
                Some("erased") => erase(&pg, person, turn).await?,
                other => panic!("unknown turn {other:?}"),
            }
            let mut read = sentence(WORDS, 1, None);
            read.sentence.proof = proof;
            read.turn = Some(turn);
            let slot = read.slot;
            let written = decide_on(&pg, person, vec![read], None).await;
            let stored: Option<Option<Uuid>> = sqlx::query_scalar(
                "SELECT turn FROM proxiima_core.decision_sentence_original WHERE slot = $1",
            )
            .bind(slot)
            .fetch_optional(pool)
            .await?;
            match case["out"].as_str() {
                Some("writtenAsRead") => {
                    written?;
                    let proving = (proof == SentenceProof::Proven).then(|| turn.into_inner());
                    assert_eq!(stored, Some(proving), "{case} {proof:?}");
                }
                Some("callRefused") => {
                    let refused = written.expect_err("the turn is gone");
                    assert!(
                        matches!(
                            refused.downcast_ref::<StorageError>(),
                            Some(StorageError::UnreadableRead { memory }) if *memory == turn
                        ),
                        "{case} {proof:?}: {refused}"
                    );
                    assert_eq!(stored, None, "{case} {proof:?}");
                }
                other => panic!("unknown end {other:?}"),
            }
        }
    }
    drop_db(&name).await?;
    Ok(())
}

/// `Proxiima.Decisions.DecideStep.holdTurns`: an erase by source holds the
/// owner's fence only shared, so it deletes a turn beside a decision. The
/// decision waits for it and is refused.
#[tokio::test]
async fn decision_turn_at_commit_waits_for_an_erase_by_source() -> TestResult {
    let (name, pg) = fresh().await?;
    let pool = pg.pool_for_tests();
    let person = owner(pool, "personal").await?;
    let turn = decide(&pg, person).await?;
    let mut deletion = pool.begin().await?;
    sqlx::query("SELECT proxiima_core.lock_owner_fence_shared_for_erase($1)")
        .bind(person.into_inner())
        .execute(&mut *deletion)
        .await?;
    for table in ["decision_statement", "decision_v1", "memory"] {
        let mut sql = proxiima_core::SqlText::new("DELETE FROM proxiima_core.");
        sql.push(table).push(" WHERE t = $1");
        sqlx::query(sql)
            .bind(turn.into_inner())
            .execute(&mut *deletion)
            .await?;
    }
    let mut read = sentence(WORDS, 1, None);
    read.turn = Some(turn);
    let (written, deleted) = tokio::join!(decide_on(&pg, person, vec![read], None), async {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        deletion.commit().await
    });
    deleted?;
    let refused = written.expect_err("the turn is gone");
    assert!(
        matches!(
            refused.downcast_ref::<StorageError>(),
            Some(StorageError::UnreadableRead { memory }) if *memory == turn
        ),
        "{refused}"
    );
    assert_eq!(words_left(pool).await?.matches("forty").count(), 0);
    drop_db(&name).await?;
    Ok(())
}

/// `Proxiima.Decisions.takeBack` over the rows as each case leaves them.
#[tokio::test]
async fn share_take_back_matches_ledger_vectors() -> TestResult {
    let (name, pg) = fresh().await?;
    let pool = pg.pool_for_tests();
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../core/tests/ledger_vectors.json"))?;
    let cases = vectors["Proxiima.Decisions.takeBack"].as_array().unwrap();
    assert_eq!(cases.len(), 8);
    for row in cases {
        let case = row["in"][0].as_str().unwrap();
        let (sayer, group) = (owner(pool, "personal").await?, owner(pool, "group").await?);
        let said = sentence(WORDS, 1, None);
        let slot = said.slot;
        let decision = decide_on(&pg, sayer, vec![said], None).await?;
        move_to(&pg, decision, sayer, group).await?;
        if case != "neverGiven" {
            give(pool, &[slot]).await?;
        }
        let place = place_of(pool, slot).await?;
        let mut caller = sayer;
        match case {
            // No role is stored for anybody here, so every case has none.
            "given" | "givenWithoutRole" | "neverGiven" => {}
            "givenAndMovedOn" => {
                let admin = owner(pool, "personal").await?;
                sqlx::query(
                    "WITH m AS (UPDATE proxiima_core.memory SET owner_id = $2 WHERE t = $1),
                          h AS (UPDATE proxiima_core.memory_head SET owner_id = $2 WHERE t = $1),
                          p AS (UPDATE proxiima_core.projection SET owner_id = $2
                                 WHERE memory_id = $1)
                     UPDATE proxiima_core.decision_sentence SET owner_id = $2 WHERE t = $1",
                )
                .bind(decision.into_inner())
                .bind(admin.into_inner())
                .execute(pool)
                .await?;
            }
            "givenAndForgotten" => {
                pg.forget_memory(&sayer_permit(group), decision).await?;
            }
            "givenAndDeleted" => {
                delete_original(pool, slot).await?;
                assert_eq!(place_of(pool, slot).await?, place);
            }
            "erased" => erase(&pg, group, decision).await?,
            "anothers" => caller = owner(pool, "personal").await?,
            other => panic!("unknown case {other}"),
        }
        let answer = pg.take_back_sentences(&sayer_permit(caller), &[slot]).await;
        let did = match answer.as_deref() {
            Err(_) => "refused",
            Ok([]) => "nothingToDo",
            Ok(cleared) => {
                assert_eq!(cleared, [slot]);
                let left = words_left(pool).await?;
                assert!(
                    !left.contains("forty") && !left.contains("forti"),
                    "{case}: {left}"
                );
                "cleared"
            }
        };
        assert_eq!(row["out"], did, "{row}: {answer:?}");
        if case != "erased" {
            let place = place.filter(|_| case != "givenAndDeleted");
            assert_eq!(place_of(pool, slot).await?, place, "{case}");
        }
        let again = pg
            .take_back_sentences(&sayer_permit(caller), &[slot])
            .await?;
        assert_eq!(again, [] as [Uuid; 0], "{case}: a repeat changes nothing");
        // Leave the next case an empty store to search.
        if case == "anothers" {
            pg.take_back_sentences(&sayer_permit(sayer), &[slot])
                .await?;
        }
    }
    drop_db(&name).await?;
    Ok(())
}

/// A shared decision of `sayer` in `group` with two sentences, both given. The
/// sayer deleted the first since, so its original has nothing but its place.
async fn shared_with_a_bare_place(
    pg: &PgStorage,
    sayer: OwnerId,
    group: OwnerId,
) -> TestResult<(MemoryId, [Uuid; 2])> {
    let pool = pg.pool_for_tests();
    let (gone, stays) = (
        sentence(WORDS, 1, None),
        sentence("The oven is slow.", 2, None),
    );
    let slots = [gone.slot, stays.slot];
    let decision = decide_on(pg, sayer, vec![gone, stays], None).await?;
    move_to(pg, decision, sayer, group).await?;
    give(pool, &slots).await?;
    delete_original(pool, slots[0]).await?;
    Ok((decision, slots))
}

/// A group's decision comes into a personal space, the sayer's own or that of
/// another admin, and goes on to another group. The words stay behind there,
/// and with them the place of the sentence its sayer had deleted, which in the
/// sayer's own space is gone at once. The one the sayer still holds keeps its
/// place.
#[tokio::test]
async fn share_a_move_that_leaves_deleted_words_behind_leaves_no_place() -> TestResult {
    let (name, pg) = fresh().await?;
    let pool = pg.pool_for_tests();
    let sayer = owner(pool, "personal").await?;
    for admin in [sayer, owner(pool, "personal").await?] {
        let (group, other) = (owner(pool, "group").await?, owner(pool, "group").await?);
        let (decision, slots) = shared_with_a_bare_place(&pg, sayer, group).await?;
        let places = async || -> TestResult<[Option<String>; 2]> {
            Ok([
                place_of(pool, slots[0]).await?,
                place_of(pool, slots[1]).await?,
            ])
        };
        let [deleted, held] = places().await?;
        assert!(deleted.is_some() && held.is_some());
        move_to(&pg, decision, group, admin).await?;
        let deleted = deleted.filter(|_| admin != sayer);
        assert_eq!(places().await?, [deleted, held.clone()]);
        move_to(&pg, decision, admin, other).await?;
        assert_eq!(places().await?, [None, held]);
        assert!(!words_left(pool).await?.contains("forty"));
    }
    drop_db(&name).await?;
    Ok(())
}

/// A decision with a sentence whose original has nothing but its place is
/// forgotten and erased like any other, in the group and in the sayer's own
/// space, and the place goes with the row.
#[tokio::test]
async fn share_a_bare_place_outlives_no_erase() -> TestResult {
    let (name, pg) = fresh().await?;
    let pool = pg.pool_for_tests();
    let context = PgHostStateEraseContext::for_surfaces_for_tests(surfaces())?;
    for in_own_space in [false, true] {
        for case in ["forgotten", "version", "decision", "person"] {
            let case = format!("{case}, own space {in_own_space}");
            let (sayer, group) = (owner(pool, "personal").await?, owner(pool, "group").await?);
            let (first, [bare, _]) = shared_with_a_bare_place(&pg, sayer, group).await?;
            let mut holder = group;
            if in_own_space {
                move_to(&pg, first, group, sayer).await?;
                holder = sayer;
            }
            let second = decide_on(&pg, holder, Vec::new(), Some(first)).await?;
            let versions = [first, second].map(MemoryId::into_inner);
            assert_eq!(rows_of(pool, &versions).await?, [2; 4], "{case}");
            let place = place_of(pool, bare).await?;
            assert_eq!(place.is_none(), in_own_space, "{case}");

            let left = if case.starts_with("forgotten") {
                for version in [second, first] {
                    pg.forget_memory(&sayer_permit(holder), version).await?;
                }
                let cleared = pg
                    .take_back_sentences(&sayer_permit(sayer), &[bare])
                    .await?;
                assert_eq!(cleared.is_empty(), in_own_space, "{case}");
                assert_eq!(place_of(pool, bare).await?, None, "{case}");
                [2; 4]
            } else if case.starts_with("person") {
                let user_id = sayer.as_user();
                let target = OwnerEraseTarget::PersonalOwner {
                    user_id,
                    drop_event_id: Uuid::now_v7().to_string(),
                };
                let erased = pg
                    .erase_personal_owner(
                        &EraseAuthorization::new_for_tests(target),
                        user_id,
                        &surfaces(),
                    )
                    .await?;
                assert!(
                    matches!(erased, OwnerEraseOutcome::Completed { .. }),
                    "{case}: {erased:?}"
                );
                // The group keeps the words it was given.
                if in_own_space { [0; 4] } else { [2, 2, 2, 0] }
            } else {
                let mut tx = pool.begin().await?;
                let [first, second] = versions;
                if case.starts_with("version") {
                    for version in [second, first] {
                        erase_memory(&mut tx, &core_pg_sidecars(), &context, &holder, version)
                            .await
                            .map_err(|error| format!("{case}: {error}"))?;
                    }
                } else {
                    erase_memory_series(&mut tx, &core_pg_sidecars(), &context, &holder, &[first])
                        .await
                        .map_err(|error| format!("{case}: {error}"))?;
                }
                tx.commit().await?;
                [0; 4]
            };
            assert_eq!(rows_of(pool, &versions).await?, left, "{case}");
        }
    }
    drop_db(&name).await?;
    Ok(())
}

/// Replays `Proxiima.Decisions.afterTakeBack`, also for an answer whose original
/// the sayer deleted since.
#[tokio::test]
async fn share_question_and_answer_taken_back_match_ledger_vectors() -> TestResult {
    let (name, pg) = fresh().await?;
    let pool = pg.pool_for_tests();
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../core/tests/ledger_vectors.json"))?;
    let cases = vectors["Proxiima.Decisions.afterTakeBack"]
        .as_array()
        .unwrap();
    assert_eq!(cases.len(), 8);
    for (row, deleted) in cases.iter().flat_map(|row| [(row, false), (row, true)]) {
        let (sayer, group) = (owner(pool, "personal").await?, owner(pool, "group").await?);
        let question = sentence("Open until 17:00?", 1, None);
        let answer = sentence("Yes.", 2, Some(question.slot));
        let slots = [question.slot, answer.slot];
        let decision = decide_on(&pg, sayer, vec![question, answer], None).await?;
        move_to(&pg, decision, sayer, group).await?;
        let had: &[Uuid] = match row["in"][1].as_str().unwrap() {
            "both" => &slots,
            "questionAlone" => &slots[..1],
            "answerAlone" => &slots[1..],
            "neither" => &[],
            other => panic!("unknown exchange {other}"),
        };
        give(pool, had).await?;
        if deleted {
            delete_original(pool, slots[1]).await?;
        }
        let named = match row["in"][0].as_str().unwrap() {
            "question" => slots[0],
            "answer" => slots[1],
            other => panic!("unknown sentence {other}"),
        };
        pg.take_back_sentences(&sayer_permit(sayer), &[named])
            .await?;
        let left: Vec<Uuid> = sqlx::query_scalar(
            "SELECT slot FROM proxiima_core.decision_sentence
              WHERE t = $1 AND words IS NOT NULL ORDER BY \"position\"",
        )
        .bind(decision.into_inner())
        .fetch_all(pool)
        .await?;
        let left = match (left.contains(&slots[0]), left.contains(&slots[1])) {
            (true, true) => "both",
            (true, false) => "questionAlone",
            (false, true) => "answerAlone",
            (false, false) => "neither",
        };
        assert_eq!(row["out"], left, "{row}, answer deleted: {deleted}");
    }
    drop_db(&name).await?;
    Ok(())
}

/// The sentences of one conversation, spread over two decisions of a group
/// with several versions each, go in one call. What the call does not name
/// stays, for search too.
#[tokio::test]
async fn share_take_back_clears_every_version_of_every_decision() -> TestResult {
    let (name, pg) = fresh().await?;
    let pool = pg.pool_for_tests();
    let (sayer, group) = (owner(pool, "personal").await?, owner(pool, "group").await?);
    let (mut named, mut kept, mut versions) = (Vec::new(), Vec::new(), Vec::new());
    for _ in 0..2 {
        let (gone, stays, before) = (
            sentence(WORDS, 1, None),
            sentence("The oven is slow.", 3, None),
            sentence("The dough is ready.", 2, None),
        );
        named.push(gone.slot);
        kept.extend([stays.slot, before.slot]);
        let first = decide_on(&pg, sayer, vec![gone, stays], None).await?;
        // Its new sentence was said before one the first version has.
        let second = decide_on(&pg, sayer, vec![before], Some(first)).await?;
        move_to(&pg, first, sayer, group).await?;
        let third = decide_on(&pg, group, Vec::new(), Some(second)).await?;
        pg.forget_memory(&sayer_permit(group), second).await?;
        versions.extend([first, second, third]);
    }
    give(pool, &named).await?;
    give(pool, &kept).await?;
    assert!(words_left(pool).await?.contains("forty"));

    let mut cleared = pg.take_back_sentences(&sayer_permit(sayer), &named).await?;
    cleared.sort_unstable();
    let mut expected = named.clone();
    expected.sort_unstable();
    assert_eq!(cleared, expected);
    let left = words_left(pool).await?;
    assert!(!left.contains("forty") && !left.contains("forti"), "{left}");
    let texts: Vec<Option<String>> =
        sqlx::query_scalar("SELECT given_text FROM proxiima_core.decision_v1")
            .fetch_all(pool)
            .await?;
    assert_eq!(texts.len(), versions.len());
    let (first, later) = (
        "The oven is slow.",
        "The dough is ready.\nThe oven is slow.",
    );
    let count = |text| texts.iter().flatten().filter(|one| *one == text).count();
    assert_eq!((count(first), count(later)), (2, 4), "{texts:?}");
    let found: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM proxiima_core.projection
          WHERE search_tsv @@ to_tsquery('english', 'oven & pickup')",
    )
    .fetch_one(pool)
    .await?;
    assert!(
        found >= 4,
        "the statement and the other sentence are found: {found}"
    );
    assert_eq!(
        pg.take_back_sentences(&sayer_permit(sayer), &named).await?,
        [] as [Uuid; 0]
    );
    drop_db(&name).await?;
    Ok(())
}

/// Run `act` beside a deletion that holds the original of `slot`, blanks the
/// row that follows the decision and commits. Fails when `act` holds that row
/// while it waits for the original, or does not wait.
async fn beside_a_deletion<T>(
    pool: &sqlx::PgPool,
    slot: Uuid,
    act: impl Future<Output = T>,
) -> TestResult<T> {
    macro_rules! gone {
        ($table:literal, $rest:literal) => {
            concat!(
                "UPDATE proxiima_core.",
                $table,
                " SET words = NULL, speaker = NULL, proof = NULL, said_at = NULL, tool = NULL,
                      answers = NULL, recorded_apart = NULL, ",
                $rest,
                " WHERE slot = $1"
            )
        };
    }
    let mut deletion = pool.begin().await?;
    sqlx::query("SET LOCAL lock_timeout = '2s'")
        .execute(&mut *deletion)
        .await?;
    sqlx::query(gone!(
        "decision_sentence_original",
        "place = NULL, turn = NULL, conversation_id = NULL, noted_by = NULL, noted_via = NULL"
    ))
    .bind(slot)
    .execute(&mut *deletion)
    .await?;
    let committed = std::sync::atomic::AtomicBool::new(false);
    let (done, deleted) = tokio::join!(
        async {
            let done = act.await;
            let waited = committed.load(std::sync::atomic::Ordering::SeqCst);
            (done, waited)
        },
        async {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            sqlx::query(gone!("decision_sentence", "\"position\" = NULL"))
                .bind(slot)
                .execute(&mut *deletion)
                .await?;
            committed.store(true, std::sync::atomic::Ordering::SeqCst);
            deletion.commit().await
        }
    );
    deleted?;
    let (done, waited) = done;
    assert!(waited, "it did not wait for the original");
    Ok(done)
}

/// A move, a take back and a deletion of one sentence hold its original
/// before the row that follows the decision.
#[tokio::test]
async fn share_take_back_and_move_wait_for_a_deletion() -> TestResult {
    let (name, pg) = fresh().await?;
    let pool = pg.pool_for_tests();
    let (sayer, group) = (owner(pool, "personal").await?, owner(pool, "group").await?);
    let said = sentence(WORDS, 1, None);
    let slot = said.slot;
    let decision = decide_on(&pg, sayer, vec![said], None).await?;
    beside_a_deletion(pool, slot, move_to(&pg, decision, sayer, group)).await??;

    let said = sentence(WORDS, 1, None);
    let slot = said.slot;
    let decision = decide_on(&pg, sayer, vec![said], None).await?;
    move_to(&pg, decision, sayer, group).await?;
    give(pool, &[slot]).await?;
    let (permit, named) = (sayer_permit(sayer), [slot]);
    beside_a_deletion(pool, slot, pg.take_back_sentences(&permit, &named)).await??;
    let left: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM proxiima_core.decision_sentence WHERE words IS NOT NULL",
    )
    .fetch_one(pool)
    .await?;
    assert_eq!(left, 0);
    drop_db(&name).await?;
    Ok(())
}

/// A version written while the words are taken back copies none of them: the
/// take back waits for the write and clears it too.
#[tokio::test]
async fn share_take_back_waits_for_a_version_being_written() -> TestResult {
    let (name, pg) = fresh().await?;
    let pool = pg.pool_for_tests();
    let (sayer, group) = (owner(pool, "personal").await?, owner(pool, "group").await?);
    let said = sentence(WORDS, 1, None);
    let slot = said.slot;
    let decision = decide_on(&pg, sayer, vec![said], None).await?;
    move_to(&pg, decision, sayer, group).await?;
    give(pool, &[slot]).await?;

    // An append holds the series and has read the words.
    let mut append = pool.begin().await?;
    let words: String = sqlx::query_scalar(
        "SELECT d.given_text FROM proxiima_core.decision_v1 d JOIN proxiima_core.memory m USING (t),
                LATERAL (SELECT pg_advisory_xact_lock(
                    hashtextextended('proxiima-memory-handle:' || m.handle::text, 0))) held
          WHERE t = $1",
    )
    .bind(decision.into_inner())
    .fetch_one(&mut *append)
    .await?;
    let permit = sayer_permit(sayer);
    let named = [slot];
    let (cleared, written) = tokio::join!(pg.take_back_sentences(&permit, &named), async {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        sqlx::query("UPDATE proxiima_core.decision_v1 SET given_text = $2 WHERE t = $1")
            .bind(decision.into_inner())
            .bind(&words)
            .execute(&mut *append)
            .await?;
        append.commit().await
    });
    written?;
    assert_eq!(cleared?, [slot]);
    let left = words_left(pool).await?;
    assert!(!left.contains("forty"), "{left}");
    drop_db(&name).await?;
    Ok(())
}

async fn share(
    pg: &PgStorage,
    decision: MemoryId,
    sayer: OwnerId,
    to: OwnerId,
    named: &[Uuid],
) -> TestResult<ShareOutcome> {
    Ok(pg
        .share_decision(
            &OwnerWritePermit::share_for_tests(sayer, to),
            decision,
            named,
            &surfaces(),
            &WriteSpaces::declined(),
        )
        .await?)
}

/// Whether the holder's row of `slot` has its words.
async fn row_of(pool: &sqlx::PgPool, slot: Uuid) -> TestResult<&'static str> {
    let filled: bool = sqlx::query_scalar(
        "SELECT words IS NOT NULL FROM proxiima_core.decision_sentence WHERE slot = $1",
    )
    .bind(slot)
    .fetch_one(pool)
    .await?;
    Ok(if filled { "filled" } else { "blank" })
}

// `Proxiima.Decisions.afterShare`.
#[tokio::test]
async fn share_leaves_each_sentence_as_the_ledger_says() -> TestResult {
    let (name, pg) = fresh().await?;
    let pool = pg.pool_for_tests();
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../core/tests/ledger_vectors.json"))?;
    let cases = vectors["Proxiima.Decisions.afterShare"].as_array().unwrap();
    assert_eq!(cases.len(), 8);
    for row in cases {
        let (own, named) = (row["in"][0] == true, row["in"][1] == true);
        let was = row["in"][2].as_str().unwrap();
        let (sayer, group) = (owner(pool, "personal").await?, owner(pool, "group").await?);
        let said = sentence(WORDS, 1, None);
        let slot = said.slot;
        let decision = decide_on(&pg, sayer, vec![said], None).await?;
        let first: &[Uuid] = if was == "filled" { &[slot] } else { &[] };
        let shared = share(&pg, decision, sayer, group, first).await?;
        assert!(matches!(shared, ShareOutcome::Shared(_)), "{shared:?}");
        assert_eq!(row_of(pool, slot).await?, was);

        let caller = if own {
            sayer
        } else {
            owner(pool, "personal").await?
        };
        let give: &[Uuid] = if named { &[slot] } else { &[] };
        let answer = pg
            .give_sentences(&sayer_permit(caller), decision, GivenChange::Exactly(give))
            .await?;
        let left = row_of(pool, slot).await?;
        if let Some(after) = row["out"].as_str() {
            let GiveOutcome::Set(given) = answer else {
                panic!("{row}: {answer:?}");
            };
            assert_eq!(left, after, "{row}");
            assert_eq!(given.changed, left != was, "{row}");
            assert_eq!(
                words_left(pool).await?.contains("forty"),
                after == "filled",
                "{row}"
            );
        } else {
            assert!(
                matches!(answer, GiveOutcome::Refused(_)),
                "{row}: {answer:?}"
            );
            assert_eq!(left, was, "{row}: a refused share writes nothing");
        }
        // Leave the next case an empty store to search.
        pg.take_back_sentences(&sayer_permit(sayer), &[slot])
            .await?;
    }
    drop_db(&name).await?;
    Ok(())
}

/// `Proxiima.OwnerAuthority.a_share_never_reaches_a_person`: also a person
/// the store knows, and one it does not, which a transfer would register.
#[tokio::test]
async fn share_reaches_no_person_and_no_unknown_space() -> TestResult {
    let (name, pg) = fresh().await?;
    let pool = pg.pool_for_tests();
    let sayer = owner(pool, "personal").await?;
    let decision = decide(&pg, sayer).await?;
    let known = "SELECT count(*) FROM proxiima_core.owners";
    let person = owner(pool, "personal").await?;
    let owners: i64 = sqlx::query_scalar(known).fetch_one(pool).await?;
    for to in [person, OwnerId::new(Uuid::now_v7())] {
        assert_eq!(
            share(&pg, decision, sayer, to, &[]).await?,
            ShareOutcome::NotAGroup
        );
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>(known).fetch_one(pool).await?,
        owners
    );
    let holder: Uuid = sqlx::query_scalar("SELECT owner_id FROM proxiima_core.memory WHERE t = $1")
        .bind(decision.into_inner())
        .fetch_one(pool)
        .await?;
    assert_eq!(holder, sayer.into_inner());
    drop_db(&name).await?;
    Ok(())
}

/// A share withholds and gives in the transaction that moves the decision:
/// no other transaction wrote the rows, and a refused one moved nothing.
#[tokio::test]
async fn share_moves_and_gives_in_one_transaction() -> TestResult {
    let (name, pg) = fresh().await?;
    let pool = pg.pool_for_tests();
    let (sayer, group) = (owner(pool, "personal").await?, owner(pool, "group").await?);
    let (ticked, other) = (
        sentence("The oven is slow.", 1, None),
        sentence(WORDS, 2, None),
    );
    let (give, withheld) = (ticked.slot, other.slot);
    let first = decide_on(&pg, sayer, vec![ticked, other], None).await?;
    let second = decide_on(&pg, sayer, Vec::new(), Some(first)).await?;
    assert_eq!(
        share(&pg, first, sayer, group, &[]).await?,
        ShareOutcome::HeadMoved(second)
    );
    let stranger = Uuid::new_v4();
    let refused = share(&pg, second, sayer, group, &[give, stranger]).await?;
    assert!(
        matches!(&refused, ShareOutcome::Refused(why)
            if why.len() == 1 && why[0].sentence == stranger
               && why[0].why == GiveRefusal::NotTheSayer),
        "{refused:?}"
    );
    let moved = "SELECT count(*) FROM proxiima_core.memory WHERE owner_id = $1";
    let there = |owner: OwnerId| {
        sqlx::query_scalar::<_, i64>(moved)
            .bind(owner.into_inner())
            .fetch_one(pool)
    };
    assert_eq!((there(sayer).await?, there(group).await?), (2, 0));

    let shared = share(&pg, second, sayer, group, &[give]).await?;
    assert_eq!(
        shared,
        ShareOutcome::Shared(Given {
            given: 1,
            withheld: 1,
            changed: true
        })
    );
    assert_eq!((there(sayer).await?, there(group).await?), (0, 2));
    assert_eq!(row_of(pool, give).await?, "filled");
    assert_eq!(row_of(pool, withheld).await?, "blank");
    assert!(!words_left(pool).await?.contains("forty"));
    let late: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM proxiima_core.decision_sentence s
           JOIN proxiima_core.memory m USING (t) WHERE s.xmin <> m.xmin",
    )
    .fetch_one(pool)
    .await?;
    assert_eq!(late, 0);
    drop_db(&name).await?;
    Ok(())
}

/// A sentence being given waits for the deletion of its original and is then
/// refused: no words reach a group whose sayer just deleted them.
#[tokio::test]
async fn share_beside_a_deletion_gives_no_deleted_words() -> TestResult {
    let (name, pg) = fresh().await?;
    let pool = pg.pool_for_tests();
    let (sayer, group) = (owner(pool, "personal").await?, owner(pool, "group").await?);
    let gone = |slot| {
        vec![GiveRefused {
            sentence: slot,
            why: GiveRefusal::SentenceGone,
        }]
    };

    let said = sentence(WORDS, 1, None);
    let slot = said.slot;
    let decision = decide_on(&pg, sayer, vec![said], None).await?;
    let shared =
        beside_a_deletion(pool, slot, share(&pg, decision, sayer, group, &[slot])).await??;
    assert_eq!(shared, ShareOutcome::Refused(gone(slot)));

    let said = sentence(WORDS, 1, None);
    let slot = said.slot;
    let decision = decide_on(&pg, sayer, vec![said], None).await?;
    share(&pg, decision, sayer, group, &[]).await?;
    let (permit, named) = (sayer_permit(sayer), [slot]);
    let given = beside_a_deletion(
        pool,
        slot,
        pg.give_sentences(&permit, decision, GivenChange::Also(&named)),
    )
    .await??;
    assert_eq!(given, GiveOutcome::Refused(gone(slot)));

    let filled: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM proxiima_core.decision_sentence WHERE words IS NOT NULL",
    )
    .fetch_one(pool)
    .await?;
    assert_eq!(filled, 0);
    drop_db(&name).await?;
    Ok(())
}

/// A take back that finds a sentence as given and cannot clear it answers
/// with an error and does not look forever.
#[tokio::test]
async fn share_take_back_that_clears_nothing_ends() -> TestResult {
    let (name, pg) = fresh().await?;
    let pool = pg.pool_for_tests();
    let (sayer, group) = (owner(pool, "personal").await?, owner(pool, "group").await?);
    let said = sentence(WORDS, 1, None);
    let slot = said.slot;
    let decision = decide_on(&pg, sayer, vec![said], None).await?;
    share(&pg, decision, sayer, group, &[slot]).await?;
    for statement in [
        "CREATE FUNCTION keep_given() RETURNS trigger LANGUAGE plpgsql AS
            $$ BEGIN RETURN CASE WHEN OLD.given AND NOT NEW.given THEN NULL ELSE NEW END; END $$",
        "CREATE TRIGGER keep_given BEFORE UPDATE ON proxiima_core.decision_sentence_original
            FOR EACH ROW EXECUTE FUNCTION keep_given()",
    ] {
        sqlx::query(statement).execute(pool).await?;
    }
    let (permit, named) = (sayer_permit(sayer), [slot]);
    let answer = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        pg.take_back_sentences(&permit, &named),
    )
    .await
    .map_err(|_| "the take back never ends")?;
    assert!(
        matches!(answer, Err(StorageError::Internal(_))),
        "{answer:?}"
    );
    drop_db(&name).await?;
    Ok(())
}

/// Two calls that take back the same sentences at once both answer, and what
/// one cleared the other passes over.
#[tokio::test]
async fn share_take_back_twice_at_once_ends_for_both() -> TestResult {
    let (name, pg) = fresh().await?;
    let pool = pg.pool_for_tests();
    let (sayer, group) = (owner(pool, "personal").await?, owner(pool, "group").await?);
    let mut named = Vec::new();
    for _ in 0..12 {
        let said = sentence(WORDS, 1, None);
        let slot = said.slot;
        let decision = decide_on(&pg, sayer, vec![said], None).await?;
        share(&pg, decision, sayer, group, &[slot]).await?;
        named.push(slot);
    }
    let permit = sayer_permit(sayer);
    let (one, two) = tokio::join!(
        pg.take_back_sentences(&permit, &named),
        pg.take_back_sentences(&permit, &named)
    );
    let mut cleared = one?;
    cleared.extend(two?);
    cleared.sort_unstable();
    named.sort_unstable();
    assert_eq!(cleared, named);
    drop_db(&name).await?;
    Ok(())
}
