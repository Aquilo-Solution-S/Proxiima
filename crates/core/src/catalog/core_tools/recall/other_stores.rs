//! What the recalls of other stores add to one here.

use super::{
    Earlier, NAMED_GOALS, RecallConversations, RecallOutput, RecallReason, RecallSketch,
    RecallTurn, SaidLater, cut_said, newest_first, start, start_of, truncate_sketch,
};
use crate::NextTurn;
use crate::embedding::PASSAGE_CHARS;
use crate::storage_ports::other_stores::{OtherStoresError, RemoteRecall, rrf_merge};
use crate::verbs::query::EntityKind;

/// What another store found for the question, read where it enters: only what it
/// holds itself, no more than it was asked for, and cut as the sketches here.
#[derive(Debug)]
pub(crate) struct StoreRecall {
    matches: Matches,
    conversations: Option<RecallConversations>,
    degraded_to_lexical: bool,
}

/// The sketches that match the question, each list best first.
#[derive(Debug, Default)]
struct Matches {
    memories: Vec<RecallSketch>,
    goals: Vec<RecallSketch>,
}

impl StoreRecall {
    /// # Errors
    ///
    /// The store did not answer safely where it names a memory of another one.
    pub(crate) fn of(
        store: u16,
        recalled: RecallOutput,
        asked: &RemoteRecall,
    ) -> Result<Self, OtherStoresError> {
        let turns = recalled.conversations.iter().flat_map(|found| &found.turns);
        let of_turns = turns.flat_map(|turn| std::iter::once(&turn.handle).chain(&turn.copies));
        let mut handles = recalled.sketches.iter().map(|sketch| &sketch.handle);
        let own = |handle: &String| {
            crate::catalog::parse_wire_uuid(handle)
                .is_ok_and(|memory| crate::memory_store_number(memory) == store)
        };
        if !handles.all(own) || !of_turns.into_iter().all(own) {
            return Err(OtherStoresError::Unavailable(
                "recall returned a memory from another store".into(),
            ));
        }
        let goals = if asked.kind == Some(EntityKind::Goal) {
            asked.limit
        } else {
            NAMED_GOALS
        };
        let mut matches = Matches::default();
        for sketch in recalled.sketches {
            // What stands there for another reason is of a space there.
            if sketch.reason == RecallReason::Question {
                matches.push(of_store(store, sketch));
            }
        }
        matches.memories.truncate(places(asked.limit));
        matches.goals.truncate(places(goals));
        Ok(Self {
            matches,
            conversations: recalled.conversations.map(|found| RecallConversations {
                turns: found
                    .turns
                    .into_iter()
                    .map(|turn| turn_of_store(store, turn))
                    .collect(),
                has_more: found.has_more,
            }),
            degraded_to_lexical: recalled.degraded_to_lexical,
        })
    }
}

impl Matches {
    fn push(&mut self, sketch: RecallSketch) {
        if sketch.kind == EntityKind::Goal {
            self.goals.push(sketch);
        } else {
            self.memories.push(sketch);
        }
    }
}

fn places(limit: u32) -> usize {
    usize::try_from(limit).unwrap_or(usize::MAX)
}

/// A memory has a text and is read here by its address. A Goal has what was
/// changed, its title or its text, and is read in the store that holds it.
fn earlier_of_store(is_goal: bool, there: Earlier) -> Option<Earlier> {
    let title = there.title.filter(|_| is_goal);
    let title = title.as_deref().map(truncate_sketch);
    let text = there.text.as_deref().map(start_of);
    (title.is_some() || text.is_some()).then_some(Earlier {
        title,
        text,
        read: there.read.filter(|_| !is_goal),
    })
}

fn of_store(store: u16, sketch: RecallSketch) -> RecallSketch {
    let said = sketch.said.iter();
    let is_goal = sketch.kind == EntityKind::Goal;
    RecallSketch {
        store: Some(store),
        sketch: truncate_sketch(&sketch.sketch),
        text: sketch.text.as_deref().map(cut_there),
        said: cut_said(said.map(|sentence| (sentence.speaker, sentence.text.as_str()))),
        earlier: sketch
            .earlier
            .and_then(|earlier| earlier_of_store(is_goal, earlier)),
        // Read in the store that holds the sentences.
        why: None,
        ..sketch
    }
}

/// The start or the passage another store cut out, held to the length of a
/// passage and its two marks.
fn cut_there(text: &str) -> String {
    const MARKS: usize = 4;
    start(text, PASSAGE_CHARS + MARKS)
}

fn turn_of_store(store: u16, turn: RecallTurn) -> RecallTurn {
    let first_line = |text: String| NextTurn::of(crate::Speaker::User, &text).line;
    RecallTurn {
        store: Some(store),
        sketch: cut_there(&turn.sketch),
        next_turn: turn
            .next_turn
            .map(|next| NextTurn::of(next.speaker, &next.line)),
        person_reply: turn.person_reply.map(first_line),
        replies_to: turn.replies_to.map(first_line),
        said_later_near_this: turn.said_later_near_this.map(|later| SaidLater {
            line: first_line(later.line),
            ..later
        }),
        ..turn
    }
}

impl RecallOutput {
    /// Adds what the other stores found to the question's sketches here, by rank
    /// (`Proxiima.Search.storeHitOrder`), and to its turns, by their time.
    /// Nothing found here gives up its place.
    pub(super) fn add(&mut self, others: Vec<StoreRecall>) {
        let mut found = vec![Matches::default()];
        let (mut before, mut after) = (Vec::new(), Vec::new());
        for sketch in std::mem::take(&mut self.sketches) {
            match sketch.reason {
                RecallReason::Subject | RecallReason::CueTouch => before.push(sketch),
                RecallReason::Question => found[0].push(sketch),
                RecallReason::AssignedGoal | RecallReason::UnassignedGoal => after.push(sketch),
            }
        }
        for other in others {
            found.push(other.matches);
            self.degraded_to_lexical |= other.degraded_to_lexical;
            if let Some(theirs) = other.conversations {
                let ours = self
                    .conversations
                    .get_or_insert_with(|| RecallConversations {
                        turns: Vec::new(),
                        has_more: false,
                    });
                ours.turns.extend(theirs.turns);
                ours.has_more |= theirs.has_more;
            }
        }
        if let Some(found) = &mut self.conversations {
            let said = |turn: &RecallTurn| turn.turn.said_at;
            found
                .turns
                .sort_by(|one, two| newest_first(said(one), said(two)));
        }
        let (memories, goals) = found
            .into_iter()
            .map(|found| (found.memories, found.goals))
            .unzip();
        self.sketches = before;
        for lists in [memories, goals] {
            let ranked = rrf_merge(lists).into_iter();
            self.sketches.extend(ranked.map(|(sketch, _)| sketch));
        }
        self.sketches.extend(after);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verbs::goal_write::GoalState;

    fn sketch(store: u16, kind: EntityKind, reason: RecallReason, title: &str) -> RecallSketch {
        RecallSketch {
            handle: crate::new_memory_uuid(store).to_string(),
            store: None,
            space: Some("current".into()),
            written_by: None,
            kind,
            created_at: None,
            occurred_at: None,
            sketch: title.into(),
            text: None,
            reason,
            turn: None,
            why: Some(format!("why of {title}")),
            said: Vec::new(),
            earlier: None,
            state: (kind == EntityKind::Goal).then_some(GoalState::Active),
        }
    }

    fn recalled(sketches: Vec<RecallSketch>) -> RecallOutput {
        RecallOutput {
            sketches,
            ..RecallOutput::empty("current".into())
        }
    }

    /// A memory is read here by the address the other store gives, a Goal only
    /// there. What either said before is cut like everything of another store.
    #[test]
    fn an_earlier_wording_of_another_store_names_only_what_is_read_here() {
        let shown = [EntityKind::Fact, EntityKind::Goal].map(|kind| {
            let mut found = sketch(1, kind, RecallReason::Question, "theirs");
            found.earlier = Some(Earlier {
                title: Some("t".repeat(9_000)),
                text: Some("w".repeat(9_000)),
                read: Some("its address".into()),
            });
            of_store(1, found).earlier.expect("still there")
        });
        let (title, text) = ("t".repeat(9_000), "w".repeat(9_000));
        let text = Some(start_of(&text));
        let of_memory = Earlier {
            title: None,
            text: text.clone(),
            read: Some("its address".into()),
        };
        let of_goal = Earlier {
            title: Some(truncate_sketch(&title)),
            text,
            read: None,
        };
        assert_eq!(shown, [of_memory, of_goal]);
    }

    const ASKED: RemoteRecall = RemoteRecall {
        query: String::new(),
        other_words: None,
        kind: None,
        limit: 2,
    };

    /// What was found here all stays, in its order. The matches of another store
    /// stand between those here by rank, and nothing it says of its own spaces.
    #[test]
    fn another_stores_matches_stand_between_those_here() {
        use EntityKind::{Fact, Goal};
        use RecallReason::{AssignedGoal, Question, Subject};
        let mut here = recalled(vec![
            sketch(0, Fact, Subject, "subject"),
            sketch(0, Fact, Question, "ours 1"),
            sketch(0, Fact, Question, "ours 2"),
            sketch(0, Fact, Question, "ours 3"),
            sketch(0, Goal, Question, "our goal"),
            sketch(0, Goal, AssignedGoal, "assigned"),
        ]);
        let there = recalled(vec![
            sketch(1, Fact, Question, "theirs 1"),
            sketch(1, Fact, Question, "theirs 2"),
            sketch(1, Fact, Question, "more than asked for"),
            sketch(1, Goal, Question, "their goal"),
            sketch(1, Goal, AssignedGoal, "of their space"),
        ]);
        here.add(vec![StoreRecall::of(1, there, &ASKED).expect("its own")]);
        let shown = here.sketches.iter();
        let shown = shown.map(|found| (found.store, found.sketch.as_str(), found.why.is_some()));
        assert_eq!(
            shown.collect::<Vec<_>>(),
            [
                (None, "subject", true),
                (None, "ours 1", true),
                (Some(1), "theirs 1", false),
                (None, "ours 2", true),
                (Some(1), "theirs 2", false),
                (None, "ours 3", true),
                (None, "our goal", true),
                (Some(1), "their goal", false),
                (None, "assigned", true),
            ]
        );
    }

    #[test]
    fn a_store_answers_for_its_own_memories_alone_and_no_longer_than_here() {
        let of = |store, text: String| {
            let mut found = sketch(store, EntityKind::Fact, RecallReason::Question, "found");
            found.text = Some(text);
            StoreRecall::of(1, recalled(vec![found]), &ASKED)
        };
        let foreign = of(2, "short".into()).expect_err("a memory of store 2");
        assert!(foreign.to_string().contains("another store"), "{foreign}");
        let cut = of(1, "x".repeat(9_000)).expect("its own").matches.memories;
        let text = cut[0].text.as_deref().expect("a text");
        assert_eq!(text, cut_there(&"x".repeat(9_000)));
        assert!(text.len() < 1_000);
    }
}
