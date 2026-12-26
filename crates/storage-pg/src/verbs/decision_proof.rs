//! Proof on arrival: a noted sentence of a decision is proven in the
//! transaction that stores its turn.
//!
//! The write that records a decision and the write that stores a turn end
//! the same way. Each locks the conversations it touched, looks up their
//! noted sentences again and proves the ones a stored turn holds, so of two
//! that run at the same time the second sees the first
//! (`Proxiima.Decisions.ProofStep`, `Proxiima.Decisions.proofOrder`,
//! `Causa.Decisions.one_of_two_writers_sees_the_other`). What proves a
//! sentence is [`Quotation::stands_in`], the rule of `core_decide`.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use proxiima_core::storage_ports::OwnerWritePermit;
use proxiima_core::verbs::decision::{
    Proven, Question, Quotation, Quoting, StoredTurn, TurnsWanted,
};
use proxiima_core::verbs::fact_ingest::FactIngestOutcome;
use proxiima_core::{
    ConversationTool, DecisionV1, MemoryId, MemoryKind, NewSentence, OCCURRED_AT_FUTURE_BOUND,
    OwnerId, OwnerScope, SentenceProof, SentenceSpeaker, SidecarPayload, StorageError, UtteranceV1,
    WriterAttribution,
};
use sqlx::{Acquire, PgConnection, Postgres, Transaction};
use time::OffsetDateTime;
use uuid::Uuid;

use super::query::conversation_turns_on_connection;
use crate::error::map_err;
use crate::lifecycle_scope::PgLifecycleScope;

/// The conversations one transaction added a turn or a noted sentence to.
#[derive(Debug, Default)]
pub(crate) struct TouchedConversations {
    /// The time of the earliest turn added, or `None` where a decision was
    /// written: its own sentences are looked up whatever the time.
    earliest: BTreeMap<(OwnerId, String), Option<OffsetDateTime>>,
    /// What the caller reads: a turn they moved to a group still counts.
    read_scope: Option<OwnerScope>,
}

impl TouchedConversations {
    /// Keep the conversations a payload of a Fact this transaction stored
    /// under `permit` is part of.
    pub(crate) fn note(
        &mut self,
        permit: &OwnerWritePermit,
        payload: &SidecarPayload,
        occurred_at: Option<OffsetDateTime>,
        outcome: &FactIngestOutcome,
    ) {
        if outcome.idempotent_replay {
            return;
        }
        if let Some(turn) = payload.downcast_ref::<UtteranceV1>() {
            let said = occurred_at.unwrap_or_else(|| outcome.memory_id.created_at());
            self.earliest
                .entry((*permit.owner(), turn.conversation_id.clone()))
                .and_modify(|earliest| *earliest = earliest.map(|time| time.min(said)))
                .or_insert(Some(said));
        } else if let Some(decision) = payload.downcast_ref::<DecisionV1>() {
            for conversation in awaited(&decision.basis.new) {
                self.earliest
                    .insert((*permit.owner(), conversation.clone()), None);
            }
        } else {
            return;
        }
        self.read_scope = permit.read_scope().cloned();
    }

    /// Prove what the stored turns prove, as the last work of the
    /// transaction.
    pub(crate) async fn prove(
        self,
        tx: &mut Transaction<'_, Postgres>,
    ) -> Result<(), StorageError> {
        let Some(read_scope) = self.read_scope else {
            return Ok(());
        };
        let conversations = Conversations::sorted(self.earliest);
        lock(tx, &conversations.owners, &conversations.ids).await?;
        let noted = conversations.noted(tx).await?;
        if !noted.is_empty() {
            prove_in(tx, &read_scope, noted).await?;
        }
        #[cfg(test)]
        if let Some(owner) = conversations.owners.first() {
            crate::pause_point::reach(crate::pause_point::AFTER_NOTED_LOOKUP, *owner).await;
        }
        Ok(())
    }
}

/// The conversations in which a turn can still prove one of `new`. A sentence
/// that names none waits for no turn (`Proxiima.Decisions.awaitsATurn`,
/// `Proxiima.Decisions.NotedWith`,
/// `Proxiima.Decisions.an_unnamed_conversation_is_never_searched`).
fn awaited(new: &[NewSentence]) -> impl Iterator<Item = &String> {
    new.iter()
        .filter(|new| new.sentence.proof == SentenceProof::Noted)
        .filter_map(|new| new.conversation_id.as_ref())
}

/// Hold the conversations of the noted sentences `decision` introduces, before
/// its write holds the rows of the sentences it lists. A turn that proves one
/// of those holds its conversation and waits for the row, so the other order
/// would let the two wait for each other
/// (`Causa.Decisions.a_decision_holds_its_conversations_first`).
pub(crate) async fn hold_conversations(
    tx: &mut Transaction<'_, Postgres>,
    decision: MemoryId,
    new: &[NewSentence],
) -> Result<(), StorageError> {
    let ids: BTreeSet<_> = awaited(new).cloned().collect();
    if ids.is_empty() {
        return Ok(());
    }
    let owner: Uuid = sqlx::query_scalar(
        "SELECT owner_id FROM proxiima_core.memory_including_forgotten WHERE t = $1",
    )
    .bind(decision.into_inner())
    .fetch_one(tx.as_mut())
    .await
    .map_err(map_err)?;
    let ids: Vec<_> = ids.into_iter().collect();
    lock(tx, &vec![owner; ids.len()], &ids).await
}

/// `Proxiima.Decisions.ProofLock`, `Proxiima.Decisions.proofLockOrder`. The
/// arrays are sorted, and `unnest` hands them over in their order, as in
/// [`super::forget::lock_memory_handles_tx`].
async fn lock(
    tx: &mut Transaction<'_, Postgres>,
    owners: &[Uuid],
    ids: &[String],
) -> Result<(), StorageError> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(
                    hashtextextended('proxiima-conversation:' || owner || ':' || id, 0))
           FROM unnest($1::uuid[], $2::text[]) AS touched(owner, id)",
    )
    .bind(owners)
    .bind(ids)
    .execute(tx.as_mut())
    .await
    .map_err(map_err)?;
    Ok(())
}

/// Prove the sentences of `noted` that a stored turn holds.
async fn prove_in(
    tx: &mut Transaction<'_, Postgres>,
    read_scope: &OwnerScope,
    noted: Vec<NotedRow>,
) -> Result<(), StorageError> {
    // The write is narrowed to one owner. The savepoint lends it the caller's
    // reads and takes them back whatever happens inside.
    let mut reading = tx.begin().await.map_err(map_err)?;
    crate::owner_scope::bind_owner_scope(&mut reading, read_scope).await?;
    let proven = look_up(&mut reading, read_scope, noted).await?;
    reading.rollback().await.map_err(map_err)?;
    store(tx, proven).await
}

/// The noted sentences of the conversations `$1` (owners) and `$2` (IDs),
/// binding `$3` each one's earliest turn and `$4` the seconds a turn may be
/// later than the decision. One of an unknown writer waits for no turn
/// (`Proxiima.Decisions.NotedWith`).
const NOTED_SENTENCES: &str =
    "SELECT o.t, o.slot, o.owner_id, o.noted_in, o.noted_by, o.noted_via, o.words, o.speaker,
        o.conversation_id, o.answers, question.turn AS asked_in
   FROM unnest($1::uuid[], $2::text[], $3::timestamptz[])
            AS touched(owner_id, id, earliest)
   JOIN proxiima_core.decision_sentence_original o
     ON o.conversation_id = touched.id AND o.owner_id = touched.owner_id
   LEFT JOIN proxiima_core.decision_sentence_original question
     ON question.t = o.t AND question.slot = o.answers
  WHERE o.proof = 'noted' AND o.noted_by IS NOT NULL
    AND (touched.earliest IS NULL
         OR touched.earliest
            <= proxiima_core.memory_created_at(o.noted_in) + make_interval(secs => $4))
  ORDER BY o.t, o.slot";

#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
#[must_use]
pub fn noted_sentences_sql_for_tests() -> &'static str {
    NOTED_SENTENCES
}

struct Conversations {
    owners: Vec<Uuid>,
    ids: Vec<String>,
    earliest: Vec<Option<OffsetDateTime>>,
}

/// A noted sentence of a touched conversation.
#[derive(Debug, sqlx::FromRow)]
struct NotedRow {
    t: Uuid,
    slot: Uuid,
    owner_id: Uuid,
    /// The call that noted it, whichever version holds it now
    /// (`Causa.Decisions.sharing_first_changes_no_proof`).
    noted_in: Uuid,
    noted_by: Uuid,
    noted_via: Option<Uuid>,
    words: String,
    speaker: String,
    conversation_id: String,
    answers: Option<Uuid>,
    /// The turn that proves the question already.
    asked_in: Option<Uuid>,
}

struct ProvenRow {
    t: Uuid,
    slot: Uuid,
    tool: ConversationTool,
    proven: Proven,
}

impl Conversations {
    fn sorted(touched: BTreeMap<(OwnerId, String), Option<OffsetDateTime>>) -> Self {
        let mut sorted = Self {
            owners: Vec::with_capacity(touched.len()),
            ids: Vec::with_capacity(touched.len()),
            earliest: Vec::with_capacity(touched.len()),
        };
        for ((owner, id), earliest) in touched {
            sorted.owners.push(owner.into_inner());
            sorted.ids.push(id);
            sorted.earliest.push(earliest);
        }
        sorted
    }

    /// Their noted sentences a turn stored now can prove. One said later than
    /// the decision proves nothing, so a conversation that went on long after
    /// it is not read again.
    async fn noted(
        &self,
        tx: &mut Transaction<'_, Postgres>,
    ) -> Result<Vec<NotedRow>, StorageError> {
        sqlx::query_as(NOTED_SENTENCES)
            .bind(&self.owners)
            .bind(&self.ids)
            .bind(&self.earliest)
            .bind(OCCURRED_AT_FUTURE_BOUND.as_seconds_f64())
            .fetch_all(tx.as_mut())
            .await
            .map_err(map_err)
    }
}

/// The sentences of `noted` a stored turn proves now, a question before its
/// answers.
async fn look_up(
    tx: &mut Transaction<'_, Postgres>,
    read_scope: &OwnerScope,
    noted: Vec<NotedRow>,
) -> Result<Vec<ProvenRow>, StorageError> {
    let read_owners = read_scope.readable_owners(MemoryKind::Fact);
    let mut newest: HashMap<(Uuid, String, Uuid), Vec<StoredTurn>> = HashMap::new();
    let mut asked_in: HashMap<Uuid, Uuid> = HashMap::new();
    let mut proven = Vec::new();
    let mut open = noted;
    loop {
        let before = open.len();
        let mut still_open = Vec::new();
        for row in open {
            let by = row.noted_by;
            let quoting = Quoting {
                writer: WriterAttribution {
                    by,
                    via: row.noted_via,
                },
                at: MemoryId::new(row.noted_in).created_at(),
            };
            let question = match (row.answers, row.asked_in) {
                (None, _) => Question::None,
                (Some(_), Some(turn)) => Question::AskedIn(MemoryId::new(turn)),
                (Some(slot), None) => asked_in.get(&slot).map_or(Question::Unproven, |turn| {
                    Question::AskedIn(MemoryId::new(*turn))
                }),
            };
            let quotation = Quotation {
                words: &row.words,
                speaker: SentenceSpeaker::parse(&row.speaker).ok_or_else(|| {
                    StorageError::Internal(format!(
                        "sentence {} has speaker {}",
                        row.slot, row.speaker
                    ))
                })?,
                conversation_id: Some(&row.conversation_id),
                question,
            };
            let owner = OwnerId::new(row.owner_id);
            let found = match (quotation.wanted(), question) {
                (None, _) => None,
                (Some(wanted), Question::None) => {
                    let turns = match newest.entry((row.owner_id, row.conversation_id.clone(), by))
                    {
                        Entry::Occupied(read) => read.into_mut(),
                        Entry::Vacant(unread) => unread.insert(
                            turns_amid_live_reads(tx, owner, &read_owners, by, wanted).await?,
                        ),
                    };
                    quotation
                        .stands_in(turns, quoting)
                        .and_then(|standing| standing.proven)
                }
                (Some(wanted), _) => {
                    let next = turns_amid_live_reads(tx, owner, &read_owners, by, wanted).await?;
                    quotation
                        .stands_in(&next, quoting)
                        .and_then(|standing| standing.proven)
                }
            };
            match found {
                Some(found) => {
                    asked_in.insert(row.slot, found.turn.into_inner());
                    proven.push(ProvenRow {
                        t: row.t,
                        slot: row.slot,
                        tool: ConversationTool::of_conversation(&row.conversation_id),
                        proven: found,
                    });
                }
                None => still_open.push(row),
            }
        }
        // `Proxiima.Decisions.answerProof`: only an answer can follow from
        // what this round proved.
        open = still_open
            .into_iter()
            .filter(|row| row.answers.is_some())
            .collect();
        if open.is_empty() || open.len() == before {
            return Ok(proven);
        }
    }
}

/// Give the originals their proof, their time and their tool. Their words,
/// their place, the conversation, the version they were noted in and its
/// writer stay (`Proxiima.Decisions.arrivalWrites`,
/// `Proxiima.Decisions.StoredWith`,
/// `Proxiima.Decisions.a_proof_leaves_the_sentence_where_it_was`). An original
/// deleted or proven meanwhile stays as it is (`Proxiima.Decisions.arrive`,
/// `Proxiima.Decisions.a_proof_never_weakens`).
///
/// A trigger tells the row that follows the decision, where its words are
/// given (`Proxiima.Decisions.Sentence`). Each sentence has a statement of its
/// own, because the order of the slots is the one in which a decision holds the
/// rows it lists
/// ([`hold_listed`](super::decision_sentences::hold_listed)).
async fn store(
    tx: &mut Transaction<'_, Postgres>,
    mut proven: Vec<ProvenRow>,
) -> Result<(), StorageError> {
    if proven.is_empty() {
        return Ok(());
    }
    let (versions, slots): (Vec<_>, Vec<_>) = proven.iter().map(|row| (row.t, row.slot)).unzip();
    let noted: Vec<Uuid> = sqlx::query_scalar(
        "SELECT o.slot
           FROM proxiima_core.decision_sentence_original o
           JOIN unnest($1::uuid[], $2::uuid[]) AS p(t, slot) ON p.t = o.t AND p.slot = o.slot
          WHERE o.proof = 'noted'
          ORDER BY o.t, o.slot
            FOR UPDATE OF o",
    )
    .bind(versions)
    .bind(slots)
    .fetch_all(tx.as_mut())
    .await
    .map_err(map_err)?;
    proven.retain(|row| noted.contains(&row.slot));
    proven.sort_unstable_by_key(|row| row.slot);
    for row in proven {
        sqlx::query(
            "UPDATE proxiima_core.decision_sentence_original
                SET proof = 'proven', turn = $3, said_at = $4, tool = $5, recorded_apart = $6
              WHERE t = $1 AND slot = $2",
        )
        .bind(row.t)
        .bind(row.slot)
        .bind(row.proven.turn.into_inner())
        .bind(row.proven.said_at)
        .bind(row.tool.name())
        .bind(row.proven.recorded_apart)
        .execute(tx.as_mut())
        .await
        .map_err(map_err)?;
    }
    Ok(())
}

/// [`conversation_turns_on_connection`] in a transaction whose other
/// statements see live memories alone.
async fn turns_amid_live_reads(
    tx: &mut PgConnection,
    owner: OwnerId,
    read_owners: &[OwnerId],
    writer: Uuid,
    wanted: TurnsWanted<'_>,
) -> Result<Vec<StoredTurn>, StorageError> {
    let lifecycle = PgLifecycleScope::enter(&mut *tx).await?;
    let turns =
        conversation_turns_on_connection(&mut *tx, &lifecycle, owner, read_owners, writer, wanted)
            .await;
    lifecycle.finish(tx, turns).await
}

#[cfg(test)]
#[path = "decision_proof_pg_tests.rs"]
mod tests;
