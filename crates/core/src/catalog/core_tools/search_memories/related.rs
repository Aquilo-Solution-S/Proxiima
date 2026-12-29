//! What belongs to the matter a recall found and does not match its question.
//!
//! A question names a matter as the person sees it, and finds the talk or the
//! note that opened it. A later one that changed the matter often names only what
//! the first one settled, "he can't come tuesday after all", and is near that one,
//! not near the question. And who that one names, another note says more about. So
//! the found one's own words ask once more.

use std::collections::{HashMap, HashSet};

use uuid::Uuid;

use super::super::recall::SaidLater;
use super::said_later::{Talks, name_later};
use crate::embedding::AskedVector;
use crate::engine::row_reader::RowReader;
use crate::spiice::spiice0::BAND_SUBSTRING;
use crate::verbs::query::SearchMode;

use super::conversations::{every_row, only_page};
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
/// How many of the first matches a recall looks for newer memories of, of those
/// that keep their place.
const LATER_OF: usize = crate::ledger!(Proxiima.Search.laterMemoriesOf);
/// The most memories that get a place for a name they share with the best one.
const SAME_NAMES: u32 = crate::ledger!(Proxiima.Search.sameNamesMax);
/// What is read for each of the two, best first, whenever it was noted.
const RELATED_READ: u32 = crate::ledger!(Proxiima.Search.relatedRead);
/// What is read for the later turns, nearest first, whenever it was said.
const LATER_TURNS_READ: u32 = crate::ledger!(Proxiima.Search.laterTurnsRead);

/// The question a recall asked, and where.
#[derive(Clone, Copy)]
pub(super) struct Asked<'a> {
    pub(super) query: &'a str,
    pub(super) spaces: &'a [ResolvedMemorySpace],
    /// Whether a space could not be asked by vectors just now. It is not sent a
    /// memory's words either.
    pub(super) degraded: bool,
    pub(super) reader: &'a RowReader<'a>,
    /// The question as it was asked by meaning.
    pub(super) vectors: &'a [AskedVector],
}

/// What the question found in one of a recall's two lists, best first, with a row
/// for each stored copy of a message.
pub(super) struct FirstRead<'a> {
    shared: StatementShared<'a>,
    pub(super) rows: OnlyPage,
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
        let (rows, degraded) = every_row(&shared, statements, results).await?;
        let read = Self {
            shared,
            rows,
            shown,
        };
        Ok((read, degraded))
    }

    /// Both lists in turn; what is read next is read as for this one.
    pub(super) fn in_turn_with(mut self, other: Self) -> Self {
        self.rows = self.rows.in_turn_with(other.rows);
        self
    }
}

/// The turns a recall shows, and what was said later on the matter of one, by its id.
pub(super) struct RecalledTurns {
    pub(super) page: OnlyPage,
    pub(super) said_later: HashMap<Uuid, SaidLater>,
}

/// The places of a recall's memories that others than its matches may take: the
/// last ones, and never more than half.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct RelatedPlaces {
    /// For memories newer than one of the first matches and near to it.
    later: u32,
    /// For memories that share a name with the best one.
    same_names: u32,
}

impl RelatedPlaces {
    pub(super) fn of(limit: u32) -> Self {
        let later = LATER_MEMORIES.min(limit / 2);
        let same_names = SAME_NAMES.min(limit / 2 - later);
        Self { later, same_names }
    }

    fn count(self) -> usize {
        (self.later + self.same_names) as usize
    }
}

/// Both lists as the recall shows them, each with what belongs to the matter of
/// its best entry, and whether something is missing for want of vectors.
pub(super) async fn with_related(
    asked: Asked<'_>,
    memories: FirstRead<'_>,
    places: RelatedPlaces,
    turns: Option<FirstRead<'_>>,
) -> Result<(OnlyPage, Option<RecalledTurns>, bool), ToolError> {
    let later_turns = async {
        let turns = turns?;
        let page = turns.rows.each_message_once(&turns.shared);
        Some(choose_with_later(&turns.shared, asked, page, turns.shown).await)
    };
    let (memories, turns) =
        futures::future::join(cut_with_related(asked, memories, places), later_turns).await;
    let ((memories, no_memories), (turns, no_turns)) = (memories?, turns.transpose()?.unzip());
    Ok((memories, turns, no_memories || no_turns == Some(true)))
}

/// The memories a recall shows, the last `places` of them given to those that
/// belong to the first of them. Without the newer ones where they cannot be had, and
/// says so (the second value).
async fn cut_with_related(
    asked: Asked<'_>,
    memories: FirstRead<'_>,
    places: RelatedPlaces,
) -> Result<(OnlyPage, bool), ToolError> {
    let FirstRead {
        shared,
        rows: mut page,
        shown,
    } = memories;
    let Some(best) = page.hits.first().map(Hit::shown) else {
        return Ok((page, asked.degraded));
    };
    let later = async {
        if asked.degraded || places.later == 0 {
            return (Vec::new(), asked.degraded);
        }
        let standing = shown as usize - places.count();
        let first = page.hits.iter().take(LATER_OF.min(standing));
        let newer = first.map(|found| newer_than(found.shown(), asked, &shared));
        match futures::future::try_join_all(newer).await {
            Ok(near) => {
                let mut near: Vec<_> = near.into_iter().flatten().collect();
                let similarity = |hit: &Hit| hit.shown().similarity_score;
                near.sort_by(|a, b| similarity(b).total_cmp(&similarity(a)));
                (near, false)
            }
            Err(err) => {
                tracing::warn!(error = %err, "recall without its later memories");
                (Vec::new(), true)
            }
        }
    };
    let same_names = async {
        let words = names_beside(asked.query, &best.snippet);
        if places.same_names == 0 || words.is_empty() {
            return Ok(Vec::new());
        }
        let spaces = asked.spaces.to_vec();
        let asks = SecondQuestion {
            words,
            by: SearchMemoriesMode::Lexical,
            // More than a piece of a longer word scores: "ann" is no "planning". A
            // spiice with a substring band of its own above core's still finds those.
            min_score: Some(BAND_SUBSTRING.ceiling.next_up()),
            limit: RELATED_READ,
        };
        read_for(asks, &shared, spaces).await
    };
    let ((later, degraded), same_names) = futures::future::join(later, same_names).await;
    let others = [
        (later, places.later as usize),
        (same_names?, places.same_names as usize),
    ];
    // By series: a memory superseded between two reads would stand twice.
    page.hits = give_last_places(page.hits, shown as usize, others, |hit| hit.shown().series);
    Ok((page, degraded))
}

/// The memories newer than `found` and near to it and the question, the nearest
/// first.
async fn newer_than(
    found: &SearchMemoryOutput,
    asked: Asked<'_>,
    shared: &StatementShared<'_>,
) -> Result<Vec<Hit>, ToolError> {
    let words = format!("{}\n{}", asked.query, found.snippet);
    let mut near = near_to(found, words, RELATED_READ, shared, asked.spaces).await?;
    near.retain(|hit| noted_at(hit.shown()) > noted_at(found));
    Ok(near)
}

/// The names in `text` that `query` does not hold, for a search by words: words
/// with a capital letter or a digit. All of its words would find little more, and
/// a common one among them makes the search read most of what is stored. Without
/// the signs around a word, and without `or`, which such a search reads as
/// commands.
fn names_beside(query: &str, text: &str) -> String {
    let bare = |word: &'_ str| {
        word.trim_matches(|sign: char| !sign.is_alphanumeric())
            .to_lowercase()
    };
    let asked: HashSet<_> = query.split_whitespace().map(bare).collect();
    text.split_whitespace()
        .filter(|word| word.contains(|sign: char| sign.is_uppercase() || sign.is_ascii_digit()))
        .map(bare)
        .filter(|word| word != "or" && !asked.contains(word))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The first of `matches`, all but the last places of `limit`, then of each of the
/// `others` as many as it has places. An entry stands once. A place that none of
/// the others takes is a match's.
fn give_last_places<T, const N: usize>(
    mut matches: Vec<T>,
    limit: usize,
    others: [(Vec<T>, usize); N],
    id: impl Fn(&T) -> uuid::Uuid,
) -> Vec<T> {
    let places: usize = others.iter().map(|(_, places)| places).sum();
    let kept = matches.iter().take(limit - places);
    let mut standing: HashSet<_> = kept.map(&id).collect();
    let mut given = Vec::new();
    for (entries, places) in others {
        let new = entries
            .into_iter()
            .filter(|entry| standing.insert(id(entry)));
        given.extend(new.take(places));
    }
    let moved: HashSet<_> = given.iter().map(&id).collect();
    matches.retain(|entry| !moved.contains(&id(entry)));
    matches.truncate(limit - given.len());
    matches.extend(given);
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
) -> Result<(RecalledTurns, bool), ToolError> {
    let (matched, unread) = (page.memories(), page.has_more);
    let mut degraded = asked.degraded;
    let mut passed_over = page.choose(shown);
    let best = page.hits.first().map(Hit::shown);
    if let Some((best, said_at)) = best.and_then(|best| Some((best, said_at(best)?)))
        && !degraded
    {
        let words = words_of_talk(asked.query, best);
        let near = near_to(best, words, LATER_TURNS_READ, turns, asked.spaces).await;
        match near.and_then(whole_turns) {
            Ok(near) => add_later(&mut page, &mut passed_over, said_at, near),
            Err(err) => {
                tracing::warn!(error = %err, "recall without its later turns");
                degraded = true;
            }
        }
    }
    let said_later = name_later(&mut page, passed_over, asked).await?;
    page.has_more = unread || !matched.is_subset(&page.memories());
    Ok((RecalledTurns { page, said_later }, degraded))
}

/// Adds the first of `near` that were said after `said_at`: messages that `page`
/// does not hold, one of each talk it does not show. The others go to those
/// `passed_over`.
fn add_later(
    page: &mut OnlyPage,
    passed_over: &mut Vec<Hit>,
    said_at: time::OffsetDateTime,
    near: Vec<Hit>,
) {
    // A message passed over, or held, can name a copy, and with it a talk, that
    // `page` does not.
    let talks = Talks::of(page.hits.iter().chain(&*passed_over).chain(&near));
    let mut shown: HashSet<_> = page.hits.iter().map(|hit| talks.talk_of(hit)).collect();
    let mut places = LATER_TURNS;
    for hit in near {
        if places > 0
            && self::said_at(hit.shown()) > Some(said_at)
            && shown.insert(talks.talk_of(&hit))
        {
            places -= 1;
            page.hits.push(hit);
        } else {
            passed_over.push(hit);
        }
    }
}

/// What `shared` reads nearest to `words`, words of the memory `best` among them.
///
/// Only the space the memory was read in is asked, so its words reach no other
/// space's provider.
async fn near_to(
    best: &SearchMemoryOutput,
    words: String,
    limit: u32,
    shared: &StatementShared<'_>,
    spaces: &[ResolvedMemorySpace],
) -> Result<Vec<Hit>, ToolError> {
    let space = spaces
        .iter()
        .find(|space| space.owner.into_inner() == best.owner)
        .cloned()
        .ok_or_else(|| ToolError::Other("a memory of a space that was not asked".into()))?;
    let asks = SecondQuestion {
        words,
        by: SearchMemoriesMode::Semantic,
        min_score: None,
        limit,
    };
    read_for(asks, shared, vec![space]).await
}

/// What a recall asks for the memories that belong to its best one.
struct SecondQuestion {
    words: String,
    by: SearchMemoriesMode,
    min_score: Option<f32>,
    limit: u32,
}

/// What `shared` reads for a second question, best first, of any time. The time is
/// no condition of the read: a window of it costs more than the read itself, and
/// where nothing later is among the nearest there is none to show.
///
/// The routes of the spaces are looked up again just before: a model move may
/// have retired the one that the question went through.
async fn read_for(
    SecondQuestion {
        words,
        by,
        min_score,
        limit,
    }: SecondQuestion,
    shared: &StatementShared<'_>,
    spaces: Vec<ResolvedMemorySpace>,
) -> Result<Vec<Hit>, ToolError> {
    let mode = SearchMode::from(by);
    let routed = resolve_owner_routes(shared.ctx, mode, Some(&words), spaces, false, false).await?;
    let revisions = route_revisions(&routed.plans);
    let asked = statements(embed_owner_routes(mode, Some(&words), routed).await?);

    let args = SearchMemoriesArgs {
        mode: Some(by),
        min_score,
        limit,
        ..shared.args.clone()
    };
    let prepared = PreparedSearch {
        query: Some(words),
        limit,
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
    fn a_name_the_question_holds_is_not_asked_for() {
        let beside = |text| names_beside("Who books the van?", text);
        assert_eq!(
            beside("The van (blue or red) is booked through \"Oskar\"."),
            "oskar"
        );
        assert_eq!(beside("-5 Co-op, – OR the VAN!"), "5 co-op");
        assert_eq!(beside("the van costs ½"), "");
    }

    #[test]
    fn newer_memories_take_places_before_names_do() {
        let places = |limit| {
            let RelatedPlaces { later, same_names } = RelatedPlaces::of(limit);
            (later, same_names)
        };
        let of = [1, 2, 4, 5, 6, 8, 16].map(places);
        assert_eq!(of, [(0, 0), (1, 0), (2, 0), (2, 0), (2, 1), (2, 2), (2, 2)]);
    }

    #[test]
    fn related_entries_take_the_last_places() {
        // The best of these matches is 1. Six places: two for later ones, one for
        // one with the same name.
        let shown = |matches: &[u128], later: &[u128], same_names: &[u128]| {
            let others = [(later.to_vec(), 2), (same_names.to_vec(), 1)];
            give_last_places(matches.to_vec(), 6, others, |id| uuid::Uuid::from_u128(*id))
        };
        for (matches, later, same_names, expected) in [
            (
                &[1, 2, 3, 4, 5, 6][..],
                &[8, 9, 7][..],
                &[1, 7, 6][..],
                &[1, 2, 3, 8, 9, 7][..],
            ),
            // One entry takes one place, whichever lists it stands in.
            (
                &[1, 2, 3, 4, 5, 6],
                &[2, 8, 9],
                &[9, 8, 7],
                &[1, 2, 3, 8, 9, 7],
            ),
            (&[1, 2, 3, 4, 5, 6], &[5], &[5, 4], &[1, 2, 3, 6, 5, 4]),
            // A place that none takes is a match's.
            (&[1, 2, 3, 4, 5, 6], &[], &[8, 9], &[1, 2, 3, 4, 5, 8]),
            (&[1, 2, 3, 4, 5, 6], &[8], &[1, 2], &[1, 2, 3, 4, 5, 8]),
            // Fewer matches than places: the answer grows, up to six.
            (&[1, 2], &[8, 9], &[7], &[1, 2, 8, 9, 7]),
            (&[1, 2, 3, 4], &[8, 9], &[7], &[1, 2, 3, 8, 9, 7]),
            (&[1, 2], &[2, 8], &[1], &[1, 2, 8]),
        ] {
            let shown = shown(matches, later, same_names);
            assert_eq!(shown, expected, "{matches:?} {later:?} {same_names:?}");
        }
    }
}
