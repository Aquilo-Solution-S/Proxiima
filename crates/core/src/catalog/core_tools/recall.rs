//! `core_recall` — cue-driven sketch packet. This is how Self is retrieved.

use crate::PinTargetKind;
use crate::catalog::ToolEffect;
use crate::engine::row_reader::{RowReader, goal_versions};
use std::collections::{HashMap, HashSet};

use futures::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::embedding::{AskedVector, NearestPassage};
use crate::engine::GetMemoriesReadRequest;
use crate::protocol::tool as protocol_tool;
use crate::read_models::{EARLIER_VERSIONS_MAX, MemorySnapshot};
use crate::storage_ports::other_stores::RemoteRecall;
use crate::verbs::decision::SentenceRow;
use crate::verbs::goal_write::GoalState;
use crate::verbs::query::{
    EarlierGoalWords, EntityKind, GoalMotivationFilter, GoalRow, QueryRequest, SupersessionStatus,
};
use crate::{
    EmbeddableEntityRef, GoalHandle, GoalId, MemoryId, MemoryKind, NextTurn, SentenceSpeaker, Tool,
    ToolCtx, ToolError,
};
use uuid::Uuid;

use super::get_memories::memories_uri;
use super::get_memory::{goal_versions_uri, memory_uri};
use super::goal_reads::readable_goal_uri;
use super::memory_spaces::ResolvedMemorySpace;
use super::memory_why::why_uri;
use super::other_stores::{SearchStores, only_here, recall_remotes, route_search};
use super::search_memories::recall_question::{NamedGoals, RecallQuestion};
use super::search_memories::{SearchConversations, UnansweredStore};
use super::turn::{SaidBy, Turn, newest_first};
use super::written_by::{Asker, WrittenBy};

pub(super) mod other_stores;

const DEFAULT_LIMIT: u32 = crate::ledger!(Proxiima.Query.defaultRecallLimit);
const MAX_LIMIT: u32 = crate::ledger!(Proxiima.Query.maxRecallLimit);
const MAX_SUBJECTS: usize = crate::ledger!(Proxiima.Query.maxRecallSubjects);
const SKETCH_CHARS: usize = crate::ledger!(Proxiima.Query.sketchChars);
const TEXT_CHARS: usize = crate::ledger!(Proxiima.Query.recallTextChars);
/// Goals shown for the question's words beside memories.
const NAMED_GOALS: u32 = crate::ledger!(Proxiima.Query.recallNamedGoalsMax);

#[derive(Debug, Default)]
pub struct RecallTool;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RecallArgs {
    #[serde(default)]
    #[schemars(
        length(max = crate::catalog::MAX_QUERY_CHARS),
        description = "The question or situation, in words. At least one of query or subjects is required."
    )]
    pub query: Option<String>,
    #[serde(default)]
    #[schemars(
        length(max = crate::catalog::MAX_QUERY_CHARS),
        description = "The query again in other words: the everyday ones people may have said or noted it in, in their language. Often finds more."
    )]
    pub other_words: Option<String>,
    #[serde(default)]
    #[schemars(
        length(max = MAX_SUBJECTS),
        description = "Memories the situation is about, by UUID."
    )]
    pub subjects: Vec<String>,
    #[serde(default)]
    #[schemars(
        description = "Goal finds Goals for the query, then lists Active/InProgress ones. Perspective keeps these Goals too."
    )]
    pub kind: Option<EntityKind>,
    #[serde(default = "default_limit")]
    #[schemars(
        range(min = 1),
        description = "Max sketches, at most 32. Up to four Goals come on top unless kind is Goal."
    )]
    pub limit: u32,
    #[serde(default)]
    #[schemars(description = "Key from core_memory_spaces. Omit for all.")]
    pub space: Option<String>,
    /// The stores the query asks. Left out of the static schema: a deployment
    /// with an other-stores port renders it per caller
    /// ([`super::render_stores`]); without one only this
    /// store's number is accepted.
    #[serde(default)]
    #[schemars(skip)]
    pub stores: Option<Vec<u16>>,
}

fn default_limit() -> u32 {
    DEFAULT_LIMIT
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct RecallOutput {
    /// The selected space key (`current` for the session's bound owner,
    /// otherwise the owner key from `core_memory_spaces`) for the subjects'
    /// Perspectives and the Active or `InProgress` Goals the question did
    /// not find. Question matches, Goals among them, come from it alone
    /// when the request names it, else from every readable space; each names
    /// its own.
    pub space: String,
    pub sketches: Vec<RecallSketch>,
    /// The conversation turns that match the question and those said later on the
    /// matter, apart from `sketches`, so that no turn takes a memory's place.
    /// Absent without a question, and where `kind` asks for no Facts
    /// (`Proxiima.Query.turnPlace`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversations: Option<RecallConversations>,
    /// The question leg ran lexical-only in a space it read: the space's
    /// Owner had no route meeting its minimum revision, the embedding call
    /// failed, or storage refused the vector read.
    ///
    /// Declared rather than logged. A silent Hybrid→Lexical degrade reads to
    /// the caller as "nothing is remembered about X" during what is actually a
    /// provider outage; `core/search_memories` already reports this case on
    /// the wire, and the two surfaces have to agree that it is declarable.
    ///
    /// Also `true` where only a second question failed, the one for the turns
    /// said later (`Proxiima.Search.laterTurnsMax`) or for the newer memories
    /// (`Proxiima.Search.laterMemoriesMax`): then those are missing. So is
    /// `said_later_near_this` where no question was asked by vectors. Those that
    /// share a name with the best match need no vectors. It says so of another
    /// store's answer too.
    pub degraded_to_lexical: bool,
    /// Present when the question asked other stores: each that did not answer,
    /// as `{store, why}`. What they hold on the matter is missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unanswered: Option<Vec<UnansweredStore>>,
    /// `true` when other stores are wired but their list did not answer, so the
    /// question asked this store only. Absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inventory_unanswered: Option<bool>,
    /// What is left to do with the message that brought the question. Store what
    /// it tells and no hit holds: a small agent asks first and, when it finds
    /// nothing, answers and lets the news go. That part is absent where `kind`
    /// asks for no Facts and for a caller who may not store a note. Bring a Goal
    /// shown here up to date where the message ends or changes it: that part
    /// stands where an open Goal of this store is shown and the caller is offered
    /// `mark_achieved`, `abandon`, `pause` or `modify` of `core_goal` for its
    /// owner. Absent without a question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_you_answer: Option<String>,
}

impl RecallOutput {
    /// Nothing found in the space `space`.
    fn empty(space: String) -> Self {
        Self {
            space,
            sketches: Vec::new(),
            conversations: None,
            degraded_to_lexical: false,
            unanswered: None,
            inventory_unanswered: None,
            before_you_answer: None,
        }
    }
}

/// The turns of a recall that stand apart from its sketches.
#[derive(Debug, Serialize, Deserialize, JsonSchema, Clone)]
pub struct RecallConversations {
    /// The best matches, at most `limit` and never more than
    /// `Proxiima.Search.recallTurnsMax`, and beside them at most
    /// `Proxiima.Search.laterTurnsMax` turns said later on the matter of the
    /// best one and `Proxiima.Search.namedTurnsMax` that a shown one names in
    /// `said_later_near_this`, newest first; turns without a known time stand last
    /// (`Proxiima.Query.standsBefore`). Those of another store come on
    /// top and are counted there.
    pub turns: Vec<RecallTurn>,
    /// Whether more turns matched the question than are shown, or may have:
    /// what was left unread can also be copies of the shown ones.
    /// `core_search_memories` over the same spaces with
    /// `schema_id: "core/utterance-v1"` pages through all of them, one wording of
    /// the question at a time. A turn said later that stands here need not match
    /// the question itself.
    pub has_more: bool,
}

const fn turn_kind() -> EntityKind {
    EntityKind::Fact
}

/// One conversation turn, cut to its start or the passage that matches.
#[derive(Debug, Serialize, Deserialize, JsonSchema, Clone)]
pub struct RecallTurn {
    pub handle: String,
    /// Full resource URI to read this turn, when the caller's token offers the
    /// memory resource.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    /// Always `Fact`: a conversation turn is a memory, never a Goal.
    #[serde(default = "turn_kind")]
    pub kind: EntityKind,
    /// As on a [`RecallSketch`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<u16>,
    /// The space the turn is in, as on a [`RecallSketch`].
    pub space: String,
    /// Present where somebody else wrote it, so that its "I" and "my" are not
    /// the caller's. Absent on the caller's own words and in their own space.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub written_by: Option<WrittenBy>,
    pub sketch: String,
    pub turn: SaidBy,
    /// The first line of the turn after this one in its conversation. Absent
    /// when no readable turn follows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_turn: Option<NextTurn>,
    /// Where `next_turn` is the agent's: the first line of the next turn the
    /// person said, so that a suggestion shows what they made of it. Absent
    /// when they said no more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person_reply: Option<String>,
    /// On an agent's turn: the first line of what the person said last before
    /// it, so that a confirmation shows what it confirms. Absent when they said
    /// nothing before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replies_to: Option<String>,
    /// The turn that was said later in another conversation and lies nearest to this
    /// one, so that it may have changed what this one says. Absent where none is near
    /// (`Proxiima.Search.saidLaterPercent`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub said_later_near_this: Option<SaidLater>,
    /// The handles of the other turns that store this message, as a forked
    /// conversation leaves them, by admission. Absent when there are none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub copies: Vec<String>,
}

/// A later turn, by its time and its first line. Its handle is there where this recall
/// does not show it.
#[derive(Debug, Serialize, Deserialize, JsonSchema, Clone, PartialEq, Eq)]
pub struct SaidLater {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    #[schemars(with = "String")]
    pub said_at: time::OffsetDateTime,
    pub line: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, Clone)]
pub struct RecallSketch {
    pub handle: String,
    /// Full resource URI to read this item, when the caller's token offers that
    /// resource here. Absent for another store's Goal and when the caller's
    /// scope does not offer it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    /// On another store's Goal: where to read it at its issuing store, when
    /// both stores allow the Goal resource. Absent everywhere else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_at_store: Option<String>,
    /// The number of the other store that holds it. Absent on a memory of this
    /// one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<u16>,
    /// The memory's owning space, as a `proxiima://memory/{id}` read reports it: `current`
    /// for the session's own owner, otherwise the owner's key from
    /// `core_memory_spaces`. Always present; `null` means the owner is
    /// unknown: the memory is no longer readable. Beside `store`, the key that
    /// store gives the space, where `current` is the caller's own space there.
    /// A missing `space` is refused, never read as unknown.
    #[serde(deserialize_with = "Option::deserialize")]
    pub space: Option<String>,
    /// Present where somebody else wrote it, so that its "I" and "my" are not
    /// the caller's. Absent on the caller's own words, in their own space and
    /// on a Goal, whose versions are written by whoever changes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub written_by: Option<WrittenBy>,
    pub kind: EntityKind,
    /// When this version was written, as in `core_search_memories`; for a
    /// Goal, its last change. Absent only in an answer stored before
    /// sketches carried it.
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<String>")]
    pub created_at: Option<time::OffsetDateTime>,
    /// When a Fact was observed, as in `core_search_memories`. Absent for
    /// every other kind.
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<String>")]
    pub occurred_at: Option<time::OffsetDateTime>,
    pub sketch: String,
    /// The start of the memory's own text or, of a long one, the passage that
    /// matches the question; `…` where words are left out. For a Goal, of what
    /// it asks for beside its title. Absent where `sketch` says all of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    pub reason: RecallReason,
    /// Who said a conversation turn, with which tool and when. Absent when the
    /// memory is no turn. Only a subject can be one: the question's turns
    /// stand in `conversations`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<SaidBy>,
    /// On a decision of this store: the resource that reads the sentences it
    /// rests on and the version it replaced. Absent on every other memory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// Beside `why`: the sentences the decision rests on, in the order said, as
    /// far as they fit in the length of a `text`. `why` reads all of them, with
    /// day and tool. Absent where the caller may read none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub said: Vec<SaidSentence>,
    /// On a memory that was revised, and on a Goal whose words were: what it said
    /// before. Absent where nothing readable came before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earlier: Option<Earlier>,
    /// The state of a Goal at its current version. Absent on every other
    /// kind and on a subject that names an earlier version of a Goal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<GoalState>,
}

/// A sentence a decision rests on.
#[derive(Debug, Serialize, Deserialize, JsonSchema, Clone, PartialEq, Eq)]
pub struct SaidSentence {
    pub speaker: SentenceSpeaker,
    /// `…` where it is cut.
    pub text: String,
}

/// The first `TEXT_CHARS` characters of what `rows` show their reader
/// (`Proxiima.Decisions.shows`).
fn start_of_sentences(rows: &[SentenceRow]) -> Vec<SaidSentence> {
    let shown = rows.iter().filter_map(|row| row.shown().words());
    cut_said(shown.map(|sentence| (sentence.speaker, sentence.words.as_ref())))
}

/// The first `TEXT_CHARS` characters of `sentences` together.
fn cut_said<'a>(sentences: impl Iterator<Item = (SentenceSpeaker, &'a str)>) -> Vec<SaidSentence> {
    let mut left = TEXT_CHARS;
    let mut said = Vec::new();
    for (speaker, words) in sentences {
        if left == 0 {
            break;
        }
        said.push(SaidSentence {
            speaker,
            text: start(words, left),
        });
        left = left.saturating_sub(words.chars().count());
    }
    said
}

/// What a revised memory or Goal said before.
#[derive(Debug, Serialize, Deserialize, JsonSchema, Clone, PartialEq, Eq)]
pub struct Earlier {
    /// The title a Goal had before, where that was another one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The start of the text of the version it replaced, `…` where it is cut.
    /// Absent where only a Goal's title was changed or one of the texts is not
    /// known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// The resource that reads that version and those before it, newest first; for
    /// a Goal, all its versions.
    /// Absent where the caller's token does not offer it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<String>,
}

impl Earlier {
    /// What the Goal `goal` said before its words were changed.
    pub(super) fn of_goal(ctx: &ToolCtx, goal: &GoalRow, before: &EarlierGoalWords) -> Self {
        let text = before.text.as_ref().zip(goal.text.as_ref());
        let text = text.filter(|(before, now)| before != now);
        Self {
            title: (before.title != goal.title).then(|| before.title.clone()),
            text: text.map(|(before, _)| start_of(before)),
            read: goal_versions_uri(ctx, goal.handle),
        }
    }

    /// What `replaced` says of itself and of the versions before it, all from
    /// its own read: one forgotten since is not named.
    fn of(ctx: &ToolCtx, replaced: &MemorySnapshot) -> Option<Self> {
        let before = replaced.earlier.iter().copied();
        let versions: Vec<_> = std::iter::once(replaced.memory_id)
            .chain(before)
            .take(usize::try_from(EARLIER_VERSIONS_MAX).unwrap_or(usize::MAX))
            .collect();
        Some(Self {
            title: None,
            text: Some(start_of(replaced.text.as_deref()?)),
            read: memories_uri(ctx, &versions),
        })
    }
}

/// Why a sketch is in the packet, in packet order. `question` stands on the
/// matches and on what belongs to the first of them: memories newer than the best
/// or the second match and near to it (`Proxiima.Search.laterMemoriesOf`), and
/// memories that share a name with the best, or a part of one
/// (`Proxiima.Search.sameNamesMax`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum RecallReason {
    Subject,
    CueTouch,
    Question,
    AssignedGoal,
    UnassignedGoal,
}

impl Tool for RecallTool {
    const OPEN_WORLD: bool = true;
    // `stores` is rendered per caller.
    const CALLER_RENDERED_FIELDS: &'static [&'static str] = &["stores"];
    const NAME: &'static str = protocol_tool::CORE_RECALL;
    const TITLE: &'static str = "Recall a memory";
    const DESCRIPTION: &'static str = "Sketches for a query and/or subject handles, long text cut (`…`). A query asks every readable space, or only `space`; Goals it matches come in any state. Perspectives and other Active/InProgress Goals from `space` (default current), other subjects from any. Matching conversation turns and later ones on the matter stand apart in `conversations`, newest first and cut short: search before you rely on one, and say its tool and day where known. A recall goes by meaning, not by date: for what happened, was said or decided in a period use core_search_memories with since and until; also for other filters. For what the user is working on, should do next, has open, paused, finished or gave up, do not query: read the list `proxiima://goals?state=Active,InProgress,Paused,Achieved,Abandoned` with the states asked for, `&space=` for one space.";
    const EFFECT: Option<ToolEffect> = Some(ToolEffect::ReadOnly);
    type Args = RecallArgs;
    type Output = RecallOutput;

    fn call(ctx: ToolCtx, args: RecallArgs) -> BoxFuture<'static, Result<RecallOutput, ToolError>> {
        Box::pin(async move { recall(ctx, args).await })
    }
}

async fn recall(ctx: ToolCtx, args: RecallArgs) -> Result<RecallOutput, ToolError> {
    crate::reject_zero_limit(Some(args.limit))?;
    let question = Question::of(&args);
    require_cue(!matches!(question, Ok(None)), &args.subjects)?;
    if args.subjects.len() > MAX_SUBJECTS {
        return Err(ToolError::InvalidInput(format!(
            "at most {MAX_SUBJECTS} subjects; got {}",
            args.subjects.len()
        )));
    }
    let question = question?;
    let limit = args.limit.min(MAX_LIMIT);
    let stores = stores_asked(&ctx, &args, question.is_some()).await?;
    let here = async {
        // The subjects are looked up here, whoever is asked the question.
        if stores.route.local || !args.subjects.is_empty() {
            recall_here(&ctx, &args, question, limit, stores.route.local).await
        } else {
            let nothing = RecallOutput::empty(space_of(&ctx, &args)?.key);
            Ok((nothing, OpenGoal::NotShown))
        }
    };
    let there = async {
        let (question, service) = question.zip(stores.service.as_deref())?;
        if stores.route.remotes.is_empty() {
            return None;
        }
        let asked = RemoteRecall {
            query: question.query.to_owned(),
            other_words: question.other_words.map(str::to_owned),
            kind: args.kind,
            limit: limit.div_ceil(2),
        };
        Some(recall_remotes(&ctx, service, &stores.route.remotes, &asked).await)
    };
    let ((mut answer, open_goal), there) =
        futures::future::try_join(here, async { Ok(there.await) }).await?;
    answer.inventory_unanswered = stores.inventory_unanswered.then_some(true);
    if question.is_some() {
        answer.before_you_answer = what_is_left(&ctx, args.kind, open_goal);
    }
    if let Some((answered, unanswered)) = there {
        answer.add(answered.into_iter().map(|(_, found)| found).collect());
        let unanswered = unanswered.into_iter();
        let unanswered = unanswered.map(|(store, why)| UnansweredStore { store, why });
        answer.unanswered = Some(unanswered.collect());
    }
    Ok(answer)
}

/// Whether a recall shows an open Goal that the caller can end or change.
#[derive(Clone, Copy)]
enum OpenGoal {
    Shown,
    NotShown,
}

/// `RecallOutput::before_you_answer` of a recall of `kind`.
fn what_is_left(ctx: &ToolCtx, kind: Option<EntityKind>, open_goal: OpenGoal) -> Option<String> {
    let news = match kind {
        None | Some(EntityKind::Fact) => store_what_is_new(ctx),
        Some(EntityKind::Abstraction | EntityKind::Perspective | EntityKind::Goal) => None,
    };
    let goal = match open_goal {
        OpenGoal::Shown => Some(
            "A Goal above that the user's message finishes, drops, puts off or changes is out of \
             date: set it right with core_goal before you answer."
                .to_owned(),
        ),
        OpenGoal::NotShown => None,
    };
    match (news, goal) {
        (Some(news), Some(goal)) => Some(format!("{news} {goal}")),
        (one, other) => one.or(other),
    }
}

/// The request to store what no hit holds. It names a tool where the caller's
/// listing does: one that writes to a space the call names needs any that takes
/// a write, `core_decide` the caller's own.
fn store_what_is_new(ctx: &ToolCtx) -> Option<String> {
    let authz = ctx.authz();
    let decides = ctx.may_call(protocol_tool::CORE_DECIDE)
        && authz.own_space().is_some_and(crate::OwnSpace::is_writable);
    let (decision, revised) = if decides {
        (" (a decision with core_decide)", "note or decision")
    } else {
        ("", "note")
    };
    let stores = ctx.may_call(protocol_tool::CORE_REMEMBER)
        && !authz.writable_owners(MemoryKind::Fact).is_empty();
    stores.then(|| {
        format!(
            "What the user has just told you and no hit here holds is still to be stored: store \
             what will still hold after this task with core_remember{decision}, before you \
             answer. What changes a stored {revised} names it in `supersedes`; what a hit already \
             says is not stored again."
        )
    })
}

/// The question of a recall in the wordings it is given in.
#[derive(Clone, Copy)]
struct Question<'a> {
    query: &'a str,
    other_words: Option<&'a str>,
}

impl<'a> Question<'a> {
    /// The one wording given is the query, whichever argument holds it.
    fn of(args: &'a RecallArgs) -> Result<Option<Self>, ToolError> {
        let words = |field, given: &'a Option<String>| {
            let given = given.as_deref().filter(|words| !words.trim().is_empty());
            given
                .map(|words| crate::validate_trimmed_len(field, words, crate::MAX_QUERY_CHARS))
                .transpose()
        };
        let other_words = words("other_words", &args.other_words)?;
        Ok(match words("query", &args.query)? {
            Some(query) => Some(Self { query, other_words }),
            None => other_words.map(|query| Self {
                query,
                other_words: None,
            }),
        })
    }
}

/// The stores the question goes to. A space is one of this store, and a memory
/// among the subjects is looked up here.
async fn stores_asked(
    ctx: &ToolCtx,
    args: &RecallArgs,
    question: bool,
) -> Result<SearchStores, ToolError> {
    let named = args.stores.as_deref();
    super::other_stores::require_a_store(named)?;
    match (question, &args.space) {
        (true, None) => route_search(ctx, named, None).await,
        (true, Some(_)) => only_here(ctx, "space", named),
        (false, _) => only_here(ctx, "subjects", named),
    }
}

/// What this store holds: the subjects and what belongs to them. Where the
/// question is `asked_here`, also what matches it and the open Goals of the space.
async fn recall_here(
    ctx: &ToolCtx,
    args: &RecallArgs,
    question: Option<Question<'_>>,
    limit: u32,
    asked_here: bool,
) -> Result<(RecallOutput, OpenGoal), ToolError> {
    let space = space_of(ctx, args)?;
    let engine = ctx.engine();
    let mut subjects = Vec::new();
    for raw in &args.subjects {
        subjects.push(ctx.resolve_memory(raw)?);
    }

    let reader = engine.row_reader(ctx.authz()).await?;
    let mut packet = Packet::new();
    let mut asked = AskedQuestion::default();
    // `Causa.situatedSelf`.
    collect_subjects(ctx, &reader, space.owner, &subjects, &mut packet).await?;
    collect_cue_touch(ctx, &reader, space.owner, &subjects, &mut packet).await?;
    // A recall of Goals shows no memory. It needs the Perspectives that match,
    // for the Goals they motivate, and those of the selected space.
    let goals_only = args.kind == Some(EntityKind::Goal);
    if let Some(Question { query, other_words }) = question.filter(|_| asked_here) {
        let named_goals = if goals_only { limit } else { NAMED_GOALS };
        let question = RecallQuestion {
            query,
            other_words,
            kind: args
                .kind
                .map(|kind| MemoryKind::of(kind).unwrap_or(MemoryKind::Perspective)),
            limit,
            shows_memories: !goals_only,
            goals: match (includes_goals(args.kind), &args.space) {
                (false, _) => NamedGoals::None,
                (true, Some(_)) => NamedGoals::OfItsSpace(&reader),
                (true, None) => NamedGoals::OfAllSpaces(&reader),
            },
            goals_read: named_goals + packet.held_goals(),
            space: (args.space.is_some() || goals_only).then_some(space.key.as_str()),
        };
        asked = collect_question(ctx, &reader, &question, named_goals, &mut packet).await?;
    }
    mark_perspective_heads(&reader, &mut packet).await?;
    if includes_goals(args.kind) {
        let slot = packet.goal_slot(args.kind, limit);
        let perspectives = packet.head_perspective_ids(space.owner, slot);
        collect_assigned_goals(ctx, &reader, perspectives, limit, &mut packet).await?;
        if slot == GoalSlot::Available && asked_here {
            collect_unassigned_goals(ctx, engine, space.owner, limit, &mut packet).await?;
        }
    }

    let shown = packet.finish(args.kind, limit);
    let turns = asked.turns.iter().flat_map(|found| &found.turns);
    let turns = turns.map(|hit| {
        let turn = EmbeddableEntityRef::Memory {
            kind: MemoryKind::Fact,
            memory_id: MemoryId::new(hit.memory),
        };
        (crate::OwnerId::new(hit.owner), turn)
    });
    let versions: Vec<_> = shown.iter().map(Entry::version).chain(turns).collect();
    let passages = async { Ok(reader.nearest_passages(&versions, &asked.vectors).await?) };
    let (read, passages) =
        futures::future::try_join(read_shown(ctx, &reader, &shown), passages).await?;
    let conversations = asked
        .turns
        .map(|found| recalled_turns(ctx, found, &passages, asked.said_later))
        .transpose()?;
    let shown = told(ctx, shown, read, &passages);
    let can_set_right = |entry: &Entry| {
        let may = |action| ctx.may_take(protocol_tool::CORE_GOAL, action, &entry.owner);
        entry.state.is_some_and(GoalState::is_open)
            && ["mark_achieved", "abandon", "pause", "modify"]
                .into_iter()
                .any(may)
    };
    let open_goal = if shown.iter().any(can_set_right) {
        OpenGoal::Shown
    } else {
        OpenGoal::NotShown
    };
    let answer = RecallOutput {
        sketches: shown.into_iter().map(Entry::into_sketch).collect(),
        conversations,
        degraded_to_lexical: asked.degraded_to_lexical,
        ..RecallOutput::empty(space.key)
    };
    Ok((answer, open_goal))
}

/// The space the Goals and Perspectives of a recall come from.
fn space_of(ctx: &ToolCtx, args: &RecallArgs) -> Result<ResolvedMemorySpace, ToolError> {
    super::memory_spaces::resolve_space_owner(
        ctx,
        args.space.as_deref(),
        super::memory_spaces::SpaceDefault::Current,
    )
}

async fn collect_subjects(
    ctx: &ToolCtx,
    reader: &RowReader<'_>,
    owner: crate::OwnerId,
    subjects: &[MemoryId],
    packet: &mut Packet,
) -> Result<(), ToolError> {
    if subjects.is_empty() {
        return Ok(());
    }
    let named: Vec<Found> = subjects.iter().map(|id| (*id, None)).collect();
    let sketches = load_sketches_in_order(reader, &named).await?;
    for sketch in sketches {
        if sketch.kind == EntityKind::Perspective && sketch.owner != owner {
            continue;
        }
        packet.insert(ctx, &sketch, RecallReason::Subject);
        packet.set_head(sketch.id, sketch.kind != EntityKind::Perspective);
    }
    name_goals(reader, packet).await
}

/// A sketch keeps no state either: it is read for the Goals among the
/// subjects that are named by their current version. An older version says
/// none, since the Goal has moved on.
async fn name_goals(reader: &RowReader<'_>, packet: &mut Packet) -> Result<(), ToolError> {
    let versions = packet.ids_of(EntityKind::Goal);
    if versions.is_empty() {
        return Ok(());
    }
    let version = |goal: MemoryId| GoalId::new(goal.into_inner());
    let req = goal_versions(versions.into_iter().map(version).collect());
    let mut heads = QueryRequest {
        goal_ids: Vec::new(),
        ..req.clone()
    };
    let read = reader.goals(&req).await?;
    heads.goal_handles = read.goals.iter().map(|goal| goal.handle).collect();
    if heads.goal_handles.is_empty() {
        return Ok(());
    }
    for goal in reader.goals(&heads).await?.goals {
        packet.set_goal(SeriesHead::of(&goal));
    }
    Ok(())
}

/// A sketch is short and keeps no payload, so what is shown is read once for the
/// rest ([`told`]).
async fn read_shown(
    ctx: &ToolCtx,
    reader: &RowReader<'_>,
    shown: &[Entry],
) -> Result<ShownRows, ToolError> {
    let ids = |goals: bool| {
        let shown = shown.iter();
        let kept = shown.filter(move |entry| (entry.kind == EntityKind::Goal) == goals);
        kept.map(|entry| entry.handle)
    };
    let read = async |memory_ids: Vec<MemoryId>| -> Result<Vec<MemorySnapshot>, ToolError> {
        if memory_ids.is_empty() {
            return Ok(Vec::new());
        }
        let read = GetMemoriesReadRequest { memory_ids };
        Ok(reader.get_memories(&read).await?.memories)
    };
    let memories = async {
        let memories = read(ids(false).map(MemoryId::new).collect()).await?;
        let last = |memory: &MemorySnapshot| memory.earlier.first().copied();
        let replaced = async { read(memories.iter().filter_map(last).collect()).await };
        let still_shown = |memory: &MemorySnapshot| {
            let version = (memory.memory_id.into_inner(), memory.owner);
            let mut shown = shown.iter();
            shown.any(|entry| (entry.handle, entry.owner) == version)
        };
        // Read for whom `why` may be read, and for no other.
        let decisions: Vec<_> = memories
            .iter()
            .filter(|memory| address_of_why(ctx, memory).is_some() && still_shown(memory))
            .map(|memory| memory.memory_id)
            .collect();
        let said = async { Ok(reader.decision_sentences(&decisions).await?) };
        let (replaced, said) = futures::future::try_join(replaced, said).await?;
        let replaced = replaced.into_iter();
        let beside = Beside {
            replaced: replaced.map(|memory| (memory.memory_id, memory)).collect(),
            said,
        };
        Ok((memories, beside))
    };
    let goals = async {
        let versions: Vec<_> = ids(true).map(GoalId::new).collect();
        if versions.is_empty() {
            return Ok::<_, ToolError>(ShownGoals::default());
        }
        let read = goal_versions(versions.clone());
        let before = reader.earlier_goal_words(&versions);
        let (rows, before) = futures::future::try_join(reader.goals(&read), before).await?;
        Ok(ShownGoals {
            rows: rows.goals,
            before,
        })
    };
    let ((memories, beside), goals) = futures::future::try_join(memories, goals).await?;
    Ok(ShownRows {
        memories,
        beside,
        goals,
    })
}

fn address_of_why(ctx: &ToolCtx, memory: &MemorySnapshot) -> Option<String> {
    let version = memory.memory_id.into_inner();
    why_uri(ctx, memory.schema_id.as_str(), version)
}

/// What is read of the shown entries.
#[derive(Default)]
struct ShownRows {
    memories: Vec<MemorySnapshot>,
    beside: Beside,
    goals: ShownGoals,
}

/// What is read beside the shown memories.
#[derive(Default)]
struct Beside {
    /// The versions they replaced.
    replaced: HashMap<MemoryId, MemorySnapshot>,
    /// What the decisions among them rest on.
    said: HashMap<MemoryId, Vec<SentenceRow>>,
}

/// The shown Goals, and what those whose words were changed said before.
#[derive(Default)]
struct ShownGoals {
    rows: Vec<GoalRow>,
    before: HashMap<GoalId, EarlierGoalWords>,
}

/// `shown` with what `read` and `beside` say of its memories and `goals` of its
/// Goals: the start of their text, who said a turn and when, a decision's
/// reasons and what a revised one said before. A memory that was forgotten or
/// handed to another space since it was found is left out, and so is a Goal the
/// caller can read no more.
fn told(ctx: &ToolCtx, mut shown: Vec<Entry>, read: ShownRows, passages: &Passages) -> Vec<Entry> {
    let ShownRows {
        memories,
        beside,
        goals,
    } = read;
    let before = goals.before;
    let mut goals: HashMap<Uuid, GoalRow> = goals
        .rows
        .into_iter()
        .map(|goal| (goal.id.into_inner(), goal))
        .collect();
    let mut read: HashMap<(Uuid, crate::OwnerId), MemorySnapshot> = memories
        .into_iter()
        .map(|memory| ((memory.memory_id.into_inner(), memory.owner), memory))
        .collect();
    shown.retain_mut(|entry| {
        if entry.kind == EntityKind::Goal {
            let Some(goal) = goals.remove(&entry.handle) else {
                return false;
            };
            entry.uri = readable_goal_uri(ctx, goal.handle);
            let words = before.get(&goal.id);
            entry.earlier = words.map(|words| Earlier::of_goal(ctx, &goal, words));
            entry.text = entry.beside_sketch(&goal.title, goal.text, passages);
            return true;
        }
        let Some(memory) = read.remove(&(entry.handle, entry.owner)) else {
            return false;
        };
        entry.uri = memory_uri(ctx, memory.memory_id.into_inner());
        entry.why = address_of_why(ctx, &memory);
        entry.earlier = memory
            .earlier
            .first()
            .and_then(|last| Earlier::of(ctx, beside.replaced.get(last)?));
        let said = beside.said.get(&memory.memory_id);
        entry.said = said.map_or_else(Vec::new, |rows| start_of_sentences(rows));
        let display = memory
            .payload
            .as_ref()
            .map(crate::storage::SidecarPayload::display);
        let (title, turn) = display.map_or((None, None), |said| (said.title, said.turn));
        entry.turn =
            turn.map(|words| Turn::of(&words, memory.occurred_at, memory.created_at).into());
        entry.text = entry.beside_sketch(&title.unwrap_or_default(), memory.text, passages);
        true
    });
    shown
}

async fn collect_cue_touch(
    ctx: &ToolCtx,
    reader: &RowReader<'_>,
    owner: crate::OwnerId,
    subjects: &[MemoryId],
    packet: &mut Packet,
) -> Result<(), ToolError> {
    if subjects.is_empty() {
        return Ok(());
    }
    let inbound = reader
        .inbound_pin_nodes(crate::InboundPinQuery {
            targets: subjects,
            target_kind: PinTargetKind::Memory,
            kind: crate::InboundPinFilter::Scope(crate::EdgeScope::All),
            owner: Some(owner),
            memory_kind: Some(crate::MemoryKind::Perspective),
            supersession: SupersessionStatus::HeadsOnly,
            after: None,
            limit: MAX_LIMIT,
        })
        .await?;
    let touching: Vec<Found> = inbound
        .into_iter()
        .filter(|node| !packet.contains(node.id))
        .map(|node| (node.id, Some(owner)))
        .collect();
    if touching.is_empty() {
        return Ok(());
    }
    let sketches = load_sketches_in_order(reader, &touching).await?;
    for sketch in sketches {
        packet.insert(ctx, &sketch, RecallReason::CueTouch);
        packet.set_head(sketch.id, true);
    }
    Ok(())
}

/// What the question found beside the sketches.
#[derive(Default)]
struct AskedQuestion {
    turns: Option<SearchConversations>,
    said_later: HashMap<Uuid, SaidLater>,
    /// Whether a read ran lexical-only.
    degraded_to_lexical: bool,
    /// The question as it was asked by meaning.
    vectors: Vec<AskedVector>,
}

/// Reads the question's matches into `packet`, the Goals after the memories, and
/// the conversation turns among them apart.
async fn collect_question(
    ctx: &ToolCtx,
    reader: &RowReader<'_>,
    question: &RecallQuestion<'_>,
    named_goals: u32,
    packet: &mut Packet,
) -> Result<AskedQuestion, ToolError> {
    let answer = question.ask(ctx, reader).await?;
    let found: Vec<Found> = answer
        .memories
        .into_iter()
        .map(|(id, owner)| (id, Some(owner)))
        .collect();
    let sketches = load_sketches_in_order(reader, &found).await?;
    for sketch in sketches {
        packet.insert(ctx, &sketch, RecallReason::Question);
        packet.set_head(sketch.id, true);
    }
    // `Proxiima.Goals.recallGoal`. One that is not among the first can still come
    // in for another reason.
    let reason = RecallReason::Question;
    let goals = goals_in_order(reader, answer.goals).await?;
    collect_goals(ctx, reader, goals, reason, named_goals, packet).await?;
    // Declared, not logged: the caller cannot see a log line.
    Ok(AskedQuestion {
        turns: answer.turns,
        said_later: answer.said_later,
        degraded_to_lexical: answer.degraded_to_lexical,
        vectors: answer.asked,
    })
}

/// The Goals `found`, in its order, without those the caller can read no more.
async fn goals_in_order(
    reader: &RowReader<'_>,
    found: Vec<(GoalHandle, GoalId)>,
) -> Result<Vec<SeriesHead>, ToolError> {
    if found.is_empty() {
        return Ok(Vec::new());
    }
    let mut req = QueryRequest::readable();
    req.entity_kind = Some(EntityKind::Goal);
    req.include_payloads = false;
    req.limit = u32::try_from(found.len()).unwrap_or(u32::MAX);
    req.goal_handles = found
        .iter()
        .map(|(series, _)| series.into_inner())
        .collect();
    let read = reader.goals(&req).await?;
    let current = read.goals.iter().map(SeriesHead::of).collect::<Vec<_>>();
    Ok(as_found(&found, &current))
}

/// Those of `current` that still stand at the version `found`, in its order. One
/// revised since then says something else than what matched.
fn as_found(found: &[(GoalHandle, GoalId)], current: &[SeriesHead]) -> Vec<SeriesHead> {
    let at: HashMap<(Uuid, Uuid), SeriesHead> = current
        .iter()
        .map(|goal| ((goal.handle, goal.head), *goal))
        .collect();
    found
        .iter()
        .filter_map(|(series, version)| at.get(&(series.into_inner(), version.into_inner())))
        .copied()
        .collect()
}

/// The passages that match the question, by the id of the version they are of.
type Passages = HashMap<Uuid, NearestPassage>;

/// The turns a search stands apart, as sketches, newest first.
fn recalled_turns(
    ctx: &ToolCtx,
    found: SearchConversations,
    passages: &Passages,
    mut said_later: HashMap<Uuid, SaidLater>,
) -> Result<RecallConversations, ToolError> {
    let mut turns = found
        .turns
        .into_iter()
        .map(|hit| {
            let (turn, text) = hit
                .turn
                .zip(hit.body)
                .ok_or_else(|| ToolError::Other("a recalled turn has no payload".into()))?;
            Ok(RecallTurn {
                handle: hit.memory.to_string(),
                uri: memory_uri(ctx, hit.memory),
                kind: hit.kind,
                store: None,
                // A hit repeats the key the search was asked for; a sketch
                // names the space the memory is in.
                space: super::memory_spaces::space_key_for_owner(
                    ctx,
                    crate::OwnerId::new(hit.owner),
                ),
                written_by: hit.written_by,
                sketch: passage_of(passages.get(&hit.memory), "", &text, SKETCH_CHARS)
                    .unwrap_or_else(|| truncate_sketch(&text)),
                turn: turn.into(),
                next_turn: hit.next_turn,
                person_reply: hit.person_reply,
                replies_to: hit.replies_to,
                said_later_near_this: said_later.remove(&hit.memory),
                copies: hit
                    .copies
                    .iter()
                    .map(|copy| copy.memory.to_string())
                    .collect(),
            })
        })
        .collect::<Result<Vec<_>, ToolError>>()?;
    turns.sort_by(|one, two| newest_first(one.turn.said_at, two.turn.said_at));
    Ok(RecallConversations {
        turns,
        has_more: found.has_more,
    })
}

async fn mark_perspective_heads(
    reader: &RowReader<'_>,
    packet: &mut Packet,
) -> Result<(), ToolError> {
    let candidates = packet.unverified_perspective_ids();
    if candidates.is_empty() {
        return Ok(());
    }
    let mut req = QueryRequest::readable();
    req.entity_kind = Some(EntityKind::Perspective);
    req.memory_ids.clone_from(&candidates);
    req.include_payloads = false;
    req.limit = u32::try_from(candidates.len()).unwrap_or(u32::MAX).max(1);
    let page = reader.query(&req).await?;
    let heads: HashSet<Uuid> = page
        .memories
        .into_iter()
        .map(|row| row.id.into_inner())
        .collect();
    packet.mark_heads(&heads);
    Ok(())
}

/// Collect Goals assigned to the packet’s head Perspectives in one query and one sketch load.
async fn collect_assigned_goals(
    ctx: &ToolCtx,
    reader: &RowReader<'_>,
    perspectives: Vec<MemoryId>,
    limit: u32,
    packet: &mut Packet,
) -> Result<(), ToolError> {
    if perspectives.is_empty() {
        return Ok(());
    }
    let mut req = QueryRequest::readable();
    req.entity_kind = Some(EntityKind::Goal);
    // `Proxiima.Goals.recallGoal`.
    req.goal_states.insert(GoalState::Active);
    req.goal_states.insert(GoalState::InProgress);
    req.motivated_by = GoalMotivationFilter::MotivatedBy(perspectives);
    req.include_payloads = false;
    req.limit = limit + packet.held_goals();
    let page = reader.goals(&req).await?;
    let goals = page.goals.iter().map(SeriesHead::of).collect();
    let reason = RecallReason::AssignedGoal;
    collect_goals(ctx, reader, goals, reason, limit, packet).await?;
    Ok(())
}

/// Add the first `most` of the Goals the packet does not hold yet, and count
/// them. One without a sketch takes no place. The legs read one after another, so a Goal written between them comes
/// back at another version: the first one stays.
async fn collect_goals(
    ctx: &ToolCtx,
    reader: &RowReader<'_>,
    goals: Vec<SeriesHead>,
    reason: RecallReason,
    most: u32,
    packet: &mut Packet,
) -> Result<u32, ToolError> {
    let fresh = packet.goals_not_held(goals);
    let ids: Vec<MemoryId> = fresh.iter().map(|goal| MemoryId::new(goal.head)).collect();
    let mut sketches: HashMap<Uuid, _> = reader
        .load_sketches(&ids)
        .await?
        .into_iter()
        .map(|sketch| (sketch.id.into_inner(), sketch))
        .collect();
    let mut added = 0;
    for goal in fresh {
        if added == most {
            break;
        }
        if let Some(sketch) = sketches.remove(&goal.head) {
            packet.insert_goal(ctx, &sketch, goal, reason);
            added += 1;
        }
    }
    Ok(added)
}

async fn collect_unassigned_goals(
    ctx: &ToolCtx,
    engine: &crate::Engine,
    owner: crate::OwnerId,
    limit: u32,
    packet: &mut Packet,
) -> Result<(), ToolError> {
    let authz = ctx
        .authz()
        .clone()
        .narrowed_to_owner(owner)
        .ok_or_else(|| ToolError::NotAuthorized("memory space read".into()))?;
    let mut req = QueryRequest::readable();
    req.entity_kind = Some(EntityKind::Goal);
    // `Proxiima.Goals.recallGoal`.
    req.goal_states.insert(GoalState::Active);
    req.goal_states.insert(GoalState::InProgress);
    req.motivated_by = GoalMotivationFilter::Unmotivated;
    req.include_payloads = false;
    req.limit = limit;
    let reader = engine.row_reader(&authz).await?;
    let mut collected = 0;
    loop {
        let page = reader.goals(&req).await?;
        let goals = page.goals.iter().map(SeriesHead::of).collect();
        let reason = RecallReason::UnassignedGoal;
        let most = limit - collected;
        collected += collect_goals(ctx, &reader, goals, reason, most, packet).await?;
        if collected == limit {
            break;
        }
        let Some(after) = page.next_cursor else {
            break;
        };
        req.page.after = Some(after);
    }
    Ok(())
}

/// A memory to sketch and the owner a read found it with, none where the caller
/// named it.
type Found = (MemoryId, Option<crate::OwnerId>);

/// Load batch sketches and reorder them into `found` order. Storage returns
/// batch sketch rows in scan order; every leg of memories reads through this
/// helper so `Packet` receives sketches in each leg's authoritative order
/// (request order for subjects, newest-first for cue-touch, and search
/// relevance order for question hits). A memory handed to another owner since it
/// was found is left out.
async fn load_sketches_in_order(
    reader: &RowReader<'_>,
    found: &[Found],
) -> Result<Vec<crate::read_models::MemorySketch>, ToolError> {
    let ids: Vec<MemoryId> = found.iter().map(|(id, _)| *id).collect();
    Ok(ordered_sketches(found, reader.load_sketches(&ids).await?))
}

fn ordered_sketches(
    found: &[Found],
    sketches: Vec<crate::read_models::MemorySketch>,
) -> Vec<crate::read_models::MemorySketch> {
    let by_id: HashMap<MemoryId, crate::read_models::MemorySketch> = sketches
        .into_iter()
        .map(|sketch| (sketch.id, sketch))
        .collect();
    found
        .iter()
        .filter_map(|(id, owner)| {
            by_id
                .get(id)
                .filter(|sketch| owner.is_none_or(|owner| sketch.owner == owner))
                .cloned()
        })
        .collect()
}

struct Entry {
    handle: Uuid,
    uri: Option<String>,
    kind: EntityKind,
    occurred_at: Option<time::OffsetDateTime>,
    reason: RecallReason,
    sketch: String,
    owner: crate::OwnerId,
    /// `owner`'s space key, built once where the owner is read.
    space: String,
    written_by: Option<WrittenBy>,
    is_head: bool,
    text: Option<String>,
    turn: Option<SaidBy>,
    why: Option<String>,
    said: Vec<SaidSentence>,
    earlier: Option<Earlier>,
    state: Option<GoalState>,
}

impl Entry {
    fn into_sketch(self) -> RecallSketch {
        RecallSketch {
            handle: self.handle.to_string(),
            uri: self.uri,
            read_at_store: None,
            store: None,
            space: Some(self.space),
            written_by: self.written_by,
            kind: self.kind,
            created_at: Some(MemoryId::new(self.handle).created_at()),
            occurred_at: self.occurred_at,
            sketch: self.sketch,
            text: self.text,
            reason: self.reason,
            turn: self.turn,
            why: self.why,
            said: self.said,
            earlier: self.earlier,
            state: self.state,
        }
    }

    /// The version it shows, as it is embedded.
    fn version(&self) -> (crate::OwnerId, EmbeddableEntityRef) {
        let entity = match MemoryKind::of(self.kind) {
            Some(kind) => EmbeddableEntityRef::Memory {
                kind,
                memory_id: MemoryId::new(self.handle),
            },
            None => EmbeddableEntityRef::Goal(GoalId::new(self.handle)),
        };
        (self.owner, entity)
    }

    /// Of the `text` under `title`, the passage nearest to the question
    /// (`Proxiima.Embeddings.passageChars`), or the start where that shows as
    /// much or none is known, unless the sketch says all of it.
    fn beside_sketch(
        &self,
        title: &str,
        text: Option<String>,
        passages: &Passages,
    ) -> Option<String> {
        let text = text?;
        let passage = passages.get(&self.handle);
        let shown =
            passage_of(passage, title, &text, TEXT_CHARS).unwrap_or_else(|| start_of(&text));
        Some(shown).filter(|shown| *shown != self.sketch)
    }

    fn visible(&self, filter: Option<EntityKind>) -> bool {
        (self.kind != EntityKind::Perspective || self.is_head)
            && filter.is_none_or(|filter| kind_matches(filter, self.kind))
    }
}

/// One Goal series' current version and its state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SeriesHead {
    handle: Uuid,
    head: Uuid,
    state: GoalState,
}

impl SeriesHead {
    const fn of(goal: &GoalRow) -> Self {
        Self {
            handle: goal.handle,
            head: goal.id.into_inner(),
            state: goal.state,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GoalSlot {
    Available,
    Question,
    Occupied,
}

impl GoalSlot {
    // `Proxiima.Query.recallGoalSource`, `Proxiima.Query.question_yields_only_to_subject`
    // and `Proxiima.Query.protected_recall_slot`.
    fn accepts(self, reason: RecallReason) -> bool {
        match self {
            Self::Available => true,
            Self::Question => reason == RecallReason::Subject,
            Self::Occupied => false,
        }
    }
}

struct Packet {
    entries: Vec<Entry>,
    by_id: HashMap<Uuid, usize>,
    /// The series of the Goals held at their current version.
    goal_series: HashSet<Uuid>,
}

impl Packet {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
            by_id: HashMap::new(),
            goal_series: HashSet::new(),
        }
    }

    fn contains(&self, id: MemoryId) -> bool {
        self.by_id.contains_key(&id.into_inner())
    }

    fn insert(
        &mut self,
        ctx: &ToolCtx,
        sketch: &crate::read_models::MemorySketch,
        reason: RecallReason,
    ) {
        self.add(ctx, sketch, sketch.kind, reason, false);
    }

    fn insert_goal(
        &mut self,
        ctx: &ToolCtx,
        sketch: &crate::read_models::MemorySketch,
        goal: SeriesHead,
        reason: RecallReason,
    ) {
        self.add(ctx, sketch, EntityKind::Goal, reason, true);
        self.set_goal(goal);
    }

    fn goals_not_held(&self, mut goals: Vec<SeriesHead>) -> Vec<SeriesHead> {
        goals.retain(|goal| {
            !self.goal_series.contains(&goal.handle) && !self.contains(MemoryId::new(goal.head))
        });
        goals
    }

    /// The most Goals a read must reach past to find others.
    fn held_goals(&self) -> u32 {
        u32::try_from(self.ids_of(EntityKind::Goal).len()).unwrap_or(u32::MAX)
    }

    fn set_goal(&mut self, goal: SeriesHead) {
        if let Some(&idx) = self.by_id.get(&goal.head) {
            self.entries[idx].state = Some(goal.state);
            self.goal_series.insert(goal.handle);
        }
    }

    fn add(
        &mut self,
        ctx: &ToolCtx,
        sketch: &crate::read_models::MemorySketch,
        kind: EntityKind,
        reason: RecallReason,
        is_head: bool,
    ) {
        let key = sketch.id.into_inner();
        if self.by_id.contains_key(&key) {
            return;
        }
        let idx = self.entries.len();
        self.entries.push(Entry {
            handle: key,
            uri: None,
            kind,
            occurred_at: sketch.occurred_at,
            reason,
            sketch: truncate_sketch(&sketch.text),
            owner: sketch.owner,
            space: super::memory_spaces::space_key_for_owner(ctx, sketch.owner),
            written_by: sketch
                .by
                .and_then(|by| Asker::of(ctx).written_by(kind, sketch.owner, by)),
            is_head,
            text: None,
            turn: None,
            why: None,
            said: Vec::new(),
            earlier: None,
            state: None,
        });
        self.by_id.insert(key, idx);
    }

    fn set_head(&mut self, id: MemoryId, is_head: bool) {
        if let Some(&idx) = self.by_id.get(&id.into_inner()) {
            self.entries[idx].is_head = is_head;
        }
    }

    fn ids_of(&self, kind: EntityKind) -> Vec<MemoryId> {
        self.entries
            .iter()
            .filter(|entry| entry.kind == kind)
            .map(|entry| MemoryId::new(entry.handle))
            .collect()
    }

    fn unverified_perspective_ids(&self) -> Vec<MemoryId> {
        self.entries
            .iter()
            .filter(|entry| entry.kind == EntityKind::Perspective && !entry.is_head)
            .map(|entry| MemoryId::new(entry.handle))
            .collect()
    }

    fn mark_heads(&mut self, heads: &HashSet<Uuid>) {
        for entry in &mut self.entries {
            if entry.kind == EntityKind::Perspective && heads.contains(&entry.handle) {
                entry.is_head = true;
            }
        }
    }

    // Plan the Goal query after the kind and head filters. When the packet
    // is full, incidental Perspectives must not spend the subject's Goal slot.
    fn goal_slot(&self, filter: Option<EntityKind>, limit: u32) -> GoalSlot {
        let last = self
            .entries
            .iter()
            .filter(|entry| entry.visible(filter))
            .nth(limit as usize - 1);
        let Some(last) = last else {
            return GoalSlot::Available;
        };
        match last.reason {
            // The place is for a Goal, and the question's own one has it.
            RecallReason::Question if last.kind == EntityKind::Goal => GoalSlot::Occupied,
            RecallReason::Question => GoalSlot::Question,
            RecallReason::Subject
            | RecallReason::CueTouch
            | RecallReason::AssignedGoal
            | RecallReason::UnassignedGoal => GoalSlot::Occupied,
        }
    }

    fn head_perspective_ids(&self, owner: crate::OwnerId, slot: GoalSlot) -> Vec<MemoryId> {
        self.entries
            .iter()
            .filter(|entry| {
                entry.kind == EntityKind::Perspective
                    && entry.is_head
                    && entry.owner == owner
                    && slot.accepts(entry.reason)
            })
            .map(|entry| MemoryId::new(entry.handle))
            .collect()
    }

    fn finish(mut self, filter: Option<EntityKind>, limit: u32) -> Vec<Entry> {
        self.entries.retain(|entry| entry.visible(filter));
        // Stable sort groups entries by `RecallReason` while preserving each
        // leg's insertion order inside `self.entries`.
        self.entries.sort_by_key(|entry| entry.reason);
        let limit = limit as usize;
        let named = |entry: &Entry| {
            entry.kind == EntityKind::Goal && entry.reason == RecallReason::Question
        };
        // `Proxiima.Query.recallGoalSource`: the last memory that matched the
        // question yields its place to the first assigned Goal beyond the limit.
        let last = limit.checked_sub(1).filter(|last| {
            let entry = self.entries.get(*last);
            entry.is_some_and(|entry| entry.reason == RecallReason::Question && !named(entry))
        });
        let assigned = |entry: &Entry| entry.reason == RecallReason::AssignedGoal;
        let yielding = last.zip(self.entries.iter().skip(limit).position(assigned));
        let mut place = 0..;
        self.entries.retain(|entry| {
            let place = place.next().unwrap_or(usize::MAX);
            match yielding {
                Some((memory, _)) if place == memory => false,
                Some((_, goal)) if place == limit + goal => true,
                // `Proxiima.Query.recallNamedGoalsMax`.
                _ => place < limit || named(entry) && filter != Some(EntityKind::Goal),
            }
        });
        self.entries
    }
}

fn kind_matches(filter: EntityKind, kind: EntityKind) -> bool {
    match filter {
        EntityKind::Fact => kind == EntityKind::Fact,
        EntityKind::Abstraction => kind == EntityKind::Abstraction,
        EntityKind::Perspective => matches!(kind, EntityKind::Perspective | EntityKind::Goal),
        EntityKind::Goal => kind == EntityKind::Goal,
    }
}

fn includes_goals(kind: Option<EntityKind>) -> bool {
    matches!(
        kind,
        None | Some(EntityKind::Perspective | EntityKind::Goal)
    )
}

fn truncate_sketch(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= SKETCH_CHARS {
        return trimmed.to_string();
    }
    trimmed.chars().take(SKETCH_CHARS).collect()
}

/// The first `TEXT_CHARS` characters of `body`, marked where more follows.
fn start_of(body: &str) -> String {
    start(body, TEXT_CHARS)
}

/// The `passage` of the `body` under `title`, marked where `body` has more.
/// `None` where the first `chars` characters of `body` show as much.
fn passage_of(
    passage: Option<&NearestPassage>,
    title: &str,
    body: &str,
    chars: usize,
) -> Option<String> {
    let body = body.trim();
    let (start, _) = body.char_indices().nth(chars)?;
    let at = passage?.within(title, body).filter(|at| at.end > start)?;
    let before = if at.start == 0 { "" } else { "… " };
    let after = if at.end == body.len() { "" } else { " …" };
    Some(format!("{before}{}{after}", &body[at]))
}

fn start(body: &str, chars: usize) -> String {
    let (mut start, cut) = super::search_memories::truncate_body(body.trim(), chars);
    if cut {
        start.push('…');
    }
    start
}

fn require_cue(question: bool, subjects: &[String]) -> Result<(), ToolError> {
    // `Proxiima.Query.recallHasCue`.
    if !question && subjects.is_empty() {
        return Err(ToolError::InvalidInput(
            "recall requires a query and/or subjects; Self is not parameterless".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn recall_cue_admission_matches_ledger_vectors() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/ledger_vectors.json"))
            .expect("generated ledger vectors");
    let rows = vectors["Proxiima.Query.recallHasCue"]
        .as_array()
        .expect("cue vectors");
    for row in rows {
        let question = row["in"][0].as_bool().expect("question");
        let subjects: Vec<String> = row["in"][1]
            .as_bool()
            .expect("subjects")
            .then(|| uuid::Uuid::nil().to_string())
            .into_iter()
            .collect();
        assert_eq!(
            require_cue(question, &subjects).is_ok(),
            row["out"].as_bool().expect("cue admission")
        );
    }
}

#[cfg(test)]
#[test]
fn question_reads_schema_matches_ledger_vectors() {
    use crate::spiice::{LanguagePolicy, RecallSearch, SearchProjectionDecl, SubstringArm};
    let projected = |recall| SearchProjectionDecl::Projected {
        fields: &[],
        tag_column: None,
        language: LanguagePolicy::Pinned("simple"),
        bands: &[],
        substring: SubstringArm::Off,
        recall,
    };
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/ledger_vectors.json"))
            .expect("generated ledger vectors");
    let rows = vectors["Proxiima.Query.questionReadsSchema"]
        .as_array()
        .expect("question-read vectors");
    for row in rows {
        let declaration = match row["in"][0].as_str().expect("declaration") {
            "noSurface" => SearchProjectionDecl::None {
                why: "a vector row",
                tag_column: None,
            },
            "searched" => projected(RecallSearch::Searched),
            "leftOut" => projected(RecallSearch::LeftOut {
                why: "a vector row",
            }),
            other => panic!("unknown recall declaration {other}"),
        };
        assert_eq!(
            declaration.recall_question_reads(),
            row["out"].as_bool().expect("reads"),
            "{row}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sketch(n: u128, kind: EntityKind, text: &str) -> crate::read_models::MemorySketch {
        crate::read_models::MemorySketch {
            id: MemoryId::new(Uuid::from_u128(n)),
            owner: crate::UserId::new(Uuid::from_u128(1)).into(),
            by: None,
            kind,
            text: text.into(),
            occurred_at: None,
        }
    }

    #[test]
    fn empty_cue_is_rejected() {
        let err = require_cue(false, &[]).expect_err("empty");
        assert!(err.to_string().contains("not parameterless"));
    }

    #[test]
    fn kind_accepts_only_the_wire_spelling() {
        let parse = |kind: &str| {
            serde_json::from_value::<RecallArgs>(
                serde_json::json!({"query": "what changed", "kind": kind}),
            )
        };
        for kind in [
            EntityKind::Fact,
            EntityKind::Abstraction,
            EntityKind::Perspective,
            EntityKind::Goal,
        ] {
            let args = parse(kind.as_str()).expect("the wire spelling parses");
            assert_eq!(args.kind, Some(kind));
        }
        for bad in ["fact", "goal", "PERSPECTIVE", "Note"] {
            assert!(parse(bad).is_err(), "{bad} must be refused");
        }
    }

    #[test]
    fn question_or_subject_is_enough() {
        assert!(require_cue(true, &[]).is_ok());
        assert!(require_cue(false, &["00000000-0000-8000-8000-000000000001".into()]).is_ok());
    }

    fn read(n: u128, owner: u128, text: &str) -> MemorySnapshot {
        let owner = crate::UserId::new(Uuid::from_u128(owner)).into();
        MemorySnapshot {
            memory_id: MemoryId::new(Uuid::from_u128(n)),
            earlier: Vec::new(),
            series: crate::SeriesHandle::new(Uuid::from_u128(n)),
            kind: EntityKind::Fact,
            schema_id: crate::SchemaId::new("test/note-v1".into()),
            schema_version: crate::SchemaVersion::new(1),
            owner,
            writer: crate::WriterAttribution {
                by: owner.into_inner(),
                via: None,
            },
            guided_by: Vec::new(),
            created_at: time::OffsetDateTime::UNIX_EPOCH,
            occurred_at: None,
            text: Some(text.into()),
            tags: Vec::new(),
            payload: None,
        }
    }

    #[test]
    fn what_the_caller_can_read_no_more_since_it_was_found_is_not_shown() {
        let subject = crate::UserId::new(Uuid::from_u128(1));
        let ctx = super::super::memory_spaces::test_ctx::ctx_for(subject, vec![]);
        let mut packet = Packet::new();
        for (n, kind, title) in [
            (10, EntityKind::Fact, "kept"),
            (20, EntityKind::Fact, "gone"),
            (25, EntityKind::Fact, "moved"),
            (30, EntityKind::Goal, "goal"),
        ] {
            packet.insert(&ctx, &sketch(n, kind, title), RecallReason::Question);
        }

        let now = ShownRows {
            memories: vec![read(10, 1, "its body"), read(25, 2, "in another space")],
            ..ShownRows::default()
        };
        let shown: Vec<_> = told(&ctx, packet.finish(None, 4), now, &Passages::new())
            .into_iter()
            .map(|entry| (entry.sketch, entry.text))
            .collect();

        assert_eq!(shown, [("kept".into(), Some("its body".into()))]);
    }

    #[test]
    fn the_sentences_of_a_decision_share_the_length_of_one_text() {
        let row = |words: String| SentenceRow {
            slot: Uuid::new_v4(),
            home: None,
            given: Some(crate::Sentence {
                words,
                speaker: SentenceSpeaker::Person,
                proof: crate::SentenceProof::Typed,
                said_at: None,
                tool: crate::ConversationTool::Unknown,
                answers: None,
                recorded_apart: false,
            }),
            original: None,
        };
        let unread = SentenceRow {
            given: None,
            ..row(String::new())
        };
        let (half, most) = ("a".repeat(TEXT_CHARS / 2), "b".repeat(TEXT_CHARS));
        let rows = [
            row(half.clone()),
            unread,
            row(most.clone()),
            row("c".into()),
        ];
        let said = start_of_sentences(&rows).into_iter();
        let said: Vec<_> = said.map(|sentence| sentence.text).collect();
        let rest = TEXT_CHARS - half.len();
        assert_eq!(said, [half, format!("{}…", &most[..rest])]);
    }

    #[test]
    fn a_recall_leaves_out_what_was_handed_to_another_space_since_it_was_found() {
        let here = sketch(10, EntityKind::Fact, "here");
        let mut gone = sketch(20, EntityKind::Fact, "gone");
        gone.owner = crate::UserId::new(Uuid::from_u128(2)).into();
        let both = vec![here, gone];
        let read =
            |owner| ordered_sketches(&[(both[0].id, owner), (both[1].id, owner)], both.clone());

        assert_eq!(read(None), both, "the caller named them");
        assert_eq!(read(Some(both[0].owner)), both[..1]);

        // Two spaces asked in turn can both have found one that moved between.
        let twice = [both[0].owner, both[1].owner].map(|owner| (both[1].id, Some(owner)));
        assert_eq!(ordered_sketches(&twice, both.clone()), both[1..]);
    }

    /// The cut keeps the first characters exactly, a space at the end too.
    #[test]
    fn the_start_of_a_text_is_its_first_characters() {
        let whole = "a".repeat(TEXT_CHARS);
        assert_eq!(start_of(&whole), whole);
        let spaced = format!("{} b", "a".repeat(TEXT_CHARS - 1));
        assert_eq!(
            start_of(&spaced),
            format!("{} …", "a".repeat(TEXT_CHARS - 1))
        );
    }

    #[test]
    fn packet_preserves_question_rank_order_under_cap() {
        let subject = crate::UserId::new(Uuid::from_u128(1));
        let ctx = super::super::memory_spaces::test_ctx::ctx_for(subject, vec![]);
        // UUIDs satisfy a < b < c < s; search ranks c > a > b while storage
        // returns batch rows in scan order, here [a, b, c].
        let a = sketch(10, EntityKind::Fact, "a");
        let b = sketch(20, EntityKind::Fact, "b");
        let c = sketch(30, EntityKind::Fact, "c");
        let s = sketch(40, EntityKind::Fact, "s");

        let ranked = [c.id, a.id, b.id].map(|id| (id, None));
        let mut packet = Packet::new();
        packet.insert(&ctx, &s, RecallReason::Subject);
        packet.set_head(s.id, true);
        for hit in ordered_sketches(&ranked, vec![a.clone(), b.clone(), c.clone()]) {
            packet.insert(&ctx, &hit, RecallReason::Question);
            packet.set_head(hit.id, true);
        }

        let kept: Vec<(Uuid, RecallReason)> = packet
            .finish(None, 3)
            .into_iter()
            .map(|row| (row.handle, row.reason))
            .collect();
        assert_eq!(
            kept,
            vec![
                (s.id.into_inner(), RecallReason::Subject),
                (c.id.into_inner(), RecallReason::Question),
                (a.id.into_inner(), RecallReason::Question),
            ]
        );
    }

    /// A Goal written between two legs comes back at another version.
    #[test]
    fn a_packet_takes_no_second_version_of_a_goal() {
        let subject = crate::UserId::new(Uuid::from_u128(1));
        let ctx = super::super::memory_spaces::test_ctx::ctx_for(subject, vec![]);
        let version = |series: u128, sketch: &crate::read_models::MemorySketch| SeriesHead {
            handle: Uuid::from_u128(series),
            head: sketch.id.into_inner(),
            state: GoalState::Active,
        };
        let first = sketch(10, EntityKind::Goal, "work");
        let later = sketch(20, EntityKind::Goal, "work, revised");
        let other = sketch(30, EntityKind::Goal, "other work");
        let mut packet = Packet::new();
        packet.insert_goal(&ctx, &first, version(1, &first), RecallReason::Question);
        assert_eq!(
            packet.goals_not_held(vec![version(1, &later), version(2, &other)]),
            [version(2, &other)]
        );
    }

    #[test]
    fn a_goal_revised_after_the_search_is_no_match() {
        let id = Uuid::from_u128;
        let head = |series, version| SeriesHead {
            handle: id(series),
            head: id(version),
            state: GoalState::Active,
        };
        let found = [(3, 30), (1, 10), (2, 20), (4, 40)]
            .map(|(series, version)| (GoalHandle::new(id(series)), GoalId::new(id(version))));
        // The first one was revised, and the caller reads the last no more.
        let current = [head(1, 10), head(2, 20), head(3, 31)];
        assert_eq!(as_found(&found, &current), [head(1, 10), head(2, 20)]);
    }

    #[test]
    fn recall_goal_selection_matches_ledger() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../tests/ledger_vectors.json"))
                .expect("generated ledger vectors");
        let subject = crate::UserId::new(Uuid::from_u128(1));
        let ctx = super::super::memory_spaces::test_ctx::ctx_for(subject, vec![]);
        let stance = sketch(10, EntityKind::Perspective, "stance");
        let hit = sketch(20, EntityKind::Fact, "match");
        let goal = sketch(30, EntityKind::Goal, "work");
        for row in vectors["Proxiima.Query.recallGoalSource"]
            .as_array()
            .expect("goal slots")
        {
            let limit = match row["in"][0].as_str().expect("slot") {
                "occupied" => 1,
                "question" => 2,
                "available" => 3,
                other => panic!("unknown slot {other}"),
            };
            let reason = if row["in"][1].as_bool().expect("explicit subject") {
                RecallReason::Subject
            } else {
                RecallReason::CueTouch
            };
            let mut packet = Packet::new();
            packet.insert(&ctx, &stance, reason);
            packet.set_head(stance.id, true);
            packet.insert(&ctx, &hit, RecallReason::Question);
            let slot = packet.goal_slot(None, limit);
            if packet
                .head_perspective_ids(stance.owner, slot)
                .contains(&stance.id)
            {
                let head = SeriesHead {
                    handle: Uuid::now_v7(),
                    head: goal.id.into_inner(),
                    state: GoalState::Active,
                };
                packet.insert_goal(&ctx, &goal, head, RecallReason::AssignedGoal);
            }
            let kept = packet.finish(None, limit);
            assert_eq!(kept[0].reason, reason);
            assert_eq!(
                kept.last().unwrap().reason == RecallReason::AssignedGoal,
                row["out"],
                "{row}"
            );
        }
    }
}

#[cfg(test)]
mod wire_tests {
    use super::*;

    #[test]
    fn a_sketch_keeps_the_words_clients_read() {
        let sketch = RecallSketch {
            store: None,
            handle: "h".into(),
            uri: None,
            read_at_store: None,
            space: Some("current".into()),
            written_by: None,
            kind: EntityKind::Fact,
            created_at: Some(time::OffsetDateTime::UNIX_EPOCH + time::Duration::days(1)),
            occurred_at: Some(time::OffsetDateTime::UNIX_EPOCH),
            sketch: "s".into(),
            text: Some("t".into()),
            reason: RecallReason::CueTouch,
            turn: None,
            why: None,
            said: Vec::new(),
            earlier: None,
            state: None,
        };
        assert_eq!(
            serde_json::to_value(&sketch).expect("serializes"),
            serde_json::json!({
                "handle": "h", "space": "current", "kind": "Fact",
                "created_at": "1970-01-02T00:00:00Z", "occurred_at": "1970-01-01T00:00:00Z",
                "sketch": "s", "text": "t", "reason": "cue_touch"
            })
        );
        for (reason, word) in [
            (RecallReason::Subject, "subject"),
            (RecallReason::Question, "question"),
            (RecallReason::AssignedGoal, "assigned_goal"),
            (RecallReason::UnassignedGoal, "unassigned_goal"),
        ] {
            assert_eq!(serde_json::to_value(reason).expect("serializes"), word);
        }
        let schema =
            serde_json::to_string(&schemars::schema_for!(RecallOutput)).expect("schema serializes");
        assert!(
            schema.contains("cue_touch") && schema.contains("Perspective"),
            "{schema}"
        );
    }

    /// A host keeps the answer of a recall that waited for approval, so one
    /// stored before sketches carried dates still reads, and gains none.
    #[test]
    fn a_stored_sketch_without_dates_reads_and_stays_undated() {
        let stored = serde_json::json!({
            "handle": "h", "space": "current", "kind": "Fact", "sketch": "s",
            "reason": "question"
        });
        let sketch: RecallSketch = serde_json::from_value(stored.clone()).expect("reads");
        assert_eq!(serde_json::to_value(sketch).expect("serializes"), stored);
    }

    /// #676: a sketch always carries `space`, null only when the owner is unknown.
    #[test]
    fn sketch_schema_requires_the_nullable_space() {
        let schema =
            crate::catalog::schema::mcp_output_schema::<RecallOutput>().expect("recall schema");
        let sketch = &schema["properties"]["sketches"]["items"];
        let required = sketch["required"].as_array().expect("required fields");
        assert!(required.contains(&serde_json::json!("space")));
        assert_eq!(
            sketch["properties"]["space"]["type"],
            serde_json::json!(["string", "null"])
        );
    }

    #[test]
    fn recall_output_requires_non_null_space_even_when_empty() {
        let schema =
            crate::catalog::schema::mcp_output_schema::<RecallOutput>().expect("recall schema");
        let required = schema["required"].as_array().expect("required fields");
        assert!(required.contains(&serde_json::json!("space")));
        assert_eq!(
            schema["properties"]["space"]["type"],
            serde_json::json!("string")
        );

        let empty = RecallOutput::empty("current".into());
        let wire = serde_json::to_value(&empty).expect("serializes");
        assert_eq!(
            wire,
            serde_json::json!({
                "space": "current",
                "sketches": [],
                "degraded_to_lexical": false,
            })
        );
        let parsed: RecallOutput = serde_json::from_value(wire).expect("round-trips");
        assert_eq!(parsed.space, "current");
        assert!(
            serde_json::from_value::<RecallOutput>(serde_json::json!({
                "sketches": [],
                "degraded_to_lexical": false,
            }))
            .is_err(),
            "missing space must be refused"
        );
    }
}
