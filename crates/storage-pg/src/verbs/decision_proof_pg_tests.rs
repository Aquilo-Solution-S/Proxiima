//! `Causa.Decisions.one_of_two_writers_sees_the_other` over two open
//! transactions.

use proxiima_core::storage_ports::{FactIngestPort, OwnerWritePermit};
use proxiima_core::verbs::fact_ingest::FactWriteCommand;
use proxiima_core::{
    AuthorizedFactWrite, ConversationTool, DecisionBasis, DecisionV1, FactPayload, MemoryId,
    MemoryKind, NewSentence, OwnerId, Sentence, SentencePlace, SentenceProof, SentenceSpeaker,
    SidecarPayload, Speaker, StorageError, UserId, UtteranceV1, WriteSpaces,
};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::PgStorage;
use crate::pause_point::{AFTER_NOTED_LOOKUP, arm};
use crate::test_fixtures::{fresh_pg, wait_for_lock_waiters};

const CONVERSATION: &str = "codex/7f3a";
const QUESTION: &str = "Shall we close early?";
const YES: &str = "Yes.";

/// A decision names its writer, so only an original of an earlier release can
/// lack one (`decision_sentences_get_their_writer_from_its_migration`).
#[test]
fn decision_arrival_awaited_matches_ledger_vectors() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../core/tests/ledger_vectors.json")).unwrap();
    let mut asked = 0;
    for row in vectors["Proxiima.Decisions.awaitsATurn"]
        .as_array()
        .unwrap()
    {
        let conversation_id = match row["in"][0].as_str().unwrap() {
            "conversation" => Some(CONVERSATION.to_owned()),
            "noConversation" => None,
            "writerUnknown" => continue,
            other => panic!("unknown case {other}"),
        };
        let proof = SentenceProof::parse(row["in"][1].as_str().unwrap()).unwrap();
        let new = [NewSentence {
            slot: Uuid::new_v4(),
            place: SentencePlace::new(OffsetDateTime::UNIX_EPOCH, None, 0),
            sentence: Sentence {
                words: YES.into(),
                speaker: SentenceSpeaker::Person,
                proof,
                said_at: None,
                tool: ConversationTool::Unknown,
                answers: None,
                recorded_apart: false,
            },
            turn: None,
            conversation_id,
        }];
        assert_eq!(super::awaited(&new).count() == 1, row["out"], "{row}");
        asked += 1;
    }
    assert_eq!(asked, 6);
}

/// The owner writes each turn and each decision.
fn permit(owner: OwnerId) -> OwnerWritePermit {
    OwnerWritePermit::written_by_for_tests(owner, MemoryKind::Fact, owner.as_user())
}

fn fact<P: FactPayload + Clone>(
    owner: OwnerId,
    payload: &P,
    occurred_at: Option<OffsetDateTime>,
) -> AuthorizedFactWrite {
    let mut draft =
        FactWriteCommand::from_payload(format!("core/conversation/{}", Uuid::now_v7()), payload)
            .with_lexical_language(Some("english".into()));
    draft.occurred_at = occurred_at;
    AuthorizedFactWrite::new_for_tests(
        permit(owner),
        draft,
        P::sidecar_table().map(str::to_owned),
        Vec::new(),
    )
    .with_sidecar_payloads_for_tests(vec![SidecarPayload::fact(payload.clone())])
}

/// A turn said `minute` minutes into the conversation, all long before now.
fn turn(owner: OwnerId, speaker: Speaker, minute: i64, text: &str) -> AuthorizedFactWrite {
    let payload = UtteranceV1 {
        speaker,
        conversation_id: CONVERSATION.into(),
        text: text.into(),
    };
    let said = OffsetDateTime::UNIX_EPOCH + time::Duration::minutes(minute);
    fact(owner, &payload, Some(said))
}

/// A decision that rests on the question and the answer to it.
fn decision(owner: OwnerId, turns: [Option<Uuid>; 2], kept: Vec<Uuid>) -> AuthorizedFactWrite {
    let slots = [Uuid::new_v4(), Uuid::new_v4()];
    let sentence = |at: usize, speaker, words: &str| NewSentence {
        slot: slots[at],
        place: SentencePlace::new(OffsetDateTime::UNIX_EPOCH, None, at),
        sentence: Sentence {
            words: words.into(),
            speaker,
            proof: match turns[at] {
                Some(_) => SentenceProof::Proven,
                None => SentenceProof::Noted,
            },
            said_at: None,
            tool: ConversationTool::Unknown,
            answers: (at == 1).then_some(slots[0]),
            recorded_apart: false,
        },
        turn: turns[at].map(MemoryId::new),
        conversation_id: Some(CONVERSATION.into()),
    };
    let payload = DecisionV1 {
        statement: "Close early".into(),
        basis: DecisionBasis {
            corrects: None,
            kept,
            new: vec![
                sentence(0, SentenceSpeaker::Agent, QUESTION),
                sentence(1, SentenceSpeaker::Person, YES),
            ],
        },
    };
    fact(owner, &payload, None)
}

async fn store(pg: &PgStorage, write: &AuthorizedFactWrite) -> Result<Uuid, StorageError> {
    let outcome = pg
        .ingest_authorized_fact(write, &WriteSpaces::declined())
        .await?;
    Ok(outcome.memory_id.into_inner())
}

/// The proofs in both rows of the question and the answer.
async fn proofs(pg: &PgStorage) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT o.proof, s.proof
           FROM proxiima_core.decision_sentence_original o
           JOIN proxiima_core.decision_sentence s USING (t, slot)
          ORDER BY o.place",
    )
    .fetch_all(pg.pool_for_tests())
    .await
    .expect("proofs")
}

/// `first` has looked and is not committed when `second` comes to look.
async fn both_open(
    pg: &PgStorage,
    owner: OwnerId,
    first: AuthorizedFactWrite,
    second: AuthorizedFactWrite,
) {
    let gate = arm(AFTER_NOTED_LOOKUP, owner.into_inner());
    let (one, two) = (pg.clone(), pg.clone());
    let mut first = tokio::spawn(async move { store(&one, &first).await });
    tokio::select! {
        () = gate.reached() => {}
        done = &mut first => panic!("the first write ended without a look: {done:?}"),
    }
    let mut second = tokio::spawn(async move { store(&two, &second).await });
    // Without the lock the second write commits here, blind to the first.
    let waits = wait_for_lock_waiters(pg.pool_for_tests(), 1);
    let done = tokio::select! {
        () = waits => None,
        done = &mut second => Some(done),
    };
    gate.resume().await;
    first.await.expect("first task").expect("first write");
    match done {
        Some(done) => done,
        None => second.await,
    }
    .expect("second task")
    .expect("second write");
}

#[tokio::test]
async fn decision_arrival_of_a_turn_beside_an_open_decision_is_seen() {
    for decision_first in [true, false] {
        let (pg, _db) = fresh_pg("decision_arrival_race").await;
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        store(&pg, &turn(owner, Speaker::Agent, 1, QUESTION))
            .await
            .expect("question");
        let (decision, yes) = (
            decision(owner, [None, None], Vec::new()),
            turn(owner, Speaker::User, 2, YES),
        );
        let (first, second) = if decision_first {
            (decision, yes)
        } else {
            (yes, decision)
        };
        both_open(&pg, owner, first, second).await;
        let proven = ("proven".to_owned(), "proven".to_owned());
        assert_eq!(
            proofs(&pg).await,
            [proven.clone(), proven],
            "decision first: {decision_first}"
        );
    }
}

/// The write of the answer has to see the question another write proves.
#[tokio::test]
async fn decision_arrival_of_question_and_answer_at_once_proves_both() {
    for question_first in [true, false] {
        let (pg, _db) = fresh_pg("decision_arrival_pair").await;
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        store(&pg, &decision(owner, [None, None], Vec::new()))
            .await
            .expect("decision");
        let (question, yes) = (
            turn(owner, Speaker::Agent, 1, QUESTION),
            turn(owner, Speaker::User, 2, YES),
        );
        let (first, second) = if question_first {
            (question, yes)
        } else {
            (yes, question)
        };
        both_open(&pg, owner, first, second).await;
        let proven = ("proven".to_owned(), "proven".to_owned());
        assert_eq!(
            proofs(&pg).await,
            [proven.clone(), proven],
            "question first: {question_first}"
        );
    }
}

/// A decision that keeps a sentence of the version before holds its row for
/// the search text, and the turn that proves the sentence writes that row. So
/// the turn waits for the conversation, never for the row while it holds the
/// conversation.
// `Causa.Decisions.a_decision_holds_its_conversations_first`.
#[tokio::test]
async fn decision_arrival_beside_a_correction_waits_for_the_conversation() {
    let (pg, _db) = fresh_pg("decision_arrival_kept").await;
    let pool = pg.pool_for_tests();
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    store(&pg, &decision(owner, [None, None], Vec::new()))
        .await
        .expect("decision");
    let kept = sqlx::query_scalar("SELECT slot FROM proxiima_core.decision_sentence")
        .fetch_all(pool)
        .await
        .expect("slots");
    // The next version stops where it holds the rows it lists.
    let mut holding = pool.begin().await.expect("transaction");
    sqlx::query("SELECT 1 FROM proxiima_core.decision_sentence FOR UPDATE")
        .execute(&mut *holding)
        .await
        .expect("lock");
    let (one, next) = (pg.clone(), decision(owner, [None, None], kept));
    let deciding = tokio::spawn(async move { store(&one, &next).await });
    wait_for_lock_waiters(pool, 1).await;
    let (two, asked) = (pg.clone(), turn(owner, Speaker::Agent, 1, QUESTION));
    let arriving = tokio::spawn(async move { store(&two, &asked).await });
    wait_for_lock_waiters(pool, 2).await;
    let on_a_conversation: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid
          WHERE NOT l.granted AND l.locktype = 'advisory' AND a.datname = current_database()",
    )
    .fetch_one(pool)
    .await
    .expect("waiters");
    assert_eq!(on_a_conversation, 1);
    holding.commit().await.expect("commit");
    deciding.await.expect("task").expect("next version");
    arriving.await.expect("task").expect("turn");
    let proven = proofs(&pg)
        .await
        .into_iter()
        .filter(|(original, row)| (original.as_str(), row.as_str()) == ("proven", "proven"));
    assert_eq!(proven.count(), 2, "the question of both versions");
}
