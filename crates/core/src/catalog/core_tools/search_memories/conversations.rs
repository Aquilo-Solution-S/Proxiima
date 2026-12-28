//! The conversation turns a search answers beside the memories.

use crate::verbs::query::{MAX_SEARCH_PAGE_LIMIT, SearchOrder, SearchTimeBasis};
use crate::{FactPayload, UtteranceV1};

use super::super::turn::{TurnPlace, merge_copies, turn_place};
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

/// With a query the turns are read by the time said, whatever clock the
/// request asks for; a listing keeps its own.
/// `Proxiima.Search.turnTimeBasis`,
/// `Proxiima.Search.a_ranked_search_reads_turns_by_the_time_said`,
/// `Proxiima.Search.a_listing_keeps_its_clock`.
const fn turn_time_basis(ranked: bool, asked: SearchTimeBasis) -> SearchTimeBasis {
    match (ranked, asked) {
        (true, SearchTimeBasis::Created | SearchTimeBasis::Observed) => SearchTimeBasis::Observed,
        (false, asked) => asked,
    }
}

/// The clock of a question over the turns alone. Where it bounds and orders
/// nothing, the request's own stands, and with it its plan.
pub(super) fn clock_of_turns(args: &SearchMemoriesArgs) -> SearchTimeBasis {
    let clocked =
        args.since.is_some() || args.until.is_some() || args.order == SearchOrder::Recency;
    turn_time_basis(clocked && args.query.is_some(), args.time_basis)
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
                time_basis: clock_of_turns(args),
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
        hits: if shared.merges_copies {
            merge_copies(rows)
        } else {
            rows
        },
        has_more: more_rows,
    };
    Ok((page, degraded))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_time_basis_matches_ledger_vectors() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../../tests/ledger_vectors.json"))
                .expect("ledger vectors are valid JSON");
        let rows = vectors["Proxiima.Search.turnTimeBasis"]
            .as_array()
            .expect("ledger rows");
        assert_eq!(rows.len(), 4);
        for row in rows {
            let ranked = row["in"][0].as_bool().expect("a flag");
            let asked: SearchTimeBasis =
                serde_json::from_value(row["in"][1].clone()).expect("a basis");
            assert_eq!(
                serde_json::json!(turn_time_basis(ranked, asked)),
                row["out"],
                "{row}"
            );
        }
    }
}
