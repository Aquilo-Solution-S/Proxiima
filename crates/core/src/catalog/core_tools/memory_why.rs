//! The whole why of one memory: the sentences a decision rests on, what it
//! replaced and what came of it.

use std::num::NonZeroUsize;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::engine::row_reader::RowReader;
use crate::read_models::MemorySnapshot;
use crate::storage_ports::other_stores::ReadAt;
use crate::verbs::decision::{DecisionRows, PreviousVersion, SentenceRow, Shown, SpaceKind};
use crate::verbs::query::{QueryRequest, SupersessionStatus};
use crate::{
    ConversationTool, DecisionV1, EdgeScope, EntityKind, FactPayload, InboundPinFilter,
    InboundPinQuery, MemoryId, PinTargetKind, SentenceProof, SentenceSpeaker, ToolCtx, ToolError,
};

const CAME_OF_MAX: u32 = crate::ledger!(Proxiima.Decisions.cameOfMax);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryWhyArgs {
    pub memory: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct MemoryWhyOutput {
    /// Null for a memory that is no decision.
    pub decision: Option<WhyDecision>,
    pub sentences: WhySentences,
    /// The version before this one.
    pub replaced: WhyReplaced,
    /// Memories and current Goals with a declared link to this version, the
    /// newest first. Only what the reader can read, without a count of the
    /// rest.
    pub came_of: WhyCameOf,
    /// Whether any list of this answer was cut. The sentences never are.
    pub cut: bool,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct WhyDecision {
    pub handle: Uuid,
    pub schema_id: String,
    pub statement: String,
    #[serde(with = "time::serde::rfc3339")]
    #[schemars(with = "String")]
    pub decided_at: OffsetDateTime,
    pub visible_to: VisibleTo,
    /// On a private correction: the group's version it corrects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corrects: Option<Corrected>,
    /// The reader's own private correction of this version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub your_correction: Option<Statement>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct VisibleTo {
    pub kind: VisibleToKind,
    /// The owner of the space. The host knows its name.
    pub owner: Uuid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum VisibleToKind {
    /// One person's own space.
    Person,
    Group,
    /// The reader sees it through a Goal it is published to.
    Goal,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct Corrected {
    pub handle: Uuid,
    /// Whether it is still the newest version; null when the reader can no
    /// longer read it.
    pub is_head: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct Statement {
    pub handle: Uuid,
    pub statement: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum WhySentences {
    Recorded {
        /// How many sentences of this version the reader may not read: one
        /// bare count.
        not_readable: usize,
        /// How many sentences of this version the reader said and deleted.
        /// Absent when there is none; nobody else is told.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deleted: Option<NonZeroUsize>,
        /// The sentences the reader may read, in the order said. A noted one
        /// stands at the time it was written down.
        items: Vec<WhySentence>,
    },
    NoneRecorded,
    NotADecision,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct WhySentence {
    /// The quote. A proven one stands so in its stored turn and is whole,
    /// unless another piece of a long message was never stored. A noted one
    /// can begin or end mid-sentence.
    pub text: String,
    /// `person` or `agent`, as the recorder of the turn declared it.
    pub speaker: SentenceSpeaker,
    /// `proven`: stands in a stored turn. `noted`: the agent wrote it down
    /// and no stored turn holds it yet. `typed`: the person typed it into the
    /// card, attested by the host. `proven` does not say who said it.
    pub proof: SentenceProof,
    /// Null when unknown, never the time of storing.
    #[serde(with = "time::serde::rfc3339::option")]
    #[schemars(with = "Option<String>")]
    pub said_at: Option<OffsetDateTime>,
    /// Null when unknown.
    pub tool: Option<String>,
    /// Position in this list of the question this sentence answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answers: Option<usize>,
    /// `true` when a host attested that another session than the quoting one
    /// recorded the turn; absent when the server cannot tell. It is never a
    /// statement that the person said it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_apart: Option<bool>,
    #[serde(flatten)]
    pub yours: Option<YourSentence>,
}

/// What only the sayer of a sentence gets.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct YourSentence {
    /// The id that names this sentence. Only its sayer gets it.
    pub sentence: Uuid,
    /// Whether the group that holds the decision has this sentence. Only its
    /// sayer gets it.
    pub given: bool,
    /// The stored turn. Only the sayer gets it.
    pub turn: Option<Uuid>,
    /// The conversation of the turn. Only the sayer gets it.
    pub conversation: Option<String>,
    /// Whether the turn is still stored. Only the sayer gets it.
    pub turn_stored: bool,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum WhyReplaced {
    None,
    Readable {
        handle: Uuid,
        statement: String,
        #[serde(with = "time::serde::rfc3339")]
        #[schemars(with = "String")]
        held_until: OffsetDateTime,
    },
    /// There was one, and it was forgotten.
    Gone,
    /// The reader cannot read whether there was one.
    NotReadable,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct WhyCameOf {
    pub cut: bool,
    pub items: Vec<CameOf>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct CameOf {
    pub handle: Uuid,
    pub kind: EntityKind,
    pub title: String,
    #[serde(with = "time::serde::rfc3339")]
    #[schemars(with = "String")]
    pub at: OffsetDateTime,
}

/// On an answer that shows the decision `memory` without its reasons: the
/// address that reads them. `None` for a memory that is no decision, and for a
/// caller whose tool scope has no such resource.
pub(super) fn why_uri(ctx: &ToolCtx, schema_id: &str, memory: Uuid) -> Option<String> {
    const WHY: &crate::spiice::ResourceContract =
        crate::spiice::spiice0::resource(crate::protocol::resource::MEMORY_WHY);
    let offered = || {
        let why = crate::ScopeKey::Resource(WHY.key());
        ctx.authz().tool_scope().allows(&why)
    };
    (schema_id == DecisionV1::SCHEMA_ID && offered())
        .then(|| WHY.uri_template.replace("{id}", &memory.to_string()))
}

/// Read the whole why of one exact memory version.
///
/// # Errors
/// Returns malformed selectors, absent or unreadable memories, and storage
/// failures.
pub async fn memory_why(ctx: ToolCtx, args: MemoryWhyArgs) -> Result<MemoryWhyOutput, ToolError> {
    let memory = ctx.resolve_memory(&args.memory)?;
    if crate::memory_store_number(memory.into_inner()) != ctx.engine().store_number() {
        return Err(ToolError::InvalidInput(
            "why requires a local memory version".into(),
        ));
    }
    let reader = ctx.engine().row_reader(ctx.authz()).await?;
    let snapshot = snapshot(&reader, memory, ReadAt::Version).await?;
    let rows = reader.why_rows(memory).await?;
    let replaced = match (rows.space, rows.previous) {
        (None, _) => WhyReplaced::NotReadable,
        (Some(_), None) => WhyReplaced::None,
        (Some(_), Some(PreviousVersion::Forgotten)) => WhyReplaced::Gone,
        (Some(_), Some(PreviousVersion::Live(previous))) => {
            let previous = self::snapshot(&reader, previous, ReadAt::Version).await?;
            WhyReplaced::Readable {
                handle: previous.memory_id.into_inner(),
                statement: headline(&previous),
                held_until: decided_at(&snapshot),
            }
        }
    };
    let (decision, sentences) = match (statement(&snapshot), rows.decision) {
        (Some(decided), Some(decision)) => (
            Some(WhyDecision {
                handle: memory.into_inner(),
                schema_id: snapshot.schema_id.as_str().to_owned(),
                statement: decided.statement.clone(),
                decided_at: decided_at(&snapshot),
                visible_to: VisibleTo {
                    kind: match rows.space {
                        Some(SpaceKind::Personal) => VisibleToKind::Person,
                        Some(SpaceKind::Group) => VisibleToKind::Group,
                        None => VisibleToKind::Goal,
                    },
                    owner: snapshot.owner.into_inner(),
                },
                corrects: match decision.corrects {
                    None => None,
                    Some(corrected) => Some(Corrected {
                        handle: corrected.into_inner(),
                        is_head: is_head(&reader, corrected).await?,
                    }),
                },
                your_correction: rows.correction.map(|own| Statement {
                    handle: own.memory.into_inner(),
                    statement: own.statement,
                }),
            }),
            sentences(&decision),
        ),
        _ => (None, WhySentences::NotADecision),
    };
    let came_of = came_of(&reader, memory).await?;
    Ok(MemoryWhyOutput {
        decision,
        sentences,
        replaced,
        cut: came_of.cut,
        came_of,
    })
}

pub(super) async fn snapshot(
    reader: &RowReader<'_>,
    memory: MemoryId,
    at: ReadAt,
) -> Result<MemorySnapshot, ToolError> {
    reader
        .get_memory(&crate::GetMemoryReadRequest {
            memory_id: memory,
            neighbor_edges: crate::NeighborEdges::None,
            at,
        })
        .await?
        .memory
        .ok_or_else(|| ToolError::memory_not_found(memory.into_inner()))
}

async fn is_head(reader: &RowReader<'_>, memory: MemoryId) -> Result<Option<bool>, ToolError> {
    match snapshot(reader, memory, ReadAt::SeriesHead).await {
        Ok(head) => Ok(Some(head.memory_id == memory)),
        Err(error) if error.kind() == crate::catalog::ToolErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn statement(snapshot: &MemorySnapshot) -> Option<&DecisionV1> {
    snapshot.payload.as_ref()?.downcast_ref()
}

fn decided_at(snapshot: &MemorySnapshot) -> OffsetDateTime {
    snapshot.occurred_at.unwrap_or(snapshot.created_at)
}

/// What a memory says in one line: a decision's whole statement, else its
/// title.
fn headline(snapshot: &MemorySnapshot) -> String {
    statement(snapshot)
        .map(|decision| decision.statement.clone())
        .or_else(|| snapshot.payload.as_ref()?.display().title)
        .or_else(|| snapshot.text.as_deref().map(crate::cut_title))
        .unwrap_or_default()
}

/// The sentences this reader may read, in the order said, a count of those
/// they deleted and a bare count of the others. `answers` counts the shown
/// ones alone (`Proxiima.Decisions.shows`).
fn sentences(rows: &DecisionRows) -> WhySentences {
    if rows.sentences.is_empty() {
        return WhySentences::NoneRecorded;
    }
    let (mut shown, mut deleted) = (Vec::new(), 0);
    for row in &rows.sentences {
        match row.shown() {
            Shown::Words(sentence) => shown.push((row, sentence)),
            Shown::Deleted => deleted += 1,
            Shown::CountOnly => {}
        }
    }
    WhySentences::Recorded {
        not_readable: rows.sentences.len() - shown.len() - deleted,
        deleted: NonZeroUsize::new(deleted),
        items: shown
            .iter()
            .map(|(row, sentence)| WhySentence {
                text: sentence.words.clone(),
                speaker: sentence.speaker,
                proof: sentence.proof,
                said_at: sentence.said_at,
                tool: tool_name(sentence.tool),
                answers: sentence
                    .answers
                    .and_then(|question| shown.iter().position(|(row, _)| row.slot == question)),
                recorded_apart: sentence.recorded_apart.then_some(true),
                yours: yours(row),
            })
            .collect(),
    }
}

pub(super) fn tool_name(tool: ConversationTool) -> Option<String> {
    tool.into()
}

fn yours(row: &SentenceRow) -> Option<YourSentence> {
    let original = row.held()?;
    Some(YourSentence {
        sentence: row.slot,
        given: original.given,
        turn: original.turn.map(MemoryId::into_inner),
        conversation: original.conversation_id.clone(),
        turn_stored: original.turn_stored,
    })
}

async fn came_of(reader: &RowReader<'_>, memory: MemoryId) -> Result<WhyCameOf, ToolError> {
    let pins = reader
        .inbound_pin_nodes(InboundPinQuery {
            targets: &[memory],
            kind: InboundPinFilter::Scope(EdgeScope::Structural),
            owner: None,
            memory_kind: None,
            supersession: SupersessionStatus::HeadsOnly,
            after: None,
            limit: CAME_OF_MAX + 1,
            target_kind: PinTargetKind::Memory,
        })
        .await?;
    let memories = reader
        .get_memories(&crate::GetMemoriesReadRequest {
            memory_ids: pins.iter().map(|pin| pin.id).collect(),
        })
        .await?
        .memories;
    let mut goals = QueryRequest::readable();
    goals.entity_kind = Some(EntityKind::Goal);
    goals.goal_memory_pins = vec![memory];
    goals.include_payloads = false;
    goals.limit = CAME_OF_MAX + 1;
    let goals = reader.query(&goals).await?.goals;
    let mut items: Vec<_> = memories
        .iter()
        .map(|memory| CameOf {
            handle: memory.memory_id.into_inner(),
            kind: memory.kind,
            title: headline(memory),
            at: memory.created_at,
        })
        .chain(goals.into_iter().map(|goal| CameOf {
            handle: goal.id.into_inner(),
            kind: EntityKind::Goal,
            title: goal.title,
            at: goal.changed_at,
        }))
        .collect();
    items.sort_by_key(|item| std::cmp::Reverse((item.at, item.handle)));
    let cut = items.len() > CAME_OF_MAX as usize;
    items.truncate(CAME_OF_MAX as usize);
    Ok(WhyCameOf { cut, items })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Sentence;
    use crate::verbs::decision::{Original, SentenceOriginal};
    use serde_json::{Value, json};

    fn sentence(words: &str, answers: Option<u128>) -> Sentence {
        Sentence {
            words: words.into(),
            speaker: SentenceSpeaker::Person,
            proof: SentenceProof::Proven,
            said_at: None,
            tool: ConversationTool::Unknown,
            answers: answers.map(Uuid::from_u128),
            recorded_apart: false,
        }
    }

    /// The row as a reader of the space that holds it gets it.
    fn row(slot: u128, given: Option<Sentence>) -> SentenceRow {
        SentenceRow {
            slot: Uuid::from_u128(slot),
            home: None,
            given,
            original: None,
        }
    }

    fn answer(sentences: Vec<SentenceRow>) -> Value {
        let rows = DecisionRows {
            corrects: None,
            sentences,
        };
        serde_json::to_value(super::sentences(&rows)).unwrap()
    }

    #[test]
    fn decision_shown_sentences_match_ledger_vectors() {
        let vectors: Value =
            serde_json::from_str(include_str!("../../../tests/ledger_vectors.json")).unwrap();
        for case in vectors["Proxiima.Decisions.shows"].as_array().unwrap() {
            let words = sentence("Make it 15.", None);
            let filled = match case["in"][0].as_str().unwrap() {
                "filled" => true,
                "blank" => false,
                other => panic!("unknown sentence {other}"),
            };
            let original = |sentence| match case["in"][1].as_str().unwrap() {
                "held" => Original::Held(SentenceOriginal {
                    sentence,
                    given: filled,
                    turn: None,
                    conversation_id: None,
                    turn_stored: false,
                }),
                "deleted" => Original::Deleted,
                other => panic!("unknown original {other}"),
            };
            let (reads_space, sayer) = match case["in"][2].as_str().unwrap() {
                "sayer" => (true, true),
                "spaceReader" => (true, false),
                "goalAudience" => (false, false),
                other => panic!("unknown reader {other}"),
            };
            let row = SentenceRow {
                slot: Uuid::from_u128(1),
                home: None,
                given: (filled && reads_space).then(|| words.clone()),
                original: sayer.then(|| original(words)),
            };
            let shown = match row.shown() {
                Shown::Words(_) => "words",
                Shown::Deleted => "deleted",
                Shown::CountOnly => "countOnly",
            };
            assert_eq!(case["out"], shown, "{case}");
        }
    }

    /// Three sentences, the first withheld, then a question and its "Yes.".
    #[test]
    fn decision_answers_count_the_shown_sentences_alone() {
        let question = || row(2, Some(sentence("Open until 17:00?", None)));
        let yes = || row(3, Some(sentence("Yes.", Some(2))));
        let with_withheld = answer(vec![question(), row(1, None), yes()]);
        assert_eq!(with_withheld["items"][1]["answers"], 0);
        assert_eq!(with_withheld["items"][0].get("answers"), None);
        let mut without = answer(vec![question(), yes()]);
        assert_eq!(without["not_readable"], 0);
        without["not_readable"] = json!(1);
        assert_eq!(with_withheld, without, "no gap shows");
    }

    #[test]
    fn decision_sentence_tells_an_unknown_tool_and_time_as_null() {
        let shown = answer(vec![row(1, Some(sentence("Make it 15.", None)))]);
        assert_eq!(
            shown,
            json!({"state": "recorded", "not_readable": 0, "items": [{
                "text": "Make it 15.", "speaker": "person", "proof": "proven",
                "said_at": null, "tool": null
            }]})
        );
        assert_eq!(answer(Vec::new()), json!({"state": "none_recorded"}));
    }
}
