//! The object `turn`, which every read of a conversation turn carries, and
//! the rules by which a search and a recall list turns: where they stand, and
//! each message once.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::storage_ports::other_stores::RemoteMemory;
use crate::{
    ConversationTool, FactPayload, OwnerId, PayloadProjection, SaidAt, Speaker, TurnWords,
};

/// Who said a conversation turn, in which conversation, with which tool and
/// when. Every member is always present; `null` means not known, and a
/// missing one is refused, never read as unknown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Turn {
    pub speaker: Speaker,
    pub conversation_id: String,
    /// The tool the conversation ID names by its prefix
    /// (`Proxiima.Memory.conversationTool`).
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required, schema_with = "nullable_string")]
    pub tool: Option<String>,
    /// The time sent with the turn (`Proxiima.Memory.saidAt`): `null` where
    /// none was sent, never the time of storing.
    #[serde(
        serialize_with = "time::serde::rfc3339::option::serialize",
        deserialize_with = "time::serde::rfc3339::option::deserialize"
    )]
    #[schemars(required, schema_with = "nullable_date_time")]
    pub said_at: Option<time::OffsetDateTime>,
}

impl Turn {
    /// A stored turn's words and its two times.
    pub(super) fn of(
        words: &TurnWords,
        occurred_at: Option<time::OffsetDateTime>,
        created_at: time::OffsetDateTime,
    ) -> Self {
        Self {
            speaker: words.speaker().clone(),
            conversation_id: words.conversation_id().to_owned(),
            tool: ConversationTool::of_conversation(words.conversation_id())
                .name()
                .map(str::to_owned),
            said_at: occurred_at.and_then(|at| SaidAt::of(at, created_at).known()),
        }
    }

    /// Another store's memory, whose payload arrives as protocol JSON: `None`
    /// when it is no turn this build reads.
    pub(super) fn of_remote(memory: &RemoteMemory) -> Option<Self> {
        if memory.schema_id != crate::UtteranceV1::SCHEMA_ID
            || memory.schema_version.into_inner() != crate::UtteranceV1::SCHEMA_VERSION
        {
            return None;
        }
        let payload = serde_json::from_value::<crate::UtteranceV1>(memory.payload.clone())
            .map_err(|err| {
                tracing::warn!(
                    store = crate::memory_store_number(memory.handle),
                    error = %err,
                    "another store's turn does not decode as core/utterance-v1",
                );
            })
            .ok()?;
        let words = payload.display().turn?;
        Some(Self::of(&words, memory.occurred_at, memory.created_at))
    }
}

/// Who said a turn a recall shows, with which tool and when: a [`Turn`]
/// without its conversation. A conversation's ID is longer than most
/// sketches, and `proxiima://conversation?from=` reads on from the turn's
/// handle. Every member is always present; `null` means not known, and a
/// missing one is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SaidBy {
    pub speaker: Speaker,
    /// As in [`Turn::tool`].
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required, schema_with = "nullable_string")]
    pub tool: Option<String>,
    /// As in [`Turn::said_at`].
    #[serde(
        serialize_with = "time::serde::rfc3339::option::serialize",
        deserialize_with = "time::serde::rfc3339::option::deserialize"
    )]
    #[schemars(required, schema_with = "nullable_date_time")]
    pub said_at: Option<time::OffsetDateTime>,
}

impl From<Turn> for SaidBy {
    fn from(turn: Turn) -> Self {
        let Turn {
            speaker,
            conversation_id: _,
            tool,
            said_at,
        } = turn;
        Self {
            speaker,
            tool,
            said_at,
        }
    }
}

/// One stored turn with its words: what decides whether two turns are one
/// message.
#[derive(Debug, Clone)]
pub(super) struct StoredTurn {
    pub(super) memory: uuid::Uuid,
    pub(super) owner: OwnerId,
    pub(super) turn: Turn,
    pub(super) text: String,
    /// The turns whose lines are shown around it.
    pub(super) around: Vec<crate::MemoryId>,
}

impl StoredTurn {
    /// `Proxiima.Query.sameMessage`: what a forked conversation leaves of one
    /// message. Kept apart: two turns of one conversation
    /// (`Proxiima.Query.one_conversation_keeps_both`), another time
    /// (`Proxiima.Query.another_time_keeps_both`), an unknown time
    /// (`Proxiima.Query.unknown_time_keeps_both`), an unknown or another tool
    /// (`Proxiima.Query.unknown_tool_keeps_both`) and another owner
    /// (`Proxiima.Query.another_owner_keeps_both`).
    fn same_message(&self, other: &Self) -> bool {
        let (one, two) = (&self.turn, &other.turn);
        self.owner == other.owner
            && one.tool.is_some()
            && one.tool == two.tool
            && one.conversation_id != two.conversation_id
            && one.speaker == two.speaker
            && self.text == other.text
            && one.said_at.is_some()
            && one.said_at == two.said_at
    }
}

/// Another turn that stores the message of the turn shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TurnCopy {
    #[schemars(with = "String")]
    pub memory: uuid::Uuid,
    pub conversation_id: String,
}

/// One entry of a result list, with every stored turn it stands for: none
/// for a memory that is no turn.
#[derive(Debug)]
pub(super) struct Listed<T> {
    shown: T,
    /// Ordered by admission; `shown` is the first one's entry.
    turns: Vec<StoredTurn>,
}

impl<T> Listed<T> {
    pub(super) const fn new(shown: T) -> Self {
        Self {
            shown,
            turns: Vec::new(),
        }
    }

    pub(super) fn turn(shown: T, stored: StoredTurn) -> Self {
        Self {
            shown,
            turns: vec![stored],
        }
    }

    /// The same turns, shown another way.
    pub(super) fn map<U>(self, show: impl FnOnce(T) -> U) -> Listed<U> {
        Listed {
            shown: show(self.shown),
            turns: self.turns,
        }
    }

    pub(super) const fn shown(&self) -> &T {
        &self.shown
    }

    pub(super) const fn shown_mut(&mut self) -> &mut T {
        &mut self.shown
    }

    /// The turn it shows, if it is one.
    pub(super) fn shown_turn(&self) -> Option<&StoredTurn> {
        self.turns.first()
    }

    pub(super) fn shown_turn_mut(&mut self) -> Option<&mut StoredTurn> {
        self.turns.first_mut()
    }

    /// The entry, and the turns it stands for beside its own
    /// (`Causa.shown_is_stored_first`).
    pub(super) fn into_parts(self) -> (T, Vec<TurnCopy>) {
        let copies = self.turns.into_iter().skip(1).map(|copy| TurnCopy {
            memory: copy.memory,
            conversation_id: copy.turn.conversation_id,
        });
        (self.shown, copies.collect())
    }

    /// The memories that `into_parts` names as copies.
    pub(super) fn copied_memories(&self) -> impl Iterator<Item = uuid::Uuid> + '_ {
        self.turns.iter().skip(1).map(|copy| copy.memory)
    }

    /// The conversation of every turn it stands for, with its owner.
    pub(super) fn conversations(&self) -> impl Iterator<Item = (OwnerId, String)> + '_ {
        self.turns
            .iter()
            .map(|stored| (stored.owner, stored.turn.conversation_id.clone()))
    }

    /// Whether `other` says nothing this entry does not: a turn both stand for,
    /// or another copy of its message.
    pub(super) fn holds(&self, other: &Self) -> bool {
        let named = |turn: &StoredTurn| self.turns.iter().any(|own| own.memory == turn.memory);
        other.turns.iter().any(named) || self.same_message(other)
    }

    /// Whether every turn here is the same message as every one of `other`.
    fn same_message(&self, other: &Self) -> bool {
        !self.turns.is_empty()
            && !other.turns.is_empty()
            && self
                .turns
                .iter()
                .all(|one| other.turns.iter().all(|two| one.same_message(two)))
    }

    /// Takes the turns of `copy` in and shows the one stored first.
    fn absorb(&mut self, copy: Self) {
        if copy.turns[0].memory < self.turns[0].memory {
            self.shown = copy.shown;
        }
        self.turns.extend(copy.turns);
        self.turns.sort_by_key(|stored| stored.memory);
    }
}

/// Lists each message once, at the place of its best turn, in the order the
/// page came. A turn joins a message only when it copies every turn already
/// there, so two turns of one conversation never become one
/// (`Causa.mergeCopies`, `Causa.groups_hold_only_copies`,
/// `Causa.merge_is_a_rearrangement`,
/// `Causa.one_conversation_never_shares_a_message`).
pub(super) fn merge_copies<T>(page: Vec<Listed<T>>) -> Vec<Listed<T>> {
    let mut messages: Vec<Listed<T>> = Vec::with_capacity(page.len());
    for listed in page {
        match messages
            .iter_mut()
            .find(|message| message.same_message(&listed))
        {
            Some(message) => message.absorb(listed),
            None => messages.push(listed),
        }
    }
    messages
}

/// The `places` messages a list shows, in the list's order, and those it passes
/// over. One whose owner, speaker and words an earlier message has is chosen after
/// those that say something else: a question said again on several days matches as
/// well each time, and would take the place of the turn that answers it.
pub(super) fn choose<T>(
    messages: Vec<Listed<T>>,
    places: usize,
) -> (Vec<Listed<T>>, Vec<Listed<T>>) {
    let mut said = std::collections::HashSet::new();
    let (mut chosen, repeated): (Vec<_>, Vec<_>) =
        messages.into_iter().enumerate().partition(|(_, message)| {
            message.turns.first().is_none_or(|first| {
                said.insert((first.owner, first.turn.speaker.as_str(), first.text.clone()))
            })
        });
    chosen.extend(repeated);
    let passed_over = chosen.split_off(places.min(chosen.len()));
    chosen.sort_by_key(|(rank, _)| *rank);
    let messages = |ranked: Vec<(usize, _)>| ranked.into_iter().map(|(_, message)| message);
    (messages(chosen).collect(), messages(passed_over).collect())
}

/// Where a search or a recall answers the turns it matches
/// (`Proxiima.Query.TurnPlace`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TurnPlace {
    Memories,
    Conversations,
    Absent,
}

/// `Proxiima.Query.turnPlace`, with
/// `Proxiima.Query.ranked_turn_never_takes_a_note_place`,
/// `Proxiima.Query.first_page_never_drops_turns` and
/// `Proxiima.Query.listing_keeps_turns`.
#[allow(
    clippy::fn_params_excessive_bools,
    reason = "the four observations the ledger decision takes"
)]
pub(super) const fn turn_place(
    ranked: bool,
    named: bool,
    admitted: bool,
    continuation: bool,
) -> TurnPlace {
    if !admitted {
        TurnPlace::Absent
    } else if named || !ranked {
        TurnPlace::Memories
    } else if continuation {
        TurnPlace::Absent
    } else {
        TurnPlace::Conversations
    }
}

impl TurnPlace {
    /// Whether the read of the memories leaves the turns' schema out before
    /// it spends a candidate place (`Proxiima.Search.turnVector`,
    /// `Proxiima.Search.ranked_turn_spends_no_candidate`).
    pub(super) const fn excluded_from_memories(self) -> bool {
        match self {
            Self::Memories => false,
            Self::Conversations | Self::Absent => true,
        }
    }
}

/// Newest first, turns without a known time last. Two said at one instant
/// are equal, so a stable sort keeps them in relevance order.
pub(super) fn newest_first(
    one: Option<time::OffsetDateTime>,
    two: Option<time::OffsetDateTime>,
) -> std::cmp::Ordering {
    match (stands_before(one, two), stands_before(two, one)) {
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        (true, true) | (false, false) => std::cmp::Ordering::Equal,
    }
}

/// Whether one turn stands before another: the later word first, an unknown
/// time last (`Proxiima.Query.standsBefore`,
/// `Proxiima.Query.later_word_stands_first`).
fn stands_before(one: Option<time::OffsetDateTime>, two: Option<time::OffsetDateTime>) -> bool {
    match (one, two) {
        (Some(one), Some(two)) => one >= two,
        (Some(_) | None, None) => true,
        (None, Some(_)) => false,
    }
}

fn nullable_string(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "type": ["string", "null"] })
}

fn nullable_date_time(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "type": ["string", "null"], "format": "date-time" })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(rule: &str) -> Vec<serde_json::Value> {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../tests/ledger_vectors.json"))
                .expect("ledger vectors are valid JSON");
        vectors[rule].as_array().expect("ledger rows").clone()
    }

    fn flags(row: &serde_json::Value) -> Vec<bool> {
        let inputs = row["in"].as_array().expect("inputs");
        inputs
            .iter()
            .map(|input| input.as_bool().expect("a flag"))
            .collect()
    }

    fn at(day: i64) -> time::OffsetDateTime {
        time::OffsetDateTime::UNIX_EPOCH + time::Duration::days(day)
    }

    /// A turn of Codex, said at a known time. `memory` is its place in the
    /// order of admission.
    fn stored(memory: u128, conversation: &str, text: &str) -> StoredTurn {
        StoredTurn {
            memory: uuid::Uuid::from_u128(memory),
            owner: OwnerId::new(uuid::Uuid::from_u128(1)),
            turn: said(conversation, Some(at(1))),
            text: text.to_owned(),
            around: Vec::new(),
        }
    }

    fn said(conversation: &str, said_at: Option<time::OffsetDateTime>) -> Turn {
        Turn {
            speaker: Speaker::User,
            conversation_id: conversation.to_owned(),
            tool: ConversationTool::of_conversation(conversation)
                .name()
                .map(str::to_owned),
            said_at,
        }
    }

    /// Repetitions fill the places the others leave, and the list keeps its order.
    #[test]
    fn a_repeated_message_is_chosen_after_the_others() {
        let mut agent = stored(5, "codex/e", "how long is the change");
        agent.turn.speaker = Speaker::Agent;
        let mut other_owner = stored(6, "codex/f", "how long is the change");
        other_owner.owner = OwnerId::new(uuid::Uuid::from_u128(2));
        let list = [
            stored(1, "codex/a", "how long is the change"),
            stored(2, "codex/b", "how long is the change"),
            stored(3, "codex/c", "the change in Ghent takes nine minutes"),
            stored(4, "codex/d", "how long is the change"),
            agent,
            other_owner,
        ];
        for (places, shown) in [
            (1, &[1][..]),
            (4, &[1, 3, 5, 6]),
            (5, &[1, 2, 3, 5, 6]),
            (9, &[1, 2, 3, 4, 5, 6]),
        ] {
            let list = list
                .iter()
                .map(|stored| Listed::turn(stored.memory, stored.clone()))
                .collect();
            let (chosen, _) = choose(list, places);
            let chosen: Vec<_> = chosen
                .iter()
                .map(|message| message.shown().as_u128())
                .collect();
            assert_eq!(chosen, shown, "{places}");
        }
    }

    /// Shared turns and copies of its message are held, whichever turns were read.
    #[test]
    fn an_entry_holds_its_turns_and_every_copy_of_its_message() {
        let entry = |turns: Vec<StoredTurn>| {
            let page = turns.into_iter().map(|stored| Listed::turn((), stored));
            merge_copies(page.collect()).remove(0)
        };
        let copy = |memory, conversation| stored(memory, conversation, "Ana keeps the keys");
        let shown = entry(vec![copy(1, "codex/a"), copy(2, "codex/b")]);
        for (other, held) in [
            (entry(vec![copy(2, "codex/b"), copy(3, "codex/c")]), true),
            (entry(vec![copy(3, "codex/c"), copy(4, "codex/d")]), true),
            (entry(vec![copy(3, "codex/a")]), false),
            (entry(vec![stored(3, "codex/c", "Ben has them")]), false),
        ] {
            assert_eq!(shown.holds(&other), held, "{other:?}");
        }
    }

    /// The memories of each message, the shown one first.
    fn merged(page: Vec<StoredTurn>) -> Vec<Vec<u128>> {
        let page = page
            .into_iter()
            .map(|stored| Listed::turn(stored.memory, stored))
            .collect();
        merge_copies(page)
            .into_iter()
            .map(|message| {
                std::iter::once(*message.shown())
                    .chain(message.copied_memories())
                    .map(|memory| memory.as_u128())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn turn_place_matches_ledger_vectors() {
        for row in rows("Proxiima.Query.turnPlace") {
            let [ranked, named, admitted, continuation] = flags(&row)[..] else {
                panic!("four flags: {row}");
            };
            let place = match turn_place(ranked, named, admitted, continuation) {
                TurnPlace::Memories => "memories",
                TurnPlace::Conversations => "conversations",
                TurnPlace::Absent => "absent",
            };
            assert_eq!(row["out"], place, "{row}");
        }
        for row in rows("Proxiima.Search.turnVector") {
            let place = match row["in"][0].as_str().expect("a place") {
                "memories" => TurnPlace::Memories,
                "conversations" => TurnPlace::Conversations,
                "absent" => TurnPlace::Absent,
                other => panic!("unknown place {other}"),
            };
            assert_eq!(
                row["out"] == "excluded",
                place.excluded_from_memories(),
                "{row}"
            );
        }
    }

    #[test]
    fn same_message_matches_ledger_vectors() {
        for row in rows("Proxiima.Query.sameMessage") {
            let [owner, tool, other, speaker, text, known, instant] = flags(&row)[..] else {
                panic!("seven flags: {row}");
            };
            // The tool is read from the ID: one conversation has one tool, and
            // "not the same known tool" is then an unlisted one.
            let (one_id, two_id) = match (tool, other) {
                (true, true) => ("codex/a", "codex/b"),
                (true, false) => ("codex/a", "codex/a"),
                (false, true) => ("codex/a", "grok/b"),
                (false, false) => ("export", "export"),
            };
            let one = StoredTurn {
                turn: said(one_id, known.then(|| at(1))),
                ..stored(1, one_id, "yes")
            };
            let mut two = StoredTurn {
                turn: said(two_id, known.then(|| at(1))),
                ..stored(2, two_id, "yes")
            };
            if !instant {
                two.turn.said_at = Some(at(2));
            }
            if !owner {
                two.owner = OwnerId::new(uuid::Uuid::from_u128(2));
            }
            if !speaker {
                two.turn.speaker = Speaker::Agent;
            }
            if !text {
                two.text = "no".to_owned();
            }
            assert_eq!(row["out"], one.same_message(&two), "{row}");
            assert_eq!(row["out"], two.same_message(&one), "{row}");
        }
        // Two tools the ID does not name are not one tool.
        let unknown = |memory, id| stored(memory, id, "yes");
        assert!(!unknown(1, "export-a").same_message(&unknown(2, "export-b")));
    }

    #[test]
    fn stands_before_matches_ledger_vectors() {
        for row in rows("Proxiima.Query.standsBefore") {
            let (one, two) = match row["in"][0].as_str().expect("an order") {
                "later" => (Some(at(2)), Some(at(1))),
                "sameInstant" => (Some(at(1)), Some(at(1))),
                "earlier" => (Some(at(1)), Some(at(2))),
                "otherUnknown" => (Some(at(1)), None),
                "unknown" => (None, Some(at(1))),
                "bothUnknown" => (None, None),
                other => panic!("unknown order {other}"),
            };
            let before = stands_before(one, two);
            assert_eq!(row["out"], before, "{row}");
        }
    }

    #[test]
    fn a_message_is_listed_once_by_its_first_turn_at_its_best_place() {
        let page = vec![
            stored(9, "codex/other", "something else"),
            stored(7, "codex/fork", "book it"),
            stored(8, "codex/late", "a last word"),
            stored(3, "codex/first", "book it"),
            stored(5, "codex/second-fork", "book it"),
        ];
        assert_eq!(merged(page), [vec![9], vec![3, 5, 7], vec![8]]);
    }

    /// Three equal remarks at one instant, two of them in one conversation:
    /// that one conversation said it twice, in whatever order they came.
    #[test]
    fn two_turns_of_one_conversation_are_never_one_message() {
        let yes = [
            stored(1, "codex/a", "yes"),
            stored(2, "codex/a", "yes"),
            stored(3, "codex/b", "yes"),
        ];
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let page = order.map(|at| yes[at].clone()).to_vec();
            let messages = merged(page);
            assert_eq!(messages.len(), 2, "{order:?}: {messages:?}");
            assert!(
                !messages.iter().any(|m| m.contains(&1) && m.contains(&2)),
                "{order:?}: {messages:?}"
            );
        }
    }

    #[test]
    fn tool_and_said_at_are_required_and_nullable() {
        let wire = serde_json::json!({
            "speaker": "agent", "conversation_id": "export-november",
            "tool": null, "said_at": null,
        });
        let turn: Turn = serde_json::from_value(wire.clone()).expect("a turn with unknowns");
        assert_eq!(serde_json::to_value(&turn).expect("wire"), wire);
        for member in ["tool", "said_at"] {
            let mut missing = wire.clone();
            missing.as_object_mut().expect("object").remove(member);
            assert!(
                serde_json::from_value::<Turn>(missing).is_err(),
                "a missing `{member}` is refused"
            );
        }
        let schema = serde_json::to_value(schemars::schema_for!(Turn)).expect("schema");
        assert_eq!(
            schema["required"],
            serde_json::json!(["speaker", "conversation_id", "tool", "said_at"]),
        );
        assert_eq!(schema["properties"]["said_at"]["format"], "date-time");
    }
}
