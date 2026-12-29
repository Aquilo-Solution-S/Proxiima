//! The question of a recall: the search's own read, without a page after it.

use std::collections::HashMap;

use futures::future::OptionFuture;

use super::conversations::{RECALL_TURNS, TurnSearch, only_page};
use super::related::{Asked, FirstRead, RecalledTurns, RelatedPlaces, with_related};
use super::second_ranking::{self, rank_again};
use super::{
    Hit, LaneArm, OnlyPage, OwnerLane, OwnerRoutePlan, PreparedSearch, RouteRevisions,
    SearchConversations, SearchMemoriesArgs, SearchMemoriesMode, SearchMemoriesSupersession,
    SpaceSearchResult, Statement, StatementFailure, StatementShared, ToolCtx, ToolError,
    embed_owner_routes, per_space, resolve_owner_routes, resolve_search_spaces, route_revisions,
    search_statement, shown_hits, statements,
};
use crate::embedding::AskedVector;
use crate::engine::AuthorizedSearchOwner;
use crate::engine::row_reader::RowReader;
use crate::verbs::query::{SearchMode, SearchOrder, SearchTimeBasis, TagMatch};
use crate::{GoalHandle, GoalId, MemoryId, MemoryKind, NeighborEdges, OwnerId};

use super::super::memory_spaces::{ResolvedMemorySpace, readable_spaces, space_of};
use super::super::recall::SaidLater;
use super::super::turn::{TurnPlace, turn_place};

/// A question over one space, or without `space` over every space the caller
/// may read.
pub(in super::super) struct RecallQuestion<'a> {
    /// As `validate_search_query` answers it.
    pub(in super::super) query: &'a str,
    /// The question once more in other words, as `query` is answered.
    pub(in super::super) other_words: Option<&'a str>,
    pub(in super::super) kind: Option<MemoryKind>,
    pub(in super::super) limit: u32,
    /// `false` where the recall reads them for the Goals they motivate alone.
    pub(in super::super) shows_memories: bool,
    pub(in super::super) goals: NamedGoals<'a>,
    pub(in super::super) goals_read: u32,
    pub(in super::super) space: Option<&'a str>,
}

/// Whose Goals the question is asked of, and by which reader.
pub(in super::super) enum NamedGoals<'a> {
    /// The recall shows no Goals.
    None,
    /// Those of the space the request names.
    OfItsSpace(&'a RowReader<'a>),
    /// Those of every readable space, also where the memories come from one.
    OfAllSpaces(&'a RowReader<'a>),
}

pub(in super::super) struct RecallAnswer {
    /// Best first, then those that belong to the first ones, each with the owner it
    /// was found with.
    pub(in super::super) memories: Vec<(MemoryId, crate::OwnerId)>,
    /// `None` where `kind` asks for no Facts.
    pub(in super::super) turns: Option<SearchConversations>,
    /// What was said later on the matter of a turn in `turns`, by the turn's id.
    pub(in super::super) said_later: HashMap<uuid::Uuid, SaidLater>,
    pub(in super::super) degraded_to_lexical: bool,
    /// The Goals that match, best first, each with the version that does.
    pub(in super::super) goals: Vec<(GoalHandle, GoalId)>,
    /// The question as it was asked by meaning and answered, each vector once.
    pub(in super::super) asked: Vec<AskedVector>,
}

impl RecallAnswer {
    fn of(
        memories: &OnlyPage,
        turns: Option<RecalledTurns>,
        goals: &OnlyPage,
        degraded: bool,
        asked: Vec<AskedVector>,
    ) -> Self {
        let (turns, said_later) = turns.map(|turns| (turns.page, turns.said_later)).unzip();
        Self {
            asked,
            said_later: said_later.unwrap_or_default(),
            memories: memories
                .hits
                .iter()
                .map(Hit::shown)
                .map(|hit| (MemoryId::new(hit.memory), OwnerId::new(hit.owner)))
                .collect(),
            turns: turns.map(|turns| SearchConversations {
                has_more: turns.has_more,
                turns: shown_hits(turns.hits),
            }),
            degraded_to_lexical: degraded,
            goals: goals
                .hits
                .iter()
                .map(Hit::shown)
                .map(|hit| (GoalHandle::new(hit.series), GoalId::new(hit.memory)))
                .collect(),
        }
    }
}

/// What a question asks, each list once for every embedding space.
struct Routed {
    statements: Vec<Statement>,
    goal_statements: Vec<Statement>,
    revisions: RouteRevisions,
}

/// One wording of the question, ready to be asked.
struct Wording {
    routed: Routed,
    memories: PreparedSearch,
    goals: PreparedSearch,
    /// `None` where the recall shows no turns.
    turns: Option<PreparedSearch>,
}

/// What every wording of a question reads in.
#[derive(Clone, Copy)]
struct Reads<'a> {
    ctx: &'a ToolCtx,
    memories: &'a SearchMemoriesArgs,
    goals: &'a SearchMemoriesArgs,
    turns: Option<&'a TurnSearch>,
    authorized: &'a HashMap<OwnerId, AuthorizedSearchOwner>,
    goal_reader: Option<&'a RowReader<'a>>,
}

/// What a wording found.
struct Found<'a> {
    memories: FirstRead<'a>,
    turns: Option<FirstRead<'a>>,
    /// Whether these two miss what vectors would have found.
    degraded: bool,
    goals: OnlyPage,
    goals_degraded: bool,
}

impl Found<'_> {
    /// Its three lists.
    fn lists(&mut self) -> impl Iterator<Item = &mut OnlyPage> {
        let turns = self.turns.as_mut().map(|turns| &mut turns.rows);
        [&mut self.memories.rows, &mut self.goals]
            .into_iter()
            .chain(turns)
    }

    /// What both wordings found, in turn (`Proxiima.Search.recallWordings`).
    fn in_turn_with(self, other: Self) -> Self {
        Self {
            memories: self.memories.in_turn_with(other.memories),
            turns: self
                .turns
                .zip(other.turns)
                .map(|(own, other)| own.in_turn_with(other)),
            degraded: self.degraded || other.degraded,
            goals: self.goals.in_turn_with(other.goals),
            goals_degraded: self.goals_degraded || other.goals_degraded,
        }
    }
}

/// How the three lists of a wording are read.
struct Lists<'a> {
    memories: StatementShared<'a>,
    /// Beside the most turns the recall shows.
    turns: Option<(StatementShared<'a>, u32)>,
    goals: StatementShared<'a>,
}

impl<'a> Reads<'a> {
    fn lists(self, wording: &'a Wording) -> Lists<'a> {
        let memories = StatementShared {
            ctx: self.ctx,
            args: self.memories,
            prepared: &wording.memories,
            authorized: self.authorized,
            revisions: &wording.routed.revisions,
            merges_copies: false,
            goals: None,
        };
        let turns = |(turns, prepared): (&'a TurnSearch, _)| {
            let shared = StatementShared {
                args: &turns.args,
                prepared,
                merges_copies: true,
                ..memories
            };
            (shared, turns.shown)
        };
        Lists {
            memories,
            turns: self.turns.zip(wording.turns.as_ref()).map(turns),
            goals: StatementShared {
                args: self.goals,
                prepared: &wording.goals,
                goals: self.goal_reader,
                ..memories
            },
        }
    }

    /// Every statement of `wording`: for its memories, its turns, its Goals.
    fn statements(
        self,
        wording: &'a Wording,
    ) -> impl Iterator<Item = (StatementShared<'a>, &'a Statement)> {
        let Lists {
            memories,
            turns,
            goals,
        } = self.lists(wording);
        let turns = turns.map(|(shared, _)| shared);
        let asked = std::iter::once(memories).chain(turns);
        let each = |shared| {
            let statements = wording.routed.statements.iter();
            statements.map(move |statement| (shared, statement))
        };
        let goals = wording
            .routed
            .goal_statements
            .iter()
            .map(move |s| (goals, s));
        asked.flat_map(each).chain(goals)
    }

    /// What the `results` of [`Self::statements`] hold.
    async fn found(
        self,
        wording: &'a Wording,
        mut results: Vec<Result<SpaceSearchResult, StatementFailure>>,
    ) -> Result<Found<'a>, ToolError> {
        let Lists {
            memories,
            turns,
            goals,
        } = self.lists(wording);
        let Routed {
            statements,
            goal_statements,
            ..
        } = &wording.routed;
        let goal_results = results.split_off(results.len() - goal_statements.len());
        let turn_results = results.split_off(statements.len());
        let (goals, goals_degraded) =
            only_page(&goals, goal_statements.clone(), goal_results).await?;
        let shown = memories.args.limit;
        let (memories, mut degraded) =
            FirstRead::of(memories, statements.clone(), results, shown).await?;
        let turns = match turns {
            Some((shared, shown)) => {
                let (turns, fell_back) =
                    FirstRead::of(shared, statements.clone(), turn_results, shown).await?;
                degraded |= fell_back;
                Some(turns)
            }
            None => None,
        };
        Ok(Found {
            memories,
            turns,
            degraded,
            goals,
            goals_degraded,
        })
    }
}

/// The vectors the `statements` that have a result asked with, each once with
/// every owner it was asked of. One that had to do without vectors has none.
fn answered_vectors<'a>(
    statements: impl Iterator<Item = &'a Statement>,
    results: &[Result<SpaceSearchResult, StatementFailure>],
) -> Vec<AskedVector> {
    let mut asked: Vec<AskedVector> = Vec::new();
    for (statement, result) in statements.zip(results) {
        let (Some(vector), Ok(_)) = (statement.arm.semantic(), result) else {
            continue;
        };
        if let Some(asked) = asked.iter_mut().find(|asked| asked.vector == *vector) {
            asked.owners.extend(statement.owners());
        } else {
            asked.push(AskedVector {
                owners: statement.owners(),
                vector: vector.clone(),
            });
        }
    }
    for asked in &mut asked {
        asked.owners.sort_unstable();
        asked.owners.dedup();
    }
    asked
}

impl RecallQuestion<'_> {
    /// `reader` reads the rows of `ctx`.
    pub(in super::super) async fn ask(
        &self,
        ctx: &ToolCtx,
        reader: &RowReader<'_>,
    ) -> Result<RecallAnswer, ToolError> {
        let query = self.query;
        let asked = self.search_args(query);
        let asks_facts = self.kind.is_none_or(|kind| kind == MemoryKind::Fact);
        let turn_search = (turn_place(true, false, asks_facts, false) == TurnPlace::Conversations)
            .then(|| TurnSearch::of(&asked, RECALL_TURNS));
        // Recall reads what it shows itself; only a turn's words come from here.
        let goal_args = SearchMemoriesArgs {
            include_body: false,
            ..asked
        };
        // `Proxiima.Query.questionReadsSchema`: the schemas left out come from
        // their contracts, so a schema written in bulk states it once. They are
        // memories' schemas, and a Goal's may have the ID of one.
        let args = SearchMemoriesArgs {
            exclude_schema_ids: ctx.registry().recall_left_out_schema_ids().to_vec(),
            ..goal_args.clone()
        };

        let (spaces, authorized) = resolve_search_spaces(ctx, &args).await?;
        let owner = self
            .space
            .and_then(|_| spaces.first())
            .map(|space| space.owner);
        let goals = self.goal_reader(owner);
        let turns = turn_search.as_ref();
        let worded = |words| self.worded(ctx, words, &spaces, goals.as_ref(), turns);
        // The other words are the same question, so it is asked as the first is.
        let other = OptionFuture::from(self.other_words.map(worded));
        let (own, other) = futures::future::join(worded(query), other).await;
        let (own, other) = (own?, other.transpose()?);
        let reads = Reads {
            ctx,
            memories: &args,
            goals: &goal_args,
            turns,
            authorized: &authorized,
            goal_reader: goals.as_ref(),
        };
        let asks = [Some(&own), other.as_ref()].into_iter().flatten();
        let asks = asks.flat_map(|wording| reads.statements(wording));
        // One limit for both: they are one search (`Proxiima.Search.laneConcurrency`).
        let asks = asks.map(|(shared, statement)| async move {
            search_statement(&shared, statement, None).await
        });
        let mut results = per_space(asks.collect()).await;
        let wordings = [Some(&own), other.as_ref()].into_iter().flatten();
        let statements = wordings.flat_map(|wording| reads.statements(wording));
        let vectors = answered_vectors(statements.map(|(_, statement)| statement), &results);
        let others = results.split_off(reads.statements(&own).count());
        let mut found = reads.found(&own, results).await?;
        if let Some(other) = &other {
            found = found.in_turn_with(reads.found(other, others).await?);
        }
        rank_again(ctx, reader, query, &vectors, found.lists()).await?;
        let asked = Asked {
            query,
            spaces: &spaces,
            degraded: found.degraded,
            reader,
            vectors: &vectors,
        };
        let (memories, turns, degraded) =
            with_related(asked, found.memories, self.related_places(), found.turns).await?;
        // Last: the memories' own second reads do not depend on the Goals'.
        let degraded = degraded || found.goals_degraded;
        let goals = &found.goals;
        Ok(RecallAnswer::of(&memories, turns, goals, degraded, vectors))
    }

    async fn worded(
        &self,
        ctx: &ToolCtx,
        words: &str,
        spaces: &[ResolvedMemorySpace],
        goals: Option<&RowReader<'_>>,
        turns: Option<&TurnSearch>,
    ) -> Result<Wording, ToolError> {
        let prepared = |limit| PreparedSearch {
            query: Some(words.to_owned()),
            since: None,
            until: None,
            // Recall cuts what it shows itself, from anywhere in a turn.
            body_max_chars: usize::MAX,
            limit: second_ranking::read(ctx, limit),
        };
        Ok(Wording {
            routed: self.routed(ctx, words, spaces, goals).await?,
            memories: prepared(self.limit),
            goals: prepared(self.goals_read),
            turns: turns.map(|turns| prepared(turns.args.limit)),
        })
    }

    /// The statements for the memories of `spaces` and for the Goals `goals`
    /// reads. The question is embedded once for both, though a space can be
    /// asked for its Goals alone.
    async fn routed(
        &self,
        ctx: &ToolCtx,
        words: &str,
        spaces: &[ResolvedMemorySpace],
        goals: Option<&RowReader<'_>>,
    ) -> Result<Routed, ToolError> {
        // Recall always asks for Hybrid; a space that cannot have it answers
        // lexically, and the answer says so.
        const MODE: SearchMode = SearchMode::Hybrid;
        let query = Some(words);
        let every_space = self.space.is_none();
        let asked = |owner| spaces.iter().any(|space| space.owner == owner);
        let owners = goals.map_or(&[][..], RowReader::owners);
        let mut read = spaces.to_vec();
        let mut others = readable_spaces(ctx, owners);
        others.retain(|space| !asked(space.owner));
        read.extend(others);
        let only_share = owners
            .iter()
            .filter(|owner| read.iter().all(|space| space.owner != **owner))
            .map(|owner| space_of(ctx, *owner))
            .collect();
        // One after the other, so that both keep to `Proxiima.Search.laneConcurrency`.
        let read = resolve_owner_routes(ctx, MODE, query, read, every_space, false).await?;
        let only_share = resolve_owner_routes(ctx, MODE, query, only_share, true, false).await?;
        let mut revisions = route_revisions(&read.plans);
        revisions.extend(route_revisions(&only_share.plans));
        let mut lanes = embed_owner_routes(MODE, query, read).await?;
        let goal_statements = statements(goal_lanes(owners, &lanes, only_share.plans));
        lanes.retain(|lane| asked(lane.space.owner));
        Ok(Routed {
            statements: statements(lanes),
            goal_statements,
            revisions,
        })
    }

    /// `asked` is the Owner whose memories are asked: a host can resolve a named
    /// space to another.
    fn goal_reader(&self, asked: Option<OwnerId>) -> Option<RowReader<'_>> {
        match self.goals {
            NamedGoals::None => None,
            NamedGoals::OfAllSpaces(reader) => Some(reader.clone()),
            NamedGoals::OfItsSpace(reader) => {
                asked.and_then(|owner| reader.clone().of_owner(owner).ok())
            }
        }
    }

    /// The places for memories that belong to the first matches.
    fn related_places(&self) -> RelatedPlaces {
        if self.shows_memories {
            RelatedPlaces::of(self.limit)
        } else {
            RelatedPlaces::default()
        }
    }

    fn search_args(&self, query: &str) -> SearchMemoriesArgs {
        SearchMemoriesArgs {
            query: Some(query.to_owned()),
            mode: Some(SearchMemoriesMode::Hybrid),
            limit: self.limit,
            supersession: SearchMemoriesSupersession::HeadsOnly,
            kind: self.kind,
            schema_id: None,
            exclude_schema_ids: Vec::new(),
            tags: Vec::new(),
            tag_match: TagMatch::default(),
            time_basis: SearchTimeBasis::default(),
            since: None,
            until: None,
            order: Some(SearchOrder::Relevance),
            min_score: None,
            semantic_weight: None,
            neighbor_edges: NeighborEdges::None,
            include_body: true,
            body_max_chars: None,
            spaces: self.space.into_iter().map(str::to_owned).collect(),
            all_spaces: self.space.is_none(),
            cursor: None,
            skip: 0,
            stores: None,
        }
    }
}

/// The lanes of `owners` for their Goals. The question goes to the embedding
/// provider of no space the caller does not read: an Owner that only shares a
/// Goal with them (`only_share`) is asked with the vector the question has for a
/// space they read, where both routes name one space of vectors and word the
/// question alike, and by words alone where none does. Its lane has the arm of
/// the spaces that are asked so too, so one statement ranks them
/// (`Proxiima.Search.statementKeys`). As for any spaces of one statement, a model
/// move in one of them while it runs answers all of them by words, and the recall
/// says so.
fn goal_lanes(
    owners: &[OwnerId],
    read: &[OwnerLane],
    only_share: Vec<OwnerRoutePlan>,
) -> Vec<OwnerLane> {
    let arms = || read.iter().map(|lane| &lane.arm);
    let by_words = arms().find(|arm| arm.semantic().is_none());
    let shared = only_share
        .into_iter()
        .map(|OwnerRoutePlan { space, route }| {
            let by_meaning = route.as_ref().and_then(|route| {
                arms().find(|arm| {
                    arm.scoring_key() == Some(route.client.space())
                        && arm.wording() == Some(route.wording.as_str())
                })
            });
            let arm = by_meaning.or(by_words).unwrap_or(&LaneArm::Lexical).clone();
            OwnerLane { space, arm }
        });
    let goals_of = |lane: &&OwnerLane| owners.contains(&lane.space.owner);
    read.iter()
        .filter(goals_of)
        .cloned()
        .chain(shared)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::PlannedRoute;
    use super::*;
    use crate::embedding::BoundEmbeddingClient;
    use crate::test_fixtures::ConstantEmbedding;
    use std::sync::Arc;

    #[test]
    fn only_a_recall_that_shows_memories_has_places_for_related_ones() {
        let places = |shows_memories| {
            RecallQuestion {
                query: "who minds the hut",
                other_words: None,
                kind: None,
                limit: 16,
                shows_memories,
                goals: NamedGoals::None,
                goals_read: 0,
                space: None,
            }
            .related_places()
        };
        assert_eq!(places(false), RelatedPlaces::default());
        assert_eq!(places(true), RelatedPlaces::of(16));
    }

    /// A space that only shares a Goal is asked with the vector the question
    /// has anyway, where that one is of its model, and by words otherwise.
    /// Spaces that are asked alike share a statement.
    #[test]
    fn a_space_that_only_shares_a_goal_is_asked_with_the_vector_at_hand() {
        let lane = |owner, arm| OwnerLane {
            arm,
            ..super::super::tests::lane(owner, None)
        };
        let vectors = || {
            let LaneArm::Semantic { query, wording } = super::super::tests::lane(1, Some("m")).arm
            else {
                unreachable!("a semantic lane")
            };
            LaneArm::Hybrid { query, wording }
        };
        let routed = |model, wording: &str| {
            let client = ConstantEmbedding::prefixed(model, &[]);
            Some(PlannedRoute {
                client: BoundEmbeddingClient::bind(Arc::new(client)).expect("1024 wide"),
                wording: wording.to_owned(),
                revision: None,
            })
        };
        let asked = |read: &[OwnerLane], route| {
            let owners = [1, 2, 3].map(|owner| lane(owner, LaneArm::Lexical).space.owner);
            let space = lane(3, LaneArm::Lexical).space;
            let only_shares = vec![OwnerRoutePlan { space, route }];
            let of = |statement: &Statement| (statement.arm.mode(), statement.spaces.len());
            let asked = statements(goal_lanes(&owners, read, only_shares));
            asked.iter().map(of).collect::<Vec<_>>()
        };
        let (by_vectors, by_words) = (SearchMode::Hybrid, SearchMode::Lexical);
        let one_unrouted = [lane(1, vectors()), lane(2, LaneArm::Degraded)];
        let both_routed = [lane(1, vectors()), lane(2, vectors())];
        for (model, wording) in [("other", "needle"), ("m", "find: needle")] {
            let elsewhere = || routed(model, wording);
            let unrouted = asked(&one_unrouted, elsewhere());
            assert_eq!(unrouted, [(by_vectors, 1), (by_words, 2)]);
            let routed = asked(&both_routed, elsewhere());
            assert_eq!(routed, [(by_vectors, 2), (by_words, 1)]);
        }
        assert_eq!(asked(&both_routed, None), [(by_vectors, 2), (by_words, 1)]);
        let alike = || routed("m", "needle");
        assert_eq!(
            asked(&one_unrouted, alike()),
            [(by_vectors, 2), (by_words, 1)]
        );
        assert_eq!(asked(&both_routed, alike()), [(by_vectors, 3)]);
    }
}
