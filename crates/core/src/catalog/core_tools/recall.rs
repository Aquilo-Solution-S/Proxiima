//! `core_recall` — cue-driven sketch packet. This is how Self is retrieved.

use crate::PinTargetKind;
use crate::catalog::ToolEffect;
use crate::engine::row_reader::RowReader;
use std::collections::HashMap;

use futures::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::MemoryId;
use crate::engine::{GetMemoriesReadRequest, SearchReadRequest, SearchReadResponse};
use crate::protocol::tool as protocol_tool;
use crate::verbs::goal_write::GoalState;
use crate::verbs::query::{
    EntityKind, GoalMotivationFilter, MemorySearchRequest, QueryRequest, SearchMode,
    SupersessionStatus,
};
use crate::{FactPayload, NextTurn, Tool, ToolCtx, ToolError, UtteranceV1};
use uuid::Uuid;

use super::turn::{
    Listed, StoredTurn, Turn, TurnCopy, TurnPlace, choose, merge_copies, newest_first, turn_place,
};

const DEFAULT_LIMIT: u32 = crate::ledger!(Proxiima.Query.defaultRecallLimit);
const MAX_LIMIT: u32 = crate::ledger!(Proxiima.Query.maxRecallLimit);
const MAX_SUBJECTS: usize = crate::ledger!(Proxiima.Query.maxRecallSubjects);
const TURNS_SHOWN: u32 = crate::ledger!(Proxiima.Search.recallConversationsMax);
const TURNS_READ_PER_SHOWN: u32 = crate::ledger!(Proxiima.Search.copiesReadPerHit);
const SKETCH_CHARS: usize = crate::ledger!(Proxiima.Query.sketchChars);

#[derive(Debug, Default)]
pub struct RecallTool;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RecallArgs {
    #[serde(default)]
    #[schemars(
        length(max = crate::catalog::MAX_QUERY_CHARS),
        description = "Question / situation text. Combined with subjects as the cue. At least one of question or subjects is required."
    )]
    pub question: Option<String>,
    #[serde(default)]
    #[schemars(
        length(max = MAX_SUBJECTS),
        description = "Memories the situation is about: memory UUIDs."
    )]
    pub subjects: Vec<String>,
    #[serde(default)]
    #[schemars(
        description = "Perspective also keeps Active/InProgress Goals assigned to returned Perspectives and the selected owner's unassigned ones."
    )]
    pub kind: Option<EntityKind>,
    #[serde(default = "default_limit")]
    #[schemars(
        range(min = 1),
        description = "Max sketches; values above 32 are clamped."
    )]
    pub limit: u32,
    #[serde(default)]
    #[schemars(description = "Memory space key from core_memory_spaces. Defaults to `current`.")]
    pub space: Option<String>,
}

fn default_limit() -> u32 {
    DEFAULT_LIMIT
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct RecallOutput {
    /// The selected space key (`current` for the session's bound owner,
    /// otherwise the owner key from `core_memory_spaces`) for question matches,
    /// Perspectives, and Active or `InProgress` Goals.
    pub space: String,
    pub sketches: Vec<RecallSketch>,
    /// The conversation turns that match the question, apart from `sketches`,
    /// so that no turn takes a memory's place. Absent without a question, and
    /// where `kind` asks for no Facts (`Proxiima.Query.turnPlace`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversations: Option<RecallConversations>,
    /// The question leg ran lexical-only: the space's Owner had no route
    /// meeting its minimum revision, the embedding call failed, or storage
    /// refused the vector read.
    ///
    /// Declared rather than logged. A silent Hybrid→Lexical degrade reads to
    /// the caller as "nothing is remembered about X" during what is actually a
    /// provider outage; `core/search_memories` already reports this case on
    /// the wire, and the two surfaces have to agree that it is declarable.
    pub degraded_to_lexical: bool,
}

/// The turns of a recall that stand apart from its sketches.
#[derive(Debug, Serialize, Deserialize, JsonSchema, Clone)]
pub struct RecallConversations {
    /// The best matches, at most `limit` and never more than
    /// `Proxiima.Search.recallConversationsMax`, newest first; turns without a
    /// known time stand last (`Proxiima.Query.standsBefore`).
    pub turns: Vec<RecallTurn>,
    /// Whether more turns matched than are shown: `core_search_memories` with
    /// `schema_id: "core/utterance-v1"` pages through all of them.
    pub has_more: bool,
}

/// One conversation turn, cut to a sketch.
#[derive(Debug, Serialize, Deserialize, JsonSchema, Clone)]
pub struct RecallTurn {
    pub handle: String,
    /// The space the turn is in, as on a [`RecallSketch`].
    pub space: String,
    pub sketch: String,
    pub turn: Turn,
    /// The first line of the turn after this one in its conversation. Absent
    /// when no readable turn follows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_turn: Option<NextTurn>,
    /// The other turns that store this message, as a forked conversation
    /// leaves them, by admission. Absent when there are none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub copies: Vec<TurnCopy>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, Clone)]
pub struct RecallSketch {
    pub handle: String,
    /// The memory's owning space, as a `proxiima://memory/{id}` read reports it: `current`
    /// for the session's own owner, otherwise the owner's key from
    /// `core_memory_spaces`. Always present; `null` means the owner is
    /// unknown: the memory is no longer readable.
    /// A missing `space` is refused, never read as unknown.
    #[serde(deserialize_with = "Option::deserialize")]
    pub space: Option<String>,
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
    pub reason: RecallReason,
    /// Who said a conversation turn, where, with which tool and when. Absent
    /// when the memory is no turn. Only a subject can be one: the question's
    /// turns stand in `conversations`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<Turn>,
}

/// Why a sketch is in the packet, in packet order.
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
    const OPEN_WORLD: bool = false;
    const NAME: &'static str = protocol_tool::CORE_RECALL;
    const TITLE: &'static str = "Recall a memory";
    const DESCRIPTION: &'static str = "Recall sketches for a question and/or subject handles: question matches, Perspectives, and Active/InProgress Goals come from one selected space (default current); readable Fact/Abstraction subjects from any space. No bodies. Conversation turns that match come apart in `conversations`, newest first and cut short: search before you rely on one, and say its tool and day where known. Use core_search_memories for filters or several spaces.";
    const EFFECT: Option<ToolEffect> = Some(ToolEffect::ReadOnly);
    type Args = RecallArgs;
    type Output = RecallOutput;

    fn call(ctx: ToolCtx, args: RecallArgs) -> BoxFuture<'static, Result<RecallOutput, ToolError>> {
        Box::pin(async move { recall(ctx, args).await })
    }
}

async fn recall(ctx: ToolCtx, args: RecallArgs) -> Result<RecallOutput, ToolError> {
    crate::reject_zero_limit(Some(args.limit))?;
    require_cue(args.question.as_deref(), &args.subjects)?;
    if args.subjects.len() > MAX_SUBJECTS {
        return Err(ToolError::InvalidInput(format!(
            "at most {MAX_SUBJECTS} subjects; got {}",
            args.subjects.len()
        )));
    }
    let question = args
        .question
        .as_deref()
        .map(str::trim)
        .filter(|q| !q.is_empty());
    let limit = args.limit.min(MAX_LIMIT);
    let space = super::memory_spaces::resolve_space_owner(
        &ctx,
        args.space.as_deref(),
        super::memory_spaces::SpaceDefault::Current,
    )?;
    let engine = ctx.engine();
    let mut subjects = Vec::new();
    for raw in &args.subjects {
        subjects.push(ctx.resolve_memory(raw)?);
    }

    let reader = engine.row_reader(ctx.authz()).await?;
    let mut packet = Packet::new();
    let mut degraded_to_lexical = false;
    let mut conversations = None;
    // `Causa.situatedSelf`.
    collect_subjects(&ctx, &reader, space.owner, &subjects, &mut packet).await?;
    collect_cue_touch(&ctx, &reader, space.owner, &subjects, &mut packet).await?;
    if let Some(query) = question {
        (conversations, degraded_to_lexical) = collect_question(
            &ctx,
            &reader,
            space.owner,
            query,
            args.kind,
            limit,
            &mut packet,
        )
        .await?;
    }
    mark_perspective_heads(&reader, &mut packet).await?;
    if includes_goals(args.kind) {
        let slot = packet.goal_slot(args.kind, limit);
        let perspectives = packet.head_perspective_ids(space.owner, slot);
        collect_assigned_goals(&ctx, &reader, perspectives, limit, &mut packet).await?;
        if slot == GoalSlot::Available {
            collect_unassigned_goals(&ctx, engine, space.owner, limit, &mut packet).await?;
        }
    }

    Ok(RecallOutput {
        space: space.key,
        sketches: packet.finish(args.kind, limit),
        conversations,
        degraded_to_lexical,
    })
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
    let sketches = load_sketches_in_order(reader, subjects).await?;
    for sketch in sketches {
        if sketch.kind == EntityKind::Perspective && sketch.owner != owner {
            continue;
        }
        packet.insert(ctx, &sketch, RecallReason::Subject);
        packet.set_head(sketch.id, sketch.kind != EntityKind::Perspective);
    }
    name_turns(reader, packet).await
}

/// A sketch keeps no payload, so the Facts among the subjects are read to
/// name the ones that are conversation turns.
async fn name_turns(reader: &RowReader<'_>, packet: &mut Packet) -> Result<(), ToolError> {
    let memory_ids = packet.fact_ids();
    if memory_ids.is_empty() {
        return Ok(());
    }
    let read = reader
        .get_memories(&GetMemoriesReadRequest { memory_ids })
        .await?;
    for memory in read.memories {
        let words = memory
            .payload
            .as_ref()
            .and_then(|payload| payload.display().turn);
        if let Some(words) = words {
            let turn = Turn::of(&words, memory.occurred_at, memory.created_at);
            packet.set_turn(memory.memory_id, turn);
        }
    }
    Ok(())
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
    let touch_ids: Vec<MemoryId> = inbound
        .into_iter()
        .filter(|node| !packet.contains(node.id))
        .map(|node| node.id)
        .collect();
    if touch_ids.is_empty() {
        return Ok(());
    }
    let sketches = load_sketches_in_order(reader, &touch_ids).await?;
    for sketch in sketches {
        packet.insert(ctx, &sketch, RecallReason::CueTouch);
        packet.set_head(sketch.id, true);
    }
    Ok(())
}

/// Reads the question's matches into `packet`, and the conversation turns
/// among them apart. The second value says whether either read ran lexical-only.
async fn collect_question(
    ctx: &ToolCtx,
    reader: &RowReader<'_>,
    owner: crate::OwnerId,
    query: &str,
    kind: Option<EntityKind>,
    limit: u32,
    packet: &mut Packet,
) -> Result<(Option<RecallConversations>, bool), ToolError> {
    let engine = ctx.engine();
    let query = crate::validate_search_query(query)?;
    let admits_turns = kind.is_none_or(|kind| kind == EntityKind::Fact);
    let kind = kind.filter(|kind| *kind != EntityKind::Goal);
    // Route and search the Owner the read gate resolves the space to: a
    // host's owner resolver may answer another Owner than the key names.
    let authorized = engine.authorize_search_owner(ctx.authz(), &owner).await?;
    let owner = authorized.owner();
    // Recall always intends Hybrid, so every way of not getting it — no
    // route for the owner, a route below its minimum revision, a client
    // whose call failed, or storage refusing the vector read — is the same
    // fact to the caller: the semantic leg did not run. `degraded` carries it
    // to the wire instead of leaving it in a log line the caller cannot see.
    let semantic = match engine.embedding_route_at_floor(&owner).await {
        Ok(route) => match route.current_client() {
            Some(embed) => embed_query(embed, query)
                .await
                .map(|vector| (vector, route.revision()))
                .ok(),
            None => None,
        },
        Err(err) => {
            tracing::warn!(error = %err, "recall embedding route refused; degrading to lexical");
            None
        }
    };
    let search = QuestionSearch {
        ctx,
        authorized,
        query,
        semantic,
    };
    // `Proxiima.Query.questionReadsSchema`: the schemas left out come from
    // their contracts, so a schema written in bulk states it once.
    let left_out = ctx.registry().recall_left_out_schema_ids();
    let matches = search.read(limit, false, |search| {
        search.kind = kind;
        search.exclude_schema_ids = left_out.to_vec();
    });
    let shown = limit.min(TURNS_SHOWN);
    let place = turn_place(true, false, admits_turns, false);
    let turns = (place == TurnPlace::Conversations).then(|| {
        search.read(shown * TURNS_READ_PER_SHOWN, true, |search| {
            search.kind = Some(EntityKind::Fact);
            search.schema_id = Some(crate::SchemaId::new(UtteranceV1::SCHEMA_ID.into()));
        })
    });
    let (matches, turns) =
        futures::future::join(matches, futures::future::OptionFuture::from(turns)).await;
    let (page, mut degraded) = matches?;
    let conversations = match turns.transpose()? {
        Some((page, turns_degraded)) => {
            degraded |= turns_degraded;
            Some(recalled_turns(ctx, page, shown)?)
        }
        None => None,
    };
    let ids: Vec<MemoryId> = page.memories.iter().map(|row| row.memory_id).collect();
    let sketches = load_sketches_in_order(reader, &ids).await?;
    for sketch in sketches {
        packet.insert(ctx, &sketch, RecallReason::Question);
        packet.set_head(sketch.id, true);
    }
    Ok((conversations, degraded))
}

/// One question over one admitted space, embedded once.
struct QuestionSearch<'a> {
    ctx: &'a ToolCtx,
    authorized: crate::engine::AuthorizedSearchOwner,
    query: &'a str,
    /// The embedded question and the revision of its route.
    semantic: Option<(crate::SpaceVector, Option<u64>)>,
}

impl QuestionSearch<'_> {
    /// Runs the question over what `narrow` leaves, and says whether it ran
    /// lexical-only.
    async fn read(
        &self,
        limit: u32,
        include_body: bool,
        narrow: impl Fn(&mut MemorySearchRequest),
    ) -> Result<(SearchReadResponse, bool), ToolError> {
        let owner = self.authorized.owner();
        let request = |semantic: Option<&(crate::SpaceVector, Option<u64>)>| {
            let mode = match semantic {
                Some(_) => SearchMode::Hybrid,
                None => SearchMode::Lexical,
            };
            let mut search = MemorySearchRequest {
                route_revisions: semantic
                    .map(|(_, revision)| (owner, *revision))
                    .into_iter()
                    .collect(),
                semantic: semantic.map(|(vector, _)| vector.clone()),
                // Keep question matches in the selected memory space.
                ..MemorySearchRequest::matching(
                    crate::verbs::query::MemorySearchScope::Owners(vec![owner]),
                    self.query.to_string(),
                    mode,
                    limit,
                )
            };
            narrow(&mut search);
            SearchReadRequest {
                search,
                include_body,
                neighbor_edges: crate::NeighborEdges::None,
            }
        };
        let (engine, authz) = (self.ctx.engine(), self.ctx.authz());
        if let Some(semantic) = &self.semantic {
            match engine
                .search_authorized_owners(authz, &[self.authorized], &request(Some(semantic)))
                .await
            {
                Ok(page) => return Ok((page, false)),
                Err(crate::engine::SearchReadError::Unavailable(err)) => {
                    tracing::warn!(error = %err, "recall vector read refused; degrading to lexical");
                }
                Err(crate::engine::SearchReadError::Protocol(err)) => return Err(err.into()),
            }
        }
        let page = engine
            .search_authorized_owners(authz, &[self.authorized], &request(None))
            .await
            .map_err(crate::ProtocolError::from)?;
        Ok((page, true))
    }
}

/// The best `shown` messages of a page of turns, newest first.
fn recalled_turns(
    ctx: &ToolCtx,
    page: SearchReadResponse,
    shown: u32,
) -> Result<RecallConversations, ToolError> {
    let mut payloads: HashMap<MemoryId, _> = page
        .payloads
        .into_iter()
        .map(|payload| (payload.memory_id, payload))
        .collect();
    let mut listed = Vec::with_capacity(page.memories.len());
    for row in page.memories {
        let (words, text, next_turn) = payloads
            .remove(&row.memory_id)
            .and_then(|payload| Some((payload.turn?, payload.body?, payload.next_turn)))
            .ok_or_else(|| ToolError::Other("a recalled turn has no payload".into()))?;
        let turn = Turn::of(&words, row.occurred_at, row.created_at);
        let memory = row.memory_id.into_inner();
        let recalled = RecallTurn {
            handle: memory.to_string(),
            space: super::memory_spaces::space_key_for_owner(ctx, row.owner_id),
            sketch: truncate_sketch(&text),
            turn: turn.clone(),
            next_turn,
            copies: Vec::new(),
        };
        listed.push(Listed::turn(
            recalled,
            StoredTurn {
                memory,
                owner: row.owner_id,
                turn,
                text,
            },
        ));
    }
    let messages = merge_copies(listed);
    let shown = usize::try_from(shown).unwrap_or(usize::MAX);
    let has_more = page.has_more || messages.len() > shown;
    let mut turns: Vec<RecallTurn> = choose(messages, shown)
        .into_iter()
        .map(|message| {
            let (recalled, copies) = message.into_parts();
            RecallTurn { copies, ..recalled }
        })
        .collect();
    turns.sort_by(|one, two| newest_first(&one.turn, &two.turn));
    Ok(RecallConversations { turns, has_more })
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
    let heads: std::collections::HashSet<Uuid> = page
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
    // `Proxiima.Goals.recallActiveGoal`.
    req.goal_states.insert(GoalState::Active);
    req.goal_states.insert(GoalState::InProgress);
    req.motivated_by = GoalMotivationFilter::MotivatedBy(perspectives);
    req.include_payloads = false;
    req.limit = limit;
    let page = reader.query(&req).await?;
    let goal_ids: Vec<MemoryId> = page
        .goals
        .iter()
        .map(|goal| MemoryId::new(goal.id.into_inner()))
        .collect();
    let sketches = load_sketches_in_order(reader, &goal_ids).await?;
    for sketch in sketches {
        packet.insert_goal(ctx, &sketch, RecallReason::AssignedGoal);
    }
    Ok(())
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
    // `Proxiima.Goals.recallActiveGoal`.
    req.goal_states.insert(GoalState::Active);
    req.goal_states.insert(GoalState::InProgress);
    req.motivated_by = GoalMotivationFilter::Unmotivated;
    req.include_payloads = false;
    req.limit = limit;
    let reader = engine.row_reader(&authz).await?;
    let mut collected = 0;
    loop {
        let page = reader.query(&req).await?;
        let goal_ids: Vec<MemoryId> = page
            .goals
            .into_iter()
            .map(|goal| MemoryId::new(goal.id.into_inner()))
            .filter(|id| !packet.contains(*id))
            .collect();
        let sketches = load_sketches_in_order(&reader, &goal_ids).await?;
        collected += sketches.len();
        for sketch in sketches {
            packet.insert_goal(ctx, &sketch, RecallReason::UnassignedGoal);
        }
        if collected >= limit as usize {
            break;
        }
        let Some(after) = page.next_cursor else {
            break;
        };
        req.page.after = Some(after);
    }
    Ok(())
}

/// Load batch sketches and reorder them into `ids` order. Storage returns
/// batch sketch rows in scan order; every recall leg reads through this helper
/// so `Packet` receives sketches in each leg's authoritative order (request
/// order for subjects, newest-first for cue-touch and goals, and search
/// relevance order for question hits).
async fn load_sketches_in_order(
    reader: &RowReader<'_>,
    ids: &[MemoryId],
) -> Result<Vec<crate::read_models::MemorySketch>, ToolError> {
    let sketches = reader.load_sketches(ids).await?;
    Ok(ordered_sketches(ids, sketches))
}

fn ordered_sketches(
    ids: &[MemoryId],
    sketches: Vec<crate::read_models::MemorySketch>,
) -> Vec<crate::read_models::MemorySketch> {
    let mut by_id: HashMap<MemoryId, crate::read_models::MemorySketch> = sketches
        .into_iter()
        .map(|sketch| (sketch.id, sketch))
        .collect();
    ids.iter().filter_map(|id| by_id.remove(id)).collect()
}

struct Entry {
    handle: Uuid,
    kind: EntityKind,
    occurred_at: Option<time::OffsetDateTime>,
    reason: RecallReason,
    sketch: String,
    owner: crate::OwnerId,
    /// `owner`'s space key, built once where the owner is read.
    space: String,
    is_head: bool,
    turn: Option<Turn>,
}

impl Entry {
    fn visible(&self, filter: Option<EntityKind>) -> bool {
        (self.kind != EntityKind::Perspective || self.is_head)
            && filter.is_none_or(|filter| kind_matches(filter, self.kind))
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
}

impl Packet {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
            by_id: HashMap::new(),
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
        reason: RecallReason,
    ) {
        self.add(ctx, sketch, EntityKind::Goal, reason, true);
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
            kind,
            occurred_at: sketch.occurred_at,
            reason,
            sketch: truncate_sketch(&sketch.text),
            owner: sketch.owner,
            space: super::memory_spaces::space_key_for_owner(ctx, sketch.owner),
            is_head,
            turn: None,
        });
        self.by_id.insert(key, idx);
    }

    fn set_head(&mut self, id: MemoryId, is_head: bool) {
        if let Some(&idx) = self.by_id.get(&id.into_inner()) {
            self.entries[idx].is_head = is_head;
        }
    }

    fn set_turn(&mut self, id: MemoryId, turn: Turn) {
        if let Some(&idx) = self.by_id.get(&id.into_inner()) {
            self.entries[idx].turn = Some(turn);
        }
    }

    fn fact_ids(&self) -> Vec<MemoryId> {
        self.entries
            .iter()
            .filter(|entry| entry.kind == EntityKind::Fact)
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

    fn mark_heads(&mut self, heads: &std::collections::HashSet<Uuid>) {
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
        match last.map(|entry| entry.reason) {
            None => GoalSlot::Available,
            Some(RecallReason::Question) => GoalSlot::Question,
            Some(
                RecallReason::Subject
                | RecallReason::CueTouch
                | RecallReason::AssignedGoal
                | RecallReason::UnassignedGoal,
            ) => GoalSlot::Occupied,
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

    fn finish(mut self, filter: Option<EntityKind>, limit: u32) -> Vec<RecallSketch> {
        self.entries.retain(|entry| entry.visible(filter));
        // Stable sort groups entries by `RecallReason` while preserving each
        // leg's insertion order inside `self.entries`.
        self.entries.sort_by_key(|entry| entry.reason);
        if let Some((page, overflow)) = self.entries.split_at_mut_checked(limit as usize)
            && let Some(last) = page.last_mut()
            && last.reason == RecallReason::Question
            && let Some(goal) = overflow
                .iter_mut()
                .find(|e| e.reason == RecallReason::AssignedGoal)
        {
            std::mem::swap(last, goal);
        }
        self.entries
            .into_iter()
            .take(limit as usize)
            .map(|entry| RecallSketch {
                handle: entry.handle.to_string(),
                space: Some(entry.space),
                kind: entry.kind,
                created_at: Some(MemoryId::new(entry.handle).created_at()),
                occurred_at: entry.occurred_at,
                sketch: entry.sketch,
                reason: entry.reason,
                turn: entry.turn,
            })
            .collect()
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

fn require_cue(question: Option<&str>, subjects: &[String]) -> Result<(), ToolError> {
    // `Proxiima.Query.recallHasCue`.
    let question = question.map(str::trim).filter(|q| !q.is_empty());
    if question.is_none() && subjects.is_empty() {
        return Err(ToolError::InvalidInput(
            "recall requires a question and/or subjects; Self is not parameterless".into(),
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
        let question = row["in"][0].as_bool().expect("question").then_some("why?");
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

async fn embed_query(
    embed: &crate::embedding::BoundEmbeddingClient,
    query: &str,
) -> Result<crate::SpaceVector, String> {
    embed
        .embed_query(query, crate::embedding::QueryTask::DEFAULT)
        .await
        .map_err(|err| {
            tracing::warn!(error = %err, "embedding provider failed");
            "embedding provider error".to_string()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sketch(n: u128, kind: EntityKind, text: &str) -> crate::read_models::MemorySketch {
        crate::read_models::MemorySketch {
            id: MemoryId::new(Uuid::from_u128(n)),
            owner: crate::UserId::new(Uuid::from_u128(1)).into(),
            kind,
            text: text.into(),
            occurred_at: None,
        }
    }

    #[test]
    fn empty_cue_is_rejected() {
        let err = require_cue(None, &[]).expect_err("empty");
        assert!(err.to_string().contains("not parameterless"));
    }

    #[test]
    fn kind_accepts_only_the_wire_spelling() {
        let parse = |kind: &str| {
            serde_json::from_value::<RecallArgs>(
                serde_json::json!({"question": "what changed", "kind": kind}),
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
        assert!(require_cue(Some("what do I believe"), &[]).is_ok());
        assert!(require_cue(None, &["00000000-0000-8000-8000-000000000001".into()]).is_ok());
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

        let ranked_ids = [c.id, a.id, b.id];
        let mut packet = Packet::new();
        packet.insert(&ctx, &s, RecallReason::Subject);
        packet.set_head(s.id, true);
        for hit in ordered_sketches(&ranked_ids, vec![a.clone(), b.clone(), c.clone()]) {
            packet.insert(&ctx, &hit, RecallReason::Question);
            packet.set_head(hit.id, true);
        }

        let kept: Vec<(String, RecallReason)> = packet
            .finish(None, 3)
            .into_iter()
            .map(|row| (row.handle, row.reason))
            .collect();
        assert_eq!(
            kept,
            vec![
                (s.id.into_inner().to_string(), RecallReason::Subject),
                (c.id.into_inner().to_string(), RecallReason::Question),
                (a.id.into_inner().to_string(), RecallReason::Question),
            ]
        );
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
                packet.insert_goal(&ctx, &goal, RecallReason::AssignedGoal);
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
            handle: "h".into(),
            space: Some("current".into()),
            kind: EntityKind::Fact,
            created_at: Some(time::OffsetDateTime::UNIX_EPOCH + time::Duration::days(1)),
            occurred_at: Some(time::OffsetDateTime::UNIX_EPOCH),
            sketch: "s".into(),
            reason: RecallReason::CueTouch,
            turn: None,
        };
        assert_eq!(
            serde_json::to_value(&sketch).expect("serializes"),
            serde_json::json!({
                "handle": "h", "space": "current", "kind": "Fact",
                "created_at": "1970-01-02T00:00:00Z", "occurred_at": "1970-01-01T00:00:00Z",
                "sketch": "s", "reason": "cue_touch"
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

        let empty = RecallOutput {
            space: "current".into(),
            sketches: Vec::new(),
            conversations: None,
            degraded_to_lexical: false,
        };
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
