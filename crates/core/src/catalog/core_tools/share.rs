//! `core_share`: hand a decision to a group with the sentences its person
//! ticks, give one more later, take one back. `core_preview_share` shows
//! beforehand what a share would do.
//!
//! The preview and the share judge with the same functions, so a sheet that
//! shows the preview holds no rule of its own.

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

use super::memory_why::{Statement, VisibleTo, VisibleToKind, snapshot, tool_name};
use crate::authz::ScopeKey;
use crate::catalog::ids::parse_wire_uuid;
use crate::catalog::{
    ActionArgSpec, CoreActionMeta, OmittedSpace, OwnerNeed, Replay, ToolAnswer, ToolAudience,
    ToolEffect,
};
use crate::engine::row_reader::RowReader;
use crate::engine::{CorrectionShared, Look, NewVersion, OpenGroup, ShareAct, ShareHeld, Sharer};
use crate::error::{ErrorCode, ProtocolError};
use crate::protocol::{action as protocol_action, tool as protocol_tool};
use crate::read_models::MemorySnapshot;
use crate::storage_ports::other_stores::ReadAt;
use crate::verbs::decision::{
    DecisionRows, GiveOutcome, GiveRefusal, GiveRefused, Given, Original, SentenceRow, ShareFacts,
    ShareOutcome, SpaceKind, may_give,
};
use crate::verbs::fact_ingest::FactWriteCommand;
use crate::{
    ContentFingerprint, DecisionBasis, DecisionV1, FactPayload, IdempotencyKey, KeyScope, MemoryId,
    OwnerId, RequestKey, Sentence, SentenceProof, SentenceSpeaker, Tool, ToolCtx, ToolError,
};

const SOURCE_ID: &str = "core/share";

/// How often a share looks again when the decision moved under it.
const LOOKS: usize = 3;

pub const CORE_SHARE_ACTIONS: &[CoreActionMeta] = &[
    CoreActionMeta {
        tool: CoreShareTool::NAME,
        action: "share",
        scope_key: protocol_action::CORE_SHARE_SHARE,
        produces_schema_ids: &[DecisionV1::SCHEMA_ID],
    },
    CoreActionMeta {
        tool: CoreShareTool::NAME,
        action: "give",
        scope_key: protocol_action::CORE_SHARE_GIVE,
        produces_schema_ids: &[],
    },
    CoreActionMeta {
        tool: CoreShareTool::NAME,
        action: "take_back",
        scope_key: protocol_action::CORE_SHARE_TAKE_BACK,
        produces_schema_ids: &[],
    },
];

#[derive(Debug, Default)]
pub struct CoreShareTool;

/// The read, served alone, so a host can list its reads apart from its writes.
#[derive(Debug, Default)]
pub struct CorePreviewShareTool;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum CoreShareArgs {
    /// Hand your decision to a group you write in, with the sentences the person ticked.
    Share(ShareDecisionArgs),
    /// Give the group one more of the person's sentences.
    Give(ShareGiveArgs),
    /// Take one of the person's sentences back from every version.
    TakeBack(ShareTakeBackArgs),
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SharePreviewArgs {
    pub decision: String,
    /// Group. Omit to list `destinations`.
    #[serde(default)]
    pub to: Option<String>,
    /// Sentence ids to judge as the person's choice.
    #[serde(default)]
    pub give: Option<Vec<String>>,
    /// After `head_moved`: the newer version the person has seen.
    #[serde(default)]
    pub over: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ShareDecisionArgs {
    pub decision: String,
    /// Group the person was shown.
    pub to: String,
    /// Exactly the sentence ids the group gets. The others stay with the person.
    pub give: Vec<String>,
    /// After `head_moved`: the newer version the person has seen.
    #[serde(default)]
    pub over: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ShareGiveArgs {
    pub decision: String,
    pub sentence: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ShareTakeBackArgs {
    /// Not needed: the sentence names its decision.
    #[serde(default)]
    #[allow(dead_code, reason = "accepted so give and take_back are called alike")]
    pub decision: Option<String>,
    pub sentence: String,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum CoreShareOutput {
    Shared(ShareDone),
    NotShared(ShareRefused),
    Given(GiveAnswer),
    TakenBack(TakeBackAnswer),
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SharePreview {
    pub can_share: bool,
    /// What a share would hand over. Absent when the decision is not the
    /// caller's to share.
    #[serde(flatten)]
    pub decision: Option<ShareSheet>,
    /// What stands in the way. Empty when `can_share` is true.
    pub refusals: Vec<ShareRefusal>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ShareSheet {
    /// Whether a group already holds the decision.
    pub shared: bool,
    /// The group. Null until one is named.
    pub to: Option<VisibleTo>,
    /// With `to` null: the groups this person can share it to.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub destinations: Vec<VisibleTo>,
    pub goes: ShareGoes,
    /// On a private correction: the version of the group it replaces.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub corrects: Option<Statement>,
    /// The sentences this person can read, in the order said.
    pub sentences: Vec<ShareSentence>,
    /// How many other sentences the decision rests on.
    pub not_readable: usize,
}

/// What the group reads whatever is ticked.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ShareGoes {
    pub statement: String,
    /// The statements it had before, the newest first.
    pub earlier: Vec<String>,
    /// How many forgotten versions go along, unread.
    #[serde(skip_serializing_if = "is_zero")]
    pub forgotten: usize,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if takes a reference"
)]
const fn is_zero(count: &usize) -> bool {
    *count == 0
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ShareSentence {
    /// Names it in `give`. Absent when somebody else said it: only they give
    /// it and take it back.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sentence: Option<Uuid>,
    pub text: String,
    pub speaker: SentenceSpeaker,
    pub proof: SentenceProof,
    #[serde(with = "time::serde::rfc3339::option")]
    #[schemars(with = "Option<String>")]
    pub said_at: Option<OffsetDateTime>,
    pub tool: Option<String>,
    /// Position in this list of the question it answers. A ticked answer
    /// needs its question ticked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answers: Option<usize>,
    /// Whether the group gets it, or has it.
    pub ticked: bool,
    /// Why it cannot be given at all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked: Option<GiveRefusal>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ShareDone {
    /// Always true.
    pub shared: bool,
    pub changed: bool,
    /// How many of this person's sentences the group has.
    pub given: usize,
    /// How many of them it only counts.
    pub withheld: usize,
    /// On a correction: the group's new version.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handle: Option<Uuid>,
    /// On a correction: the private version, which is gone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub was: Option<Uuid>,
}

/// Nothing was written.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ShareRefused {
    /// Always false.
    pub shared: bool,
    pub refusals: Vec<ShareRefusal>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct GiveAnswer {
    /// Whether the group has the sentence now.
    pub given: bool,
    pub changed: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub refusals: Vec<ShareRefusal>,
}

/// What became of a take back that the caller may make.
#[derive(Debug, Serialize, JsonSchema)]
pub struct TakeBackAnswer {
    /// Always false.
    pub given: bool,
    pub changed: bool,
    /// The answers that went with a question.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub also: Vec<Uuid>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ShareRefusal {
    pub code: ShareRefusalCode,
    /// The sentence it is about. Absent when it is about the whole call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sentence: Option<Uuid>,
    /// With `head_moved`: the newest version.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<Uuid>,
    /// With `head_moved`: what the newest version says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub statement: Option<String>,
    /// With `held_for_person`: the host's reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ShareRefusalCode {
    NotADecision,
    /// Unknown, unreadable, or not this person's.
    #[default]
    NotYours,
    /// No group holds it yet.
    NotShared,
    AlreadyInAnotherGroup,
    /// This person does not write in the group.
    NoWriteRole,
    /// The group holds as many memories as it may.
    SpaceFull,
    /// This server offers no share. A preview says so.
    NotOffered,
    /// The host asks for the person themselves.
    HeldForPerson,
    /// This sign-in acts for somebody else, or is confined to one space. The
    /// person shares and gives from their own.
    NeedsOwnSignIn,
    /// There is a newer version. Show it, then share that one, or share a
    /// correction `over` it.
    HeadMoved,
    /// The group's decision it corrects is gone. Record it as a new one.
    CorrectedGone,
    /// A current Goal rests on this private correction. Share it after the
    /// Goal rests on something else.
    GoalRestsOnIt,
    /// The group would not have the question it answers.
    QuestionNotGiven,
    /// It belongs to a decision in another space. Give it there.
    HeldElsewhere,
    /// Its words name another conversation.
    NamesOtherConversation,
    /// The person deleted it.
    SentenceGone,
    /// Somebody else said it, or it is not in this decision.
    NotTheSayer,
}

impl From<ShareRefusalCode> for ShareRefusal {
    fn from(code: ShareRefusalCode) -> Self {
        Self {
            code,
            ..Self::default()
        }
    }
}

impl From<GiveRefused> for ShareRefusal {
    fn from(refused: GiveRefused) -> Self {
        Self {
            code: match refused.why {
                GiveRefusal::NotTheSayer => ShareRefusalCode::NotTheSayer,
                GiveRefusal::HeldElsewhere => ShareRefusalCode::HeldElsewhere,
                GiveRefusal::SentenceGone => ShareRefusalCode::SentenceGone,
                GiveRefusal::NamesOtherConversation => ShareRefusalCode::NamesOtherConversation,
                GiveRefusal::QuestionNotGiven => ShareRefusalCode::QuestionNotGiven,
            },
            sentence: Some(refused.sentence),
            ..Self::default()
        }
    }
}

impl From<ShareHeld> for ShareRefusal {
    fn from(held: ShareHeld) -> Self {
        match held {
            ShareHeld::NotOwnSignIn => ShareRefusalCode::NeedsOwnSignIn.into(),
            ShareHeld::NoWriteRole => ShareRefusalCode::NoWriteRole.into(),
            ShareHeld::ForPerson(reason) => Self {
                code: ShareRefusalCode::HeldForPerson,
                reason: Some(reason),
                ..Self::default()
            },
        }
    }
}

impl ShareRefusal {
    fn head_moved(newest: &Statement) -> Self {
        Self {
            code: ShareRefusalCode::HeadMoved,
            head: Some(newest.handle),
            statement: Some(newest.statement.clone()),
            ..Self::default()
        }
    }
}

impl Tool for CorePreviewShareTool {
    const OPEN_WORLD: bool = false;
    const NAME: &'static str = protocol_tool::CORE_PREVIEW_SHARE;
    const TITLE: &'static str = "Preview a share";
    const DESCRIPTION: &'static str = "Show what `core_share` would hand a group of a decision, and what blocks it. The group also sees each version's writer, app, time and sentence count.";
    const EFFECT: Option<ToolEffect> = Some(ToolEffect::ReadOnly);
    // Offered to whom `core_share` is.
    const OMITTED_SPACE: OmittedSpace = CoreShareTool::OMITTED_SPACE;
    type Args = SharePreviewArgs;
    type Output = SharePreview;

    fn call(
        ctx: ToolCtx,
        args: SharePreviewArgs,
    ) -> futures::future::BoxFuture<'static, Result<SharePreview, ToolError>> {
        Box::pin(async move {
            let choice = args.give.as_deref().map(parse_ids).transpose()?;
            let decision = ctx.resolve_memory(&args.decision)?;
            preview(
                ctx,
                decision,
                args.to.as_deref().map(parse_group).transpose()?,
                choice.as_deref(),
                args.over.as_deref().map(parse_wire_uuid).transpose()?,
            )
            .await
        })
    }
}

impl Tool for CoreShareTool {
    const OPEN_WORLD: bool = false;
    const NAME: &'static str = protocol_tool::CORE_SHARE;
    const TITLE: &'static str = "Choose what a group reads";
    const DESCRIPTION: &'static str = "Choose what a group reads of a decision: only the sentences the person ticked, and none they took back. Let them choose in `core_preview_share` first.";
    // A sentence is taken back wherever the session is bound.
    const OMITTED_SPACE: OmittedSpace = OmittedSpace::Own;
    const PRODUCES_SCHEMA_IDS: &'static [&'static str] = &[DecisionV1::SCHEMA_ID];
    const ACTION_ARG_SPECS: &'static [ActionArgSpec] = &[
        ActionArgSpec {
            action: "share",
            title: "Share with a group",
            allowed_fields: &["decision", "to", "give", "over"],
            required_fields: &["decision", "to", "give"],
            effect: ToolEffect::Disclose(Replay::Idempotent),
            audience: ToolAudience::Shared,
            need: OwnerNeed::Memory,
            answer: ToolAnswer::Value,
        },
        ActionArgSpec {
            action: "give",
            title: "Give one more sentence",
            allowed_fields: &["decision", "sentence"],
            required_fields: &["decision", "sentence"],
            effect: ToolEffect::Disclose(Replay::Idempotent),
            audience: ToolAudience::Shared,
            need: OwnerNeed::Memory,
            answer: ToolAnswer::Value,
        },
        ActionArgSpec {
            action: "take_back",
            title: "Take a sentence back",
            allowed_fields: &["decision", "sentence"],
            required_fields: &["sentence"],
            effect: ToolEffect::Destructive(Replay::Idempotent),
            audience: ToolAudience::Shared,
            need: OwnerNeed::Memory,
            answer: ToolAnswer::Value,
        },
    ];
    type Args = CoreShareArgs;
    type Output = CoreShareOutput;

    fn call(
        ctx: ToolCtx,
        args: CoreShareArgs,
    ) -> futures::future::BoxFuture<'static, Result<CoreShareOutput, ToolError>> {
        Box::pin(async move {
            match args {
                CoreShareArgs::Share(args) => {
                    let request = ShareRequest {
                        decision: ctx.resolve_memory(&args.decision)?,
                        to: parse_group(&args.to)?,
                        give: parse_ids(&args.give)?,
                        over: args.over.as_deref().map(parse_wire_uuid).transpose()?,
                    };
                    Ok(match share(ctx, &request).await {
                        Ok(done) => CoreShareOutput::Shared(done),
                        Err(refusals) => CoreShareOutput::NotShared(ShareRefused {
                            shared: false,
                            refusals: refusals.told()?,
                        }),
                    })
                }
                CoreShareArgs::Give(args) => {
                    let decision = ctx.resolve_memory(&args.decision)?;
                    let sentence = parse_wire_uuid(&args.sentence)?;
                    Ok(CoreShareOutput::Given(
                        match give(ctx, decision, sentence).await {
                            Ok(changed) => GiveAnswer {
                                given: true,
                                changed,
                                refusals: Vec::new(),
                            },
                            Err(refusals) => GiveAnswer {
                                given: false,
                                changed: false,
                                refusals: refusals.told()?,
                            },
                        },
                    ))
                }
                CoreShareArgs::TakeBack(args) => {
                    let sentence = parse_wire_uuid(&args.sentence)?;
                    let cleared = ctx
                        .engine()
                        .take_back_sentences(ctx.authz(), &[sentence])
                        .await?;
                    Ok(CoreShareOutput::TakenBack(TakeBackAnswer {
                        given: false,
                        // `Proxiima.Decisions.a_take_back_is_answered_as_it_went`.
                        changed: !cleared.is_empty(),
                        also: cleared.into_iter().filter(|id| *id != sentence).collect(),
                    }))
                }
            }
        })
    }
}

fn parse_group(raw: &str) -> Result<OwnerId, ToolError> {
    raw.parse()
        .map_err(|error| ToolError::InvalidInput(format!("to: {error}")))
}

/// The call of a person who hands over, under the authority they do it by.
struct Desk {
    ctx: ToolCtx,
    by: Sharer,
}

impl Desk {
    async fn open(ctx: ToolCtx) -> Result<Self, Stop> {
        let by = ctx
            .engine()
            .sharer(ctx.authz())
            .await
            .map_err(ToolError::from)??;
        let ctx = ctx.with_authz(by.authz().clone());
        Ok(Self { ctx, by })
    }
}

fn parse_ids(raw: &[String]) -> Result<Vec<Uuid>, ToolError> {
    raw.iter().map(|id| parse_wire_uuid(id)).collect()
}

/// Why nothing was written.
enum Stop {
    Refused(Vec<ShareRefusal>),
    Failed(ToolError),
}

impl Stop {
    /// The refusals to answer, or the failure to raise.
    fn told(self) -> Result<Vec<ShareRefusal>, ToolError> {
        match self {
            Self::Refused(refusals) => Ok(refusals),
            Self::Failed(error) => Err(error),
        }
    }
}

impl From<ShareRefusalCode> for Stop {
    fn from(code: ShareRefusalCode) -> Self {
        Self::Refused(vec![code.into()])
    }
}

impl From<ShareHeld> for Stop {
    fn from(held: ShareHeld) -> Self {
        Self::Refused(vec![held.into()])
    }
}

impl From<ToolError> for Stop {
    fn from(error: ToolError) -> Self {
        Self::Failed(error)
    }
}

/// A write that lost its role or its room between the look and the commit is
/// refused as the look would have refused it.
impl From<ProtocolError> for Stop {
    fn from(error: ProtocolError) -> Self {
        match error.code {
            ErrorCode::Forbidden => ShareRefusalCode::NoWriteRole.into(),
            ErrorCode::SpaceCapMemories => ShareRefusalCode::SpaceFull.into(),
            _ => Self::Failed(error.into()),
        }
    }
}

/// Where a decision is, seen by a person who shares it.
enum Place {
    /// In their own space. A share moves its series.
    Own,
    /// In their own space, as a correction of a group's decision. A share
    /// makes it the next version of that decision.
    Correction(Corrected),
    /// As [`Self::Correction`], and that decision is gone or unreadable.
    CorrectedGone,
    Group(OwnerId),
}

struct Corrected {
    group: OwnerId,
    series: Uuid,
    /// The version the correction names.
    named: MemoryId,
    /// The group's newest version.
    newest: Statement,
}

struct Found {
    memory: MemoryId,
    snapshot: MemorySnapshot,
    rows: DecisionRows,
    place: Place,
    /// The newest version of this series, when it is not the named one.
    newer: Option<Statement>,
}

impl Found {
    fn statement(&self) -> String {
        stated(&self.snapshot)
    }

    /// The group that has it, or gets it whatever the caller names.
    const fn group(&self) -> Option<OwnerId> {
        match &self.place {
            Place::Group(group) | Place::Correction(Corrected { group, .. }) => Some(*group),
            Place::Own | Place::CorrectedGone => None,
        }
    }

    /// Whether `group` holds the row of the sentence, or gets it with this
    /// decision.
    fn held_there(&self, row: &SentenceRow, group: Option<OwnerId>) -> bool {
        row.home.is_some_and(|home| {
            home.series == self.snapshot.series.into_inner() || Some(home.space) == group
        })
    }

    /// Whether `sentence` can go to `group` beside its question.
    fn may_give(
        &self,
        sentence: Uuid,
        group: Option<OwnerId>,
        question_given: impl FnOnce(Uuid) -> bool,
    ) -> Result<(), GiveRefusal> {
        let row = self.rows.sentences.iter().find(|row| row.slot == sentence);
        may_give(
            row.and_then(|row| row.original.as_ref()),
            row.is_some_and(|row| self.held_there(row, group)),
            question_given,
        )
    }

    /// What stands in the way of giving `group` exactly `give`.
    fn refused(&self, group: Option<OwnerId>, give: &[Uuid]) -> Vec<ShareRefusal> {
        give.iter()
            .filter_map(|sentence| {
                self.may_give(*sentence, group, |question| give.contains(&question))
                    .err()
                    .map(|why| {
                        GiveRefused {
                            sentence: *sentence,
                            why,
                        }
                        .into()
                    })
            })
            .collect()
    }

    /// The sentences of a share sheet, and the ids ticked on it. Without a
    /// `choice`, everything the group has, or can have and was never denied,
    /// is ticked. The words of somebody else are ticked while the group holds
    /// them, and stay behind otherwise
    /// (`Proxiima.Decisions.the_words_of_others_stay_out_of_a_share`).
    fn sheet(
        &self,
        group: Option<OwnerId>,
        choice: Option<&[Uuid]>,
    ) -> (Vec<ShareSentence>, Vec<Uuid>) {
        let shown: Vec<(&SentenceRow, &Sentence)> = self
            .rows
            .sentences
            .iter()
            .filter_map(|row| Some((row, row.shown().words()?)))
            .collect();
        // A question stands before its answers, so one pass settles both.
        let (mut givable, mut ticked) = (BTreeSet::new(), BTreeSet::new());
        let mut sentences = Vec::with_capacity(shown.len());
        for (row, sentence) in &shown {
            let mine = row.original.is_some();
            let with_group =
                row.given.is_some() && row.home.is_some_and(|home| Some(home.space) == group);
            let blocked = if with_group && !mine {
                None
            } else {
                self.may_give(row.slot, group, |question| givable.contains(&question))
                    .err()
            };
            if blocked.is_none() {
                givable.insert(row.slot);
            }
            let tick = match choice {
                Some(choice) if mine => choice.contains(&row.slot),
                _ => {
                    blocked.is_none()
                        && row.given.is_some()
                        && sentence
                            .answers
                            .is_none_or(|question| ticked.contains(&question))
                }
            };
            if tick {
                ticked.insert(row.slot);
            }
            sentences.push(ShareSentence {
                sentence: mine.then_some(row.slot),
                text: sentence.words.clone(),
                speaker: sentence.speaker,
                proof: sentence.proof,
                said_at: sentence.said_at,
                tool: tool_name(sentence.tool),
                answers: sentence
                    .answers
                    .and_then(|question| shown.iter().position(|(row, _)| row.slot == question)),
                ticked: tick,
                blocked,
            });
        }
        let give = match choice {
            Some(choice) => choice.to_vec(),
            None => sentences
                .iter()
                .filter(|sentence| sentence.ticked)
                .filter_map(|sentence| sentence.sentence)
                .collect(),
        };
        (sentences, give)
    }
}

fn stated(snapshot: &MemorySnapshot) -> String {
    snapshot
        .payload
        .as_ref()
        .and_then(|payload| payload.downcast_ref::<DecisionV1>())
        .map(|decision| decision.statement.clone())
        .unwrap_or_default()
}

/// The memory, or none when this caller cannot read it.
async fn readable(
    reader: &RowReader<'_>,
    memory: MemoryId,
    at: ReadAt,
) -> Result<Option<MemorySnapshot>, ToolError> {
    match snapshot(reader, memory, at).await {
        Ok(snapshot) => Ok(Some(snapshot)),
        Err(error) if error.kind() == crate::catalog::ToolErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// The newest version of the series of `memory`.
async fn newest(reader: &RowReader<'_>, memory: MemoryId) -> Result<Option<Statement>, ToolError> {
    Ok(readable(reader, memory, ReadAt::SeriesHead)
        .await?
        .map(|head| Statement {
            handle: head.memory_id.into_inner(),
            statement: stated(&head),
        }))
}

/// The decision as this person can share it. An unknown memory, one they
/// cannot read, and one that is not theirs are answered alike.
async fn find(Desk { ctx, by }: &Desk, memory: MemoryId) -> Result<Found, Stop> {
    let engine = ctx.engine();
    if crate::memory_store_number(memory.into_inner()) != engine.store_number() {
        return Err(ShareRefusalCode::NotYours.into());
    }
    let reader = engine
        .row_reader(ctx.authz())
        .await
        .map_err(ToolError::from)?;
    let Some(snapshot) = readable(&reader, memory, ReadAt::Version).await? else {
        return Err(ShareRefusalCode::NotYours.into());
    };
    let why = reader.why_rows(memory).await.map_err(ToolError::from)?;
    let Some(space) = why.space else {
        return Err(ShareRefusalCode::NotYours.into());
    };
    let Some(rows) = why.decision else {
        return Err(ShareRefusalCode::NotADecision.into());
    };
    let place = match space {
        SpaceKind::Personal if snapshot.owner == by.own() => match rows.corrects {
            None => Place::Own,
            Some(named) => corrected(&reader, by.own(), named).await?,
        },
        SpaceKind::Group
            if snapshot.writer.by == ctx.authz().writer().by
                || rows.sentences.iter().any(|row| row.original.is_some()) =>
        {
            Place::Group(snapshot.owner)
        }
        SpaceKind::Personal | SpaceKind::Group => {
            return Err(ShareRefusalCode::NotYours.into());
        }
    };
    let newer = newest(&reader, memory)
        .await?
        .filter(|newest| newest.handle != memory.into_inner());
    Ok(Found {
        memory,
        snapshot,
        rows,
        place,
        newer,
    })
}

async fn corrected(
    reader: &RowReader<'_>,
    own: OwnerId,
    named: MemoryId,
) -> Result<Place, ToolError> {
    let Some(version) = readable(reader, named, ReadAt::Version).await? else {
        return Ok(Place::CorrectedGone);
    };
    // An admin may have moved it into this person's own space.
    if version.owner == own {
        return Ok(Place::CorrectedGone);
    }
    Ok(match newest(reader, named).await? {
        Some(newest) => Place::Correction(Corrected {
            group: version.owner,
            series: version.series.into_inner(),
            named,
            newest,
        }),
        None => Place::CorrectedGone,
    })
}

/// The two gates' answers for one share or giving.
#[derive(Default)]
struct Judged {
    refusals: Vec<ShareRefusal>,
    group: Option<OpenGroup>,
    act: Option<ShareAct>,
    facts: ShareFacts,
}

/// Everything that stands between `found` and `to` for exactly `give`, in the
/// order of `Proxiima.OwnerAuthority.shareOrder`. An act that is refused
/// before the host is asked does not ask it.
async fn judge(
    Desk { ctx, by }: &Desk,
    found: &Found,
    to: Option<OwnerId>,
    give: &[Uuid],
    over: Option<Uuid>,
    look: Look,
) -> Result<Judged, Stop> {
    let engine = ctx.engine();
    let mut judged = Judged::default();
    let group = found.group().or(to);
    let held_by_group = matches!(found.place, Place::Group(_));
    if to.is_some_and(|to| group != Some(to)) {
        judged
            .refusals
            .push(ShareRefusalCode::AlreadyInAnotherGroup.into());
    }
    match (&found.place, &found.newer) {
        // What the group has of any version is its sayers' to change.
        (Place::Group(_), _) | (Place::Own, None) => {}
        (_, Some(newer)) => judged.refusals.push(ShareRefusal::head_moved(newer)),
        // `Proxiima.Decisions.a_correction_of_nothing_is_refused`.
        (Place::CorrectedGone, None) => {
            judged.refusals.push(ShareRefusalCode::CorrectedGone.into());
        }
        // `Proxiima.Decisions.join`,
        // `Proxiima.Decisions.only_a_seen_head_takes_a_version`,
        // `Proxiima.Decisions.a_moved_head_refuses_the_join`.
        (Place::Correction(corrected), None) => {
            let newest = corrected.newest.handle;
            if newest != corrected.named.into_inner() && over != Some(newest) {
                judged
                    .refusals
                    .push(ShareRefusal::head_moved(&corrected.newest));
            }
        }
    }
    if let Some(group) = group
        && !held_by_group
    {
        match engine.share_destination_gate(by, group, look).await? {
            Ok(open) => judged.group = Some(open),
            Err(held) => judged.refusals.push(held.into()),
        }
    }
    // A correction joins a decision the group counts already
    // (`Proxiima.HolderCaps.holderCapRefuses`).
    let adds_to = judged
        .group
        .as_ref()
        .filter(|_| matches!(found.place, Place::Own));
    judged.facts = engine.share_facts(found.memory, adds_to).await?;
    if judged.facts.space_full {
        judged.refusals.push(ShareRefusalCode::SpaceFull.into());
    }
    if judged.facts.goal_rests_on_it && matches!(found.place, Place::Correction(_)) {
        judged.refusals.push(ShareRefusalCode::GoalRestsOnIt.into());
    }
    judged.refusals.extend(found.refused(group, give));
    if let Some(group) = group
        && (look == Look::Preview || judged.refusals.is_empty())
    {
        match engine.share_person_gate(by, found.memory, group, give.to_vec(), look)? {
            Ok(act) => judged.act = Some(act),
            Err(held) => judged.refusals.push(held.into()),
        }
    }
    Ok(judged)
}

async fn preview(
    ctx: ToolCtx,
    memory: MemoryId,
    to: Option<OwnerId>,
    choice: Option<&[Uuid]>,
    over: Option<Uuid>,
) -> Result<SharePreview, ToolError> {
    let judged = async {
        let desk = Desk::open(ctx).await?;
        let found = find(&desk, memory).await?;
        let (sentences, ticked) = found.sheet(found.group().or(to), choice);
        let judged = judge(&desk, &found, to, &ticked, over, Look::Preview).await?;
        Ok::<_, Stop>((desk, found, sentences, judged))
    };
    let (Desk { ctx, by }, found, sentences, judged) = match judged.await {
        Ok(judged) => judged,
        Err(stop) => {
            return Ok(SharePreview {
                can_share: false,
                decision: None,
                refusals: stop.told()?,
            });
        }
    };
    let mut refusals = judged.refusals;
    if !offered(&ctx) {
        refusals.insert(0, ShareRefusalCode::NotOffered.into());
    }
    let group = found.group().or(to);
    let destinations = match group {
        Some(_) => Vec::new(),
        None => ctx.engine().share_destinations(&by).await?,
    };
    if group.is_none() && destinations.is_empty() {
        refusals.push(ShareRefusalCode::NoWriteRole.into());
    }
    let corrects = match found.place {
        Place::Correction(ref corrected) => Some(Statement {
            handle: corrected.newest.handle,
            statement: corrected.newest.statement.clone(),
        }),
        Place::Own | Place::CorrectedGone | Place::Group(_) => None,
    };
    // The private versions of a correction are erased, not shared.
    let earlier = match found.place {
        Place::Own | Place::Group(_) => judged.facts.earlier,
        Place::Correction(_) | Place::CorrectedGone => Vec::new(),
    };
    Ok(SharePreview {
        can_share: refusals.is_empty(),
        decision: Some(ShareSheet {
            shared: matches!(found.place, Place::Group(_)),
            to: group.map(as_group),
            destinations: destinations.into_iter().map(as_group).collect(),
            goes: ShareGoes {
                statement: found.statement(),
                forgotten: earlier.iter().filter(|before| before.is_none()).count(),
                earlier: earlier.into_iter().flatten().collect(),
            },
            corrects,
            not_readable: found.rows.sentences.len()
                - sentences.len()
                - found
                    .rows
                    .sentences
                    .iter()
                    .filter(|row| {
                        row.original == Some(Original::Deleted) && row.shown().words().is_none()
                    })
                    .count(),
            sentences,
        }),
        refusals,
    })
}

/// Whether this caller can call `share` on this server.
fn offered(ctx: &ToolCtx) -> bool {
    let registry = ctx.engine().registry();
    let key = ScopeKey::parse(protocol_action::CORE_SHARE_SHARE);
    registry
        .mcp_tool(CoreShareTool::NAME)
        .zip(key.ok())
        .is_some_and(|(tool, key)| {
            ctx.authz()
                .capabilities()
                .admits(&key, tool.declaration(Some("share")))
        })
}

const fn as_group(owner: OwnerId) -> VisibleTo {
    VisibleTo {
        kind: VisibleToKind::Group,
        owner: owner.into_inner(),
    }
}

struct ShareRequest {
    decision: MemoryId,
    to: OwnerId,
    give: Vec<Uuid>,
    over: Option<Uuid>,
}

/// Share, or find what an earlier call shared and set the same sentences.
async fn share(ctx: ToolCtx, request: &ShareRequest) -> Result<ShareDone, Stop> {
    let desk = Desk::open(ctx).await?;
    for _ in 0..LOOKS {
        let mut was = None;
        let found = match find(&desk, request.decision).await {
            Ok(found) => found,
            Err(stop) => {
                // A shared correction is gone from the private space. The key
                // its share wrote names the group's version.
                let key = correction_key(request.decision)?;
                match desk.ctx.engine().joined_before(&desk.by, &key).await? {
                    Some(joined) => {
                        was = Some(request.decision);
                        find(&desk, joined).await?
                    }
                    None => return Err(stop),
                }
            }
        };
        if let Some(done) = share_found(&desk, request, found, was).await? {
            return Ok(done);
        }
    }
    Err(ToolError::from(ProtocolError::capacity_exhausted(
        "the decision kept moving; share again",
    ))
    .into())
}

/// `None` when the decision moved since it was found.
async fn share_found(
    desk: &Desk,
    request: &ShareRequest,
    found: Found,
    was: Option<MemoryId>,
) -> Result<Option<ShareDone>, Stop> {
    let judged = judge(
        desk,
        &found,
        Some(request.to),
        &request.give,
        request.over,
        Look::Act,
    )
    .await?;
    let act = match judged.act {
        Some(act) if judged.refusals.is_empty() => act,
        _ => return Err(Stop::Refused(judged.refusals)),
    };
    let engine = desk.ctx.engine();
    let done =
        |given: Given, changed: bool, joined: Option<MemoryId>, was: Option<MemoryId>| ShareDone {
            shared: true,
            changed,
            given: given.given,
            withheld: given.withheld,
            handle: joined.map(MemoryId::into_inner),
            was: was.map(MemoryId::into_inner),
        };
    let stopped = match (&found.place, judged.group) {
        (Place::Group(_), _) => {
            return match engine.give_sentences(act, true).await? {
                GiveOutcome::Set(given) => {
                    let joined = was.map(|_| found.memory);
                    Ok(Some(done(given, given.changed, joined, was)))
                }
                GiveOutcome::Refused(refused) => Err(sentences_refused(refused)),
                GiveOutcome::NotWithAGroup => Ok(None),
            };
        }
        (Place::Own, Some(group)) => engine.share_decision(&desk.by, act, group).await?,
        (Place::Correction(corrected), Some(group)) => {
            let version = next_version(&found, corrected)?;
            match engine
                .share_correction(&desk.by, act, group, version)
                .await?
            {
                CorrectionShared::Joined(joined, given) => {
                    return Ok(Some(done(given, true, Some(joined), Some(found.memory))));
                }
                CorrectionShared::Stopped(stopped) => stopped,
                CorrectionShared::CorrectedGone => {
                    return Err(ShareRefusalCode::CorrectedGone.into());
                }
                CorrectionShared::GroupMovedOn | CorrectionShared::Repeated => return Ok(None),
            }
        }
        (Place::CorrectedGone, _) => return Err(ShareRefusalCode::CorrectedGone.into()),
        (Place::Own | Place::Correction(_), None) => {
            return Err(ShareRefusalCode::NoWriteRole.into());
        }
    };
    match stopped {
        ShareOutcome::Shared(given) => Ok(Some(done(given, true, None, None))),
        ShareOutcome::Refused(refused) => Err(sentences_refused(refused)),
        ShareOutcome::HeadMoved(_) | ShareOutcome::NotInOwnSpace => Ok(None),
        ShareOutcome::NotAGroup => Err(ShareRefusalCode::NoWriteRole.into()),
        ShareOutcome::GoalRestsOnIt => Err(ShareRefusalCode::GoalRestsOnIt.into()),
    }
}

fn sentences_refused(refused: Vec<GiveRefused>) -> Stop {
    Stop::Refused(refused.into_iter().map(ShareRefusal::from).collect())
}

/// The request key of the version a private correction becomes. It is made
/// from the private version alone, so a repeated share finds the first one.
fn correction_key(private: MemoryId) -> Result<RequestKey, ToolError> {
    let private = private.into_inner();
    let key = IdempotencyKey::new(format!("share:{private}")).map_err(ToolError::InvalidInput)?;
    Ok(RequestKey::new(
        KeyScope::Decision,
        key,
        ContentFingerprint::builder(KeyScope::Decision)
            .uuid_set("share", [private])
            .build(),
    ))
}

/// What the group's series gets from a private correction: its statement, its
/// day and every sentence it rests on, still withheld.
fn next_version(found: &Found, corrected: &Corrected) -> Result<NewVersion, ToolError> {
    let stored = found
        .snapshot
        .payload
        .as_ref()
        .and_then(|payload| payload.downcast_ref::<DecisionV1>())
        .ok_or_else(|| ToolError::Other("a decision without its payload".into()))?;
    let payload = DecisionV1 {
        statement: stored.statement.clone(),
        basis: DecisionBasis {
            corrects: None,
            kept: found.rows.sentences.iter().map(|row| row.slot).collect(),
            new: Vec::new(),
        },
    };
    let language = crate::lexical_language::resolve_lexical_language(None, &payload.statement)
        .map_err(|error| ToolError::InvalidInput(error.to_string()))?;
    let decided_at = found
        .snapshot
        .occurred_at
        .unwrap_or(found.snapshot.created_at);
    let draft = FactWriteCommand::from_payload(SOURCE_ID, &payload)
        .with_lexical_language(Some(language))
        .with_handle(Some(corrected.series))
        .request_key(correction_key(found.memory)?)
        .occurred_at(decided_at);
    Ok(NewVersion {
        draft,
        payload,
        over: MemoryId::new(corrected.newest.handle),
    })
}

async fn give(ctx: ToolCtx, decision: MemoryId, sentence: Uuid) -> Result<bool, Stop> {
    let desk = Desk::open(ctx).await?;
    let found = find(&desk, decision).await?;
    let Place::Group(group) = found.place else {
        return Err(ShareRefusalCode::NotShared.into());
    };
    let engine = desk.ctx.engine();
    let act = engine.share_person_gate(&desk.by, decision, group, vec![sentence], Look::Act)??;
    match engine.give_sentences(act, false).await? {
        GiveOutcome::Set(given) => Ok(given.changed),
        GiveOutcome::Refused(refused) => Err(sentences_refused(refused)),
        GiveOutcome::NotWithAGroup => Err(ShareRefusalCode::NotShared.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::validate_action_args;

    /// No alias: `preview` is not an action of the write tool.
    #[test]
    fn the_preview_is_its_own_tool() {
        assert_eq!(CorePreviewShareTool::EFFECT, Some(ToolEffect::ReadOnly));
        assert!(
            !CoreShareTool::ACTION_ARG_SPECS
                .iter()
                .any(|spec| spec.effect.is_read_only())
        );
        let old = serde_json::json!({"action": "preview", "decision": Uuid::nil()});
        let refused =
            validate_action_args(CoreShareTool::NAME, CoreShareTool::ACTION_ARG_SPECS, &old)
                .expect_err("the write tool previews nothing");
        assert!(matches!(refused, ToolError::InvalidInput(_)), "{refused:?}");
        serde_json::from_value::<SharePreviewArgs>(old).expect_err("the preview takes no action");
    }
}
