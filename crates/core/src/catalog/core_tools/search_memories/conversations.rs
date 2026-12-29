//! The conversation turns a search answers beside the memories.

use crate::verbs::query::MAX_SEARCH_PAGE_LIMIT;
use crate::{FactPayload, UtteranceV1};

use super::super::turn::{TurnPlace, turn_place};
use super::{
    LaneArm, ListPosition, MergeKind, OnlyPage, SearchMemoriesArgs, SpaceSearchResult, Statement,
    StatementFailure, StatementShared, ToolError, degrade_unavailable_statements,
    paginate_merged_outputs_with_plan, paginate_rank_fused_with_plan, ranked_lists, ranking_for,
};

/// The most turns a search shows beside its memories.
pub(super) const SEARCH_TURNS: u32 = crate::ledger!(Proxiima.Search.conversationHitsMax);
/// The most turns a recall shows of those that match its question. A decision's
/// last word often stands behind messages that repeat its subject.
pub(super) const RECALL_TURNS: u32 = crate::ledger!(Proxiima.Search.recallTurnsMax);
const TURNS_READ_PER_SHOWN: u32 = crate::ledger!(Proxiima.Search.copiesReadPerHit);
const _: () = assert!(SEARCH_TURNS * TURNS_READ_PER_SHOWN <= MAX_SEARCH_PAGE_LIMIT);
const _: () = assert!(RECALL_TURNS * TURNS_READ_PER_SHOWN <= MAX_SEARCH_PAGE_LIMIT);

/// Where this request answers the turns it matches.
pub(super) fn turns_answered_in(args: &SearchMemoriesArgs, ranked: bool) -> TurnPlace {
    let admitted = args.schema_id.as_deref().is_none_or(is_turns)
        && !args.exclude_schema_ids.iter().any(|named| is_turns(named))
        && args.kind.is_none_or(|kind| kind == crate::MemoryKind::Fact)
        && args.tags.is_empty();
    turn_place(
        ranked,
        args.schema_id.as_deref().is_some_and(is_turns),
        admitted,
        args.cursor.is_some(),
    )
}

/// The second question of one search: the same request over the turns alone.
pub(super) struct TurnSearch {
    /// `limit` is the rows to read, several for each turn shown, so that
    /// copies are merged before the list is cut.
    pub(super) args: SearchMemoriesArgs,
    /// The most turns the answer shows.
    pub(super) shown: u32,
}

impl TurnSearch {
    pub(super) fn of(args: &SearchMemoriesArgs, most: u32) -> Self {
        let shown = args.limit.min(most);
        Self {
            args: SearchMemoriesArgs {
                schema_id: Some(UtteranceV1::SCHEMA_ID.to_owned()),
                limit: shown * TURNS_READ_PER_SHOWN,
                ..args.clone()
            },
            shown,
        }
    }
}

/// Leaves the turns out of the read of the memories, as the last exclusion
/// where the caller did not name them. The cursor's fingerprint binds it.
pub(super) fn exclude_turns(exclude_schema_ids: &mut Vec<String>) {
    if !exclude_schema_ids.iter().any(|named| is_turns(named)) {
        exclude_schema_ids.push(UtteranceV1::SCHEMA_ID.to_owned());
    }
}

/// Whether the schema is the one of the conversation turns.
pub(super) fn is_turns(schema_id: &str) -> bool {
    schema_id == UtteranceV1::SCHEMA_ID
}

/// The rows of every statement, best first, each message once, with no page
/// after them, and whether any statement fell back to lexical.
pub(super) async fn only_page(
    shared: &StatementShared<'_>,
    statements: Vec<Statement>,
    results: Vec<Result<SpaceSearchResult, StatementFailure>>,
) -> Result<(OnlyPage, bool), ToolError> {
    let (rows, degraded) = every_row(shared, statements, results).await?;
    Ok((rows.each_message_once(shared), degraded))
}

/// As [`only_page`], with a row for each stored copy of a message.
pub(super) async fn every_row(
    shared: &StatementShared<'_>,
    mut statements: Vec<Statement>,
    mut results: Vec<Result<SpaceSearchResult, StatementFailure>>,
) -> Result<(OnlyPage, bool), ToolError> {
    degrade_unavailable_statements(shared, &mut statements, &mut results).await?;
    let degraded = statements
        .iter()
        .any(|statement| matches!(statement.arm, LaneArm::Degraded));
    let merge = MergeKind::of(ranking_for(&statements), shared.args.order);
    let positions = vec![ListPosition::default(); statements.len()];
    let ranked = ranked_lists(&statements, positions, results)?;
    // Every row read, in order: the cut follows the merge, and no page follows.
    let (rows, more_rows, _) = match merge {
        MergeKind::Keyset => paginate_merged_outputs_with_plan(
            ranked
                .lists
                .into_iter()
                .flat_map(|list| list.rows)
                .collect(),
            shared.args.order,
            shared.args.time_basis,
            usize::MAX,
            ranked.any_space_has_more,
            ranked.recency_resume_before,
            None,
            "",
            || None,
        ),
        MergeKind::Rank => paginate_rank_fused_with_plan(
            ranked.lists,
            shared.args.time_basis,
            usize::MAX,
            ranked.any_space_has_more,
            "",
            || None,
        ),
    };
    let page = OnlyPage {
        hits: rows,
        has_more: more_rows,
    };
    Ok((page, degraded))
}
