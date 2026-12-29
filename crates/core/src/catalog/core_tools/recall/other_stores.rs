//! What the recalls of other stores add to one here.

use super::{
    Earlier, NAMED_GOALS, RecallConversations, RecallOutput, RecallReason, RecallSketch,
    RecallTurn, SaidLater, cut_said, memories_uri, memory_uri, newest_first, start, start_of,
    truncate_sketch,
};
use crate::embedding::PASSAGE_CHARS;
use crate::read_models::EARLIER_VERSIONS_MAX;
use crate::storage_ports::other_stores::{OtherStoresError, RemoteRecall, rrf_merge};
use crate::verbs::query::EntityKind;
use crate::{MemoryId, NextTurn, ToolCtx};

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
        ctx: &ToolCtx,
        store: u16,
        recalled: RecallOutput,
        asked: &RemoteRecall,
    ) -> Result<Self, OtherStoresError> {
        let turns = recalled.conversations.iter().flat_map(|found| &found.turns);
        let of_turns = turns.flat_map(|turn| {
            std::iter::once(&turn.handle).chain(&turn.copies).chain(
                turn.said_later_near_this
                    .as_ref()
                    .and_then(|later| later.handle.as_ref()),
            )
        });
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
                matches.push(of_store(ctx, store, sketch));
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
                    .map(|turn| turn_of_store(ctx, store, turn))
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

/// Validate a remote memory's `earlier.read` link and rebuild it locally
/// through [`memories_uri`]. Accepts only a bounded exact batch
/// (`Proxiima.Query.earlierVersionsMax`) of hyphenated UUIDs belonging to
/// `store` (omitted `version` or explicit `version=exact`), withholding any
/// other selector, parameter, resource, foreign store, or over-cap list.
fn remote_earlier_read(ctx: &ToolCtx, store: u16, remote_read: Option<&str>) -> Option<String> {
    const MEMORIES: &crate::spiice::ResourceContract =
        crate::spiice::spiice0::resource(crate::protocol::resource::MEMORIES);
    let query = remote_read?
        .strip_prefix("proxiima://")?
        .strip_prefix(MEMORIES.path)?
        .strip_prefix('?')?;
    let mut raw_ids = None;
    let mut seen_version = false;
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=')?;
        match key {
            "ids" if raw_ids.is_none() => raw_ids = Some(value),
            "version" if !seen_version && value == "exact" => seen_version = true,
            _ => return None,
        }
    }
    let max = usize::try_from(EARLIER_VERSIONS_MAX).unwrap_or(usize::MAX);
    let mut versions = Vec::new();
    for raw in raw_ids?.split(',') {
        if versions.len() >= max {
            return None;
        }
        let id = crate::catalog::parse_wire_uuid(raw).ok()?;
        if crate::memory_store_number(id) != store {
            return None;
        }
        versions.push(MemoryId::new(id));
    }
    memories_uri(ctx, &versions)
}

/// A memory has a text and is read here by its address. A Goal has what was
/// changed, its title or its text, and is read in the store that holds it.
fn earlier_of_store(ctx: &ToolCtx, store: u16, is_goal: bool, there: Earlier) -> Option<Earlier> {
    let title = there.title.filter(|_| is_goal);
    let title = title.as_deref().map(truncate_sketch);
    let text = there.text.as_deref().map(start_of);
    (title.is_some() || text.is_some()).then_some(Earlier {
        title,
        text,
        read: (!is_goal)
            .then(|| remote_earlier_read(ctx, store, there.read.as_deref()))
            .flatten(),
    })
}

fn remote_memory_uri(ctx: &ToolCtx, handle: &str) -> Option<String> {
    crate::catalog::parse_wire_uuid(handle)
        .ok()
        .and_then(|id| memory_uri(ctx, id))
}

fn remote_goal_guidance(ctx: &ToolCtx, store: u16, remote_uri: Option<&str>) -> Option<String> {
    const GOAL: &crate::spiice::ResourceContract =
        crate::spiice::spiice0::resource(crate::protocol::resource::GOAL);
    if !ctx.may_read_resource(GOAL) {
        return None;
    }
    let raw = remote_uri?.strip_prefix("proxiima://goal/")?;
    let id = crate::catalog::parse_wire_uuid(raw).ok()?;
    (crate::memory_store_number(id) == store)
        .then(|| format!("Read at store {store}: proxiima://goal/{id}"))
}

fn of_store(ctx: &ToolCtx, store: u16, sketch: RecallSketch) -> RecallSketch {
    let said = sketch.said.iter();
    let is_goal = sketch.kind == EntityKind::Goal;
    // A remote memory is read here through `proxiima://memory/{id}`; a remote
    // Goal has no local Goal read and gets guidance to its issuing store when
    // both stores allow `resource:goal`.
    let uri = (!is_goal)
        .then(|| remote_memory_uri(ctx, &sketch.handle))
        .flatten();
    let read_at_store = is_goal
        .then(|| remote_goal_guidance(ctx, store, sketch.uri.as_deref()))
        .flatten();
    RecallSketch {
        uri,
        read_at_store,
        store: Some(store),
        sketch: truncate_sketch(&sketch.sketch),
        text: sketch.text.as_deref().map(cut_there),
        said: cut_said(said.map(|sentence| (sentence.speaker, sentence.text.as_str()))),
        earlier: sketch
            .earlier
            .and_then(|earlier| earlier_of_store(ctx, store, is_goal, earlier)),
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

fn turn_of_store(ctx: &ToolCtx, store: u16, turn: RecallTurn) -> RecallTurn {
    let first_line = |text: String| NextTurn::of(crate::Speaker::User, &text).line;
    let uri = remote_memory_uri(ctx, &turn.handle);
    RecallTurn {
        uri,
        kind: EntityKind::Fact,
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
    use crate::catalog::core_tools::memory_spaces::test_ctx::{ctx_for, make_ctx};
    use crate::verbs::goal_write::GoalState;
    use crate::{AuthPath, AuthzContext, OwnerId, ScopeKey, ToolScope, UserId};

    fn test_ctx() -> ToolCtx {
        ctx_for(UserId::new(uuid::Uuid::from_u128(1)), Vec::new())
    }

    fn scoped_ctx(scopes: &[&str]) -> ToolCtx {
        let subject = UserId::new(uuid::Uuid::from_u128(1));
        let palette = scopes
            .iter()
            .map(|scope| ScopeKey::parse(scope).expect("scope key"))
            .collect();
        let authz = AuthzContext::for_subject(subject, AuthPath::HostBearer)
            .with_tool_scope(ToolScope::Palette(palette));
        make_ctx(OwnerId::from(subject), authz)
    }

    fn sketch(store: u16, kind: EntityKind, reason: RecallReason, title: &str) -> RecallSketch {
        RecallSketch {
            handle: crate::new_memory_uuid(store).to_string(),
            uri: None,
            read_at_store: None,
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

    /// A memory is read here by the bounded exact batch address of its issuing
    /// store, a Goal only there. What either said before is cut like everything
    /// of another store, and invalid or ungranted links are withheld without
    /// dropping the earlier text or sketch.
    #[test]
    fn an_earlier_wording_of_another_store_names_only_what_is_read_here() {
        let batch_only = scoped_ctx(&["core_recall", "resource:memories"]);
        let v1 = crate::new_memory_uuid(1);
        let v2 = crate::new_memory_uuid(1);
        let valid_exact = format!("proxiima://memories?ids={v2},{v1}");

        let shown = [EntityKind::Fact, EntityKind::Goal].map(|kind| {
            let mut found = sketch(1, kind, RecallReason::Question, "theirs");
            found.earlier = Some(Earlier {
                title: Some("t".repeat(9_000)),
                text: Some("w".repeat(9_000)),
                read: Some(valid_exact.clone()),
            });
            of_store(&batch_only, 1, found)
                .earlier
                .expect("still there")
        });
        let (title, text) = ("t".repeat(9_000), "w".repeat(9_000));
        let text = Some(start_of(&text));
        let of_memory = Earlier {
            title: None,
            text: text.clone(),
            read: Some(valid_exact.clone()),
        };
        let of_goal = Earlier {
            title: Some(truncate_sketch(&title)),
            text,
            read: None,
        };
        assert_eq!(shown, [of_memory, of_goal]);

        // Without the batch memories resource (including single-memory only), a
        // valid remote earlier link is withheld while keeping earlier text.
        for scopes in [
            &["core_recall"][..],
            &["core_recall", "resource:memory"][..],
        ] {
            let limited = scoped_ctx(scopes);
            let mut found = sketch(1, EntityKind::Fact, RecallReason::Question, "theirs");
            found.earlier = Some(Earlier {
                title: None,
                text: Some("before".into()),
                read: Some(valid_exact.clone()),
            });
            assert_eq!(
                of_store(&limited, 1, found).earlier,
                Some(Earlier {
                    title: None,
                    text: Some("before".into()),
                    read: None,
                }),
                "{scopes:?}"
            );
        }
    }

    #[test]
    fn remote_earlier_read_withholds_unvalidated_links_without_losing_sketch() {
        let batch_only = scoped_ctx(&["core_recall", "resource:memories"]);
        let s1_a = crate::new_memory_uuid(1);
        let s1_b = crate::new_memory_uuid(1);
        let s2 = crate::new_memory_uuid(2);
        let s0 = crate::new_memory_uuid(0);
        let over_cap = (0..=crate::read_models::EARLIER_VERSIONS_MAX)
            .map(|_| crate::new_memory_uuid(1).to_string())
            .collect::<Vec<_>>()
            .join(",");

        let run = |read: &str| {
            let mut found = sketch(1, EntityKind::Fact, RecallReason::Question, "theirs");
            found.earlier = Some(Earlier {
                title: None,
                text: Some("before".into()),
                read: Some(read.into()),
            });
            let recalled = StoreRecall::of(&batch_only, 1, recalled(vec![found]), &ASKED)
                .expect("sketch is kept even when earlier.read is invalid");
            assert_eq!(recalled.matches.memories.len(), 1);
            recalled.matches.memories[0]
                .earlier
                .clone()
                .expect("earlier text is kept")
        };

        let canonical = format!("proxiima://memories?ids={s1_a},{s1_b}");
        let expected_valid = Earlier {
            title: None,
            text: Some("before".into()),
            read: Some(canonical.clone()),
        };
        for (case, valid) in [
            ("canonical exact", canonical.clone()),
            (
                "explicit version=exact",
                format!("{canonical}&version=exact"),
            ),
            (
                "version=exact before ids",
                format!("proxiima://memories?version=exact&ids={s1_a},{s1_b}"),
            ),
        ] {
            assert!(
                run(&valid) == expected_valid,
                "valid exact earlier.read case failed: {case}"
            );
        }

        let expected_withheld = Earlier {
            title: None,
            text: Some("before".into()),
            read: None,
        };
        for (case, invalid) in [
            (
                "version=head after ids",
                format!("proxiima://memories?ids={s1_a}&version=head"),
            ),
            (
                "version=head before ids",
                format!("proxiima://memories?version=head&ids={s1_a}"),
            ),
            (
                "duplicate version=exact",
                format!("proxiima://memories?ids={s1_a}&version=exact&version=exact"),
            ),
            (
                "unknown query param",
                format!("proxiima://memories?ids={s1_a}&extra=1"),
            ),
            ("goal resource", format!("proxiima://goal/{s1_a}")),
            (
                "goal versions resource",
                format!("proxiima://goal/{s1_a}/versions"),
            ),
            (
                "single memory resource",
                format!("proxiima://memory/{s1_a}"),
            ),
            ("forgotten resource", "proxiima://memories/forgotten".into()),
            ("non-URI string", "its address".into()),
            ("wrong store 2", format!("proxiima://memories?ids={s2}")),
            ("wrong store 0", format!("proxiima://memories?ids={s0}")),
            (
                "mixed issuing and foreign store",
                format!("proxiima://memories?ids={s1_a},{s2}"),
            ),
            (
                "over earlierVersionsMax cap",
                format!("proxiima://memories?ids={over_cap}"),
            ),
            ("empty ids", "proxiima://memories?ids=".into()),
        ] {
            assert!(
                run(&invalid) == expected_withheld,
                "invalid earlier.read link must be withheld: {case}"
            );
        }
    }

    /// Remote memories and turns get locally computed memory URIs when the
    /// caller's scope allows `resource:memory`; remote Goals never get a local
    /// URI, and untrusted remote URI/kind fields are ignored.
    #[test]
    fn remote_uris_honor_kind_and_local_resource_scope() {
        let full = test_ctx();
        let limited = scoped_ctx(&["core_recall"]);

        let mut memory = sketch(1, EntityKind::Fact, RecallReason::Question, "theirs");
        memory.uri = Some("proxiima://goal/spoofed".into());
        let memory_handle = memory.handle.clone();

        let mut goal = sketch(1, EntityKind::Goal, RecallReason::Question, "their goal");
        let goal_series = crate::new_memory_uuid(1);
        goal.uri = Some(format!("proxiima://goal/{goal_series}"));

        let mut foreign_goal = sketch(1, EntityKind::Goal, RecallReason::Question, "spoofed goal");
        foreign_goal.uri = Some(format!("proxiima://goal/{}", crate::new_memory_uuid(2)));

        let turn_handle = crate::new_memory_uuid(1).to_string();
        let older_turn = serde_json::json!({
            "handle": turn_handle,
            "space": "current",
            "sketch": "said there",
            "turn": {"speaker": "user", "tool": null, "said_at": null}
        });
        let parsed_turn: RecallTurn =
            serde_json::from_value(older_turn).expect("older turn without uri/kind reads");
        assert_eq!(parsed_turn.uri, None);
        assert_eq!(parsed_turn.kind, EntityKind::Fact);

        let turn = RecallTurn {
            uri: Some("proxiima://goal/spoofed".into()),
            kind: EntityKind::Goal,
            ..parsed_turn
        };

        let remote = || RecallOutput {
            sketches: vec![memory.clone(), goal.clone(), foreign_goal.clone()],
            conversations: Some(RecallConversations {
                turns: vec![turn.clone()],
                has_more: false,
            }),
            ..RecallOutput::empty("current".into())
        };

        let full_recall = StoreRecall::of(&full, 1, remote(), &ASKED).expect("full");
        assert_eq!(
            full_recall.matches.memories[0].uri.as_deref(),
            Some(format!("proxiima://memory/{memory_handle}").as_str())
        );
        assert_eq!(full_recall.matches.memories[0].read_at_store, None);
        assert_eq!(full_recall.matches.memories[0].kind, EntityKind::Fact);
        assert_eq!(full_recall.matches.goals[0].uri, None);
        assert_eq!(
            full_recall.matches.goals[0].read_at_store.as_deref(),
            Some(format!("Read at store 1: proxiima://goal/{goal_series}").as_str())
        );
        assert_eq!(full_recall.matches.goals[0].kind, EntityKind::Goal);
        assert_eq!(full_recall.matches.goals[1].uri, None);
        assert_eq!(full_recall.matches.goals[1].read_at_store, None);
        let full_turn = &full_recall.conversations.expect("turns").turns[0];
        assert_eq!(
            full_turn.uri.as_deref(),
            Some(format!("proxiima://memory/{turn_handle}").as_str())
        );
        assert_eq!(full_turn.kind, EntityKind::Fact);

        let limited_recall = StoreRecall::of(&limited, 1, remote(), &ASKED).expect("limited");
        assert_eq!(limited_recall.matches.memories[0].uri, None);
        assert_eq!(limited_recall.matches.goals[0].uri, None);
        assert_eq!(limited_recall.matches.goals[0].read_at_store, None);
        let limited_turn = &limited_recall.conversations.expect("turns").turns[0];
        assert_eq!(limited_turn.uri, None);
        assert_eq!(limited_turn.kind, EntityKind::Fact);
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
        let ctx = test_ctx();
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
        here.add(vec![
            StoreRecall::of(&ctx, 1, there, &ASKED).expect("its own"),
        ]);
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
        let ctx = test_ctx();
        let of = |store, text: String| {
            let mut found = sketch(store, EntityKind::Fact, RecallReason::Question, "found");
            found.text = Some(text);
            StoreRecall::of(&ctx, 1, recalled(vec![found]), &ASKED)
        };
        let foreign = of(2, "short".into()).expect_err("a memory of store 2");
        assert!(foreign.to_string().contains("another store"), "{foreign}");
        let cut = of(1, "x".repeat(9_000)).expect("its own").matches.memories;
        let text = cut[0].text.as_deref().expect("a text");
        assert_eq!(text, cut_there(&"x".repeat(9_000)));
        assert!(text.len() < 1_000);
    }

    #[test]
    fn remote_later_turn_handle_must_belong_to_issuing_store() {
        let ctx = test_ctx();
        let own_turn = crate::new_memory_uuid(1).to_string();
        let own_later = crate::new_memory_uuid(1).to_string();
        let local_id = crate::new_memory_uuid(0).to_string();
        let third_store_id = crate::new_memory_uuid(2).to_string();

        let run = |later_handle: Option<String>| {
            let turn = RecallTurn {
                handle: own_turn.clone(),
                uri: None,
                kind: EntityKind::Fact,
                store: None,
                space: "current".into(),
                written_by: None,
                sketch: "said there".into(),
                turn: super::super::SaidBy {
                    speaker: crate::Speaker::User,
                    said_at: None,
                    tool: None,
                },
                next_turn: None,
                person_reply: None,
                replies_to: None,
                said_later_near_this: Some(SaidLater {
                    handle: later_handle,
                    said_at: time::OffsetDateTime::UNIX_EPOCH,
                    line: "later line\nsecond line".into(),
                }),
                copies: Vec::new(),
            };
            StoreRecall::of(
                &ctx,
                1,
                RecallOutput {
                    conversations: Some(RecallConversations {
                        turns: vec![turn],
                        has_more: false,
                    }),
                    ..RecallOutput::empty("current".into())
                },
                &ASKED,
            )
        };

        for (case, handle) in [
            ("issuing store uuid", Some(own_later)),
            ("absent later handle", None),
        ] {
            let ok = run(handle.clone()).expect("valid remote later turn should pass");
            let later = ok
                .conversations
                .expect("conversations")
                .turns
                .into_iter()
                .next()
                .expect("turn")
                .said_later_near_this
                .expect("later");
            assert!(later.handle == handle, "unexpected later handle: {case}");
            assert_eq!(later.line, "later line", "{case}");
        }

        for (case, bad) in [
            ("local store uuid", local_id),
            ("third store uuid", third_store_id),
            ("free text", "not-a-uuid: arbitrary text".into()),
        ] {
            let err = run(Some(bad));
            assert!(
                matches!(err, Err(OtherStoresError::Unavailable(ref msg)) if msg.contains("another store")),
                "invalid later handle must be refused: {case}"
            );
        }
    }
}
