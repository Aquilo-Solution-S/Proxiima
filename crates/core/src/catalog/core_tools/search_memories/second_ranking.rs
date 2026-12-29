//! The lists of a recall, ordered by the host's second ranking too.

use std::collections::HashMap;

use uuid::Uuid;

use crate::embedding::{AskedVector, NearestPassage, PASSAGE_CHARS};
use crate::engine::row_reader::{RowReader, goal_versions};
use crate::storage::{MemoryGraphIdentity, MemoryGraphPayloadRow};
use crate::storage_ports::other_stores::STORE_RRF_K;
use crate::{EmbeddableEntityRef, GoalId, MemoryId, MemoryKind, OwnerId, SchemaId};

use super::{Hit, OnlyPage, SearchMemoryOutput, ToolCtx, ToolError, truncate_body};

/// What a wording of a question reads of each list, at least, for a second
/// ranking to choose from.
const READ: u32 = crate::ledger!(Proxiima.Search.rerankedRead);

/// How many of a list's first entries are ranked again: as many as its wordings
/// read in one space of vectors. What lies behind them, read in further ones,
/// stays there, so a request has a bound.
const RANKED: usize = {
    let wordings: usize = crate::ledger!(Proxiima.Search.recallWordings);
    wordings * READ as usize
};

/// How many entries a list is read with that needs `limit` of them.
pub(super) fn read(ctx: &ToolCtx, limit: u32) -> u32 {
    if ctx.engine().has_reranker() {
        limit.max(READ)
    } else {
        limit
    }
}

/// Orders the first entries of each of `lists` by the second ranking too, which is
/// asked once for all of them. They keep their order where the host has none or it
/// fails.
pub(super) async fn rank_again<'a>(
    ctx: &ToolCtx,
    reader: &RowReader<'_>,
    question: &str,
    asked: &[AskedVector],
    lists: impl Iterator<Item = &'a mut OnlyPage>,
) -> Result<(), ToolError> {
    if !ctx.engine().has_reranker() {
        return Ok(());
    }
    let mut firsts: Vec<(Vec<Hit>, &mut OnlyPage)> = lists
        .map(|list| {
            let ranked = list.hits.len().min(RANKED);
            (list.hits.drain(..ranked).collect(), list)
        })
        .collect();
    let found = || firsts.iter().flat_map(|(first, _)| first).map(Hit::shown);
    let versions: Vec<_> = found().map(version).collect();
    let passages = reader.nearest_passages(&versions, asked).await?;
    // The texts leave this server, so what can go is read for them once more. What
    // is gone is left out here as the reads after the ranking leave it out.
    let read = ReadAgain::of(reader, found()).await?;
    let mut texts = Vec::new();
    for (first, _) in &mut firsts {
        first.retain_mut(|hit| {
            let stays = read.brings_up_to_date(hit);
            let hit = hit.shown();
            texts.extend(stays.then(|| text_of(hit, passages.get(&hit.memory))));
            stays
        });
    }
    let scores = ctx.engine().rerank(question, &texts).await;
    let mut scores = scores.map(Vec::into_iter);
    for (mut first, list) in firsts {
        if let Some(scores) = &mut scores {
            let scores = scores.take(first.len()).collect();
            first = by_both_orders(first, scores);
        }
        list.hits.splice(..0, first);
    }
    Ok(())
}

/// What the caller still reads of the versions a search found. Their words never
/// change, but the lines around a turn can go.
struct ReadAgain {
    memories: HashMap<Uuid, MemoryGraphPayloadRow>,
    /// By title, which a search does not tell.
    goals: HashMap<Uuid, String>,
}

impl ReadAgain {
    async fn of(
        reader: &RowReader<'_>,
        found: impl Iterator<Item = &SearchMemoryOutput>,
    ) -> Result<Self, ToolError> {
        let (mut memories, mut goals) = (Vec::new(), Vec::new());
        for hit in found {
            match MemoryKind::of(hit.kind) {
                Some(_) => memories.push(MemoryGraphIdentity {
                    memory_id: MemoryId::new(hit.memory),
                    owner: OwnerId::new(hit.owner),
                    kind: hit.kind,
                    schema_id: SchemaId::new(hit.schema_id.clone()),
                }),
                None => goals.push(GoalId::new(hit.memory)),
            }
        }
        // Without a version named, a query lists every Goal.
        let goals = if goals.is_empty() {
            Vec::new()
        } else {
            reader.goals(&goal_versions(goals)).await?.goals
        };
        let memories = reader.found_again(&memories).await?.into_iter();
        Ok(Self {
            memories: memories
                .map(|row| (row.memory_id.into_inner(), row))
                .collect(),
            goals: goals
                .into_iter()
                .map(|goal| (goal.id.into_inner(), goal.title))
                .collect(),
        })
    }

    /// Whether `hit` is still there, which then says what was read last.
    fn brings_up_to_date(&self, found: &mut Hit) -> bool {
        let hit = found.shown_mut();
        if let Some(row) = self.memories.get(&hit.memory) {
            hit.next_turn.clone_from(&row.next_turn);
            hit.person_reply.clone_from(&row.person_reply);
            hit.replies_to.clone_from(&row.replies_to);
            if let Some(turn) = found.shown_turn_mut() {
                turn.around.clone_from(&row.turns_around);
            }
            true
        } else if let Some(title) = self.goals.get(&hit.memory) {
            hit.title = Some(title.clone());
            true
        } else {
            false
        }
    }
}

/// `found` in the order the search and the second ranking give it together: by
/// reciprocal ranks, those by `scores` counted `rerankWeight` times.
fn by_both_orders<T>(found: Vec<T>, scores: Vec<f64>) -> Vec<T> {
    let weight: f64 = f64::from({
        let weight: u8 = crate::ledger!(Proxiima.Search.rerankWeight);
        weight
    });
    // Of equal scores the search's better one stays first.
    let mut ranked: Vec<_> = (1_u32..).zip(found).zip(scores).collect();
    ranked.sort_by(|(_, one), (_, two)| two.total_cmp(one));
    let part = |rank: u32| 1.0 / (f64::from(STORE_RRF_K) + f64::from(rank));
    let ranked = (1_u32..).zip(ranked);
    let mut both: Vec<_> = ranked
        .map(|(second, ((first, entry), _))| (weight * part(second) + part(first), entry))
        .collect();
    both.sort_by(|(one, _), (two, _)| two.total_cmp(one));
    both.into_iter().map(|(_, entry)| entry).collect()
}

/// The version a hit shows, as it is embedded.
fn version(hit: &SearchMemoryOutput) -> (OwnerId, EmbeddableEntityRef) {
    let entity = match MemoryKind::of(hit.kind) {
        Some(kind) => EmbeddableEntityRef::Memory {
            kind,
            memory_id: MemoryId::new(hit.memory),
        },
        None => EmbeddableEntityRef::Goal(GoalId::new(hit.memory)),
    };
    (OwnerId::new(hit.owner), entity)
}

/// What the second ranking reads of a hit: its title, the passage nearest to the
/// question or the start where none is known, and of a turn also the lines a
/// recall shows around it, in the order said.
fn text_of(hit: &SearchMemoryOutput, passage: Option<&NearestPassage>) -> String {
    let words = match passage {
        Some(passage) => passage.words().to_owned(),
        None => truncate_body(hit.body.as_deref().unwrap_or(&hit.snippet), PASSAGE_CHARS).0,
    };
    let title = hit.title.as_deref();
    [
        hit.replies_to.as_deref(),
        title.filter(|title| !words.starts_with(title)),
        Some(&words),
        hit.next_turn.as_ref().map(|next| next.line.as_str()),
        hit.person_reply.as_deref(),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("\n")
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::super::tests::{note_payload, ranked_note_hit};
    use super::{ReadAgain, by_both_orders, text_of};

    /// The search read all of it before: a hit says what was there when it was read
    /// once more, in the text for the second ranking and in what the recall shows.
    #[test]
    fn a_hit_says_what_was_read_last() {
        let mut found = note_payload("Winter hut key");
        found.replies_to = Some("behind the stove then".into());
        let read = |rows: Vec<_>| {
            let rows = rows.into_iter();
            let read = ReadAgain {
                memories: rows
                    .map(|row: crate::MemoryGraphPayloadRow| (row.memory_id.into_inner(), row))
                    .collect(),
                goals: HashMap::new(),
            };
            let mut hit = ranked_note_hit(&found, "a key").into_hit();
            hit.shown_mut().replies_to.clone_from(&found.replies_to);
            let stays = read.brings_up_to_date(&mut hit);
            stays.then(|| (text_of(hit.shown(), None), hit.shown().replies_to.clone()))
        };
        let line = found.replies_to.clone();
        let whole = "behind the stove then\nWinter hut key\na key";
        assert_eq!(read(vec![found.clone()]), Some((whole.into(), line)));
        let mut alone = found.clone();
        alone.replies_to = None;
        let rest = Some(("Winter hut key\na key".into(), None));
        assert_eq!(read(vec![alone]), rest);
        assert_eq!(read(vec![note_payload("Summer hut key")]), None);
    }

    #[test]
    fn the_second_ranking_counts_more_than_the_search() {
        let ordered = |scores: &[f64]| {
            let found: Vec<_> = ('a'..).take(scores.len()).collect();
            by_both_orders(found, scores.to_vec())
                .into_iter()
                .collect::<String>()
        };
        assert_eq!(ordered(&[]), "");
        assert_eq!(ordered(&[0.0; 4]), "abcd");
        assert_eq!(ordered(&[0.5, -1.0, 9.0]), "cab");
        // Of 30 the last two answer best, then the first one: they come among the
        // first places, and the search's own first ones keep theirs.
        let mut scores = [0.0_f64; 30];
        (scores[29], scores[28], scores[0]) = (3.0, 2.0, 1.0);
        let order: Vec<_> = by_both_orders((1..=30).collect(), scores.to_vec());
        assert_eq!(order[..6], [1, 2, 3, 30, 4, 29]);
    }
}
