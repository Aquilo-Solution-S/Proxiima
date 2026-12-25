//! The sentences decisions keep from conversation turns, when the person who
//! said them deletes the turns (`Proxiima.Decisions.erasePage`).
//!
//! One statement says which sentences go, for the page that erases and for
//! the read before it, so the two cannot disagree.

use proxiima_core::verbs::own_erase::{
    EraseCause, GIVEN_WORDS_PAGE, GivenWords, GivenWordsPage, NamedConversation,
    SeriesEraseRefusal, SeriesEraseRefusalKind, SeriesEraseSelection, SeriesSelection,
    SharedDecision, TurnSelection,
};
use proxiima_core::{FactPayload as _, MemoryId, OwnerId, SeriesHandle, StorageError, UtteranceV1};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use super::{conversation_turns_before_seeds, selection};
use crate::error::map_err;
use crate::sidecars::{PgSidecarRegistryFrozen, int_to_u64};
use crate::verbs::decision_sentences::{blank, blank_words, given, write_search_text};

/// `going`: the sentences `$1` said that go with the turns `$2`
/// (`Proxiima.Decisions.goesWithPage`). A sentence whose turn no longer stands
/// in the space below the bound (`Proxiima.Decisions.a_gone_turn_counts_as_none`,
/// or a late proof whose turn stands past the bound while `noted_in` is below
/// it), or that never had one, goes with the conversation `$3` and only below
/// the id `$4`, judged by the earlier of `o.turn` and `o.noted_in`
/// (`Proxiima.Erased.earlierAgainstBound`), where the selection names them.
/// The answers of a question go with it (`Proxiima.Decisions.goesWithQuestion`).
/// Both were noted in one version, and whoever wrote a version said all it
/// introduced. Of an answer deleted before, only the row another space holds
/// names the question.
macro_rules! going {
    () => {
        "WITH RECURSIVE going AS (
             SELECT o.t, o.slot
               FROM proxiima_core.decision_sentence_original o
              WHERE o.owner_id = $1 AND o.words IS NOT NULL
                AND (o.turn = ANY($2::uuid[])
                     OR (o.conversation_id = $3::text
                         AND ($4::uuid IS NULL OR LEAST(o.turn, o.noted_in) < $4)
                         AND NOT EXISTS (
                             SELECT 1 FROM proxiima_core.memory_including_forgotten m
                              WHERE m.t = o.turn AND m.owner_id = $1
                                AND ($4::uuid IS NULL OR m.t < $4))))
             UNION
             SELECT answer.t, answer.slot
               FROM going question
               JOIN proxiima_core.decision_sentence_original answer
                 ON answer.t = question.t
               JOIN proxiima_core.decision_sentence held
                 ON held.t = answer.t AND held.slot = answer.slot
              WHERE question.slot IN (answer.answers, held.answers)
         ) "
    };
}

/// The sentences of `owner` that go with `turns` and `named`, locked, so that
/// none is given, taken back or deleted until the transaction ends.
async fn lock_going(
    tx: &mut Transaction<'_, Postgres>,
    owner: Uuid,
    turns: &[Uuid],
    named: Option<NamedConversation<'_>>,
) -> Result<Vec<Uuid>, StorageError> {
    sqlx::query_scalar(concat!(
        going!(),
        "SELECT o.slot FROM proxiima_core.decision_sentence_original o
           JOIN going ON going.t = o.t AND going.slot = o.slot
          WHERE o.words IS NOT NULL
          ORDER BY o.t, o.slot FOR UPDATE OF o"
    ))
    .bind(owner)
    .bind(turns)
    .bind(named.map(|named| named.conversation_id))
    .bind(
        named
            .and_then(|named| named.until)
            .map(MemoryId::into_inner),
    )
    .fetch_all(tx.as_mut())
    .await
    .map_err(map_err)
}

/// What the page that erases `turns` does with the sentences decisions keep
/// from them. The cause the host states decides, and an erase of a spiice's
/// series has none (`Proxiima.Decisions.erasePage`). Answers the refusal of the
/// page, if there is one.
pub(super) async fn end_with(
    tx: &mut Transaction<'_, Postgres>,
    owner: Uuid,
    turns: &[Uuid],
    selection: SeriesEraseSelection<'_>,
) -> Result<Option<SeriesEraseRefusal>, StorageError> {
    match selection {
        SeriesEraseSelection::ConversationTurns(selection, EraseCause::PersonDeleted { given }) => {
            delete(tx, owner, turns, selection.conversation(), given).await
        }
        SeriesEraseSelection::ConversationTurns(_, EraseCause::Aged)
        | SeriesEraseSelection::Own(_)
        | SeriesEraseSelection::RetiredSchema(_) => Ok(None),
    }
}

/// Take the sentences that go with this page out of the decisions of their
/// sayer, in every version, and leave the mark of a deleted sentence. Words
/// another space holds stay there, and the mark keeps their place. Answers the
/// refusal of the page when some are left and the person wanted them back;
/// nothing is written then.
// `Proxiima.Decisions.deletionOrder`, `Proxiima.Decisions.DeletionStep`,
// `Proxiima.Decisions.clearedWords`, `Proxiima.Decisions.WordsKeptIn`,
// `Proxiima.Decisions.rowAfterErase`,
// `Proxiima.Decisions.an_erase_leaves_the_given_words`,
// `Proxiima.Decisions.a_page_leaves_a_place_only_beside_given_words`,
// `Proxiima.Decisions.a_deletion_blanks_the_persons_own_row`,
// `Proxiima.Decisions.no_erase_fills_a_row`,
// `Proxiima.Decisions.what_does_not_go_stays`,
// `Proxiima.Decisions.a_repeated_erase_changes_no_sentence`.
async fn delete(
    tx: &mut Transaction<'_, Postgres>,
    owner: Uuid,
    turns: &[Uuid],
    named: Option<NamedConversation<'_>>,
    given: GivenWords,
) -> Result<Option<SeriesEraseRefusal>, StorageError> {
    // Lock order: owner exclusive fence (held by caller) -> conversation
    // advisory lock -> `decision_sentence_original` (t, slot) ->
    // `decision_sentence` (slot).
    if let Some(named) = named {
        crate::verbs::erased_conversations::lock_conversation_tx(tx, owner, named.conversation_id)
            .await?;
    } else {
        crate::verbs::erased_conversations::lock_conversations_of_turns_tx(tx, owner, turns)
            .await?;
    }
    let going = lock_going(tx, owner, turns, named).await?;
    if going.is_empty() {
        return Ok(None);
    }
    match given {
        GivenWords::Leave => {}
        GivenWords::TakeBack => {
            // A statement of its own, after the locks: it sees what a share
            // that held them has committed.
            let holding: Vec<Uuid> = sqlx::query_scalar(
                "SELECT (array_agg(s.t ORDER BY s.t DESC))[1]
                   FROM proxiima_core.decision_sentence s
                   JOIN proxiima_core.memory_including_forgotten m ON m.t = s.t
                  WHERE s.slot = ANY($1::uuid[]) AND s.owner_id <> $2 AND s.words IS NOT NULL
                  GROUP BY m.handle ORDER BY 1",
            )
            .bind(&going)
            .bind(owner)
            .fetch_all(tx.as_mut())
            .await
            .map_err(map_err)?;
            if !holding.is_empty() {
                return Ok(Some(SeriesEraseRefusal {
                    kind: SeriesEraseRefusalKind::GivenWordsRemain,
                    offending: holding.iter().map(|t| format!("t={t}")).collect(),
                }));
            }
        }
    }
    for statement in [
        "SELECT 1 FROM proxiima_core.decision_sentence
          WHERE slot = ANY($1::uuid[]) AND owner_id = $2
          ORDER BY slot FOR UPDATE",
        concat!(
            "UPDATE proxiima_core.decision_sentence SET ",
            blank!(),
            " WHERE slot = ANY($1::uuid[]) AND owner_id = $2"
        ),
        concat!(
            "UPDATE proxiima_core.decision_sentence_original o SET ",
            blank_words!(),
            ", turn = NULL, conversation_id = NULL, noted_by = NULL, noted_via = NULL, ",
            given!("still.given", "false"),
            " FROM (SELECT named.slot,
                           EXISTS (SELECT 1 FROM proxiima_core.decision_sentence s
                                    WHERE s.slot = named.slot AND s.owner_id <> $2
                                      AND s.words IS NOT NULL) AS given
                      FROM unnest($1::uuid[]) AS named (slot)) still
              WHERE o.slot = still.slot AND o.owner_id = $2"
        ),
    ] {
        sqlx::query(statement)
            .bind(&going)
            .bind(owner)
            .execute(tx.as_mut())
            .await
            .map_err(map_err)?;
    }
    write_search_text(tx, owner, &going).await?;
    Ok(None)
}

/// The turns in the space of `owner` that prove their sentences and that
/// `turns` selects. Asks about the series of those turns alone, not about every
/// turn of the space.
async fn selected_turns(
    tx: &mut Transaction<'_, Postgres>,
    sidecars: &PgSidecarRegistryFrozen,
    owner: Uuid,
    turns: &TurnSelection<'_>,
) -> Result<Vec<Uuid>, StorageError> {
    let proving: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT DISTINCT m.t, m.handle
           FROM proxiima_core.decision_sentence_original o
           JOIN proxiima_core.memory_including_forgotten m ON m.t = o.turn
          WHERE o.owner_id = $1 AND o.words IS NOT NULL",
    )
    .bind(owner)
    .fetch_all(tx.as_mut())
    .await
    .map_err(map_err)?;
    let mut series: Vec<Uuid> = proving.iter().map(|(_, handle)| *handle).collect();
    series.sort_unstable();
    series.dedup();
    let seeds = match turns.selection {
        SeriesSelection::Ids(ids) => ids.iter().map(|id| id.into_inner()).collect(),
        SeriesSelection::SidecarEquals { schema, predicates } => {
            selection::sidecar_equals_seeds(
                tx,
                sidecars,
                owner,
                schema,
                turns.sidecar_table,
                predicates,
                Some(&series),
                i64::MAX,
            )
            .await?
        }
        SeriesSelection::ConversationTurnsBefore {
            cutoff,
            kept_conversations,
        } => {
            conversation_turns_before_seeds(
                tx,
                owner,
                *cutoff,
                kept_conversations,
                Some(&series),
                i64::MAX,
            )
            .await?
        }
        SeriesSelection::ConversationTurnsUntil {
            conversation_id,
            erasure,
        } => {
            crate::verbs::erased_conversations::conversation_turns_until_seeds(
                tx,
                owner,
                conversation_id.trim(),
                erasure.until.into_inner(),
                Some(&series),
                i64::MAX,
            )
            .await?
        }
        SeriesSelection::AdmittedBefore { .. }
        | SeriesSelection::DeclaredBefore { .. }
        | SeriesSelection::OccurredBefore { .. } => {
            return Err(StorageError::ConstraintViolation(format!(
                "the selection names no {}",
                UtteranceV1::SCHEMA_ID
            )));
        }
    };
    let selected: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT handle FROM proxiima_core.memory_including_forgotten
          WHERE t = ANY($1::uuid[]) AND owner_id = $2",
    )
    .bind(seeds)
    .bind(owner)
    .fetch_all(tx.as_mut())
    .await
    .map_err(map_err)?;
    Ok(proving
        .into_iter()
        .filter(|(_, handle)| selected.contains(handle))
        .map(|(t, _)| t)
        .collect())
}

/// The decisions other spaces hold with sentences of `owner` that go with
/// `turns` (`Proxiima.Decisions.namedBeforehand`). Names the newest version the
/// person wrote such a sentence into, so a person who left the space learns
/// nothing somebody else decided there since.
pub(crate) async fn given_words(
    tx: &mut Transaction<'_, Postgres>,
    sidecars: &PgSidecarRegistryFrozen,
    owner: OwnerId,
    turns: &TurnSelection<'_>,
    after: Option<SeriesHandle>,
) -> Result<GivenWordsPage, StorageError> {
    let owner = owner.into_inner();
    let selected = selected_turns(tx, sidecars, owner, turns).await?;
    let named = turns.selection.conversation();
    let rows: Vec<(Uuid, Uuid, String, Uuid, i64)> = sqlx::query_as(concat!(
        going!(),
        ", shared AS (
             SELECT m.handle, m.owner_id, (array_agg(s.t ORDER BY s.t DESC))[1] AS t,
                    count(*) AS sentences
               FROM going
               JOIN proxiima_core.decision_sentence s ON s.t = going.t AND s.slot = going.slot
               JOIN proxiima_core.memory_including_forgotten m ON m.t = s.t
              WHERE s.owner_id <> $1 AND s.words IS NOT NULL
                AND ($5::uuid IS NULL OR m.handle > $5)
              GROUP BY m.handle, m.owner_id
              ORDER BY m.handle LIMIT $6
         )
         SELECT shared.handle, shared.t, d.statement, shared.owner_id, shared.sentences
           FROM shared JOIN proxiima_core.decision_statement d ON d.t = shared.t
          ORDER BY shared.handle"
    ))
    .bind(owner)
    .bind(selected)
    .bind(named.map(|named| named.conversation_id))
    .bind(
        named
            .and_then(|named| named.until)
            .map(MemoryId::into_inner),
    )
    .bind(after.map(SeriesHandle::into_inner))
    .bind(i64::try_from(GIVEN_WORDS_PAGE + 1).unwrap_or(i64::MAX))
    .fetch_all(tx.as_mut())
    .await
    .map_err(map_err)?;
    let more = rows.len() > GIVEN_WORDS_PAGE;
    let decisions = rows
        .into_iter()
        .take(GIVEN_WORDS_PAGE)
        .map(|(series, t, statement, held_by, sentences)| {
            Ok(SharedDecision {
                series: SeriesHandle::new(series),
                handle: MemoryId::new(t),
                statement,
                held_by: OwnerId::new(held_by),
                sentences: int_to_u64(sentences, "given sentences")?,
            })
        })
        .collect::<Result<Vec<_>, StorageError>>()?;
    Ok(GivenWordsPage {
        next: decisions.last().filter(|_| more).map(|last| last.series),
        decisions,
    })
}

/// The first `limit` sentences [`given_words`] counts, decision by decision.
pub(crate) async fn given_sentences(
    tx: &mut Transaction<'_, Postgres>,
    sidecars: &PgSidecarRegistryFrozen,
    owner: OwnerId,
    turns: &TurnSelection<'_>,
    limit: usize,
) -> Result<Vec<Uuid>, StorageError> {
    let owner = owner.into_inner();
    let selected = selected_turns(tx, sidecars, owner, turns).await?;
    let named = turns.selection.conversation();
    sqlx::query_scalar(concat!(
        going!(),
        "SELECT s.slot
           FROM going
           JOIN proxiima_core.decision_sentence s ON s.t = going.t AND s.slot = going.slot
          WHERE s.owner_id <> $1 AND s.words IS NOT NULL
          ORDER BY s.t, s.slot LIMIT $5"
    ))
    .bind(owner)
    .bind(selected)
    .bind(named.map(|named| named.conversation_id))
    .bind(
        named
            .and_then(|named| named.until)
            .map(MemoryId::into_inner),
    )
    .bind(i64::try_from(limit).unwrap_or(i64::MAX))
    .fetch_all(tx.as_mut())
    .await
    .map_err(map_err)
}

#[cfg(test)]
mod tests {
    use proxiima_core::storage_ports::{
        FactIngestPort as _, MemoryAuthoringPort as _, OwnerInversePort as _, OwnerWritePermit,
    };
    use proxiima_core::verbs::fact_ingest::{AuthorizedFactWrite, FactWriteCommand};
    use proxiima_core::verbs::query::SidecarAtom;
    use proxiima_core::{
        ConversationTool, DecisionBasis, DecisionV1, MemoryKind, NewSentence, SchemaId, Sentence,
        SentencePlace, SentenceProof, SentenceSpeaker, SidecarPayload, UserId, WriteSpaces,
    };

    use super::*;
    use crate::PgStorage;
    use crate::test_fixtures::{create_user, fresh_pg};

    const CONVERSATION: &str = "codex/7f3a";

    fn vectors(name: &str) -> Vec<serde_json::Value> {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../../core/tests/ledger_vectors.json"))
                .expect("ledger vectors are valid JSON");
        vectors[format!("Proxiima.Decisions.{name}")]
            .as_array()
            .unwrap_or_else(|| panic!("no vectors of {name}"))
            .clone()
    }

    /// A decision of a new person with a question and its answer.
    async fn decide(pg: &PgStorage) -> (Uuid, Uuid, [Uuid; 2]) {
        let user = UserId::new(Uuid::now_v7());
        create_user(pg.pool_for_tests(), user)
            .await
            .expect("a person");
        let (decision, slots) = decide_as(pg, user.into_inner()).await;
        (user.into_inner(), decision, slots)
    }

    async fn decide_as(pg: &PgStorage, person: Uuid) -> (Uuid, [Uuid; 2]) {
        let slots = [Uuid::new_v4(), Uuid::new_v4()];
        let sentence = |at: usize, words: &str, answers| NewSentence {
            slot: slots[at],
            place: SentencePlace::new(time::OffsetDateTime::UNIX_EPOCH, None, at),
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
            conversation_id: Some(CONVERSATION.into()),
        };
        let payload = DecisionV1 {
            // A repeated statement would be the same write again.
            statement: format!("Open until 17:00 ({})", slots[0]),
            basis: DecisionBasis {
                corrects: None,
                kept: Vec::new(),
                new: vec![
                    sentence(0, "Until 17:00?", None),
                    sentence(1, "Yes.", Some(slots[0])),
                ],
            },
        };
        let write = AuthorizedFactWrite::new_for_tests(
            OwnerWritePermit::new_for_tests(OwnerId::new(person), MemoryKind::Fact),
            FactWriteCommand::from_payload("core/decide", &payload)
                .with_lexical_language(Some("english".into())),
            DecisionV1::sidecar_table().map(str::to_owned),
            Vec::new(),
        )
        .with_sidecar_payloads_for_tests(vec![SidecarPayload::fact(payload)]);
        let decision = pg
            .ingest_authorized_fact(&write, &WriteSpaces::declined())
            .await
            .expect("the decision is stored")
            .memory_id;
        (decision.into_inner(), slots)
    }

    async fn set_turn(pg: &PgStorage, slot: Uuid, turn: Option<Uuid>) {
        sqlx::query(
            "UPDATE proxiima_core.decision_sentence_original SET turn = $1 WHERE slot = $2",
        )
        .bind(turn)
        .bind(slot)
        .execute(pg.pool_for_tests())
        .await
        .expect("the sentence's turn");
    }

    async fn going(
        pg: &PgStorage,
        person: Uuid,
        turns: &[Uuid],
        named: Option<NamedConversation<'_>>,
    ) -> Vec<Uuid> {
        let mut tx = pg.pool_for_tests().begin().await.expect("a transaction");
        let mut going = lock_going(&mut tx, person, turns, named)
            .await
            .expect("the sentences that go");
        going.sort_unstable();
        going
    }

    /// Replays `Proxiima.Decisions.goesWithPage` for every place of
    /// `Proxiima.Decisions.SentenceTurn`. A forgotten turn still stands, and
    /// one that was moved to another space is gone. `until` is compared with the
    /// id of the turn, or of the version a noted sentence was first noted in.
    #[tokio::test]
    async fn erase_cause_the_sentences_of_a_page_match_ledger_vectors() {
        let (pg, _database) = fresh_pg("erase_cause_page").await;
        let next = |id: Uuid| Uuid::from_u128(id.as_u128() + 1);
        let before = |id: Uuid| Uuid::from_u128(id.as_u128() - 1);
        let rows = vectors("goesWithPage");
        assert_eq!(rows.len(), 16);
        for row in rows {
            let user = UserId::new(Uuid::now_v7());
            create_user(pg.pool_for_tests(), user)
                .await
                .expect("a person");
            let person = user.into_inner();
            // Create the forgotten turn before the decision so `forgotten < decision`
            // (a turn standing below the bound, rather than a late proof past it).
            let forgotten = if row["in"][0].as_str() == Some("stands") {
                let (forgotten, _) = decide_as(&pg, person).await;
                let permit =
                    OwnerWritePermit::new_for_tests(OwnerId::new(person), MemoryKind::Fact);
                pg.forget_memory(&permit, MemoryId::new(forgotten))
                    .await
                    .expect("a forgotten turn");
                Some(forgotten)
            } else {
                None
            };
            let (decision, [slot, _]) = decide_as(&pg, person).await;
            // A memory of the space takes the turn's part.
            let (turns, page) = match row["in"][0].as_str() {
                Some("onThisPage") => (vec![Some(decision)], vec![decision]),
                Some("stands") => (vec![Some(decision), forgotten], Vec::new()),
                Some("gone") => {
                    let (_, elsewhere, _) = decide(&pg).await;
                    (vec![Some(before(decision)), Some(elsewhere)], Vec::new())
                }
                Some("noTurn") => (vec![None], Vec::new()),
                other => panic!("unknown turn {other:?}"),
            };
            for turn in turns {
                set_turn(&pg, slot, turn).await;
                let id = turn.map_or(decision, |turn| turn.min(decision));
                let named = |until: Option<Uuid>| {
                    Some(NamedConversation {
                        conversation_id: CONVERSATION,
                        until: until.map(MemoryId::new),
                    })
                };
                let selections = match row["in"][1].as_str() {
                    Some("notNamed") => vec![
                        None,
                        Some(NamedConversation {
                            conversation_id: "codex/other",
                            until: None,
                        }),
                    ],
                    Some("whole") => vec![named(None)],
                    Some("belowBound") => vec![named(Some(next(id)))],
                    Some("fromBoundOn") => vec![named(Some(id)), named(Some(before(id)))],
                    other => panic!("unknown selection {other:?}"),
                };
                for named in selections {
                    let goes = going(&pg, person, &page, named).await.contains(&slot);
                    assert_eq!(row["out"], goes, "{row} {turn:?} {named:?}");
                }
            }
        }
    }

    /// Replays `Proxiima.Decisions.goesWithQuestion`
    /// (`Proxiima.Decisions.a_cleared_question_clears_its_answers`,
    /// `Proxiima.Decisions.an_answer_alone_follows_its_own_turn`).
    #[tokio::test]
    async fn erase_cause_an_answer_goes_with_its_question_as_in_the_ledger() {
        let (pg, _database) = fresh_pg("erase_cause_question").await;
        let rows = vectors("goesWithQuestion");
        assert_eq!(rows.len(), 4);
        for row in rows {
            let (person, _, [question, answer]) = decide(&pg).await;
            let turns = [Uuid::now_v7(), Uuid::now_v7()];
            set_turn(&pg, question, Some(turns[0])).await;
            set_turn(&pg, answer, Some(turns[1])).await;
            let page: Vec<Uuid> = turns
                .into_iter()
                .enumerate()
                .filter(|(at, _)| row["in"][at] == true)
                .map(|(_, turn)| turn)
                .collect();
            let going = going(&pg, person, &page, None).await;
            assert_eq!(row["out"], going.contains(&answer), "{row}");
            assert_eq!(row["in"][0], going.contains(&question), "{row}");
        }
    }

    /// A stranger's sentence stays, whatever turn or conversation is named, and
    /// a take back starts from no sentence that only its person has.
    #[tokio::test]
    async fn erase_cause_reaches_the_sentences_of_one_person_alone() {
        let (pg, _database) = fresh_pg("erase_cause_person").await;
        let (_, theirs, [slot, _]) = decide(&pg).await;
        let (me, _, _) = decide(&pg).await;
        set_turn(&pg, slot, Some(theirs)).await;
        let named = Some(NamedConversation {
            conversation_id: CONVERSATION,
            until: None,
        });
        let going = going(&pg, me, &[theirs], named).await;
        assert_eq!(going.len(), 2);
        assert!(!going.contains(&slot));

        let selection = SeriesSelection::SidecarEquals {
            schema: SchemaId::new(UtteranceV1::SCHEMA_ID.into()),
            predicates: vec![(
                "conversation_id".into(),
                SidecarAtom::Text(CONVERSATION.into()),
            )],
        };
        let conversation = TurnSelection {
            selection: &selection,
            sidecar_table: UtteranceV1::sidecar_table(),
        };
        let given = pg
            .given_sentences(OwnerId::new(me), &conversation, GIVEN_WORDS_PAGE)
            .await
            .expect("the given sentences");
        assert_eq!(given, Vec::<Uuid>::new());
    }

    /// Replays `Proxiima.Erased.earlierAgainstBound` against the real `going!`
    /// SQL (`Proxiima.Erased.BoundSide`, `Proxiima.Erased.TurnAgainstBound`,
    /// `Proxiima.Erased.late_proof_moves_no_sentence`,
    /// `Proxiima.Erased.no_sentence_outlives_its_erased_turn`,
    /// `Proxiima.Erased.a_sentence_from_the_bound_on_stays`).
    #[tokio::test]
    async fn erased_earlier_against_bound_matches_ledger_vectors() {
        let (pg, _database) = fresh_pg("erased_earlier_against_bound").await;
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../../core/tests/ledger_vectors.json"))
                .expect("ledger vectors are valid JSON");
        let rows = vectors["Proxiima.Erased.earlierAgainstBound"]
            .as_array()
            .expect("earlierAgainstBound vectors");
        assert_eq!(rows.len(), 6);
        for row in rows {
            let user = UserId::new(Uuid::now_v7());
            let person = user.into_inner();
            create_user(pg.pool_for_tests(), user)
                .await
                .expect("a person");
            let (early_turn, _) = decide_as(&pg, person).await;
            let (early_decision, [early_slot, _]) = decide_as(&pg, person).await;
            let (bound, _) = decide_as(&pg, person).await;
            let (late_decision, [late_slot, _]) = decide_as(&pg, person).await;
            let (late_turn, _) = decide_as(&pg, person).await;
            assert!(early_turn < early_decision && early_decision < bound);
            assert!(bound < late_decision && late_decision < late_turn);

            let slot = match row["in"][1].as_str() {
                Some("belowBound") => early_slot,
                Some("fromBoundOn") => late_slot,
                other => panic!("unknown notedIn {other:?}"),
            };
            let (turn, page) = match row["in"][0].as_str() {
                Some("noTurn") => (None, Vec::new()),
                Some("belowBound") => (Some(early_turn), vec![early_turn]),
                Some("fromBoundOn") => (Some(late_turn), Vec::new()),
                other => panic!("unknown turn {other:?}"),
            };
            set_turn(&pg, slot, turn).await;
            let named = Some(NamedConversation {
                conversation_id: CONVERSATION,
                until: Some(MemoryId::new(bound)),
            });
            let goes = going(&pg, person, &page, named).await.contains(&slot);
            let side = if goes { "belowBound" } else { "fromBoundOn" };
            assert_eq!(row["out"], side, "{row}");
        }
    }
}
