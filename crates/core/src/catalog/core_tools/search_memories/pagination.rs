//! Keep the storage positions until the answer has a size. A different store
//! can take places on page one, and merging copies can change the displayed
//! UUID. Neither changes the local rows that the cursor must pass.

use super::{
    Hit, ListPosition, MemoryId, PageCursor, RankedCursor, RankedList, RankedListCursor,
    RankedMemoryOutput, ResumePoint, RoutedCursor, SearchCursor, SearchOrder, SearchTimeBasis,
    encode_cursor, sort_ranked_outputs,
};
use crate::OwnerId;
use crate::verbs::query::MAX_RELEVANCE_SEARCH_DEPTH;
use time::OffsetDateTime;
use uuid::Uuid;

pub(super) struct Window {
    pub hits: Vec<Hit>,
    pub more: bool,
    pub positions: Positions,
}

/// One entry per local row, before another store changes its displayed score.
pub(super) enum Positions {
    Keyset {
        keys: Vec<SearchCursor>,
        frontier: Option<SearchCursor>,
    },
    Ranked {
        initial: Vec<(OwnerId, ListPosition)>,
        keys: Vec<(usize, SearchCursor)>,
    },
}

/// How many local rows can be emitted before the next relevance
/// position would exceed the engine's limit. Zero leaves only a final page.
#[derive(Debug)]
pub(super) struct DepthLimit(pub usize);

impl Positions {
    /// `Proxiima.Search.relevanceDepthMax` bounds a cursor, not the rows
    /// of the last page. For ranked merges it applies to each list's key.
    pub(super) fn depth_limit(&self) -> Option<DepthLimit> {
        let beyond = |key: &SearchCursor| matches!(key, SearchCursor::Relevance { seen, .. } if *seen > MAX_RELEVANCE_SEARCH_DEPTH);
        match self {
            Self::Keyset { keys, .. } => keys.iter().position(beyond),
            Self::Ranked { keys, .. } => keys.iter().position(|(_, key)| beyond(key)),
        }
        .map(DepthLimit)
    }

    /// A page of remote hits alone continues at this store's first hit.
    /// No later page asks the other stores again (`Proxiima.Query.asksRemoteStores`).
    fn resume(&self, emitted: usize, more: bool) -> Option<ResumePoint> {
        match self {
            Self::Keyset { keys, frontier } => {
                if emitted == keys.len() {
                    if let Some(key) = frontier {
                        return Some(ResumePoint::Keyset(*key));
                    }
                    if !more || keys.is_empty() {
                        return None;
                    }
                }
                Some(
                    keys[..emitted]
                        .last()
                        .copied()
                        .map_or(ResumePoint::LocalStart, ResumePoint::Keyset),
                )
            }
            Self::Ranked { initial, keys } => {
                if emitted == keys.len() && (!more || keys.is_empty()) {
                    return None;
                }
                if emitted == 0 {
                    return Some(ResumePoint::LocalStart);
                }
                let mut positions = initial.clone();
                for &(index, after) in &keys[..emitted] {
                    positions[index].1 = ListPosition {
                        consumed: after.seen(),
                        after: Some(after),
                    };
                }
                let lists = positions
                    .into_iter()
                    .filter_map(|(owner, position)| {
                        position.after.map(|after| RankedListCursor {
                            owner: owner.to_string(),
                            after,
                            consumed: position.consumed,
                        })
                    })
                    .collect();
                Some(ResumePoint::Ranked(RankedCursor { lists }))
            }
        }
    }

    pub(super) fn token(
        &self,
        emitted: usize,
        more: bool,
        fingerprint: &str,
        plan: Option<Uuid>,
    ) -> Result<Option<String>, DepthLimit> {
        let Some(resume) = self.resume(emitted, more) else {
            return Ok(None);
        };
        if let Some(limit) = self.depth_limit()
            && emitted > limit.0
        {
            return Err(limit);
        }
        let cursor = match plan {
            Some(plan) => PageCursor::Routed(RoutedCursor { resume, plan }),
            None => PageCursor::Plain(resume),
        };
        Ok(Some(encode_cursor(&cursor, fingerprint)))
    }
}

/// Keep each storage score bit-for-bit, and the same clock used to rank the row.
pub(super) fn keyset(
    mut rows: Vec<RankedMemoryOutput>,
    order: SearchOrder,
    time_basis: SearchTimeBasis,
    limit: usize,
    more: bool,
    frontier: Option<(OffsetDateTime, MemoryId)>,
    after: Option<SearchCursor>,
) -> Window {
    sort_ranked_outputs(&mut rows, order);
    let frontier = frontier.filter(|_| order == SearchOrder::Recency);
    if let Some((at, id)) = frontier {
        rows.retain(|row| (row.recency_at, row.output.memory) >= (at, id.into_inner()));
    }
    let more = more || rows.len() > limit || frontier.is_some();
    rows.truncate(limit);
    let mut seen = after.map_or(0, |cursor| cursor.seen());
    let mut keys = Vec::with_capacity(rows.len());
    let hits = rows
        .into_iter()
        .map(|row| {
            seen = seen.saturating_add(1);
            let memory_id = MemoryId::new(row.output.memory);
            keys.push(match order {
                SearchOrder::Relevance => SearchCursor::Relevance {
                    time_basis,
                    score_bits: row.output.score.to_bits(),
                    memory_id,
                    seen,
                },
                SearchOrder::Recency => SearchCursor::Recency {
                    time_basis,
                    recency_at: row.recency_at,
                    memory_id,
                    seen,
                },
            });
            row.into_hit()
        })
        .collect();
    // A full window might have more rows before the scan frontier in another
    // statement. Only an exhausted, fully emitted prefix may pass the frontier.
    let frontier = frontier
        .filter(|_| keys.len() < limit)
        .map(|(recency_at, memory_id)| SearchCursor::Recency {
            time_basis,
            recency_at,
            memory_id,
            seen,
        });
    Window {
        hits,
        more,
        positions: Positions::Keyset { keys, frontier },
    }
}

/// Interleave incomparable scores by per-list rank, breaking ties by newest
/// UUID. Every prefix consumes a prefix of each contributing statement.
pub(super) fn ranked(
    lists: Vec<RankedList>,
    time_basis: SearchTimeBasis,
    limit: usize,
    more: bool,
) -> Window {
    let mut ranked = Vec::new();
    let mut initial = Vec::with_capacity(lists.len());
    for (index, list) in lists.into_iter().enumerate() {
        let mut rank = list.position.consumed;
        for row in list.rows {
            rank = rank.saturating_add(1);
            ranked.push((rank, index, row));
        }
        initial.push((list.owner, list.position));
    }
    ranked.sort_by(|(a_rank, _, a), (b_rank, _, b)| {
        a_rank
            .cmp(b_rank)
            .then_with(|| b.output.memory.cmp(&a.output.memory))
    });
    let more = more || ranked.len() > limit;
    ranked.truncate(limit);
    let mut keys = Vec::with_capacity(ranked.len());
    let hits = ranked
        .into_iter()
        .map(|(seen, index, row)| {
            keys.push((
                index,
                SearchCursor::Relevance {
                    time_basis,
                    score_bits: row.output.score.to_bits(),
                    memory_id: MemoryId::new(row.output.memory),
                    seen,
                },
            ));
            row.into_hit()
        })
        .collect();
    Window {
        hits,
        more,
        positions: Positions::Ranked { initial, keys },
    }
}
