//! What stands around one memory, and the conversation turns a quote is
//! looked for in.

use std::collections::HashMap;

use proxiima_core::verbs::decision::{
    CONVERSATION_WINDOW, DecisionRows, Original, OwnCorrection, PreviousVersion, SentenceOriginal,
    SentenceRow, SpaceKind, StoredTurn, TurnsWanted, WhyRows,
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
/// (`Proxiima.Decisions.mayHoldTheRest`): all of the space `$1`, and those
/// `$3` recorded that another space of `$4` holds. What somebody else recorded
/// there changes nothing, for a changed proof would tell that it exists. Only
/// a live turn of the space `$1` that `$3` recorded is `usable`. The others
/// count, and the query never returns them.
macro_rules! talk {
    ($conversation:literal, $wanted:literal) => {
        concat!(
            "WITH said AS (
                 SELECT m.t, m.\"by\", m.via, m.occurred_at,
                        m.forgotten_at IS NULL AND m.owner_id = $1 AND m.\"by\" = $3 AS usable,
                        proxiima_core.memory_created_at(m.t) AS created_at, u.speaker,
                        m.occurred_at = proxiima_core.memory_created_at(m.t) AS untimed
                   FROM proxiima_core.utterance_v1 u
                   JOIN proxiima_core.memory_including_forgotten m ON m.t = u.t
                  WHERE (m.owner_id = $1 OR (m.owner_id = ANY($4::uuid[]) AND m.\"by\" = $3))
                    AND u.conversation_id = ",
            $conversation,
            "), talk AS (
                 SELECT said.*,
                        count(*) OVER (PARTITION BY speaker, occurred_at) > 1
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
    owner: OwnerId,
    read_owners: &[OwnerId],
    writer: Uuid,
    wanted: TurnsWanted<'_>,
) -> Result<Vec<StoredTurn>, StorageError> {
    let read_owners: Vec<Uuid> = read_owners.iter().map(|owner| owner.into_inner()).collect();
    let lifecycle = PgLifecycleScope::enter(&mut *connection).await?;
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
        // of two turns with one time the agent's may be the earlier one.
        TurnsWanted::Next(turn) => sqlx::query_as(talk!(
            "(SELECT conversation_id FROM proxiima_core.utterance_v1 WHERE t = $2)",
            "SELECT n.* FROM talk n JOIN talk named ON named.t = $2
              WHERE n.t <> named.t
                AND ((n.occurred_at, n.t) > (named.occurred_at, named.t)
                     OR (n.occurred_at = named.occurred_at AND n.speaker = named.speaker))
              ORDER BY n.occurred_at, n.speaker = 'user', n.t LIMIT 1"
        ))
        .bind(owner.into_inner())
        .bind(turn.into_inner())
        .bind(writer)
        .bind(&read_owners),
    };
    let rows: Result<Vec<TurnRow>, _> = query.fetch_all(&mut *connection).await.map_err(map_err);
    let mut rows = lifecycle.finish(connection, rows).await?;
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

#[derive(sqlx::FromRow)]
struct FilledRow {
    slot: Uuid,
    words: String,
    speaker: String,
    proof: String,
    said_at: Option<OffsetDateTime>,
    tool: Option<String>,
    answers: Option<Uuid>,
    recorded_apart: bool,
}

impl FilledRow {
    fn sentence(self) -> Result<Sentence, StorageError> {
        let unknown = |column: &str, value: &str| {
            StorageError::Internal(format!("sentence {} has {column} {value}", self.slot))
        };
        Ok(Sentence {
            speaker: SentenceSpeaker::parse(&self.speaker)
                .ok_or_else(|| unknown("speaker", &self.speaker))?,
            proof: SentenceProof::parse(&self.proof)
                .ok_or_else(|| unknown("proof", &self.proof))?,
            words: self.words,
            said_at: self.said_at,
            tool: ConversationTool::from(self.tool),
            answers: self.answers,
            recorded_apart: self.recorded_apart,
        })
    }
}

#[derive(sqlx::FromRow)]
struct OriginalRow {
    #[sqlx(flatten)]
    filled: FilledRow,
    given: bool,
    turn: Option<Uuid>,
    conversation_id: Option<String>,
    turn_stored: bool,
}

/// `read_owners` is the one owner predicate; row security repeats it. The
/// audience of a Goal reads the decision and none of its spaces, so every
/// sentence it gets is without words (`Proxiima.Decisions.shows`).
pub(crate) async fn why_rows_on_connection(
    connection: &mut PgConnection,
    read_owners: &[OwnerId],
    memory: MemoryId,
) -> Result<WhyRows, StorageError> {
    let owners: Vec<Uuid> = read_owners.iter().map(|owner| owner.into_inner()).collect();
    let (space, previous) = around(connection, &owners, memory).await?;
    let decision: Option<(Vec<Uuid>, Option<Uuid>)> = sqlx::query_as(
        "SELECT s.sentences, d.corrects
           FROM proxiima_core.decision_statement s
           LEFT JOIN proxiima_core.decision_v1 d ON d.t = s.t
          WHERE s.t = $1",
    )
    .bind(memory.into_inner())
    .fetch_optional(&mut *connection)
    .await
    .map_err(map_err)?;
    let Some((slots, corrects)) = decision else {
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
            corrects: corrects.map(MemoryId::new),
            sentences: sentence_rows(connection, &owners, slots).await?,
        }),
        correction: correction.map(|(t, statement)| OwnCorrection {
            memory: MemoryId::new(t),
            statement,
        }),
    })
}

/// The space that holds the memory and the version before it, forgotten ones
/// included, for a reader of that space.
async fn around(
    connection: &mut PgConnection,
    owners: &[Uuid],
    memory: MemoryId,
) -> Result<(Option<SpaceKind>, Option<PreviousVersion>), StorageError> {
    let lifecycle = PgLifecycleScope::enter(&mut *connection).await?;
    let row = sqlx::query_as::<_, (String, Option<Uuid>, Option<bool>)>(
        "SELECT o.kind::text, previous.t, previous.forgotten
           FROM proxiima_core.memory_including_forgotten m
           JOIN proxiima_core.owners o ON o.owner_id = m.owner_id
           LEFT JOIN LATERAL (
                SELECT p.t, p.forgotten_at IS NOT NULL AS forgotten
                  FROM proxiima_core.memory_including_forgotten p
                 WHERE p.handle = m.handle AND p.owner_id = m.owner_id AND p.t < m.t
                 ORDER BY p.t DESC LIMIT 1) previous ON true
          WHERE m.t = $1 AND m.owner_id = ANY($2::uuid[])",
    )
    .bind(memory.into_inner())
    .bind(owners)
    .fetch_optional(&mut *connection)
    .await
    .map_err(map_err);
    let Some((kind, previous, forgotten)) = lifecycle.finish(connection, row).await? else {
        return Ok((None, None));
    };
    let space = match kind.as_str() {
        "personal" => SpaceKind::Personal,
        "group" => SpaceKind::Group,
        other => {
            return Err(StorageError::Internal(format!(
                "unknown owner kind {other}"
            )));
        }
    };
    Ok((
        Some(space),
        previous.map(|t| {
            if forgotten == Some(true) {
                PreviousVersion::Forgotten
            } else {
                PreviousVersion::Live(MemoryId::new(t))
            }
        }),
    ))
}

/// The sentences `slots`, in the order said: by the places of the originals
/// the reader holds, and the others by the number of their row.
async fn sentence_rows(
    connection: &mut PgConnection,
    owners: &[Uuid],
    slots: Vec<Uuid>,
) -> Result<Vec<SentenceRow>, StorageError> {
    let slots: Vec<Uuid> = sqlx::query_scalar(
        "SELECT listed.slot FROM unnest($1::uuid[]) AS listed(slot)
           LEFT JOIN proxiima_core.decision_sentence s
             ON s.slot = listed.slot AND s.owner_id = ANY($2::uuid[])
           LEFT JOIN proxiima_core.decision_sentence_original o
             ON o.slot = listed.slot AND o.owner_id = ANY($2::uuid[])
          ORDER BY o.place, s.\"position\", listed.slot",
    )
    .bind(&slots)
    .bind(owners)
    .fetch_all(&mut *connection)
    .await
    .map_err(map_err)?;
    let filled: Vec<FilledRow> = sqlx::query_as(
        "SELECT slot, words, speaker, proof, said_at, tool, answers, recorded_apart
           FROM proxiima_core.decision_sentence
          WHERE slot = ANY($1::uuid[]) AND owner_id = ANY($2::uuid[]) AND words IS NOT NULL",
    )
    .bind(&slots)
    .bind(owners)
    .fetch_all(&mut *connection)
    .await
    .map_err(map_err)?;
    let originals: Vec<OriginalRow> = sqlx::query_as(
        "SELECT o.slot, o.words, o.speaker, o.proof, o.said_at, o.tool, o.answers,
                o.recorded_apart, o.given, o.turn, o.conversation_id,
                EXISTS (SELECT 1 FROM proxiima_core.live_memory m WHERE m.t = o.turn)
                    AS turn_stored
           FROM proxiima_core.decision_sentence_original o
          WHERE o.slot = ANY($1::uuid[]) AND o.owner_id = ANY($2::uuid[]) AND o.words IS NOT NULL",
    )
    .bind(&slots)
    .bind(owners)
    .fetch_all(&mut *connection)
    .await
    .map_err(map_err)?;
    let deleted: Vec<Uuid> = sqlx::query_scalar(
        "SELECT slot FROM proxiima_core.decision_sentence_original
          WHERE slot = ANY($1::uuid[]) AND owner_id = ANY($2::uuid[]) AND words IS NULL",
    )
    .bind(&slots)
    .bind(owners)
    .fetch_all(&mut *connection)
    .await
    .map_err(map_err)?;
    let mut given = HashMap::new();
    for row in filled {
        given.insert(row.slot, row.sentence()?);
    }
    let mut kept: HashMap<_, _> = deleted
        .into_iter()
        .map(|slot| (slot, Original::Deleted))
        .collect();
    for row in originals {
        kept.insert(
            row.filled.slot,
            Original::Held(SentenceOriginal {
                sentence: row.filled.sentence()?,
                given: row.given,
                turn: row.turn.map(MemoryId::new),
                conversation_id: row.conversation_id,
                turn_stored: row.turn_stored,
            }),
        );
    }
    Ok(slots
        .into_iter()
        .map(|slot| SentenceRow {
            slot,
            given: given.remove(&slot),
            original: kept.remove(&slot),
        })
        .collect())
}
