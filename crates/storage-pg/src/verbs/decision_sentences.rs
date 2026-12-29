//! The rows a decision's sentences are kept in (`Proxiima.Decisions`): the
//! one that follows the decision is blanked here, and the search text of every
//! decision that lists it follows.

use std::collections::{BTreeSet, HashMap};

use proxiima_core::verbs::decision::{
    CorrectionJoin, GiveOutcome, GiveRefused, Given, GivenChange, Original, SentenceRow,
    ShareFacts, ShareOutcome, may_give,
};
use proxiima_core::{DecisionV1, FactPayload, MemoryId, OwnerId, StorageError, StorageRule};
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
/// places of their originals, since the numbers of a private decision start
/// again in each version.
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

/// The sentences `$which` (`$1`) with their places, as the start of a statement
/// that ends in [`by_place!`]. The original has the place, from the write of
/// the sentence on (`Proxiima.Decisions.placedBy`), and nothing changes it
/// while anybody has the words (`Proxiima.Decisions.keepsPlace`,
/// `Causa.Decisions.no_act_changes_a_place`).
///
/// Only the erase of its sayer takes the original and leaves the words. Such a
/// sentence stands directly behind the given one it was numbered behind
/// (`Causa.Decisions.a_row_without_a_place_keeps_its_order`). [`number`] counts
/// the given rows of one space together, so their numbers can be compared. The
/// versions `$2` were counted in the space they came from, apart from the
/// others. So the given sentences of one space keep their order for everybody.
/// Beside one that another space holds, or one that the reader withholds from
/// the space, such a sentence may stand on another side than it did.
macro_rules! with_places {
    ($which:literal) => {
        concat!(
            "WITH known AS (
                 SELECT s.t, s.slot, s.owner_id, s.words IS NOT NULL AS given,
                        s.\"position\" AS number, o.place, o.given AS counted,
                        s.t = ANY($2::uuid[]) AS arrived
                   FROM proxiima_core.decision_sentence s
                   LEFT JOIN proxiima_core.decision_sentence_original o
                     ON o.t = s.t AND o.slot = s.slot
                  WHERE ",
            $which,
            "), placed AS (
                 SELECT t, slot, given, place, slot AS behind, 0 AS number
                   FROM known WHERE place IS NOT NULL
                 UNION ALL
                 SELECT k.t, k.slot, k.given, front.place, front.slot, k.number
                   FROM known k
                   LEFT JOIN LATERAL (
                        SELECT f.place, f.slot FROM known f
                         WHERE f.counted AND f.number BETWEEN 1 AND k.number
                           AND f.owner_id = k.owner_id AND f.arrived = k.arrived
                         ORDER BY f.number DESC LIMIT 1) front ON true
                  WHERE k.place IS NULL
             ) "
        )
    };
}

/// The order said, of the rows of [`with_places!`]. Two sentences with one
/// place stand by their slots.
macro_rules! by_place {
    () => {
        "ORDER BY place NULLS FIRST, behind NULLS FIRST, number, slot"
    };
}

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
/// sentences are in `to` already, and both spaces are held exclusively, so
/// nobody adds a version meanwhile. Every decision that shares a sentence with
/// one that moved is settled again, where it left and where it arrives: it is
/// found by the words its space has now
/// (`Proxiima.Decisions.a_found_word_is_a_shown_word`).
pub(crate) async fn withhold_moved(
    tx: &mut Transaction<'_, Postgres>,
    from: Uuid,
    to: Uuid,
    versions: &[Uuid],
) -> Result<(), StorageError> {
    let Some(listed) = listed_by(tx, versions).await? else {
        return Ok(());
    };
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
    for space in [from, to] {
        let series = beside(tx, space, versions).await?;
        let settled = versions_of(tx, &series, space).await?;
        hold_originals(tx, &settled).await?;
        settle(tx, space, &settled, versions, &listed).await?;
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
    let listed = listed_by(tx, &[decision.into_inner()]).await?;
    hold_listed(tx, decision, &listed.unwrap_or_default()).await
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

/// Number the given sentences that `versions` introduced, in the order said. A
/// number counts the given ones alone, so it tells nobody where a withheld one
/// stands (`Causa.Decisions.a_withheld_sentence_moves_no_number`).
/// The numbers go on over all of them, for a version also lists sentences an
/// earlier one introduced. `arrived` are those that came from another space
/// just now.
async fn number(
    tx: &mut Transaction<'_, Postgres>,
    versions: &[Uuid],
    arrived: &[Uuid],
) -> Result<(), StorageError> {
    sqlx::query(concat!(
        with_places!("s.t = ANY($1::uuid[])"),
        ", numbered AS (
             SELECT t, slot, row_number() OVER (",
        by_place!(),
        ") AS number
               FROM placed WHERE given
         )
         UPDATE proxiima_core.decision_sentence s SET \"position\" = n.number
           FROM numbered n
          WHERE s.t = n.t AND s.slot = n.slot AND s.words IS NOT NULL"
    ))
    .bind(versions)
    .bind(arrived)
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    Ok(())
}

/// Put the sentences a reader has words of first in each decision, in the order said
/// (`Causa.Decisions.every_read_is_in_the_order_said`). The rows a reader gets
/// do not tell it: the place is with the sayer, and a number says nothing about
/// a sentence that another space holds. `decisions` were read as the reader may
/// read them, and nothing but their order comes back. Each is ordered by its own
/// sentences alone.
pub(crate) async fn put_in_order<'a>(
    platform: &PgPlatformScope,
    decisions: impl Iterator<Item = &'a mut Vec<SentenceRow>>,
) -> Result<(), StorageError> {
    let mut decisions: Vec<_> = decisions.collect();
    let (mut of, mut slots) = (Vec::new(), Vec::new());
    for (decision, rows) in (0_i64..).zip(&decisions) {
        let shown = rows.iter().filter(|row| row.shown().words().is_some());
        for row in shown {
            of.push(decision);
            slots.push(row.slot);
        }
    }
    // One sentence alone is in order.
    let lines: Vec<(i64, Vec<Uuid>)> = if of.windows(2).any(|two| two[0] == two[1]) {
        let mut read = platform.begin_read().await?;
        sqlx::query_as(concat!(
            "SELECT listed.decision, ARRAY(",
            with_places!("s.slot = ANY(listed.slots)"),
            "SELECT slot FROM placed ",
            by_place!(),
            ") FROM (SELECT decision, array_agg(slot) AS slots
                       FROM unnest($1::bigint[], $3::uuid[]) AS shown(decision, slot)
                      GROUP BY decision) listed"
        ))
        .bind(&of)
        .bind(Vec::<Uuid>::new())
        .bind(&slots)
        .fetch_all(&mut *read)
        .await
        .map_err(map_err)?
    } else {
        let alone = of.into_iter().zip(slots);
        alone
            .map(|(decision, slot)| (decision, vec![slot]))
            .collect()
    };
    let lines: HashMap<i64, Vec<Uuid>> = lines.into_iter().collect();
    for (decision, rows) in (0_i64..).zip(&mut decisions) {
        let line = lines.get(&decision).map_or(&[][..], Vec::as_slice);
        let place = |row: &SentenceRow| line.iter().position(|slot| *slot == row.slot);
        // One that was erased since its row was read stands with the unread ones.
        rows.sort_by_key(|row| (place(row).unwrap_or(line.len()), row.slot));
    }
    Ok(())
}

/// Number `versions` again, all in `space` and closed under [`beside`], and
/// bring the search text of those that list one of `changed` up to what their
/// sentences say now. The other texts stand: new numbers turn no two sentences
/// of them round.
async fn settle(
    tx: &mut Transaction<'_, Postgres>,
    space: Uuid,
    versions: &[Uuid],
    arrived: &[Uuid],
    changed: &[Uuid],
) -> Result<(), StorageError> {
    number(tx, versions, arrived).await?;
    write_search_text(tx, space, changed).await
}

/// The sentences that `versions` rest on, `None` when none of them is a
/// decision.
async fn listed_by(
    tx: &mut Transaction<'_, Postgres>,
    versions: &[Uuid],
) -> Result<Option<Vec<Uuid>>, StorageError> {
    sqlx::query_scalar(
        "SELECT CASE WHEN count(*) > 0
                     THEN ARRAY(SELECT DISTINCT unnest(listing.sentences)
                                  FROM proxiima_core.decision_statement listing
                                 WHERE listing.t = ANY($1::uuid[])) END
           FROM proxiima_core.decision_statement
          WHERE t = ANY($1::uuid[])",
    )
    .bind(versions)
    .fetch_one(&mut **tx)
    .await
    .map_err(map_err)
}

/// One decision and the space that holds it.
#[derive(Debug, PartialEq, Eq)]
struct Decision {
    handle: Uuid,
    holder: Uuid,
}

/// Take back `sentences` that `sayer` said: their words leave every version
/// of every decision that lists them, forgotten versions included, and the
/// search text. The originals stay with the sayer. The answers of a question
/// go with it (`Proxiima.Decisions.afterTakeBack`,
/// `Proxiima.Decisions.a_take_back_removes_what_it_names`). Answers every sentence
/// this call cleared.
///
/// It asks for no role and refuses no sentence: one that was never given,
/// that somebody else said or whose decision is gone is passed over
/// (`Proxiima.Decisions.takeBack`,
/// `Proxiima.Decisions.all_that_was_given_is_cleared`,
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
            let versions = match hold(&mut tx, &decision).await {
                // Its holder was erased meanwhile, and the decision with it.
                Err(StorageError::Refused {
                    rule: StorageRule::OwnerRemoved,
                    ..
                }) => return Ok(Some((decision, Vec::new()))),
                held => held?,
            };
            let page = clear(&mut tx, sayer, sentences, &decision, &versions).await?;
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
) -> Result<Option<Decision>, StorageError> {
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
    Ok(found.map(|(handle, holder)| Decision { handle, holder }))
}

/// The locks of an append, in its order: the holder's fence, then the series.
/// As [`hold_series`].
async fn hold(
    tx: &mut Transaction<'_, Postgres>,
    decision: &Decision,
) -> Result<Vec<Uuid>, StorageError> {
    let holder = OwnerId::new(decision.holder);
    crate::access::fences::lock_owner_fence_shared_tx(tx, &holder).await?;
    hold_series(tx, decision).await
}

/// Hold `decision` with every other decision of its space that shares a
/// sentence with it, as a correction does that an admin moved there: no version
/// of them is written, moved or erased until the transaction ends. Answers
/// their versions, forgotten ones included, with the originals of their
/// sentences held; none when the decision moved to another holder before. The
/// caller holds the fence of the space, so no other decision comes to list
/// them.
async fn hold_series(
    tx: &mut Transaction<'_, Postgres>,
    decision: &Decision,
) -> Result<Vec<Uuid>, StorageError> {
    let own = versions_of(tx, &[decision.handle], decision.holder).await?;
    let mut series = beside(tx, decision.holder, &own).await?;
    series.push(decision.handle);
    super::forget::lock_memory_handles_tx(tx, &series).await?;
    let versions = versions_of(tx, &series, decision.holder).await?;
    hold_originals(tx, &versions).await?;
    // Then the rows, in the order in which a decision written beside holds the
    // ones it lists ([`hold_listed`]): the two wait for each other and never
    // cross.
    sqlx::query(
        "SELECT 1 FROM proxiima_core.decision_sentence
          WHERE t = ANY($1::uuid[]) ORDER BY slot FOR UPDATE",
    )
    .bind(&versions)
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    Ok(versions)
}

/// The decisions in `space` that share a sentence with one of `versions`, or
/// with a decision that does: those whose rows are numbered together.
async fn beside(
    tx: &mut Transaction<'_, Postgres>,
    space: Uuid,
    versions: &[Uuid],
) -> Result<Vec<Uuid>, StorageError> {
    sqlx::query_scalar(
        "WITH RECURSIVE listed AS MATERIALIZED (
             SELECT m.handle, unnest(d.sentences) AS slot
               FROM proxiima_core.decision_statement d
               JOIN proxiima_core.memory_including_forgotten m ON m.t = d.t
              WHERE m.owner_id = $2
         ), near AS (
             SELECT handle FROM listed
              WHERE slot IN (SELECT unnest(sentences) FROM proxiima_core.decision_statement
                              WHERE t = ANY($1::uuid[]))
             UNION
             SELECT other.handle FROM near
               JOIN listed mine ON mine.handle = near.handle
               JOIN listed other ON other.slot = mine.slot
         )
         SELECT handle FROM near",
    )
    .bind(versions)
    .bind(space)
    .fetch_all(&mut **tx)
    .await
    .map_err(map_err)
}

/// Every version of `series` that `space` holds, forgotten ones included.
async fn versions_of(
    tx: &mut Transaction<'_, Postgres>,
    series: &[Uuid],
    space: Uuid,
) -> Result<Vec<Uuid>, StorageError> {
    sqlx::query_scalar(
        "SELECT t FROM proxiima_core.memory_including_forgotten
          WHERE handle = ANY($1::uuid[]) AND owner_id = $2",
    )
    .bind(series)
    .bind(space)
    .fetch_all(&mut **tx)
    .await
    .map_err(map_err)
}

/// Clear the named sentences that the held `versions` of `decision` and those
/// beside it introduced, and the answers of the named questions.
async fn clear(
    tx: &mut Transaction<'_, Postgres>,
    sayer: OwnerId,
    sentences: &[Uuid],
    decision: &Decision,
    versions: &[Uuid],
) -> Result<Vec<Uuid>, StorageError> {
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
    .bind(versions)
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
    settle(tx, decision.holder, versions, &[], &cleared).await?;
    Ok(cleared)
}

/// Change which sentences of the version `decision` that `sayer` said its
/// holder has (`Proxiima.Decisions.afterShare`,
/// `Proxiima.Decisions.a_named_sentence_is_given`,
/// `Proxiima.Decisions.a_named_sentence_of_another_is_refused`,
/// `Proxiima.Decisions.an_unnamed_sentence_is_withheld`,
/// `Proxiima.Decisions.a_share_leaves_the_words_of_others`). The caller holds
/// the fence of the holder.
pub(crate) async fn set_given(
    tx: &mut Transaction<'_, Postgres>,
    sayer: OwnerId,
    decision: MemoryId,
    change: GivenChange<'_>,
) -> Result<GiveOutcome, StorageError> {
    let held = found(tx, decision)
        .await?
        .ok_or_else(|| StorageError::Internal("a held decision is gone".into()))?;
    // Held before the group's row is written, in the order of a take back and
    // of a deletion. A sentence deleted meanwhile is refused below, and one
    // being given is deleted after it, from the group's row too.
    let versions = hold_series(tx, &held).await?;
    let sentences = super::query::givable(tx, sayer, decision).await?;
    let has: BTreeSet<Uuid> = sentences
        .iter()
        .filter(|(_, sentence)| sentence.given)
        .map(|(slot, _)| *slot)
        .collect();
    let (asked, wanted): (&[Uuid], BTreeSet<Uuid>) = match change {
        GivenChange::Exactly(give) => (give, give.iter().copied().collect()),
        GivenChange::Also(give) => (give, has.iter().chain(give).copied().collect()),
    };
    let refused: Vec<_> = asked
        .iter()
        .filter_map(|slot| {
            let sentence = sentences.get(slot);
            may_give(
                sentence.map(|sentence| &sentence.original),
                sentence.is_some_and(|sentence| sentence.held_there),
                |question| wanted.contains(&question),
            )
            .err()
            .map(|why| GiveRefused {
                sentence: *slot,
                why,
            })
        })
        .collect();
    if !refused.is_empty() {
        return Ok(GiveOutcome::Refused(refused));
    }
    let withdrawn: Vec<Uuid> = has.difference(&wanted).copied().collect();
    let new: Vec<Uuid> = wanted.difference(&has).copied().collect();
    if !withdrawn.is_empty() {
        clear(tx, sayer, &withdrawn, &held, &versions).await?;
    }
    if !new.is_empty() {
        fill(tx, sayer, &new, held.holder).await?;
        settle(tx, held.holder, &versions, &[], &new).await?;
    }
    Ok(GiveOutcome::Set(Given {
        given: wanted.len(),
        withheld: sentences
            .iter()
            .filter(|(slot, sentence)| {
                matches!(sentence.original, Original::Held(_)) && !wanted.contains(slot)
            })
            .count(),
        changed: !withdrawn.is_empty() || !new.is_empty(),
    }))
}

/// What a share did, from what became of its sentences.
pub(crate) fn shared(outcome: GiveOutcome) -> Result<ShareOutcome, StorageError> {
    match outcome {
        GiveOutcome::Set(given) => Ok(ShareOutcome::Shared(given)),
        GiveOutcome::Refused(refused) => Ok(ShareOutcome::Refused(refused)),
        GiveOutcome::NotWithAGroup => Err(StorageError::Internal(
            "a shared decision is with no group".into(),
        )),
    }
}

/// Fill the rows of `sentences` from their originals. [`settle`] makes their
/// numbers; until then they have none, which is 0.
async fn fill(
    tx: &mut Transaction<'_, Postgres>,
    sayer: OwnerId,
    sentences: &[Uuid],
    holder: Uuid,
) -> Result<(), StorageError> {
    let filled = sqlx::query(concat!(
        "WITH named AS (
             UPDATE proxiima_core.decision_sentence_original o SET ",
        given!("true", "o.words IS NOT NULL"),
        "     WHERE o.slot = ANY($1::uuid[]) AND o.owner_id = $2 AND o.words IS NOT NULL
             RETURNING o.*
         )
         UPDATE proxiima_core.decision_sentence s
            SET words = o.words, speaker = o.speaker, proof = o.proof, said_at = o.said_at,
                tool = o.tool, answers = o.answers, recorded_apart = o.recorded_apart,
                \"position\" = 0
           FROM named o
          WHERE s.t = o.t AND s.slot = o.slot AND s.owner_id = $3"
    ))
    .bind(sentences)
    .bind(sayer.into_inner())
    .bind(holder)
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    if filled.rows_affected() != proxiima_core::count_u64(sentences.len()) {
        return Err(StorageError::Internal(
            "a sentence to give has no row with its decision".into(),
        ));
    }
    Ok(())
}

/// [`set_given`] in a transaction of its own, for a decision a group holds.
/// It asks for no role in that group: a sentence is its sayer's to give
/// (`Proxiima.Decisions.give`).
pub(crate) async fn give(
    platform: &PgPlatformScope,
    sayer: OwnerId,
    decision: MemoryId,
    change: GivenChange<'_>,
) -> Result<GiveOutcome, StorageError> {
    with_bounded_retry(move || async move {
        let mut tx = platform.begin().await?;
        let Some(held) = with_a_group(&mut tx, decision).await? else {
            return Ok(GiveOutcome::NotWithAGroup);
        };
        hold(&mut tx, &held).await?;
        if found(&mut tx, decision)
            .await?
            .is_none_or(|now| now.holder != held.holder)
        {
            return Err(StorageError::Retryable(
                "the decision moved while a sentence was given".into(),
            ));
        }
        let outcome = set_given(&mut tx, sayer, decision, change).await?;
        // No cap is asked: the group holds the decision already.
        if let GiveOutcome::Set(_) = outcome {
            tx.commit().await.map_err(map_err)?;
        }
        Ok(outcome)
    })
    .await
}

/// The decision with this version.
async fn found(
    tx: &mut Transaction<'_, Postgres>,
    version: MemoryId,
) -> Result<Option<Decision>, StorageError> {
    let row: Option<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT handle, owner_id FROM proxiima_core.memory_including_forgotten
          WHERE t = $1 AND schema_id = $2",
    )
    .bind(version.into_inner())
    .bind(DecisionV1::SCHEMA_ID)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_err)?;
    Ok(row.map(|(handle, holder)| Decision { handle, holder }))
}

/// [`found`], when a group holds it.
async fn with_a_group(
    tx: &mut Transaction<'_, Postgres>,
    version: MemoryId,
) -> Result<Option<Decision>, StorageError> {
    let Some(decision) = found(tx, version).await? else {
        return Ok(None);
    };
    let group: bool =
        sqlx::query_scalar("SELECT kind = 'group' FROM proxiima_core.owners WHERE owner_id = $1")
            .bind(decision.holder)
            .fetch_one(&mut **tx)
            .await
            .map_err(map_err)?;
    Ok(group.then_some(decision))
}

/// What a preview of sharing `decision` tells beside its sentences.
pub(crate) async fn share_facts(
    platform: &PgPlatformScope,
    decision: MemoryId,
    to_owner: Option<OwnerId>,
) -> Result<ShareFacts, StorageError> {
    let mut read = platform.begin_read().await?;
    let earlier: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT CASE WHEN e.forgotten_at IS NULL THEN d.statement END
           FROM proxiima_core.memory_including_forgotten m
           JOIN proxiima_core.memory_including_forgotten e
             ON e.handle = m.handle AND e.owner_id = m.owner_id AND e.t < m.t
           JOIN proxiima_core.decision_v1 d ON d.t = e.t
          WHERE m.t = $1 ORDER BY e.t DESC",
    )
    .bind(decision.into_inner())
    .fetch_all(&mut *read)
    .await
    .map_err(map_err)?;
    // `Proxiima.HolderCaps.holderCapRefuses`: the check at the commit decides;
    // this tells it before the person picks sentences.
    let space_full: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM proxiima_core.space_cap c
               LEFT JOIN proxiima_core.holder_space_count held USING (space_id)
              WHERE c.space_id = $1 AND COALESCE(held.memories, 0) >= c.memories)",
    )
    .bind(to_owner.map(OwnerId::into_inner))
    .fetch_one(&mut *read)
    .await
    .map_err(map_err)?;
    Ok(ShareFacts {
        earlier,
        goal_rests_on_it: goal_rests_on(&mut read, decision).await?,
        space_full,
    })
}

/// Whether a Goal as it stands has a version of the series of `decision` in
/// its evidence. A forgotten Goal is not told of, and comes back without it.
async fn goal_rests_on(
    connection: &mut PgConnection,
    decision: MemoryId,
) -> Result<bool, StorageError> {
    sqlx::query_scalar(
        "WITH versions AS (
             SELECT array_agg(v.t) AS ts
               FROM proxiima_core.memory_including_forgotten m
               JOIN proxiima_core.memory_including_forgotten v USING (handle)
              WHERE m.t = $1
         )
         SELECT EXISTS (
             SELECT 1
               FROM versions
               JOIN LATERAL (SELECT DISTINCT g.handle FROM proxiima_core.goal g
                              WHERE g.evidence_t && versions.ts) named ON true
               JOIN proxiima_core.goal_head h
                 ON h.handle = named.handle AND h.forgotten_at IS NULL
               JOIN LATERAL proxiima_core.goal_evidence_in_force(h.handle, h.t) e
                 ON e.memory_t = ANY(versions.ts))",
    )
    .bind(decision.into_inner())
    .fetch_one(&mut *connection)
    .await
    .map_err(map_err)
}

/// Let the new version `join.joined` of a group's decision take over the
/// sentences of the private correction it was made from
/// (`Proxiima.Decisions.joinOrder`). `sayer`'s own space is held exclusively
/// and the group's series by the append.
pub(crate) async fn join_correction(
    tx: &mut Transaction<'_, Postgres>,
    sayer: OwnerId,
    group: OwnerId,
    join: CorrectionJoin<'_>,
) -> Result<ShareOutcome, StorageError> {
    let head: Option<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT h.t, h.handle FROM proxiima_core.memory_including_forgotten m
           JOIN proxiima_core.memory_head h USING (handle)
          WHERE m.t = $1 AND m.owner_id = $2",
    )
    .bind(join.private.into_inner())
    .bind(sayer.into_inner())
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_err)?;
    let handle = match head {
        None => return Ok(ShareOutcome::NotInOwnSpace),
        Some((head, _)) if head != join.private.into_inner() => {
            return Ok(ShareOutcome::HeadMoved(MemoryId::new(head)));
        }
        Some((_, handle)) => handle,
    };
    if goal_rests_on(tx, join.private).await? {
        return Ok(ShareOutcome::GoalRestsOnIt);
    }
    let private: Vec<Uuid> = sqlx::query_scalar(
        "SELECT t FROM proxiima_core.memory_including_forgotten WHERE handle = $1",
    )
    .bind(handle)
    .fetch_all(&mut **tx)
    .await
    .map_err(map_err)?;
    // Both rows of a sentence in one statement: the original names its
    // sentence by the version. The row arrives blank in the group, as after a
    // move (`Proxiima.Decisions.afterMove`).
    sqlx::query(concat!(
        "WITH listed AS (
             SELECT s.t, s.slot
               FROM proxiima_core.decision_statement d
               JOIN proxiima_core.decision_sentence s ON s.slot = ANY(d.sentences)
              WHERE d.t = $1 AND s.t = ANY($3::uuid[])
         ), moved AS (
             UPDATE proxiima_core.decision_sentence s SET t = $2, owner_id = $4, ",
        blank!(),
        " FROM listed WHERE s.t = listed.t AND s.slot = listed.slot
         )
         UPDATE proxiima_core.decision_sentence_original o SET t = $2, ",
        given!("false", "o.words IS NOT NULL"),
        " FROM listed WHERE o.t = listed.t AND o.slot = listed.slot"
    ))
    .bind(join.private.into_inner())
    .bind(join.joined.into_inner())
    .bind(&private)
    .bind(group.into_inner())
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    shared(set_given(tx, sayer, join.joined, GivenChange::Exactly(join.give)).await?)
}
