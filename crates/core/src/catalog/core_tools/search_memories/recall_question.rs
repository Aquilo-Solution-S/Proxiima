//! The question of a recall: the search's own read, without a page after it.

use super::conversations::{RECALL_TURNS, TurnSearch};
use super::related::{Asked, FirstRead, RelatedPlaces, with_related};
use super::{
    Hit, PreparedSearch, SearchConversations, SearchMemoriesArgs, SearchMemoriesMode,
    SearchMemoriesSupersession, StatementShared, ToolCtx, ToolError, effective_body_max_chars,
    embed_owner_routes, per_space, resolve_owner_routes, resolve_search_spaces, route_revisions,
    search_statement, shown_hits, statements,
};
use crate::engine::row_reader::RowReader;
use crate::verbs::query::{SearchMode, SearchOrder, SearchTimeBasis, SeriesHead, TagMatch};
use crate::{MemoryId, MemoryKind, NeighborEdges, OwnerId};

use super::super::turn::{TurnPlace, turn_place};

/// A question over one space, or without `space` over every space the caller
/// may read.
pub(in super::super) struct RecallQuestion<'a> {
    /// As `validate_search_query` answers it.
    pub(in super::super) query: &'a str,
    pub(in super::super) kind: Option<MemoryKind>,
    pub(in super::super) limit: u32,
    /// `false` where the recall reads them for the Goals they motivate alone.
    pub(in super::super) shows_memories: bool,
    pub(in super::super) goals: NamedGoals<'a>,
    pub(in super::super) goals_read: u32,
    pub(in super::super) space: Option<&'a str>,
}

/// Whose Goals are compared with the question's words, and by which reader.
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
    pub(in super::super) degraded_to_lexical: bool,
    /// The Goals with the question's words, those with most of them first.
    pub(in super::super) goals: Vec<SeriesHead>,
}

impl RecallQuestion<'_> {
    pub(in super::super) async fn ask(&self, ctx: &ToolCtx) -> Result<RecallAnswer, ToolError> {
        // Recall always asks for Hybrid; a space that cannot have it answers
        // lexically, and the answer says so.
        const MODE: SearchMode = SearchMode::Hybrid;
        let query = self.query;
        let mut args = self.search_args(query);
        let asks_facts = self.kind.is_none_or(|kind| kind == MemoryKind::Fact);
        let turn_search = (turn_place(true, false, asks_facts, false) == TurnPlace::Conversations)
            .then(|| TurnSearch::of(&args, RECALL_TURNS));
        // `Proxiima.Query.questionReadsSchema`: the schemas left out come from
        // their contracts, so a schema written in bulk states it once.
        args.exclude_schema_ids = ctx.registry().recall_left_out_schema_ids().to_vec();
        // Recall reads the memories it shows itself; only a turn's words come
        // from here.
        args.include_body = false;

        let (spaces, authorized) = resolve_search_spaces(ctx, &args).await?;
        let owner = self
            .space
            .and_then(|_| spaces.first())
            .map(|space| space.owner);
        let routed = resolve_owner_routes(
            ctx,
            MODE,
            Some(query),
            spaces.clone(),
            args.all_spaces,
            false,
        )
        .await?;
        let revisions = route_revisions(&routed.plans);
        let statements = statements(embed_owner_routes(MODE, Some(query), routed).await?);

        let prepared = PreparedSearch {
            query: Some(query.to_owned()),
            since: None,
            until: None,
            body_max_chars: effective_body_max_chars(None),
            limit: self.limit,
        };
        let memories = StatementShared {
            ctx,
            args: &args,
            prepared: &prepared,
            authorized: &authorized,
            revisions: &revisions,
            merges_copies: false,
        };
        let turn_prepared = turn_search.as_ref().map(|turns| PreparedSearch {
            limit: turns.args.limit,
            ..prepared.clone()
        });
        let turns = turn_search
            .as_ref()
            .zip(turn_prepared.as_ref())
            .map(|(turns, prepared)| StatementShared {
                args: &turns.args,
                prepared,
                merges_copies: true,
                ..memories
            });
        let asked = std::iter::once(&memories).chain(&turns);
        let results = per_space(
            asked
                .flat_map(|shared| {
                    statements
                        .iter()
                        .map(move |statement| search_statement(shared, statement, None))
                })
                .collect::<Vec<_>>(),
        );
        let (mut results, goals) =
            futures::future::join(results, self.goals_with_its_words(owner)).await;
        let turn_results = results.split_off(statements.len());
        let (memories, mut degraded) =
            FirstRead::of(memories, statements.clone(), results, self.limit).await?;
        let turns = match (turns, &turn_search) {
            (Some(shared), Some(search)) => {
                let (turns, fell_back) =
                    FirstRead::of(shared, statements, turn_results, search.shown).await?;
                degraded |= fell_back;
                Some(turns)
            }
            _ => None,
        };
        let asked = Asked {
            query,
            spaces: &spaces,
            degraded,
        };
        let (memories, turns, degraded) =
            with_related(asked, memories, self.related_places(), turns).await?;
        Ok(RecallAnswer {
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
            goals: goals?,
        })
    }

    /// `asked` is the Owner whose memories are asked: a host can resolve a named
    /// space to another.
    async fn goals_with_its_words(
        &self,
        asked: Option<OwnerId>,
    ) -> Result<Vec<SeriesHead>, ToolError> {
        let reader = match self.goals {
            NamedGoals::None => None,
            NamedGoals::OfAllSpaces(reader) => Some(reader.clone()),
            NamedGoals::OfItsSpace(reader) => {
                asked.and_then(|owner| reader.clone().of_owner(owner).ok())
            }
        };
        match reader {
            Some(reader) => Ok(reader.goals_by_words(self.query, self.goals_read).await?),
            None => Ok(Vec::new()),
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
            order: SearchOrder::Relevance,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_recall_that_shows_memories_has_places_for_related_ones() {
        let places = |shows_memories| {
            RecallQuestion {
                query: "who minds the hut",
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
}
