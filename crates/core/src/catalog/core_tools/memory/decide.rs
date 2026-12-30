//! `core_decide`: a decision with the exact sentences it rests on.
//!
//! Every row it writes belongs to the caller's own space. A decision a group
//! holds is corrected by a private one that names it
//! (`Proxiima.Decisions.a_write_without_a_share_changes_nothing_a_group_reads`).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

use super::super::memory_spaces::own_space_to_write;
use super::util::{
    fingerprint_revised_version, parse_conversation_id, parse_idempotency_key,
    parse_revised_version,
};
use crate::catalog::{OmittedSpace, Replay, ToolEffect, validate_trimmed_len};
use crate::error::{ErrorCode, ProtocolError};
use crate::memory::proof::{
    NOT_FOUND, Proven, Question, Quotation, Quoting, Standing, proven, start_in,
};
use crate::memory::quote::{AnchorRefusal, around_anchor, normalized};
use crate::protocol::tool as protocol_tool;
use crate::verbs::decision::{DecisionRows, Original, SentenceOriginal, StoredTurn, TurnsWanted};
use crate::verbs::fact_ingest::FactWriteCommand;
use crate::{
    AuthzContext, ConversationTool, DecisionBasis, DecisionV1, FactPayload, MemoryId, MemoryKind,
    NewSentence, OwnerId, RequestKey, RevisedVersion, Sentence, SentencePlace, SentenceProof,
    SentenceSpeaker, SidecarPayload, Tool, ToolCtx, ToolError, WriterAttribution,
};

const STATEMENT_MAX: usize = crate::ledger!(Proxiima.Memory.claimMax);
const SENTENCE_MAX: usize = crate::ledger!(Proxiima.Decisions.sentenceMax);
const SENTENCE_MAX_CHARS: usize = crate::ledger!(Proxiima.Decisions.sentenceMaxChars);
const SOURCE_ID: &str = "core/decide";
const NOTE_STANDS: &str = "If a note says otherwise, it still stands: replace it with \
                           core_remember and `supersedes`, so that no outdated one is left.";

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DecideArgs {
    #[schemars(
        length(min = 1, max = STATEMENT_MAX),
        description = format!("What holds from now on in one sentence. {} Add no scope, condition or reason its sentences lack.", super::trimmed_doc(STATEMENT_MAX))
    )]
    pub statement: String,
    #[serde(default)]
    #[schemars(
        length(max = SENTENCE_MAX),
        description = format!("Quote the choice and reason in order, even from earlier messages, with the question before its \"yes\". Up to {SENTENCE_MAX} sentences including your retained ones, at most {SENTENCE_MAX_CHARS} characters per sentence.")
    )]
    pub rests_on: Vec<RestsOn>,
    #[serde(default)]
    #[schemars(
        description = "The newest version of the decision this replaces or takes back. Its sentences are kept. A group does not see its decision corrected."
    )]
    pub supersedes: Option<String>,
    #[serde(default)]
    #[schemars(description = "With `supersedes`: ids of sentences to leave out.")]
    pub drop: Vec<String>,
    #[serde(default)]
    #[schemars(
        length(min = 1, max = crate::IdempotencyKey::MAX_CHARS),
        description = super::replay_key_doc()
    )]
    pub idempotency_key: Option<String>,
}

/// One sentence: `said` with `speaker`, or `turn` with `anchor`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RestsOn {
    #[serde(default)]
    #[schemars(description = "The whole sentence, word for word, without a stored turn.")]
    pub said: Option<String>,
    #[serde(default)]
    #[schemars(description = "Who said it. `said` needs it, a turn knows it.")]
    pub speaker: Option<SentenceSpeaker>,
    #[serde(default)]
    #[schemars(
        description = "With `said`: its conversation, only when you know it. Its stored turn proves the sentence."
    )]
    pub conversation_id: Option<String>,
    #[serde(default)]
    #[schemars(description = "UUID of a stored turn in your own space.")]
    pub turn: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "With `turn`: words that stand in it once. Their whole sentence is kept."
    )]
    pub anchor: Option<String>,
    #[serde(default)]
    #[schemars(description = "Position in this list, from 0, of the question it answers.")]
    pub answers: Option<usize>,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum DecideOutput {
    Recorded(DecideRecorded),
    Refused(DecideRefused),
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct DecideRecorded {
    pub handle: String,
    pub idempotent_replay: bool,
    /// Present (true) only on a replay of a decision that has been forgotten.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub forgotten: bool,
    /// The version of your own space this one replaced.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded: Option<String>,
    /// The group's version this private decision corrects.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub corrects: Option<String>,
    /// Present (true) with `corrects`: the group sees nothing of it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub private: bool,
    /// Your sentences of this version, in the order said.
    pub sentences: Vec<RecordedSentence>,
    /// What is left to do: a decision replaces a decision, so a note that says
    /// otherwise stands until it is replaced too. Absent for a call that named
    /// `supersedes`, on a replay, and for a caller without `core_remember`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before_you_answer: Option<&'static str>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct RecordedSentence {
    /// Names the sentence in `drop`.
    pub sentence: Uuid,
    pub proof: SentenceProof,
    pub speaker: SentenceSpeaker,
    pub text: String,
}

/// Nothing was written. Mend the named items and call again.
#[derive(Debug, Serialize, JsonSchema)]
pub struct DecideRefused {
    /// Always false.
    pub recorded: bool,
    pub refusals: Vec<DecideRefusal>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct DecideRefusal {
    /// Position in `rests_on`. Absent when the whole call is refused.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item: Option<usize>,
    pub code: RefusalCode,
    /// With `head_moved`: the newest version.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<Uuid>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RefusalCode {
    /// The anchor does not stand in the turn, or `speaker` did not say it.
    QuoteNotFound,
    /// The anchor stands in the turn more than once. Give more words.
    QuoteAmbiguous,
    /// No turn you recorded in your own space, or one that was deleted or
    /// forgotten while this call ran.
    TurnNotUsable,
    SentenceTooLong,
    /// The version would rest on too many of your sentences, the kept ones
    /// included.
    TooManySentences,
    /// `supersedes` is not the newest version.
    HeadMoved,
    /// `drop` names a question but keeps its answer.
    QuestionDropped,
}

/// Why a decision was not written.
#[derive(Debug)]
enum Stop {
    Refused(Vec<DecideRefusal>),
    Failed(ToolError),
}

impl From<ToolError> for Stop {
    fn from(error: ToolError) -> Self {
        Self::Failed(error)
    }
}

impl From<ProtocolError> for Stop {
    fn from(error: ProtocolError) -> Self {
        Self::Failed(error.into())
    }
}

impl Stop {
    fn whole(code: RefusalCode, head: Option<MemoryId>) -> Self {
        Self::Refused(vec![DecideRefusal {
            item: None,
            code,
            head: head.map(MemoryId::into_inner),
        }])
    }
}

#[derive(Debug)]
pub struct DecideTool;

impl Tool for DecideTool {
    const OPEN_WORLD: bool = false;
    const NAME: &'static str = protocol_tool::CORE_DECIDE;
    const TITLE: &'static str = "Record a decision";
    const DESCRIPTION: &'static str = "Save a decision the person made, or a new rule or change of their own from now on or from a date, even if they never say \"decide\". Quote the choice and its reason. It goes to your own space; read it with proxiima://memory/{id}/why.";
    const EFFECT: Option<ToolEffect> = Some(ToolEffect::Additive(Replay::NonIdempotent));
    const OMITTED_SPACE: OmittedSpace = OmittedSpace::Own;
    type Args = DecideArgs;
    type Output = DecideOutput;

    fn call(
        ctx: ToolCtx,
        args: DecideArgs,
    ) -> futures::future::BoxFuture<'static, Result<DecideOutput, ToolError>> {
        Box::pin(async move {
            let owner = own_space_to_write(&ctx)?;
            let authz = ctx
                .authz()
                .clone()
                .narrowed_to_owner(owner)
                .ok_or_else(|| ToolError::NotAuthorized(Self::NAME.into()))?
                .without_read_set();
            let decision = ParsedDecision::parse(args)?;
            let written = match write(&ctx, &authz, owner, &decision).await {
                Ok(written) => Ok(written),
                Err(stop) => ctx
                    .engine()
                    .replay_or(
                        &authz,
                        &owner,
                        MemoryKind::Fact,
                        Some(&decision.request),
                        stop,
                    )
                    .await
                    .map(|replay| Written::replay(replay.memory_id, replay.forgotten)),
            };
            match written {
                Ok(written) => recorded(&ctx, &decision, written)
                    .await
                    .map(DecideOutput::Recorded),
                Err(Stop::Refused(refusals)) => Ok(DecideOutput::Refused(DecideRefused {
                    recorded: false,
                    refusals,
                })),
                Err(Stop::Failed(error)) => Err(error),
            }
        })
    }
}

/// A decision write as its arguments alone say it.
struct ParsedDecision {
    statement: String,
    items: Vec<Item>,
    named: Option<MemoryId>,
    drop: Vec<Uuid>,
    request: RequestKey,
}

struct Item {
    source: Source,
    /// An earlier item.
    answers: Option<usize>,
}

enum Source {
    Said {
        words: String,
        speaker: SentenceSpeaker,
        conversation_id: Option<String>,
    },
    Turn {
        turn: MemoryId,
        anchor: String,
        /// Whom the caller takes for the speaker. The turn knows it.
        taken_for: Option<SentenceSpeaker>,
    },
}

impl Source {
    /// Whether `stored` is the sentence this names.
    fn says(&self, stored: &SentenceOriginal) -> bool {
        let words = normalized(&stored.sentence.words);
        match self {
            Self::Said {
                words: said,
                speaker,
                ..
            } => stored.sentence.speaker == *speaker && words == normalized(said),
            Self::Turn {
                turn,
                anchor,
                taken_for,
            } => {
                stored.turn.is_none_or(|stored| stored == *turn)
                    && taken_for.is_none_or(|speaker| speaker == stored.sentence.speaker)
                    && words.contains(&normalized(anchor))
            }
        }
    }
}

impl ParsedDecision {
    fn parse(args: DecideArgs) -> Result<Self, ToolError> {
        let statement = validate_trimmed_len("statement", &args.statement, STATEMENT_MAX)?;
        let named = parse_revised_version(args.supersedes.as_deref(), args.supersedes.is_some())?;
        let drop = args
            .drop
            .iter()
            .map(|id| crate::catalog::ids::parse_wire_uuid(id))
            .collect::<Result<Vec<_>, _>>()?;
        if named.is_none() && !drop.is_empty() {
            return Err(ToolError::InvalidInput("drop requires supersedes".into()));
        }
        let rests_on = serde_json::to_value(&args.rests_on)
            .map_err(|error| ToolError::Other(format!("encode rests_on: {error}")))?;
        let key = match parse_idempotency_key(args.idempotency_key.as_deref())? {
            Some(key) => key,
            None => crate::IdempotencyKey::generated("decide").map_err(ToolError::InvalidInput)?,
        };
        let fingerprint = crate::ContentFingerprint::builder(crate::KeyScope::Decision)
            .text("statement", statement)
            .bytes("rests_on", &crate::canonical_json_bytes(&rests_on))
            .uuid_set("drop", drop.iter().copied());
        let request = RequestKey::new(
            crate::KeyScope::Decision,
            key,
            fingerprint_revised_version(fingerprint, named).build(),
        );
        let items = args
            .rests_on
            .into_iter()
            .enumerate()
            .map(|(at, item)| Item::parse(at, item))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            statement: statement.to_owned(),
            items,
            named: named.map(RevisedVersion::memory_id),
            drop,
            request,
        })
    }
}

impl Item {
    fn parse(at: usize, item: RestsOn) -> Result<Self, ToolError> {
        let invalid = |reason: &str| ToolError::InvalidInput(format!("rests_on[{at}] {reason}"));
        let source = match item {
            RestsOn {
                said: Some(words),
                speaker: Some(speaker),
                conversation_id,
                turn: None,
                anchor: None,
                ..
            } => Source::Said {
                words: Some(words.trim())
                    .filter(|words| !words.is_empty())
                    .ok_or_else(|| invalid("has no words"))?
                    .to_owned(),
                speaker,
                conversation_id: conversation_id
                    .as_deref()
                    .map(parse_conversation_id)
                    .transpose()?
                    .map(str::to_owned),
            },
            RestsOn {
                said: None,
                speaker,
                conversation_id: None,
                turn: Some(turn),
                anchor: Some(anchor),
                ..
            } => Source::Turn {
                turn: MemoryId::new(crate::catalog::ids::parse_wire_uuid(&turn)?),
                anchor,
                taken_for: speaker,
            },
            _ => return Err(invalid("takes said with speaker, or turn with anchor")),
        };
        if item.answers.is_some_and(|question| question >= at) {
            return Err(invalid("answers must name an earlier sentence"));
        }
        Ok(Self {
            source,
            answers: item.answers,
        })
    }
}

/// The version a call wrote or repeats.
struct Written {
    memory: MemoryId,
    replay: bool,
    forgotten: bool,
    superseded: Option<MemoryId>,
}

impl Written {
    const fn replay(memory: MemoryId, forgotten: bool) -> Self {
        Self {
            memory,
            replay: true,
            forgotten,
            superseded: None,
        }
    }
}

async fn recorded(
    ctx: &ToolCtx,
    decision: &ParsedDecision,
    written: Written,
) -> Result<DecideRecorded, ToolError> {
    let rows = ctx
        .engine()
        .why_rows(ctx.authz(), written.memory)
        .await?
        .decision
        .unwrap_or_default();
    Ok(DecideRecorded {
        handle: written.memory.into_inner().to_string(),
        idempotent_replay: written.replay,
        forgotten: written.forgotten,
        superseded: written.superseded.map(|id| id.into_inner().to_string()),
        corrects: rows.corrects.map(|id| id.into_inner().to_string()),
        private: rows.corrects.is_some(),
        sentences: rows
            .sentences
            .iter()
            .filter_map(|row| Some((row.slot, &row.held()?.sentence)))
            .map(|(slot, sentence)| RecordedSentence {
                sentence: slot,
                proof: sentence.proof,
                speaker: sentence.speaker,
                text: sentence.words.clone(),
            })
            .collect(),
        before_you_answer: (!written.replay
            && decision.named.is_none()
            && ctx.may_call(protocol_tool::CORE_REMEMBER))
        .then_some(NOTE_STANDS),
    })
}

/// What `supersedes` names.
// `Proxiima.Decisions.Superseded`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Superseded {
    Nothing,
    OwnHead,
    OwnOlder,
    GroupHead,
    GroupOlder,
}

// `Proxiima.Decisions.DecisionWrite`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecisionWrite {
    StartSeries,
    AppendToOwnSeries,
    CorrectPrivately,
    RefuseMovedHead,
}

// `Proxiima.Decisions.decisionWrite`.
const fn decision_write(named: Superseded) -> DecisionWrite {
    match named {
        Superseded::Nothing => DecisionWrite::StartSeries,
        Superseded::OwnHead => DecisionWrite::AppendToOwnSeries,
        Superseded::GroupHead => DecisionWrite::CorrectPrivately,
        Superseded::OwnOlder | Superseded::GroupOlder => DecisionWrite::RefuseMovedHead,
    }
}

async fn write(
    ctx: &ToolCtx,
    authz: &AuthzContext,
    owner: OwnerId,
    decision: &ParsedDecision,
) -> Result<Written, Stop> {
    let engine = ctx.engine();
    let mut named_as = Superseded::Nothing;
    let mut head = None;
    let mut series = None;
    let mut rows = DecisionRows::default();
    if let Some(named) = decision.named {
        let version = read_decision(
            ctx,
            named,
            crate::storage_ports::other_stores::ReadAt::Version,
        )
        .await?;
        let newest = read_decision(
            ctx,
            named,
            crate::storage_ports::other_stores::ReadAt::SeriesHead,
        )
        .await?;
        named_as = match (version.owner == owner, newest.memory_id == named) {
            (true, true) => Superseded::OwnHead,
            (true, false) => Superseded::OwnOlder,
            (false, true) => Superseded::GroupHead,
            (false, false) => Superseded::GroupOlder,
        };
        head = Some(newest);
        series = Some(version.series.into_inner());
        rows = engine
            .why_rows(ctx.authz(), named)
            .await?
            .decision
            .ok_or_else(|| ToolError::memory_not_found(named.into_inner()))?;
    }
    let (series, required_head, corrects) = match decision_write(named_as) {
        DecisionWrite::StartSeries => (None, None, None),
        // A later version of a private correction still corrects the same one.
        DecisionWrite::AppendToOwnSeries => (series, decision.named, rows.corrects),
        DecisionWrite::CorrectPrivately => (None, None, decision.named),
        DecisionWrite::RefuseMovedHead => {
            let head = head.expect("a named version has a head");
            // The key answers for the caller's own series. A move to a group
            // drops it, so there the content tells a repeated call.
            let repeated = named_as == Superseded::GroupOlder
                && repeats(ctx, authz.writer(), decision, &rows, &head).await?;
            return if repeated {
                Ok(Written::replay(head.memory_id, false))
            } else {
                Err(Stop::whole(RefusalCode::HeadMoved, Some(head.memory_id)))
            };
        }
    };
    let kept = keep(&rows, &decision.drop)?;
    // `Proxiima.Decisions.countsForWriter`: the ones the caller has an id to
    // drop by (`Proxiima.Decisions.droppable`,
    // `Proxiima.Decisions.only_a_droppable_sentence_counts`).
    let own = rows
        .sentences
        .iter()
        .filter(|row| matches!(row.original, Some(Original::Held(_))) && kept.contains(&row.slot))
        .count();
    if own + decision.items.len() > SENTENCE_MAX {
        return Err(Stop::whole(RefusalCode::TooManySentences, None));
    }
    let now = OffsetDateTime::now_utc();
    let found = find_all(ctx, owner, &decision.items, now).await?;
    let turns: Vec<_> = found.iter().map(|found| found.turn).collect();
    let decided_at = decided_at(&found, now);
    let new = arrange(found);
    let payload = DecisionV1 {
        statement: decision.statement.clone(),
        basis: DecisionBasis {
            corrects,
            kept,
            new,
        },
    };
    let language = crate::lexical_language::resolve_lexical_language(None, &payload.statement)
        .map_err(|error| ToolError::InvalidInput(error.to_string()))?;
    let mut draft = FactWriteCommand::from_payload(SOURCE_ID, &payload)
        .with_lexical_language(Some(language))
        .with_handle(series)
        .request_key(decision.request.clone());
    draft.occurred_at = decided_at;
    let authorized = engine
        .authorize_fact_ingest(authz, draft, &[SidecarPayload::fact(payload)])
        .await?
        .requiring_head(required_head);
    match engine.ingest_authorized_fact(&authorized).await {
        Ok(outcome) => Ok(Written {
            memory: outcome.memory_id,
            replay: outcome.idempotent_replay,
            forgotten: outcome.forgotten,
            superseded: outcome.displaced,
        }),
        Err(error) if error.code == ErrorCode::HeadMoved => Err(Stop::whole(
            RefusalCode::HeadMoved,
            error.existing.map(MemoryId::new),
        )),
        Err(error) => Err(lost_turn(&turns, &error).unwrap_or_else(|| error.into())),
    }
}

/// The refusal of every item whose turn the write no longer found. `turns`
/// names the turn each item was read in.
// `Proxiima.Decisions.ReadSentenceEnd`.
fn lost_turn(turns: &[Option<MemoryId>], error: &ProtocolError) -> Option<Stop> {
    let lost = error.unreadable_source()?;
    let refusals: Vec<_> = turns
        .iter()
        .enumerate()
        .filter(|(_, turn)| **turn == Some(lost))
        .map(|(at, _)| DecideRefusal {
            item: Some(at),
            code: RefusalCode::TurnNotUsable,
            head: None,
        })
        .collect();
    (!refusals.is_empty()).then_some(Stop::Refused(refusals))
}

/// A decision version the caller reads.
async fn read_decision(
    ctx: &ToolCtx,
    memory: MemoryId,
    at: crate::storage_ports::other_stores::ReadAt,
) -> Result<crate::read_models::MemorySnapshot, ToolError> {
    let snapshot = ctx
        .engine()
        .get_memory(
            ctx.authz(),
            &crate::GetMemoryReadRequest {
                memory_id: memory,
                neighbor_edges: crate::NeighborEdges::None,
                at,
            },
        )
        .await?
        .memory
        .ok_or_else(|| ToolError::memory_not_found(memory.into_inner()))?;
    if snapshot.schema_id.as_str() != DecisionV1::SCHEMA_ID {
        return Err(super::util::cannot_replace(
            ctx,
            &snapshot,
            DecisionV1::SCHEMA_ID,
        ));
    }
    Ok(snapshot)
}

/// Whether `head` is what an earlier call of this caller made of the version
/// that rests on `rows`.
async fn repeats(
    ctx: &ToolCtx,
    writer: WriterAttribution,
    decision: &ParsedDecision,
    rows: &DecisionRows,
    head: &crate::read_models::MemorySnapshot,
) -> Result<bool, ToolError> {
    let same_statement = head
        .payload
        .as_ref()
        .and_then(|payload| payload.downcast_ref::<DecisionV1>())
        .is_some_and(|stored| stored.statement == decision.statement);
    if head.writer.by != writer.by || !same_statement {
        return Ok(false);
    }
    let made = ctx.engine().why_rows(ctx.authz(), head.memory_id).await?;
    let follows = decision
        .named
        .map(crate::verbs::decision::PreviousVersion::Live);
    Ok(made.previous == follows
        && made
            .decision
            .is_some_and(|made| same_sentences(decision, rows, &made)))
}

/// Whether `made` rests on what `decision` makes of `rows`: the sentences it
/// keeps and one new sentence for each of its items.
fn same_sentences(decision: &ParsedDecision, rows: &DecisionRows, made: &DecisionRows) -> bool {
    let before = |slot: Uuid| rows.sentences.iter().any(|row| row.slot == slot);
    let kept = made.sentences.iter().filter(|row| before(row.slot)).count();
    let drops_kept = decision
        .drop
        .iter()
        .any(|slot| made.sentences.iter().any(|row| row.slot == *slot));
    let mut slots: Vec<Uuid> = Vec::new();
    for item in &decision.items {
        let answers = item.answers.map(|question| slots[question]);
        let Some(row) = made.sentences.iter().find(|row| {
            !before(row.slot)
                && !slots.contains(&row.slot)
                && row.held().is_some_and(|original| {
                    original.sentence.answers == answers && item.source.says(original)
                })
        }) else {
            return false;
        };
        slots.push(row.slot);
    }
    !drops_kept
        && kept + decision.drop.len() == rows.sentences.len()
        && kept + slots.len() == made.sentences.len()
}

/// The slots the next version keeps: all but those the call drops by name,
/// whatever the caller may read of them.
// `Causa.Decisions.nextSentences`,
// `Causa.Decisions.no_sentence_is_lost_in_silence`,
// `Proxiima.Decisions.keepsAnswer`,
// `Proxiima.Decisions.a_yes_keeps_its_question`.
fn keep(rows: &DecisionRows, drop: &[Uuid]) -> Result<Vec<Uuid>, Stop> {
    if let Some(unknown) = drop
        .iter()
        .find(|slot| !rows.sentences.iter().any(|row| row.slot == **slot))
    {
        return Err(ToolError::InvalidInput(format!(
            "drop names {unknown}, which is no sentence of the superseded decision"
        ))
        .into());
    }
    let kept: Vec<_> = rows
        .sentences
        .iter()
        .filter(|row| !drop.contains(&row.slot))
        .collect();
    let answers_a_dropped = kept
        .iter()
        .filter_map(|row| row.shown().words()?.answers)
        .any(|question| !keeps_answer(!drop.contains(&question), true));
    if answers_a_dropped {
        return Err(Stop::whole(RefusalCode::QuestionDropped, None));
    }
    Ok(kept.into_iter().map(|row| row.slot).collect())
}

const fn keeps_answer(question: bool, answer: bool) -> bool {
    question || !answer
}

/// The moment a sentence has its place by.
// `Proxiima.Decisions.Moment`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Moment {
    Said,
    Noted,
}

// `Proxiima.Decisions.placedBy`,
// `Proxiima.Decisions.only_a_stored_turn_dates_a_sentence`.
const fn placed_by(proof: SentenceProof) -> Moment {
    match proof {
        SentenceProof::Proven => Moment::Said,
        SentenceProof::Noted | SentenceProof::Typed => Moment::Noted,
    }
}

/// The day the decision that brings these sentences was taken, as its first
/// instant (UTC): the day the last of them was said, if that was before today.
/// `None` where one was said at no known time, or there is none: the decision
/// is of the moment it is written, `now`. A turn stored after this lookup
/// still proves its sentence and dates no decision.
// `Proxiima.Decisions.decidedAt`,
// `Proxiima.Decisions.an_unknown_time_dates_no_decision`.
fn decided_at(found: &[Found], now: OffsetDateTime) -> Option<OffsetDateTime> {
    let day = |at: OffsetDateTime| at.to_offset(time::UtcOffset::UTC).date();
    let said: Option<Vec<_>> = found.iter().map(|found| found.said_at.map(day)).collect();
    let last = said?.into_iter().max()?;
    (last < day(now)).then(|| last.midnight().assume_utc())
}

/// A sentence the caller gave, looked up among the stored turns.
struct Found {
    words: String,
    speaker: SentenceSpeaker,
    proof: SentenceProof,
    said_at: Option<OffsetDateTime>,
    /// Its own place, whatever it answers.
    place: SentencePlace,
    conversation_id: Option<String>,
    recorded_apart: bool,
    /// The stored turn the words were read in, whether it proves them or not.
    turn: Option<MemoryId>,
    answers: Option<usize>,
}

impl Found {
    /// `words` as they stand in `turn`, which proves them or does not.
    fn in_turn(
        turn: &StoredTurn,
        words: &str,
        proven: Option<Proven>,
        written: SentencePlace,
    ) -> Self {
        let (proof, said_at, recorded_apart) = match proven {
            Some(proven) => (SentenceProof::Proven, proven.said_at, proven.recorded_apart),
            None => (SentenceProof::Noted, None, false),
        };
        let place = match placed_by(proof) {
            Moment::Said => {
                SentencePlace::new(turn.occurred_at, Some(turn.memory), start_in(turn, words))
            }
            Moment::Noted => written,
        };
        Self {
            words: words.to_owned(),
            speaker: turn.speaker,
            proof,
            said_at,
            place,
            conversation_id: Some(turn.conversation_id.clone()),
            recorded_apart,
            turn: Some(turn.memory),
            answers: None,
        }
    }

    fn noted(
        words: &str,
        speaker: SentenceSpeaker,
        conversation_id: Option<String>,
        written: SentencePlace,
    ) -> Self {
        Self {
            words: words.to_owned(),
            speaker,
            proof: NOT_FOUND,
            said_at: None,
            place: written,
            conversation_id,
            recorded_apart: false,
            turn: None,
            answers: None,
        }
    }
}

async fn find_all(
    ctx: &ToolCtx,
    owner: OwnerId,
    items: &[Item],
    now: OffsetDateTime,
) -> Result<Vec<Found>, Stop> {
    let mut found: Vec<Found> = Vec::with_capacity(items.len());
    let mut refusals = Vec::new();
    for (at, item) in items.iter().enumerate() {
        let question = item.answers.map(|question| &found[question]);
        let written = SentencePlace::new(now, None, at);
        let mut sentence = match find(ctx, owner, item, question, now, written.clone()).await? {
            Ok(sentence) if sentence.words.chars().count() > SENTENCE_MAX_CHARS => {
                Err(RefusalCode::SentenceTooLong)
            }
            answer => answer,
        }
        .unwrap_or_else(|code| {
            refusals.push(DecideRefusal {
                item: Some(at),
                code,
                head: None,
            });
            // Keeps the positions `answers` names; a refusal writes nothing.
            Found::noted("", SentenceSpeaker::Person, None, written)
        });
        sentence.answers = item.answers;
        found.push(sentence);
    }
    if refusals.is_empty() {
        Ok(found)
    } else {
        Err(Stop::Refused(refusals))
    }
}

/// Look one sentence up.
async fn find(
    ctx: &ToolCtx,
    owner: OwnerId,
    item: &Item,
    question: Option<&Found>,
    now: OffsetDateTime,
    written: SentencePlace,
) -> Result<Result<Found, RefusalCode>, ToolError> {
    // All spaces the caller reads: a turn they moved to a group still counts.
    let authz = ctx.authz();
    let quoting = Quoting {
        writer: authz.writer(),
        at: now,
    };
    let read =
        async |wanted: TurnsWanted<'_>| ctx.engine().conversation_turns(authz, owner, wanted).await;
    let asked = match question {
        None => Question::None,
        Some(question) => match (question.proof, question.turn) {
            (SentenceProof::Proven, Some(turn)) => Question::AskedIn(turn),
            _ => Question::Unproven,
        },
    };
    match &item.source {
        Source::Said {
            words,
            speaker,
            conversation_id,
        } => {
            let quotation = Quotation {
                words,
                speaker: *speaker,
                conversation_id: conversation_id.as_deref(),
                question: asked,
            };
            let turns = match quotation.wanted() {
                Some(wanted) => read(wanted).await?,
                None => Vec::new(),
            };
            Ok(Ok(match quotation.stands_in(&turns, quoting) {
                Some(Standing {
                    turn,
                    words,
                    proven: Some(proven),
                }) => Found::in_turn(turn, words, Some(proven), written),
                unproven => {
                    // An answer stands in the conversation of its question.
                    let conversation_id = conversation_id
                        .clone()
                        .or_else(|| question?.conversation_id.clone());
                    Found {
                        turn: unproven.map(|stands| stands.turn.memory),
                        ..Found::noted(words, *speaker, conversation_id, written)
                    }
                }
            }))
        }
        Source::Turn {
            turn,
            anchor,
            taken_for,
        } => {
            let Some(turn) = read(TurnsWanted::Turn(*turn)).await?.pop() else {
                return Ok(Err(RefusalCode::TurnNotUsable));
            };
            if taken_for.is_some_and(|speaker| speaker != turn.speaker) {
                return Ok(Err(RefusalCode::QuoteNotFound));
            }
            let words = match around_anchor(&turn.text, anchor) {
                Ok(words) => words,
                Err(AnchorRefusal::NotFound) => return Ok(Err(RefusalCode::QuoteNotFound)),
                Err(AnchorRefusal::Ambiguous) => return Ok(Err(RefusalCode::QuoteAmbiguous)),
            };
            let answers = match asked {
                Question::None => true,
                Question::Unproven => false,
                Question::AskedIn(asked) => {
                    read(TurnsWanted::Next(asked)).await?.iter().any(|next| {
                        next.memory == turn.memory && next.speaker == SentenceSpeaker::Person
                    })
                }
            };
            let proven = proven(&turn, words, quoting, answers);
            Ok(Ok(Found::in_turn(&turn, words, proven, written)))
        }
    }
}

/// Give the new sentences their slots and their places.
fn arrange(found: Vec<Found>) -> Vec<NewSentence> {
    let mut new: Vec<NewSentence> = Vec::with_capacity(found.len());
    for found in found {
        let question = found.answers.map(|question| &new[question]);
        let sentence = NewSentence {
            slot: Uuid::new_v4(),
            place: match question {
                Some(question) => found.place.answering(&question.place),
                None => found.place,
            },
            sentence: Sentence {
                words: found.words,
                speaker: found.speaker,
                proof: found.proof,
                said_at: found.said_at,
                tool: match (found.proof, &found.conversation_id) {
                    (SentenceProof::Proven, Some(id)) => ConversationTool::of_conversation(id),
                    (SentenceProof::Proven, None)
                    | (SentenceProof::Noted | SentenceProof::Typed, _) => ConversationTool::Unknown,
                },
                answers: question.map(|question| question.slot),
                recorded_apart: found.recorded_apart,
            },
            turn: found.turn,
            conversation_id: found.conversation_id,
        };
        new.push(sentence);
    }
    new
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn rows(rule: &str) -> Vec<Value> {
        let vectors: Value =
            serde_json::from_str(include_str!("../../../../tests/ledger_vectors.json")).unwrap();
        vectors[format!("Proxiima.Decisions.{rule}")]
            .as_array()
            .unwrap()
            .clone()
    }

    fn at(minute: i64) -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH + time::Duration::minutes(minute)
    }

    const ME: WriterAttribution = WriterAttribution {
        by: Uuid::from_u128(1),
        via: Some(Uuid::from_u128(10)),
    };
    const CAPTURE: WriterAttribution = WriterAttribution {
        by: ME.by,
        via: Some(Uuid::from_u128(11)),
    };

    /// `words`, a slice of the text of `turn`, as a call in minute 9 quotes them.
    fn quote(turn: &StoredTurn, words: &str, answers: bool, start: usize) -> Found {
        let quoting = Quoting {
            writer: ME,
            at: at(9),
        };
        let proven = proven(turn, words, quoting, answers);
        Found::in_turn(turn, words, proven, written(9, start))
    }

    /// The place of the sentence `start` of a call in `minute`.
    fn written(minute: i64, start: usize) -> SentencePlace {
        SentencePlace::new(at(minute), None, start)
    }

    /// A turn recorded an hour after it was said.
    fn turn(id: u128, speaker: SentenceSpeaker, minute: i64, text: &str) -> StoredTurn {
        StoredTurn {
            memory: MemoryId::new(Uuid::from_u128(id)),
            writer: CAPTURE,
            speaker,
            conversation_id: "codex/7f3a".into(),
            text: text.into(),
            occurred_at: at(minute),
            created_at: at(minute + 60),
            may_be_a_piece: false,
        }
    }

    #[test]
    fn decision_write_matches_ledger_vectors() {
        for row in rows("decisionWrite") {
            let named = match row["in"][0].as_str().unwrap() {
                "nothing" => Superseded::Nothing,
                "ownHead" => Superseded::OwnHead,
                "ownOlder" => Superseded::OwnOlder,
                "groupHead" => Superseded::GroupHead,
                "groupOlder" => Superseded::GroupOlder,
                other => panic!("unknown version {other}"),
            };
            let write = match decision_write(named) {
                DecisionWrite::StartSeries => "startSeries",
                DecisionWrite::AppendToOwnSeries => "appendToOwnSeries",
                DecisionWrite::CorrectPrivately => "correctPrivately",
                DecisionWrite::RefuseMovedHead => "refuseMovedHead",
            };
            assert_eq!(row["out"], write);
        }
    }

    #[test]
    fn decision_kept_answers_match_ledger_vectors() {
        for row in rows("keepsAnswer") {
            let [question, answer] = [0, 1].map(|at| row["in"][at].as_bool().unwrap());
            assert_eq!(row["out"], keeps_answer(question, answer), "{row}");
        }
    }

    #[test]
    fn decision_moments_match_ledger_vectors() {
        let stored = turn(1, SentenceSpeaker::Person, 1, "Hello. Make it 15.");
        for row in rows("placedBy") {
            let (proof, stands) = match row["in"][0].as_str().unwrap() {
                "proven" => (SentenceProof::Proven, Some(true)),
                "noted" => (SentenceProof::Noted, Some(false)),
                // No quote is typed.
                "typed" => (SentenceProof::Typed, None),
                other => panic!("unknown proof {other}"),
            };
            let (moment, place) = match placed_by(proof) {
                Moment::Said => ("said", SentencePlace::new(at(1), Some(stored.memory), 7)),
                Moment::Noted => ("noted", written(9, 3)),
            };
            assert_eq!(row["out"], moment, "{row}");
            if let Some(stands) = stands {
                let found = quote(&stored, &stored.text[7..], stands, 3);
                assert_eq!((found.proof, found.place), (proof, place), "{row}");
            }
        }
    }

    #[test]
    fn decision_days_match_ledger_vectors() {
        let person = SentenceSpeaker::Person;
        // The question was asked the day before.
        let [asked, said] = [1 - 24 * 60, 3].map(|at| turn(1, person, at, "Make it 15."));
        let day = at(0);
        for row in rows("decidedAt") {
            let [brings, known, before_today] =
                [0, 1, 2].map(|at| row["in"][at].as_bool().unwrap());
            let mut found = vec![
                quote(&said, &said.text, true, 0),
                quote(&asked, &asked.text, known, 1),
            ];
            found.truncate(if brings { 2 } else { 0 });
            let now = if before_today {
                day + time::Duration::DAY
            } else {
                at(9)
            };
            let taken = match row["out"].as_str().unwrap() {
                "daySaid" => Some(day),
                "noted" => None,
                other => panic!("unknown time {other}"),
            };
            assert_eq!(decided_at(&found, now), taken, "{row}");
        }
    }

    /// Noted sentences stand in the order given, answers too.
    #[test]
    fn decision_noted_answers_stand_in_the_order_given() {
        let noted = [None, None, Some(0), None, Some(2)]
            .into_iter()
            .enumerate()
            .map(|(at, answers)| Found {
                answers,
                ..Found::noted("Yes.", SentenceSpeaker::Person, None, written(9, at))
            });
        let new = arrange(noted.collect());
        assert!(new.is_sorted_by(|one, other| one.place < other.place));
    }

    /// A sentence has the place it would have alone, beside its question.
    #[test]
    fn decision_place_follows_from_the_sentence_alone() {
        let person = SentenceSpeaker::Person;
        let early = turn(1, person, 1, "Yes. Make it five. That will do.");
        let asked = turn(2, person, 1, "It is slow. Close early? Five is fine.");
        let place = |turn: &StoredTurn, anchor: &str, answers, before: Vec<Found>| {
            let words = around_anchor(&turn.text, anchor).unwrap();
            let mut found = before;
            found.push(Found {
                answers,
                ..quote(turn, words, true, 0)
            });
            arrange(found).pop().unwrap().place
        };
        let question = || quote(&asked, &asked.text[12..24], true, 0);
        let own = |anchor| place(&early, anchor, None, Vec::new());
        assert_eq!(own("five"), place(&early, "five", None, vec![question()]));
        assert!(own("Yes") < own("five") && own("five") < own("do"));

        // The turn of the answers was stored before the one that asks.
        let close = question().place;
        let answer = |anchor| place(&early, anchor, Some(0), vec![question()]);
        assert!(own("do") < close, "{close:?}");
        assert!(close < answer("Yes") && answer("Yes") < answer("five"));
        assert!(answer("five") < place(&asked, "Five", None, Vec::new()));
        // An answer that comes later anyway stays where it is.
        let late = turn(3, person, 1, "Yes.");
        assert_eq!(
            place(&late, "Yes", Some(0), vec![question()]),
            place(&late, "Yes", None, Vec::new())
        );
    }
}
