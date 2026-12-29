//! What was said later on the matter of a turn a recall shows.
//!
//! A talk that changes a matter seldom says so, and often shares no word with a
//! question about it. The recall has read it all the same, behind the turns it shows.
//! So an older turn names the later one that lies near to it, and the recall shows the
//! nearest of those as well.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use uuid::Uuid;

use super::super::recall::SaidLater;
use super::super::turn::StoredTurn;
use super::related::Asked;
use super::{Hit, OnlyPage, ToolError};
use crate::storage_ports::{TurnAmongLines, TurnsApart};
use crate::{MemoryId, NextTurn, OwnerId};

/// The most turns this adds to a recall.
const NAMED_TURNS: usize = crate::ledger!(Proxiima.Search.namedTurnsMax);

/// How near is near, in parts of the distance in the middle.
fn near() -> f64 {
    let percent: u8 = crate::ledger!(Proxiima.Search.saidLaterPercent);
    f64::from(percent) / 100.0
}

/// A turn that was read.
struct Read {
    turn: StoredTurn,
    /// Its talk among [`Talks`].
    talk: usize,
    shown: bool,
}

/// A turn that was said later, and how far it is from the one it is named for, in parts
/// of the distance in the middle: so that of two models neither counts as nearer.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Later {
    turn: Uuid,
    apart: f64,
}

/// Conversations, each with its owner.
type Talk = HashSet<(OwnerId, String)>;

/// The talks that turns belong to. A conversation that was forked goes on with what it
/// copied, so all that share a message are one talk.
pub(super) struct Talks(Vec<Talk>);

impl Talks {
    /// The talks of all these `turns`.
    pub(super) fn of<'a>(turns: impl Iterator<Item = &'a Hit>) -> Self {
        let turns: Vec<_> = turns.collect();
        Self::sharing(turns.iter().map(|hit| {
            let copies = turns.iter().filter(|other| hit.holds(other));
            copies.flat_map(|copy| copy.conversations()).collect()
        }))
    }

    /// Those of `messages`, each the conversations that hold it.
    fn sharing(messages: impl Iterator<Item = Talk>) -> Self {
        Self(messages.fold(Vec::new(), |talks, message| {
            let (same, mut talks): (Vec<_>, Vec<_>) = talks
                .into_iter()
                .partition(|talk: &Talk| !talk.is_disjoint(&message));
            talks.push(same.into_iter().flatten().chain(message).collect());
            talks
        }))
    }

    /// Which of them the turn `hit` is of, if it is a turn.
    pub(super) fn talk_of(&self, hit: &Hit) -> Option<usize> {
        let said_in = hit.conversations().next()?;
        self.0.iter().position(|talk| talk.contains(&said_in))
    }
}

/// For each turn of `page` what was said later on its matter, by the turn's id: the
/// nearest of the page and of `passed_over`, the other turns that were read. Adds the
/// nearest of those to `page`, one of each talk it does not show.
pub(super) async fn name_later(
    page: &mut OnlyPage,
    mut passed_over: Vec<Hit>,
    asked: Asked<'_>,
) -> Result<HashMap<Uuid, SaidLater>, ToolError> {
    let talks = Talks::of(page.hits.iter().chain(&passed_over));
    // Two reads can bring one turn, each with the lines around it at its own time.
    let mut once: HashSet<_> = page.hits.iter().map(|hit| hit.shown().memory).collect();
    passed_over.retain(|hit| once.insert(hit.shown().memory));
    let read_turn = |hit: &Hit, shown| {
        let (turn, talk) = (hit.shown_turn()?.clone(), talks.talk_of(hit)?);
        Some((turn.memory, Read { turn, talk, shown }))
    };
    let shown = page.hits.iter().filter_map(|hit| read_turn(hit, true));
    let others = passed_over.iter().filter_map(|hit| read_turn(hit, false));
    let read: HashMap<Uuid, Read> = shown.chain(others).collect();
    let among_lines = |read: &Read| TurnAmongLines {
        turn: MemoryId::new(read.turn.memory),
        around: read.turn.around.clone(),
    };
    let among_lines: Vec<_> = read.values().map(among_lines).collect();
    let apart = asked.reader.turns_apart(&among_lines, asked.vectors);
    let later = nearest_later(&read, &apart.await?);

    let of_shown = page.hits.iter().map(|hit| later.get(&hit.shown().memory));
    let mut named: Vec<&Later> = of_shown.flatten().collect();
    named.sort_by(|one, other| one.apart.total_cmp(&other.apart));
    let shown = read.values().filter(|read| read.shown);
    let mut talks: HashSet<_> = shown.map(|read| read.talk).collect();
    let places = page.hits.len() + NAMED_TURNS;
    for Later { turn, .. } in named {
        let place = passed_over
            .iter()
            .position(|hit| hit.shown().memory == *turn);
        if let (Some(place), Some(named)) = (place, read.get(turn))
            && page.hits.len() < places
            && talks.insert(named.talk)
        {
            page.hits.push(passed_over.swap_remove(place));
        }
    }
    let shown: HashSet<_> = page.hits.iter().map(|hit| hit.shown().memory).collect();
    let named = |turn: &Uuid| {
        let StoredTurn {
            memory, turn, text, ..
        } = &read.get(&later.get(turn)?.turn)?.turn;
        Some(SaidLater {
            handle: (!shown.contains(memory)).then(|| memory.to_string()),
            said_at: turn.said_at?,
            line: NextTurn::of(turn.speaker.clone(), text).line,
        })
    };
    let named = shown.iter().filter_map(|turn| Some((*turn, named(turn)?)));
    Ok(named.collect())
}

/// For each of the turns `read` the nearest one that was said after it in another talk,
/// where it has one that is near. `apart` holds a list for each space of vectors: how
/// far is far differs from model to model, and is taken from the turns shown.
fn nearest_later(read: &HashMap<Uuid, Read>, apart: &[Vec<TurnsApart>]) -> HashMap<Uuid, Later> {
    let shown = |turn: &Uuid| read.get(turn).is_some_and(|read| read.shown);
    let in_one_space = |apart: &Vec<TurnsApart>| {
        let ordered = |pair| Some((earlier_first(read, pair)?, pair.distance));
        let mut pairs: Vec<([Uuid; 2], f64)> = apart.iter().filter_map(ordered).collect();
        pairs.sort_by(|(_, one), (_, other)| one.total_cmp(other));
        let both_shown = pairs.iter().filter(|(turns, _)| turns.iter().all(shown));
        let distances: Vec<f64> = both_shown.map(|(_, distance)| *distance).collect();
        let middle = middle(&distances)?;
        let later = move |([turn, later], distance): ([Uuid; 2], f64)| {
            let apart = distance / middle;
            (turn, Later { turn: later, apart })
        };
        Some(pairs.into_iter().map(later))
    };
    // A turn has vectors in two spaces while a model takes the place of another.
    let named = apart.iter().filter_map(in_one_space).flatten();
    let mut named: Vec<_> = named.filter(|(_, later)| later.apart < near()).collect();
    named.sort_by(|(_, one), (_, other)| one.apart.total_cmp(&other.apart));
    let mut nearest = HashMap::new();
    for (turn, later) in named {
        nearest.entry(turn).or_insert(later);
    }
    nearest
}

/// The earlier turn of a pair and the later one, of two talks and said at two known
/// times.
fn earlier_first(read: &HashMap<Uuid, Read>, pair: &TurnsApart) -> Option<[Uuid; 2]> {
    let [one, other] = pair.turns.map(MemoryId::into_inner);
    let (first, second) = (read.get(&one)?, read.get(&other)?);
    if first.talk == second.talk || pair.distance.is_nan() {
        return None;
    }
    let [at, after] = [first, second].map(|read| read.turn.turn.said_at);
    match at?.cmp(&after?) {
        Ordering::Less => Some([one, other]),
        Ordering::Greater => Some([other, one]),
        Ordering::Equal => None,
    }
}

/// The median of the sorted `distances`.
fn middle(distances: &[f64]) -> Option<f64> {
    let last = distances.len().checked_sub(1)?;
    let half = distances.len() / 2;
    Some(f64::midpoint(distances[last / 2], distances[half]))
}

#[cfg(test)]
mod tests {
    use super::super::super::turn::Turn;
    use super::*;
    use crate::Speaker;

    /// Turn `n` was said on day `n` in a talk of its own, and 1 to 9 are shown. But 4 and
    /// 5 are of one, and nobody knows the day of 9.
    fn turn(n: u128) -> Read {
        let day = time::Duration::days(i64::try_from(n).expect("a day"));
        let talk = if n == 5 { 4 } else { n };
        Read {
            talk: usize::try_from(talk).expect("a talk"),
            shown: n < 10,
            turn: StoredTurn {
                memory: Uuid::from_u128(n),
                owner: OwnerId::new(Uuid::nil()),
                turn: Turn {
                    speaker: Speaker::User,
                    conversation_id: format!("codex/{talk}"),
                    tool: None,
                    said_at: (n != 9).then(|| time::OffsetDateTime::UNIX_EPOCH + day),
                },
                text: "yes".into(),
                around: Vec::new(),
            },
        }
    }

    type Apart = (u128, u128, f64);

    fn nearest(spaces: &[&[Apart]]) -> Vec<(u128, u128, f64)> {
        let read = (1..=12).map(|n| (Uuid::from_u128(n), turn(n))).collect();
        let apart = |&(one, two, distance): &Apart| TurnsApart {
            turns: [one, two].map(|n| MemoryId::new(Uuid::from_u128(n))),
            distance,
        };
        let spaces = spaces.iter().map(|one| one.iter().map(apart).collect());
        let mut later: Vec<_> = nearest_later(&read, &spaces.collect::<Vec<_>>())
            .into_iter()
            .map(|(turn, later)| (turn.as_u128(), later.turn.as_u128(), later.apart))
            .collect();
        later.sort_unstable_by_key(|&(turn, ..)| turn);
        later
    }

    fn later(spaces: &[&[Apart]]) -> Vec<(u128, u128)> {
        let nearest = nearest(spaces).into_iter();
        nearest.map(|(turn, later, _)| (turn, later)).collect()
    }

    #[test]
    fn conversations_that_share_a_message_are_one_talk() {
        let owner = |n| OwnerId::new(Uuid::from_u128(n));
        let said_in = |names: &str| names.chars().map(|name| (owner(1), name.into())).collect();
        let messages = ["a", "b", "ab", "c", "cd", "e"].map(said_in);
        let other_owner = Talk::from([(owner(2), "a".into())]);
        let talks = Talks::sharing(messages.into_iter().chain([other_owner]));
        let mut sizes: Vec<_> = talks.0.iter().map(HashSet::len).collect();
        sizes.sort_unstable();
        assert_eq!(sizes, [1, 1, 2, 2]);
    }

    #[test]
    fn an_older_turn_names_the_nearest_later_one() {
        let far = [(1, 7, 0.8), (2, 7, 0.8), (3, 7, 0.8), (4, 7, 0.8)];
        let with = |near: &[Apart]| later(&[&[near, &far].concat()]);
        assert_eq!(with(&[]), []);
        // In either order, and of two the nearer one.
        assert_eq!(with(&[(3, 1, 0.3), (1, 2, 0.4)]), [(1, 3)]);
        assert_eq!(with(&[(1, 2, 0.7)]), [], "not clearly nearer");
        assert_eq!(with(&[(4, 5, 0.1)]), [], "of one conversation");
        assert_eq!(with(&[(1, 9, 0.1)]), [], "said on no known day");
        assert_eq!(with(&[(1, 2, f64::NAN)]), []);
        // Two alone have no others to be nearer than.
        assert_eq!(later(&[&[(1, 2, 0.1)]]), []);
        assert_eq!(later(&[]), []);
        // One that is not shown is named, and names the next one.
        let chain = [(1, 10, 0.3), (1, 3, 0.4), (10, 11, 0.3)];
        assert_eq!(with(&chain), [(1, 10), (10, 11)]);
        let hidden = [(10, 11, 0.1), (10, 12, 0.1), (11, 12, 0.1), (1, 12, 0.5)];
        let named = with(&hidden).contains(&(1, 12));
        assert!(named, "the middle is of the turns shown");
    }

    #[test]
    fn near_is_measured_against_the_middle_of_one_space() {
        // Of four the middle is between the second and the third, 0.9: near is 0.675.
        let four = |near| [(1, 2, near), (3, 7, 0.8), (1, 7, 1.0), (2, 7, 1.0)];
        assert_eq!(later(&[&four(0.67)]), [(1, 2)]);
        assert_eq!(later(&[&four(0.68)]), []);
        // Another model's turns lie farther apart, which makes no pair here a near one.
        let far = [(3, 4, 1.0), (3, 7, 1.0), (4, 7, 1.0)];
        assert_eq!(later(&[&[(1, 2, 0.4)], &far]), []);
        // So 0.25 of a model whose turns lie far apart is nearer than 0.125 of another.
        let close = [(1, 2, 0.125), (1, 8, 0.25), (2, 8, 0.25)];
        let far = [(3, 4, 0.25), (3, 7, 1.0), (4, 7, 1.0)];
        assert_eq!(nearest(&[&close, &far]), [(1, 2, 0.5), (3, 4, 0.25)]);
        // And of two models that both hold a turn the nearer later one is named.
        let far = [(1, 4, 0.25), (3, 7, 1.0), (4, 7, 1.0)];
        assert_eq!(nearest(&[&close, &far]), [(1, 4, 0.25)]);
        assert_eq!(nearest(&[&far, &close]), [(1, 4, 0.25)]);
    }
}
