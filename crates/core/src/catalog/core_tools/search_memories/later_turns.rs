//! What was said later on the matter a recall found.
//!
//! A question names a matter as the person sees it, and finds the talk that
//! opened it. A later talk that changed the matter often names only what the
//! first one settled, "he can't come tuesday after all", and is near that talk,
//! not near the question. So the found talk's own words ask once more.

use std::collections::HashSet;

use crate::verbs::query::SearchMode;

use super::conversations::only_page;
use super::{
    Hit, OnlyPage, PreparedSearch, ResolvedMemorySpace, SearchMemoriesArgs, SearchMemoriesMode,
    SearchMemoryOutput, StatementShared, ToolError, embed_owner_routes, per_space,
    resolve_owner_routes, route_revisions, search_statement, statements, truncate_body,
};

/// The most turns this question adds to a recall.
const LATER_TURNS: usize = crate::ledger!(Proxiima.Search.laterTurnsMax);
/// The turns read for them, nearest first, whenever they were said.
const LATER_TURNS_READ: u32 = crate::ledger!(Proxiima.Search.laterTurnsRead);

/// The `shown` best turns of `page`, and with them what was said later on the
/// matter of the first. The answer without the later ones stands where they
/// cannot be had, and says so (the second value).
pub(super) async fn choose_with_later(
    turns: &StatementShared<'_>,
    query: &str,
    spaces: Vec<ResolvedMemorySpace>,
    mut page: OnlyPage,
    mut degraded: bool,
    shown: u32,
) -> (OnlyPage, bool) {
    let (matched, unread) = (page.memories(), page.has_more);
    page.choose(shown);
    let best = page.hits.first().map(Hit::shown);
    // A space that could not be asked by vectors just now is not sent a talk's
    // words either.
    if let Some((best, said_at)) = best.and_then(|best| Some((best, said_at(best)?)))
        && !degraded
    {
        match near_talk_of(turns, query, spaces, best).await {
            Ok(near) => add_later(&mut page, said_at, near),
            Err(err) => {
                tracing::warn!(error = %err, "recall without its later turns");
                degraded = true;
            }
        }
    }
    page.has_more = unread || !matched.is_subset(&page.memories());
    (page, degraded)
}

/// Adds the first of `near` that were said after `said_at`: messages that `page`
/// does not hold, one of each talk it does not show.
fn add_later(page: &mut OnlyPage, said_at: time::OffsetDateTime, near: Vec<Hit>) {
    let (held, new): (Vec<_>, Vec<_>) = near
        .into_iter()
        .partition(|hit| page.hits.iter().any(|shown| shown.holds(hit)));
    // A message held can name a copy, and with it a talk, that `page` does not.
    let shown = page.hits.iter().chain(&held);
    let mut talks: HashSet<_> = shown.flat_map(Hit::conversations).collect();
    let mut later = Vec::new();
    for hit in new {
        if self::said_at(hit.shown()) > Some(said_at)
            && hit.conversations().all(|talk| !talks.contains(&talk))
        {
            talks.extend(hit.conversations());
            later.push(hit);
        }
    }
    page.hits.extend(later.into_iter().take(LATER_TURNS));
}

/// The turns nearest to the words of the talk that holds `best`, whenever they
/// were said. The time is no condition of the read: a window of it costs more than
/// the read itself, and where no later turn is among the nearest there is none to
/// show.
///
/// Only the space `best` was read in is asked, so its words reach no other space's
/// provider. Its route is looked up again: a model move may have retired the one
/// that `query` went through, and a talk's words go to no retired one.
async fn near_talk_of(
    turns: &StatementShared<'_>,
    query: &str,
    spaces: Vec<ResolvedMemorySpace>,
    best: &SearchMemoryOutput,
) -> Result<Vec<Hit>, ToolError> {
    let words = words_of_talk(query, best);
    let space = spaces
        .into_iter()
        .find(|space| space.owner.into_inner() == best.owner)
        .ok_or_else(|| ToolError::Other("a turn of a space that was not asked".into()))?;
    let mode = SearchMode::Semantic;
    let routed =
        resolve_owner_routes(turns.ctx, mode, Some(&words), vec![space], false, false).await?;
    let revisions = route_revisions(&routed.plans);
    let asked = statements(embed_owner_routes(mode, Some(&words), routed).await?);

    let args = SearchMemoriesArgs {
        mode: Some(SearchMemoriesMode::Semantic),
        limit: LATER_TURNS_READ,
        ..turns.args.clone()
    };
    let prepared = PreparedSearch {
        query: Some(words),
        limit: LATER_TURNS_READ,
        ..turns.prepared.clone()
    };
    let shared = StatementShared {
        args: &args,
        prepared: &prepared,
        revisions: &revisions,
        ..*turns
    };
    let results = per_space(
        asked
            .iter()
            .map(|statement| search_statement(&shared, statement, None))
            .collect(),
    )
    .await;
    let near = only_page(&shared, asked, results).await?.0.hits;
    let whole = |hit: &SearchMemoryOutput| hit.turn.is_some() && hit.body.is_some();
    if !near.iter().all(|hit| whole(hit.shown())) {
        return Err(ToolError::Other("a later turn has no payload".into()));
    }
    Ok(near)
}

fn said_at(turn: &SearchMemoryOutput) -> Option<time::OffsetDateTime> {
    turn.turn.as_ref()?.said_at
}

/// The question, and the start of the found turn with the lines a recall shows
/// around it, in the order said. The start is as long as a question may be.
fn words_of_talk(query: &str, best: &SearchMemoryOutput) -> String {
    let said = best
        .body
        .as_deref()
        .map(|text| truncate_body(text, crate::MAX_QUERY_CHARS).0);
    [
        Some(query),
        best.replies_to.as_deref(),
        said.as_deref(),
        best.next_turn.as_ref().map(|next| next.line.as_str()),
        best.person_reply.as_deref(),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("\n")
}
