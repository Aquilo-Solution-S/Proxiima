//! The rows a decision's sentences are kept in.

use proxiima_core::owner_inverse::OwnerSurfaces;
use proxiima_core::storage_ports::{
    FactIngestPort, MemoryAuthoringPort, OwnerTransferPort, OwnerWritePermit,
};
use proxiima_core::verbs::fact_ingest::{AuthorizedFactWrite, FactWriteCommand};
use proxiima_core::{
    ConversationTool, DecisionBasis, DecisionV1, EntityId, FactPayload, GroupId, MemoryId,
    MemoryKind, NewSentence, OwnerId, Sentence, SentencePlace, SentenceProof, SentenceSpeaker,
    SidecarPayload, SpiiceRegistry, UserId, WriteSpaces,
};
use proxiima_pg_testkit::{db_url, drop_db};
use proxiima_storage_pg::test_fixtures::{create_core_db, create_group, create_user};
use proxiima_storage_pg::verbs::forget::{erase_memory, erase_memory_series};
use proxiima_storage_pg::{PgHostStateEraseContext, PgStorage, core_pg_sidecars};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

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

/// A decision of `owner` with one sentence.
async fn decide(pg: &PgStorage, owner: OwnerId) -> TestResult<MemoryId> {
    decide_again(pg, owner, None, Vec::new()).await
}

/// The next version of `series`, which rests on `kept` and one new sentence.
async fn decide_again(
    pg: &PgStorage,
    owner: OwnerId,
    series: Option<Uuid>,
    kept: Vec<Uuid>,
) -> TestResult<MemoryId> {
    let payload = DecisionV1 {
        statement: "Pickup slots are 15 minutes".into(),
        basis: DecisionBasis {
            corrects: None,
            kept,
            new: vec![NewSentence {
                slot: Uuid::new_v4(),
                place: SentencePlace::new(OffsetDateTime::now_utc(), None, 0),
                sentence: Sentence {
                    words: WORDS.into(),
                    speaker: SentenceSpeaker::Person,
                    proof: SentenceProof::Noted,
                    said_at: None,
                    tool: ConversationTool::Unknown,
                    answers: None,
                    recorded_apart: false,
                },
                turn: None,
                conversation_id: Some("codex/7f3a".into()),
            }],
        },
    };
    // A source of its own, so an equal statement is no replay.
    let draft = FactWriteCommand::from_payload(format!("core/decide/{}", Uuid::now_v7()), &payload)
        .with_lexical_language(Some("english".into()))
        .with_handle(series);
    let write = AuthorizedFactWrite::new_for_tests(
        OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact),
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
            ", turn = NULL, conversation_id = NULL",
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
            let first = decide(&pg, person).await?.into_inner();
            let (series, slot): (Uuid, Uuid) = sqlx::query_as(
                "SELECT m.handle, s.slot FROM proxiima_core.memory m
                   JOIN proxiima_core.decision_sentence s ON s.t = m.t WHERE m.t = $1",
            )
            .bind(first)
            .fetch_one(pool)
            .await?;
            let second = decide_again(&pg, person, Some(series), vec![slot]).await?;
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
