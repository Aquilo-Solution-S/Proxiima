//! What was said or noted later on the matter a recall found.
//!
//! A question names a matter as the person sees it, and finds the talk or the
//! note that opened it. A later one that changed the matter often names only what
//! the first one settled, "he can't come tuesday after all", and is near that one,
//! not near the question. So the found one's own words ask once more.

use std::collections::HashSet;

use crate::verbs::query::SearchMode;

use super::conversations::only_page;
use super::{
    Hit, OnlyPage, PreparedSearch, ResolvedMemorySpace, SearchMemoriesArgs, SearchMemoriesMode,
    SearchMemoryOutput, SpaceSearchResult, Statement, StatementFailure, StatementShared, ToolError,
    embed_owner_routes, per_space, resolve_owner_routes, route_revisions, search_statement,
    statements, truncate_body,
};

/// The most turns this question adds to a recall.
const LATER_TURNS: usize = crate::ledger!(Proxiima.Search.laterTurnsMax);
/// The most memories it gives a place in a recall.
const LATER_MEMORIES: u32 = crate::ledger!(Proxiima.Search.laterMemoriesMax);
/// What is read for them, nearest first, whenever it was said.
const LATER_READ: u32 = crate::ledger!(Proxiima.Search.laterRead);

/// The question a recall asked, and where.
#[derive(Clone, Copy)]
pub(super) struct Asked<'a> {
    pub(super) query: &'a str,
    pub(super) spaces: &'a [ResolvedMemorySpace],
    /// Whether a space could not be asked by vectors just now. It is not sent a
    /// memory's words either.
    pub(super) degraded: bool,
}

/// What the question found in one of a recall's two lists, best first.
pub(super) struct FirstRead<'a> {
    shared: StatementShared<'a>,
    page: OnlyPage,
    /// How many of them the recall shows.
    shown: u32,
}

impl<'a> FirstRead<'a> {
    /// The list of these `results`, and whether a space fell back to words alone.
    pub(super) async fn of(
        shared: StatementShared<'a>,
        statements: Vec<Statement>,
        results: Vec<Result<SpaceSearchResult, StatementFailure>>,
        shown: u32,
    ) -> Result<(Self, bool), ToolError> {
        let (page, degraded) = only_page(&shared, statements, results).await?;
        let read = Self {
            shared,
            page,
            shown,
        };
        Ok((read, degraded))
    }
}

/// Both lists as the recall shows them, each with what is newer on the matter of
/// its best entry, and whether something is missing for want of vectors.
/// `later_memories` places are for the newer memories.
pub(super) async fn with_later(
    asked: Asked<'_>,
    memories: FirstRead<'_>,
    later_memories: u32,
    turns: Option<FirstRead<'_>>,
) -> (OnlyPage, Option<OnlyPage>, bool) {
    let later_turns = async {
        let turns = turns?;
        Some(choose_with_later(&turns.shared, asked, turns.page, turns.shown).await)
    };
    let ((memories, no_memories), turns) =
        futures::future::join(cut_with_later(asked, memories, later_memories), later_turns).await;
    let (turns, no_turns) = turns.unzip();
    (memories, turns, no_memories || no_turns == Some(true))
}

/// The places of a recall of `limit` memories that newer ones may take: the last
/// ones, and never more than half.
pub(super) fn later_memory_places(limit: u32) -> u32 {
    LATER_MEMORIES.min(limit / 2)
}

/// The memories a recall shows. The last `places` of them go to memories that are
/// newer than the best one and near to it. The answer without them stands where
/// they cannot be had, and says so (the second value).
async fn cut_with_later(
    asked: Asked<'_>,
    memories: FirstRead<'_>,
    places: u32,
) -> (OnlyPage, bool) {
    let (mut page, limit) = (memories.page, memories.shown);
    let mut degraded = asked.degraded;
    if let Some(best) = page.hits.first().map(Hit::shown)
        && places > 0
        && !degraded
    {
        let words = format!("{}\n{}", asked.query, best.snippet);
        let noted_at = noted_at(best);
        match nearest(&memories.shared, asked.spaces, best.owner, words).await {
            Ok(near) => {
                let newer = near
                    .into_iter()
                    .filter(|hit| self::noted_at(hit.shown()) > noted_at);
                let (limit, places) = (limit as usize, places as usize);
                page.hits =
                    give_last_places(page.hits, newer, limit, places, |hit| hit.shown().memory);
                return (page, false);
            }
            Err(err) => {
                tracing::warn!(error = %err, "recall without its later memories");
                degraded = true;
            }
        }
    }
    page.cut(limit);
    (page, degraded)
}

/// The first `limit` of `matches`, the last `places` of them given to the first of
/// `later` that do not stand before those. A place no later one takes stays a
/// match's, and there are never more entries than matches took.
fn give_last_places<T>(
    mut matches: Vec<T>,
    later: impl Iterator<Item = T>,
    limit: usize,
    places: usize,
    id: impl Fn(&T) -> uuid::Uuid,
) -> Vec<T> {
    let shown = matches.len().min(limit);
    let kept = shown.min(limit - places);
    let before: HashSet<_> = matches[..kept].iter().map(&id).collect();
    let later: Vec<T> = later
        .filter(|entry| !before.contains(&id(entry)))
        .take(shown - kept)
        .collect();
    let given: HashSet<_> = later.iter().map(&id).collect();
    matches.retain(|entry| !given.contains(&id(entry)));
    matches.truncate(shown - later.len());
    matches.extend(later);
    matches
}

/// When a memory was observed, or was written where nobody observed it.
fn noted_at(memory: &SearchMemoryOutput) -> time::OffsetDateTime {
    memory.occurred_at.unwrap_or(memory.created_at)
}

/// The `shown` best turns of `page`, and with them what was said later on the
/// matter of the first. The answer without the later ones stands where they
/// cannot be had, and says so (the second value).
async fn choose_with_later(
    turns: &StatementShared<'_>,
    asked: Asked<'_>,
    mut page: OnlyPage,
    shown: u32,
) -> (OnlyPage, bool) {
    let (matched, unread) = (page.memories(), page.has_more);
    let mut degraded = asked.degraded;
    page.choose(shown);
    let best = page.hits.first().map(Hit::shown);
    if let Some((best, said_at)) = best.and_then(|best| Some((best, said_at(best)?)))
        && !degraded
    {
        let words = words_of_talk(asked.query, best);
        match nearest(turns, asked.spaces, best.owner, words)
            .await
            .and_then(whole_turns)
        {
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

/// What `shared` reads nearest to `words`, a memory of `owner` among them,
/// whenever it was said. The time is no condition of the read: a window of it
/// costs more than the read itself, and where nothing later is among the nearest
/// there is none to show.
///
/// Only the space the memory was read in is asked, so its words reach no other
/// space's provider. Its route is looked up again just before: a model move may
/// have retired the one that the question went through.
async fn nearest(
    shared: &StatementShared<'_>,
    spaces: &[ResolvedMemorySpace],
    owner: uuid::Uuid,
    words: String,
) -> Result<Vec<Hit>, ToolError> {
    let space = spaces
        .iter()
        .find(|space| space.owner.into_inner() == owner)
        .cloned()
        .ok_or_else(|| ToolError::Other("a memory of a space that was not asked".into()))?;
    let mode = SearchMode::Semantic;
    let routed =
        resolve_owner_routes(shared.ctx, mode, Some(&words), vec![space], false, false).await?;
    let revisions = route_revisions(&routed.plans);
    let asked = statements(embed_owner_routes(mode, Some(&words), routed).await?);

    let args = SearchMemoriesArgs {
        mode: Some(SearchMemoriesMode::Semantic),
        limit: LATER_READ,
        ..shared.args.clone()
    };
    let prepared = PreparedSearch {
        query: Some(words),
        limit: LATER_READ,
        ..shared.prepared.clone()
    };
    let shared = StatementShared {
        args: &args,
        prepared: &prepared,
        revisions: &revisions,
        ..*shared
    };
    let results = per_space(
        asked
            .iter()
            .map(|statement| search_statement(&shared, statement, None))
            .collect(),
    )
    .await;
    Ok(only_page(&shared, asked, results).await?.0.hits)
}

fn whole_turns(turns: Vec<Hit>) -> Result<Vec<Hit>, ToolError> {
    let whole = |hit: &SearchMemoryOutput| hit.turn.is_some() && hit.body.is_some();
    if turns.iter().all(|hit| whole(hit.shown())) {
        Ok(turns)
    } else {
        Err(ToolError::Other("a later turn has no payload".into()))
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn later_entries_take_the_last_places() {
        // The best of these matches is 1. Four places, two of them for later ones.
        let shown = |matches: &[u128], later: &[u128]| {
            let later = later.iter().copied();
            give_last_places(matches.to_vec(), later, 4, 2, |id| {
                uuid::Uuid::from_u128(*id)
            })
        };
        for (matches, later, expected) in [
            (&[1, 2, 3, 4, 5][..], &[8, 9, 7][..], &[1, 2, 8, 9][..]),
            // One stands before the last places, one took such a place itself.
            (&[1, 2, 3, 4, 5], &[2, 3, 9], &[1, 2, 3, 9]),
            (&[1, 2, 3, 4, 5], &[3], &[1, 2, 4, 3]),
            (&[1, 2, 3, 4, 5], &[5], &[1, 2, 3, 5]),
            (&[1, 2, 3, 4, 5], &[], &[1, 2, 3, 4]),
            // Fewer matches than places: nothing is added to them.
            (&[1, 2, 3], &[8, 9], &[1, 2, 8]),
            (&[1, 2], &[8, 9], &[1, 2]),
            (&[], &[8], &[]),
        ] {
            assert_eq!(shown(matches, later), expected, "{matches:?} {later:?}");
        }
    }
}
