//! The rows a decision's sentences are kept in (`Proxiima.Decisions`): the
//! one that follows the decision is blanked here, and the search text of every
//! decision that lists it follows.

use proxiima_core::{MemoryId, OwnerId, StorageError, StorageRule};
use sqlx::{PgConnection, Postgres, Transaction};
use uuid::Uuid;

use crate::PgPlatformScope;
use crate::error::{map_err, with_bounded_retry};

/// The words of a sentence and all that is known of them, blanked, as the
/// assignments of an `UPDATE`. Where it stands is left to say.
macro_rules! blank_words {
    () => {
        "words = NULL, speaker = NULL, proof = NULL, said_at = NULL, tool = NULL, \
         answers = NULL, recorded_apart = NULL"
    };
}

/// `Proxiima.Decisions.Sentence.blank` for the row that follows the decision,
/// as the assignments of an `UPDATE`.
macro_rules! blank {
    () => {
        concat!(
            $crate::verbs::decision_sentences::blank_words!(),
            ", \"position\" = NULL"
        )
    };
}

/// Whether the holder of the decision has the words of the original `o` from
/// now on, as the assignments of an `UPDATE`. The place goes with the last
/// words: it stays while the person holds them, which `$held` says, or while
/// they are given. Nothing else writes `given`, so no caller has to remember it
/// (`Proxiima.Decisions.keepsPlace`,
/// `Proxiima.Decisions.a_sentence_nobody_has_leaves_no_place`,
/// `Proxiima.Decisions.a_held_sentence_keeps_its_place`).
macro_rules! given {
    ($given:literal, $held:literal) => {
        concat!(
            "given = ",
            $given,
            ", place = CASE WHEN ",
            $held,
            " OR ",
            $given,
            " THEN o.place END"
        )
    };
}

/// The words of the filled sentences among `$slots` in the space `$owner`,
/// for text search alone (`Proxiima.Decisions.foundByWords`). They stand by the
/// places of their originals, since the numbers start again in each version.
macro_rules! given_text {
    ($slots:literal, $owner:literal) => {
        concat!(
            "(SELECT string_agg(s.words, E'\\n' ORDER BY o.place, s.\"position\", s.slot)
                FROM proxiima_core.decision_sentence s
                LEFT JOIN proxiima_core.decision_sentence_original o
                  ON o.t = s.t AND o.slot = s.slot
               WHERE s.slot = ANY(",
            $slots,
            ") AND s.owner_id = ",
            $owner,
            ")"
        )
    };
}
pub(crate) use {blank, blank_words, given, given_text};

/// The named sentences `$1` of the sayer `$2` with the answers of every
/// question among them, as the start of a statement. A question and its
/// answers belong to one version. Of an answer the sayer deleted, only the row
/// that follows the decision still names the question.
/// `Proxiima.Decisions.a_question_taken_back_takes_its_answers`.
macro_rules! with_taken {
    () => {
        "WITH RECURSIVE taken AS (
             SELECT o.t, o.slot FROM proxiima_core.decision_sentence_original o
              WHERE o.slot = ANY($1::uuid[]) AND o.owner_id = $2
             UNION
             SELECT a.t, a.slot FROM proxiima_core.decision_sentence_original a
               JOIN proxiima_core.decision_sentence s ON s.t = a.t AND s.slot = a.slot
               JOIN taken question
                 ON a.t = question.t AND question.slot IN (a.answers, s.answers)
              WHERE a.owner_id = $2
         ) "
    };
}

/// Hold the originals of the sentences that `versions` introduced until the
/// transaction ends. Whoever writes the row that follows a decision holds the
/// original first, so a move, a giving, a take back and a deletion of one
/// sentence wait for each other and never cross.
pub(crate) async fn hold_originals(
    tx: &mut Transaction<'_, Postgres>,
    versions: &[Uuid],
) -> Result<(), StorageError> {
    sqlx::query(
        "SELECT 1 FROM proxiima_core.decision_sentence_original
          WHERE t = ANY($1::uuid[]) ORDER BY t, slot FOR UPDATE",
    )
    .bind(versions)
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    Ok(())
}

/// Blank the sentences of every decision that leaves a personal space, in the
/// transaction that moves it: `Proxiima.Decisions.afterMove`,
/// `Proxiima.Decisions.a_move_out_of_a_personal_space_gives_nothing`,
/// `Proxiima.OwnerAuthority.transferOrder`. The
/// originals stay with their sayers. A group's own words go along unchanged
/// (`Proxiima.Decisions.leaving_a_group_changes_no_sentence`), except into the
/// space of a sayer who deleted some of them: those are blanked
/// (`Proxiima.Decisions.afterArrival`, `Proxiima.Decisions.Arrival`,
/// `Proxiima.Decisions.a_deleted_sentence_never_comes_back`,
/// `Proxiima.Decisions.an_arrival_takes_nothing_else`). The rows of the
/// sentences are in `to` already, and both spaces are held exclusively.
pub(crate) async fn withhold_moved(
    tx: &mut Transaction<'_, Postgres>,
    from: Uuid,
    to: Uuid,
    versions: &[Uuid],
) -> Result<(), StorageError> {
    let from_a_person: bool = sqlx::query_scalar(
        "SELECT kind = 'personal' FROM proxiima_core.owners WHERE owner_id = $1",
    )
    .bind(from)
    .fetch_one(&mut **tx)
    .await
    .map_err(map_err)?;
    if from_a_person {
        for statement in [
            concat!(
                "UPDATE proxiima_core.decision_sentence SET ",
                blank!(),
                " WHERE t = ANY($1::uuid[])"
            ),
            concat!(
                "UPDATE proxiima_core.decision_sentence_original o SET ",
                given!("false", "o.words IS NOT NULL"),
                " WHERE o.t = ANY($1::uuid[]) AND o.given"
            ),
            "UPDATE proxiima_core.decision_v1 SET corrects = NULL
              WHERE t = ANY($1::uuid[]) AND corrects IS NOT NULL",
        ] {
            sqlx::query(statement)
                .bind(versions)
                .execute(&mut **tx)
                .await
                .map_err(map_err)?;
        }
    }
    sqlx::query(concat!(
        "WITH deleted AS (
             UPDATE proxiima_core.decision_sentence_original o SET ",
        given!("false", "o.words IS NOT NULL"),
        " WHERE o.t = ANY($1::uuid[]) AND o.owner_id = $2 AND o.words IS NULL
             RETURNING o.t, o.slot
         )
         UPDATE proxiima_core.decision_sentence s SET ",
        blank!(),
        " FROM deleted WHERE s.t = deleted.t AND s.slot = deleted.slot"
    ))
    .bind(versions)
    .bind(to)
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    let listed: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT unnest(sentences) FROM proxiima_core.decision_statement
          WHERE t = ANY($1::uuid[])",
    )
    .bind(versions)
    .fetch_all(&mut **tx)
    .await
    .map_err(map_err)?;
    for space in [from, to] {
        write_search_text(tx, space, &listed).await?;
    }
    Ok(())
}

/// Make the search text of every decision in `space` that lists one of
/// `sentences`, forgotten versions included, from the rows as they stand. A
/// correction lists the sentences of the decision it corrects under a handle of
/// its own, so whoever changed a row names the sentence and never a decision
/// (`Proxiima.Decisions.textFollows`, `Proxiima.Decisions.Listing`,
/// `Proxiima.Decisions.every_decision_that_lists_it_follows`,
/// `Causa.Decisions.no_search_text_keeps_a_blanked_sentence`).
///
/// Call it after the rows are changed: a decision written beside holds them
/// ([`hold_listed`]), so by then it has committed and is found.
pub(crate) async fn write_search_text(
    connection: &mut PgConnection,
    space: Uuid,
    sentences: &[Uuid],
) -> Result<(), StorageError> {
    if sentences.is_empty() {
        return Ok(());
    }
    // Two texts of one decision are made one after the other, each from rows
    // read once it holds the decision.
    let versions: Vec<Uuid> = sqlx::query_scalar(
        "SELECT d.t FROM proxiima_core.decision_v1 d
           JOIN proxiima_core.decision_statement listing ON listing.t = d.t
           JOIN proxiima_core.memory_including_forgotten m ON m.t = d.t
          WHERE m.owner_id = $1 AND listing.sentences && $2::uuid[]
          ORDER BY d.t FOR UPDATE OF d",
    )
    .bind(space)
    .bind(sentences)
    .fetch_all(&mut *connection)
    .await
    .map_err(map_err)?;
    for statement in [
        concat!(
            "UPDATE proxiima_core.decision_v1 d SET given_text = ",
            given_text!("listing.sentences", "m.owner_id"),
            " FROM proxiima_core.decision_statement listing
              JOIN proxiima_core.memory_including_forgotten m ON m.t = listing.t
              WHERE listing.t = d.t AND d.t = ANY($1::uuid[])"
        ),
        "UPDATE proxiima_core.projection p
            SET search_tsv = proxiima_core.lexical_tsv(p.lexical_language,
                    proxiima_core.lexical_join(VARIADIC ARRAY[NULLIF(d.statement, ''),
                                                              NULLIF(d.given_text, '')]))
           FROM proxiima_core.decision_v1 d
          WHERE d.t = ANY($1::uuid[]) AND p.memory_id = d.t",
    ] {
        sqlx::query(statement)
            .bind(&versions)
            .execute(&mut *connection)
            .await
            .map_err(map_err)?;
    }
    Ok(())
}

/// Hold the rows that the stored version `decision` is about to copy words
/// from into its search text, those of `sentences` in its own space, until the
/// transaction ends. Whoever blanks or erases one of them waits, and then finds
/// the decision ([`write_search_text`]).
///
/// A private correction also lists sentences whose rows its group holds. Their
/// words never enter its search text (`given_text!` reads its own space alone),
/// so it holds none of them and waits for nobody in the group. None of them
/// comes into its space meanwhile: a move holds the fence of both spaces
/// exclusively and writes `memory`. A write, a restore and an import hold the
/// fence of its space, and a schema evolution locks that table.
pub(crate) async fn hold_listed(
    tx: &mut Transaction<'_, Postgres>,
    decision: MemoryId,
    sentences: &[Uuid],
) -> Result<(), StorageError> {
    sqlx::query(
        "SELECT 1 FROM proxiima_core.decision_sentence
          WHERE slot = ANY($1::uuid[])
            AND owner_id = (SELECT m.owner_id FROM proxiima_core.memory_including_forgotten m
                             WHERE m.t = $2)
          ORDER BY slot FOR SHARE",
    )
    .bind(sentences)
    .bind(decision.into_inner())
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    Ok(())
}

/// [`hold_listed`] for all that the stored version `decision` lists, before its
/// search row is made from its search text.
pub(crate) async fn hold_listed_by(
    tx: &mut Transaction<'_, Postgres>,
    decision: MemoryId,
) -> Result<(), StorageError> {
    let listed: Vec<Uuid> = sqlx::query_scalar(
        "SELECT unnest(sentences) FROM proxiima_core.decision_statement WHERE t = $1",
    )
    .bind(decision.into_inner())
    .fetch_all(&mut **tx)
    .await
    .map_err(map_err)?;
    hold_listed(tx, decision, &listed).await
}

/// The sentences that the version `t` introduced, for an erase that takes their
/// rows and leaves other decisions that list them.
pub(crate) async fn introduced_by(
    connection: &mut PgConnection,
    t: Uuid,
) -> Result<Vec<Uuid>, StorageError> {
    sqlx::query_scalar("SELECT slot FROM proxiima_core.decision_sentence WHERE t = $1")
        .bind(t)
        .fetch_all(connection)
        .await
        .map_err(map_err)
}

/// One decision, held so that no version of it is written, moved or erased
/// until the transaction ends.
#[derive(PartialEq, Eq)]
struct HeldDecision {
    handle: Uuid,
    holder: Uuid,
}

/// Take back `sentences` that `sayer` said: their words leave every version
/// of every decision that lists them, forgotten versions included, and the
/// search text. The originals stay with the sayer. The answers of a question
/// go with it (`Proxiima.Decisions.afterTakeBack`). Answers every sentence
/// this call cleared.
///
/// It asks for no role and refuses no sentence: one that was never given,
/// that somebody else said or whose decision is gone is passed over
/// (`Proxiima.Decisions.takeBack`,
/// `Proxiima.Decisions.the_sayers_take_back_is_never_refused`,
/// `Proxiima.Decisions.only_the_sayer_takes_back`).
///
/// Each decision is cleared in a transaction of its own, whole or not at all,
/// so a long list holds the locks of one decision at a time. Safe to repeat:
/// after a failure or a lost reply the same list clears what is left
/// (`Proxiima.Decisions.a_take_back_with_nothing_left_answers_done`).
///
/// # Errors
///
/// Database errors, and [`StorageError::Internal`] when a given sentence is
/// found again and again and cannot be cleared. What was cleared before one stays cleared.
pub(crate) async fn take_back(
    platform: &PgPlatformScope,
    sayer: OwnerId,
    sentences: &[Uuid],
) -> Result<Vec<Uuid>, StorageError> {
    let mut cleared = Vec::new();
    // The decision the last look found and could clear nothing of.
    let mut stuck = None;
    loop {
        let page = with_bounded_retry(move || async move {
            let mut tx = platform.begin().await?;
            let Some(decision) = next_given(&mut tx, sayer, sentences).await? else {
                return Ok(None);
            };
            match hold(&mut tx, &decision).await {
                // Its holder was erased meanwhile, and the decision with it.
                Err(StorageError::Refused {
                    rule: StorageRule::OwnerRemoved,
                    ..
                }) => return Ok(Some((decision, Vec::new()))),
                held => held?,
            }
            let page = clear(&mut tx, sayer, sentences, &decision).await?;
            // No cap is asked: a take back adds nothing.
            tx.commit().await.map_err(map_err)?;
            Ok(Some((decision, page)))
        })
        .await?;
        let Some((decision, page)) = page else {
            return Ok(cleared);
        };
        if page.is_empty() {
            // It moved, or another call cleared it, before it was held. A
            // look after that finds something else or nothing.
            if stuck.as_ref() == Some(&decision) {
                return Err(StorageError::Internal(format!(
                    "decision {} keeps a sentence that was taken back",
                    decision.handle
                )));
            }
            stuck = Some(decision);
        }
        cleared.extend(page);
    }
}

/// The first decision by its handle that has one of `sentences` or an answer
/// to one.
async fn next_given(
    tx: &mut Transaction<'_, Postgres>,
    sayer: OwnerId,
    sentences: &[Uuid],
) -> Result<Option<HeldDecision>, StorageError> {
    let found: Option<(Uuid, Uuid)> = sqlx::query_as(concat!(
        with_taken!(),
        "SELECT m.handle, m.owner_id
           FROM taken
           JOIN proxiima_core.decision_sentence_original o ON o.t = taken.t AND o.slot = taken.slot
           JOIN proxiima_core.memory_including_forgotten m ON m.t = taken.t
          WHERE o.given
          ORDER BY m.handle LIMIT 1"
    ))
    .bind(sentences)
    .bind(sayer.into_inner())
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_err)?;
    Ok(found.map(|(handle, holder)| HeldDecision { handle, holder }))
}

/// The locks of an append, in its order: the holder's fence, then the series.
async fn hold(
    tx: &mut Transaction<'_, Postgres>,
    decision: &HeldDecision,
) -> Result<(), StorageError> {
    let holder = OwnerId::new(decision.holder);
    crate::access::fences::lock_owner_fence_shared_tx(tx, &holder).await?;
    super::forget::lock_memory_handles_tx(tx, &[decision.handle]).await
}

/// Clear the named sentences of one held decision and the answers of the
/// named questions. Clears nothing when the decision moved to another holder
/// before it was held; the caller then finds it there.
async fn clear(
    tx: &mut Transaction<'_, Postgres>,
    sayer: OwnerId,
    sentences: &[Uuid],
    decision: &HeldDecision,
) -> Result<Vec<Uuid>, StorageError> {
    let versions: Vec<Uuid> = sqlx::query_scalar(
        "SELECT t FROM proxiima_core.memory_including_forgotten
          WHERE handle = $1 AND owner_id = $2",
    )
    .bind(decision.handle)
    .bind(decision.holder)
    .fetch_all(&mut **tx)
    .await
    .map_err(map_err)?;
    hold_originals(tx, &versions).await?;
    let cleared: Vec<Uuid> = sqlx::query_scalar(concat!(
        with_taken!(),
        "UPDATE proxiima_core.decision_sentence_original o SET ",
        given!("false", "o.words IS NOT NULL"),
        " FROM taken
          WHERE o.t = taken.t AND o.slot = taken.slot AND o.given AND o.t = ANY($3::uuid[])
         RETURNING o.slot"
    ))
    .bind(sentences)
    .bind(sayer.into_inner())
    .bind(&versions)
    .fetch_all(&mut **tx)
    .await
    .map_err(map_err)?;
    if cleared.is_empty() {
        return Ok(cleared);
    }
    // One row holds the words for every version that lists the sentence. In
    // the sayer's own space, where an admin can move a group's decision, the
    // words are theirs.
    sqlx::query(concat!(
        "UPDATE proxiima_core.decision_sentence SET ",
        blank!(),
        " WHERE slot = ANY($1::uuid[]) AND owner_id <> $2"
    ))
    .bind(&cleared)
    .bind(sayer.into_inner())
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    write_search_text(tx, decision.holder, &cleared).await?;
    Ok(cleared)
}
