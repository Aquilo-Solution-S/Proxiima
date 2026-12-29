//! What stands around one memory, and the conversation turns a quote is
//! looked for in.

use std::collections::{BTreeMap, HashMap};

use proxiima_core::verbs::decision::{
    CONVERSATION_WINDOW, DecisionRows, Original, OwnCorrection, PreviousVersion, SentenceHome,
    SentenceOriginal, SentenceRow, SpaceKind, StoredTurn, TurnsWanted, WhyRows,
};
use proxiima_core::{
    ConversationTool, MemoryId, OwnerId, Sentence, SentenceProof, SentenceSpeaker, StorageError,
    WriterAttribution,
};
use sqlx::PgConnection;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::error::map_err;
use crate::lifecycle_scope::PgLifecycleScope;

#[derive(sqlx::FromRow)]
struct TurnRow {
    t: Uuid,
    by: Uuid,
    via: Option<Uuid>,
    speaker: String,
    conversation_id: String,
    text: String,
    occurred_at: OffsetDateTime,
    created_at: OffsetDateTime,
    may_be_a_piece: bool,
}

/// The turns of the conversation `$2` names, forgotten ones included, in the
/// order said, each with whether another may hold the rest of its message
/// (`Proxiima.Decisions.mayHoldTheRest`) and whether the turns of its time are
/// `in_order` by id, for none has a supplied time: all of the space `$1`, and
/// those `$3` recorded that another space of `$4` holds. What somebody else
/// recorded there changes nothing, for a changed proof would tell that it
/// exists. Only a live turn of the space `$1` that `$3` recorded is `usable`.
/// The others count, and the query never returns them.
macro_rules! talk {
    ($conversation:literal, $wanted:literal) => {
        concat!(
            "WITH said AS (
                 SELECT m.t, m.\"by\", m.via, m.occurred_at,
                        m.forgotten_at IS NULL AND m.owner_id = $1 AND m.\"by\" = $3 AS usable,
                        proxiima_core.memory_created_at(m.t) AS created_at, u.speaker,
                        m.occurred_at = proxiima_core.memory_created_at(m.t) AS untimed,
                        bool_and(m.occurred_at = proxiima_core.memory_created_at(m.t))
                            OVER (PARTITION BY m.occurred_at) AS in_order
                   FROM proxiima_core.utterance_v1 u
                   JOIN proxiima_core.memory_including_forgotten m ON m.t = u.t
                  WHERE (m.owner_id = $1 OR (m.owner_id = ANY($4::uuid[]) AND m.\"by\" = $3))
                    AND u.conversation_id = ",
            $conversation,
            "), talk AS (
                 SELECT said.*,
                        (NOT in_order
                         AND count(*) OVER (PARTITION BY speaker, occurred_at) > 1)
                        OR COALESCE(lag(speaker) OVER line = speaker
                                    AND (untimed OR lag(untimed) OVER line), false)
                        OR COALESCE(lead(speaker) OVER line = speaker
                                    AND (untimed OR lead(untimed) OVER line), false)
                            AS may_be_a_piece
                   FROM said WINDOW line AS (ORDER BY occurred_at, t)
             ), wanted AS (",
            $wanted,
            ")
             SELECT w.t, w.\"by\", w.via, w.speaker, u.conversation_id, u.text, w.occurred_at,
                    w.created_at, w.may_be_a_piece
               FROM wanted w JOIN proxiima_core.utterance_v1 u ON u.t = w.t
              WHERE w.usable"
        )
    };
}

/// The live turns `writer` recorded in `owner`'s space, in the order said.
/// Those `writer` recorded that `read_owners` hold now count beside them.
pub(crate) async fn conversation_turns_on_connection(
    connection: &mut PgConnection,
    _forgotten_too: &PgLifecycleScope,
    owner: OwnerId,
    read_owners: &[OwnerId],
    writer: Uuid,
    wanted: TurnsWanted<'_>,
) -> Result<Vec<StoredTurn>, StorageError> {
    let read_owners: Vec<Uuid> = read_owners.iter().map(|owner| owner.into_inner()).collect();
    let query = match wanted {
        TurnsWanted::Newest(conversation) => sqlx::query_as(talk!(
            "$2",
            "SELECT * FROM talk WHERE usable ORDER BY occurred_at DESC, t DESC LIMIT $5"
        ))
        .bind(owner.into_inner())
        .bind(conversation)
        .bind(writer)
        .bind(&read_owners)
        .bind(i64::from(CONVERSATION_WINDOW)),
        TurnsWanted::Turn(turn) => sqlx::query_as(talk!(
            "(SELECT conversation_id FROM proxiima_core.utterance_v1 WHERE t = $2)",
            "SELECT * FROM talk WHERE t = $2"
        ))
        .bind(owner.into_inner())
        .bind(turn.into_inner())
        .bind(writer)
        .bind(&read_owners),
        // Pieces of the turn itself come next wherever they were stored, and
        // of two turns with one supplied time the agent's may be the earlier
        // one. Turns stored in one moment without a time follow their ids
        // (`Proxiima.Decisions.mayComeNext`).
        TurnsWanted::Next(turn) => sqlx::query_as(talk!(
            "(SELECT conversation_id FROM proxiima_core.utterance_v1 WHERE t = $2)",
            "SELECT n.* FROM talk n JOIN talk named ON named.t = $2
              WHERE n.t <> named.t
                AND ((n.occurred_at, n.t) > (named.occurred_at, named.t)
                     OR (NOT named.in_order AND n.occurred_at = named.occurred_at
                         AND n.speaker = named.speaker))
              ORDER BY n.occurred_at, NOT n.in_order AND n.speaker = 'user', n.t LIMIT 1"
        ))
        .bind(owner.into_inner())
        .bind(turn.into_inner())
        .bind(writer)
        .bind(&read_owners),
    };
    let mut rows: Vec<TurnRow> = query.fetch_all(connection).await.map_err(map_err)?;
    rows.sort_by_key(|row| (row.occurred_at, row.t));
    rows.into_iter()
        .map(|row| {
            Ok(StoredTurn {
                memory: MemoryId::new(row.t),
                writer: WriterAttribution {
                    by: row.by,
                    via: row.via,
                },
                speaker: match row.speaker.as_str() {
                    "user" => SentenceSpeaker::Person,
                    "agent" => SentenceSpeaker::Agent,
                    other => {
                        return Err(StorageError::Internal(format!(
                            "invalid utterance speaker {other}"
                        )));
                    }
                },
                conversation_id: row.conversation_id,
                text: row.text,
                occurred_at: row.occurred_at,
                created_at: row.created_at,
                may_be_a_piece: row.may_be_a_piece,
            })
        })
        .collect()
}

/// The columns of a sentence: all of them set, or all blank.
#[derive(sqlx::FromRow)]
struct SentenceColumns {
    words: Option<String>,
    speaker: Option<String>,
    proof: Option<String>,
    said_at: Option<OffsetDateTime>,
    tool: Option<String>,
    answers: Option<Uuid>,
    recorded_apart: Option<bool>,
}

impl SentenceColumns {
    /// The sentence `slot` holds, `None` when it is blank.
    fn sentence(self, slot: Uuid) -> Result<Option<Sentence>, StorageError> {
        let Some(words) = self.words else {
            return Ok(None);
        };
        let unknown = |column: &str, value: Option<&str>| {
            StorageError::Internal(format!("sentence {slot} has {column} {value:?}"))
        };
        let speaker = self.speaker.as_deref();
        let proof = self.proof.as_deref();
        Ok(Some(Sentence {
            speaker: speaker
                .and_then(SentenceSpeaker::parse)
                .ok_or_else(|| unknown("speaker", speaker))?,
            proof: proof
                .and_then(SentenceProof::parse)
                .ok_or_else(|| unknown("proof", proof))?,
            words,
            said_at: self.said_at,
            tool: ConversationTool::from(self.tool),
            answers: self.answers,
            recorded_apart: self
                .recorded_apart
                .ok_or_else(|| unknown("recorded_apart", None))?,
        }))
    }
}

/// Where a sentence is and what it says there.
#[derive(sqlx::FromRow)]
struct HomeRow {
    slot: Uuid,
    space: Uuid,
    series: Uuid,
    #[sqlx(flatten)]
    columns: SentenceColumns,
}

#[derive(sqlx::FromRow)]
struct OriginalRow {
    slot: Uuid,
    #[sqlx(flatten)]
    columns: SentenceColumns,
    given: bool,
    turn: Option<Uuid>,
    conversation_id: Option<String>,
    turn_stored: bool,
}

/// A sentence of a decision as the person who said it can give it.
pub(crate) struct Givable {
    pub(crate) original: Original,
    /// Whether the holder of the decision holds the row of the sentence.
    pub(crate) held_there: bool,
    /// Whether that row has the words.
    pub(crate) given: bool,
}

/// The sentences of the version `decision` that `sayer` said. The caller
/// holds their originals.
pub(crate) async fn givable(
    connection: &mut PgConnection,
    sayer: OwnerId,
    decision: MemoryId,
) -> Result<BTreeMap<Uuid, Givable>, StorageError> {
    let held: Vec<(Uuid, bool, bool)> = sqlx::query_as(
        "SELECT o.slot, s.owner_id = m.owner_id, o.given AND s.owner_id = m.owner_id
           FROM proxiima_core.decision_statement d
           JOIN proxiima_core.memory_including_forgotten m ON m.t = d.t
           JOIN proxiima_core.decision_sentence s ON s.slot = ANY(d.sentences)
           JOIN proxiima_core.decision_sentence_original o ON o.t = s.t AND o.slot = s.slot
          WHERE d.t = $1 AND o.owner_id = $2",
    )
    .bind(decision.into_inner())
    .bind(sayer.into_inner())
    .fetch_all(&mut *connection)
    .await
    .map_err(map_err)?;
    let slots: Vec<Uuid> = held.iter().map(|(slot, ..)| *slot).collect();
    let mut originals = originals(connection, &[sayer.into_inner()], &slots).await?;
    held.into_iter()
        .map(|(slot, held_there, given)| {
            let original = originals.remove(&slot).ok_or_else(|| {
                StorageError::Internal(format!("sentence {slot} lost its original"))
            })?;
            let sentence = Givable {
                original,
                held_there,
                given,
            };
            Ok((slot, sentence))
        })
        .collect()
}

/// The originals of `slots` that `owners` hold, or held and deleted.
async fn originals(
    connection: &mut PgConnection,
    owners: &[Uuid],
    slots: &[Uuid],
) -> Result<HashMap<Uuid, Original>, StorageError> {
    let rows: Vec<OriginalRow> = sqlx::query_as(
        "SELECT o.slot, o.words, o.speaker, o.proof, o.said_at, o.tool, o.answers,
                o.recorded_apart, o.given, o.turn, o.conversation_id,
                EXISTS (SELECT 1 FROM proxiima_core.live_memory m WHERE m.t = o.turn)
                    AS turn_stored
           FROM proxiima_core.decision_sentence_original o
          WHERE o.slot = ANY($1::uuid[]) AND o.owner_id = ANY($2::uuid[])",
    )
    .bind(slots)
    .bind(owners)
    .fetch_all(&mut *connection)
    .await
    .map_err(map_err)?;
    rows.into_iter()
        .map(|row| {
            let original = match row.columns.sentence(row.slot)? {
                None => Original::Deleted,
                Some(sentence) => Original::Held(SentenceOriginal {
                    sentence,
                    given: row.given,
                    turn: row.turn.map(MemoryId::new),
                    conversation_id: row.conversation_id,
                    turn_stored: row.turn_stored,
                }),
            };
            Ok((row.slot, original))
        })
        .collect()
}

#[derive(sqlx::FromRow)]
struct WhyRow {
    space_kind: Option<String>,
    previous: Option<Uuid>,
    previous_forgotten: Option<bool>,
    /// The sentences of a decision; `None` for any other memory.
    sentences: Option<Vec<Uuid>>,
    corrects: Option<Uuid>,
}

/// `read_owners` is the one owner predicate; row security repeats it. The
/// audience of a Goal reads the decision and none of its spaces, so every
/// sentence it gets is without words (`Proxiima.Decisions.shows`).
/// `decision_sentences::put_in_order` follows, for the order of the sentences.
/// The version before can be forgotten, as can the one that introduced a
/// sentence; the decision and its correction are live.
pub(crate) async fn why_rows_on_connection(
    connection: &mut PgConnection,
    _forgotten_too: &PgLifecycleScope,
    read_owners: &[OwnerId],
    memory: MemoryId,
) -> Result<WhyRows, StorageError> {
    let owners: Vec<Uuid> = read_owners.iter().map(|owner| owner.into_inner()).collect();
    let row: WhyRow = sqlx::query_as(
        "SELECT o.kind::text AS space_kind, before.t AS previous,
                before.forgotten AS previous_forgotten, s.sentences, d.corrects
           FROM (VALUES ($1::uuid)) AS named(t)
           LEFT JOIN proxiima_core.memory_including_forgotten m
                  ON m.t = named.t AND m.owner_id = ANY($2::uuid[])
           LEFT JOIN proxiima_core.owners o ON o.owner_id = m.owner_id
           LEFT JOIN LATERAL (
                SELECT p.t, p.forgotten_at IS NOT NULL AS forgotten
                  FROM proxiima_core.memory_including_forgotten p
                 WHERE p.handle = m.handle AND p.owner_id = m.owner_id AND p.t < m.t
                 ORDER BY p.t DESC LIMIT 1) before ON true
           LEFT JOIN proxiima_core.live_memory live ON live.t = named.t
           LEFT JOIN proxiima_core.decision_statement s ON s.t = live.t
           LEFT JOIN proxiima_core.decision_v1 d ON d.t = s.t",
    )
    .bind(memory.into_inner())
    .bind(&owners)
    .fetch_one(&mut *connection)
    .await
    .map_err(map_err)?;
    let space = row.space_kind.as_deref().map(space_kind).transpose()?;
    let previous = row.previous.map(|t| match row.previous_forgotten {
        Some(true) => PreviousVersion::Forgotten,
        Some(false) | None => PreviousVersion::Live(MemoryId::new(t)),
    });
    let Some(slots) = row.sentences else {
        return Ok(WhyRows {
            space,
            previous,
            ..WhyRows::default()
        });
    };
    let correction: Option<(Uuid, String)> = sqlx::query_as(
        "SELECT d.t, d.statement
           FROM proxiima_core.decision_v1 d
           JOIN proxiima_core.live_memory m ON m.t = d.t
           JOIN proxiima_core.memory_head h ON h.handle = m.handle AND h.t = m.t
          WHERE d.corrects = $1 AND m.owner_id = ANY($2::uuid[])
          ORDER BY d.t DESC
          LIMIT 1",
    )
    .bind(memory.into_inner())
    .bind(&owners)
    .fetch_optional(&mut *connection)
    .await
    .map_err(map_err)?;
    Ok(WhyRows {
        space,
        previous,
        decision: Some(DecisionRows {
            corrects: row.corrects.map(MemoryId::new),
            sentences: sentence_rows(connection, &owners, slots).await?,
        }),
        correction: correction.map(|(t, statement)| OwnCorrection {
            memory: MemoryId::new(t),
            statement,
        }),
    })
}

/// The sentences of each live decision among `memories`, as
/// [`why_rows_on_connection`] reads them.
pub(crate) async fn decision_sentences_on_connection(
    connection: &mut PgConnection,
    _forgotten_too: &PgLifecycleScope,
    read_owners: &[OwnerId],
    memories: &[MemoryId],
) -> Result<HashMap<MemoryId, Vec<SentenceRow>>, StorageError> {
    let owners: Vec<Uuid> = read_owners.iter().map(|owner| owner.into_inner()).collect();
    let memories: Vec<Uuid> = memories.iter().map(|memory| memory.into_inner()).collect();
    let listed: Vec<(Uuid, Vec<Uuid>)> = sqlx::query_as(
        "SELECT s.t, s.sentences
           FROM proxiima_core.decision_statement s
           JOIN proxiima_core.live_memory live ON live.t = s.t
          WHERE s.t = ANY($1::uuid[])",
    )
    .bind(&memories)
    .fetch_all(&mut *connection)
    .await
    .map_err(map_err)?;
    let mut slots: Vec<Uuid> = listed.iter().flat_map(|(_, slots)| slots.clone()).collect();
    slots.sort_unstable();
    slots.dedup();
    let sentences = sentence_rows(connection, &owners, slots).await?;
    let of = |slots: Vec<Uuid>| {
        let rows = sentences.iter().filter(|row| slots.contains(&row.slot));
        rows.cloned().collect()
    };
    Ok(listed
        .into_iter()
        .map(|(decision, slots)| (MemoryId::new(decision), of(slots)))
        .collect())
}

/// What `kind` of `proxiima_core.owners` names.
fn space_kind(kind: &str) -> Result<SpaceKind, StorageError> {
    match kind {
        "personal" => Ok(SpaceKind::Personal),
        "group" => Ok(SpaceKind::Group),
        other => Err(StorageError::Internal(format!(
            "unknown owner kind {other}"
        ))),
    }
}

async fn sentence_rows(
    connection: &mut PgConnection,
    owners: &[Uuid],
    slots: Vec<Uuid>,
) -> Result<Vec<SentenceRow>, StorageError> {
    let homes: Vec<HomeRow> = sqlx::query_as(
        "SELECT s.slot, s.owner_id AS space, m.handle AS series, s.words, s.speaker, s.proof,
                s.said_at, s.tool, s.answers, s.recorded_apart
           FROM proxiima_core.decision_sentence s
           JOIN proxiima_core.memory_including_forgotten m ON m.t = s.t
          WHERE s.slot = ANY($1::uuid[]) AND s.owner_id = ANY($2::uuid[])",
    )
    .bind(&slots)
    .bind(owners)
    .fetch_all(&mut *connection)
    .await
    .map_err(map_err)?;
    let mut originals = originals(connection, owners, &slots).await?;
    let mut held = HashMap::with_capacity(homes.len());
    for row in homes {
        let home = SentenceHome {
            space: OwnerId::new(row.space),
            series: row.series,
        };
        held.insert(row.slot, (home, row.columns.sentence(row.slot)?));
    }
    Ok(slots
        .into_iter()
        .map(|slot| {
            let (home, given) = held.remove(&slot).unzip();
            SentenceRow {
                slot,
                home,
                given: given.flatten(),
                original: originals.remove(&slot),
            }
        })
        .collect())
}
