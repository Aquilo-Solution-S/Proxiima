//! Which stored turn proves a sentence a decision quotes.
//!
//! The call that records a decision and the write that stores a turn ask the
//! same function, so a turn stored late proves what a decision recorded late
//! would prove (`Proxiima.Decisions.arrive`,
//! `Proxiima.Decisions.a_late_turn_proves_what_a_late_decision_would`).

use time::OffsetDateTime;
use uuid::Uuid;

use super::quote::as_whole_units;
use crate::verbs::decision::{StoredTurn, TurnsWanted};
use crate::verbs::fact_ingest::OCCURRED_AT_FUTURE_BOUND;
use crate::{MemoryId, SaidAt, SentenceProof, SentenceSpeaker, WriterAttribution};

/// How a quoted sentence stands to the stored turns.
// `Proxiima.Decisions.Quoted`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Quoted {
    StandsInOwnTurn,
    InNoTurn,
    MayGoOnElsewhere,
    RecordedByQuotingSession,
    NotTheNextTurn,
    SaidAfterTheDecision,
}

// `Proxiima.Decisions.quotedProof`,
// `Proxiima.Decisions.only_a_stored_unit_is_proven`,
// `Proxiima.Decisions.an_agent_cannot_mark_typed`.
const fn quoted_proof(quoted: Quoted) -> SentenceProof {
    match quoted {
        Quoted::StandsInOwnTurn => SentenceProof::Proven,
        Quoted::InNoTurn
        | Quoted::MayGoOnElsewhere
        | Quoted::RecordedByQuotingSession
        | Quoted::NotTheNextTurn
        | Quoted::SaidAfterTheDecision => SentenceProof::Noted,
    }
}

/// The proof of words that stand in no stored turn.
pub(crate) const NOT_FOUND: SentenceProof = quoted_proof(Quoted::InNoTurn);

// `Proxiima.Decisions.Sessions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sessions {
    Same,
    Different,
    Unattested,
}

impl Sessions {
    const fn of(recorded: Option<Uuid>, quoted: Option<Uuid>) -> Self {
        match (recorded, quoted) {
            (Some(recorded), Some(quoted)) if recorded.as_u128() == quoted.as_u128() => Self::Same,
            (Some(_), Some(_)) => Self::Different,
            _ => Self::Unattested,
        }
    }

    // `Proxiima.Decisions.recordedApart`,
    // `Proxiima.Decisions.an_unattested_session_is_not_called_apart`.
    const fn recorded_apart(self) -> bool {
        matches!(self, Self::Different)
    }
}

/// The call that recorded the decision: who made it, and when.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quoting {
    pub writer: WriterAttribution,
    pub at: OffsetDateTime,
}

/// The question a quoted sentence answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Question {
    /// It answers none.
    None,
    /// No stored turn proves the question, so nothing proves the answer.
    Unproven,
    /// This turn proves the question.
    AskedIn(MemoryId),
}

/// A sentence as an agent wrote it down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quotation<'a> {
    pub words: &'a str,
    pub speaker: SentenceSpeaker,
    pub conversation_id: Option<&'a str>,
    pub question: Question,
}

/// What a stored turn says of the sentence it proves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Proven {
    pub turn: MemoryId,
    /// `None` when nobody supplied the time.
    pub said_at: Option<OffsetDateTime>,
    pub recorded_apart: bool,
}

/// The stored turn a sentence was read in, whether it proves it or not.
#[derive(Debug, Clone, Copy)]
pub struct Standing<'t> {
    pub turn: &'t StoredTurn,
    /// The words as the turn has them.
    pub words: &'t str,
    pub proven: Option<Proven>,
}

impl<'a> Quotation<'a> {
    /// The turns that can prove it: for an answer the one turn directly after
    /// its proven question, so no other "Yes." ever fits
    /// (`Proxiima.Decisions.answerProof`,
    /// `Proxiima.Decisions.an_answer_is_quoted_like_any_sentence`,
    /// `Proxiima.Decisions.a_yes_waits_for_its_question`).
    #[must_use]
    pub const fn wanted(&self) -> Option<TurnsWanted<'a>> {
        match (self.question, self.conversation_id) {
            (Question::AskedIn(asked), _) => Some(TurnsWanted::Next(asked)),
            (Question::None, Some(conversation)) => Some(TurnsWanted::Newest(conversation)),
            (Question::Unproven, _) | (Question::None, None) => None,
        }
    }

    /// The last of the [`wanted`](Self::wanted) `turns` that proves it, or
    /// where none does, the last that holds its words.
    #[must_use]
    pub fn stands_in<'t>(&self, turns: &'t [StoredTurn], quoting: Quoting) -> Option<Standing<'t>> {
        let answers = !matches!(self.question, Question::None);
        let mut held = None;
        let proven = turns
            .iter()
            .rev()
            .filter(|turn| {
                turn.speaker == self.speaker
                    && (!answers || turn.speaker == SentenceSpeaker::Person)
                    && self
                        .conversation_id
                        .is_none_or(|id| turn.conversation_id == id)
            })
            .filter_map(|turn| {
                let words = as_whole_units(&turn.text, self.words)?;
                Some(Standing {
                    turn,
                    words,
                    proven: proven(turn, words, quoting, true),
                })
            })
            .inspect(|standing| held = held.or(Some(*standing)))
            .find(|standing| standing.proven.is_some());
        proven.or(held)
    }
}

/// The byte of `turn` at which `words`, a slice of its text, start.
pub(crate) fn start_in(turn: &StoredTurn, words: &str) -> usize {
    words.as_ptr() as usize - turn.text.as_ptr() as usize
}

/// Whether `turn` proves `words`, a slice of its text. `answers` says whether
/// the turn answers the question the sentence names, if it names one.
pub(crate) fn proven(
    turn: &StoredTurn,
    words: &str,
    quoting: Quoting,
    answers: bool,
) -> Option<Proven> {
    let start = start_in(turn, words);
    let (before, after) = (&turn.text[..start], &turn.text[start + words.len()..]);
    let at_an_edge = before.trim().is_empty() || after.trim().is_empty();
    let sessions = Sessions::of(turn.writer.via, quoting.writer.via);
    let stands = if turn.may_be_a_piece && at_an_edge {
        Quoted::MayGoOnElsewhere
    } else if sessions == Sessions::Same {
        Quoted::RecordedByQuotingSession
    } else if !answers {
        Quoted::NotTheNextTurn
    } else if turn.occurred_at > quoting.at + OCCURRED_AT_FUTURE_BOUND {
        Quoted::SaidAfterTheDecision
    } else {
        Quoted::StandsInOwnTurn
    };
    (quoted_proof(stands) == SentenceProof::Proven).then(|| Proven {
        turn: turn.memory,
        said_at: SaidAt::of(turn.occurred_at, turn.created_at).known(),
        recorded_apart: sessions.recorded_apart(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::quote::around_anchor;
    use serde_json::{Value, json};

    fn rows(rule: &str) -> Vec<Value> {
        let vectors: Value =
            serde_json::from_str(include_str!("../../tests/ledger_vectors.json")).unwrap();
        vectors[format!("Proxiima.Decisions.{rule}")]
            .as_array()
            .unwrap()
            .clone()
    }

    fn at(minute: i64) -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH + time::Duration::minutes(minute)
    }

    const ME: WriterAttribution = WriterAttribution {
        by: Uuid::from_u128(1),
        via: Some(Uuid::from_u128(10)),
    };
    const CAPTURE: WriterAttribution = WriterAttribution {
        by: ME.by,
        via: Some(Uuid::from_u128(11)),
    };

    /// A turn recorded an hour after it was said.
    fn turn(id: u128, speaker: SentenceSpeaker, minute: i64, text: &str) -> StoredTurn {
        StoredTurn {
            memory: MemoryId::new(Uuid::from_u128(id)),
            writer: CAPTURE,
            speaker,
            conversation_id: "codex/7f3a".into(),
            text: text.into(),
            occurred_at: at(minute),
            created_at: at(minute + 60),
            may_be_a_piece: false,
        }
    }

    const QUOTING: Quoting = Quoting {
        writer: ME,
        at: OffsetDateTime::UNIX_EPOCH,
    };

    /// The row of `quotedProof` for a stored turn that stands so.
    fn stored_as(case: &str) -> (StoredTurn, bool) {
        let text = match case {
            "inNoTurn" => "Make it 20.",
            _ => "Make it 15.",
        };
        let mut stored = turn(1, SentenceSpeaker::Person, 0, text);
        let mut answers = true;
        match case {
            "standsInOwnTurn" | "inNoTurn" => {}
            "mayGoOnElsewhere" => stored.may_be_a_piece = true,
            "recordedByQuotingSession" => stored.writer = ME,
            "notTheNextTurn" => answers = false,
            "saidAfterTheDecision" => {
                stored.occurred_at =
                    QUOTING.at + OCCURRED_AT_FUTURE_BOUND + time::Duration::microseconds(1);
            }
            other => panic!("unknown quote {other}"),
        }
        (stored, answers)
    }

    #[test]
    fn decision_sessions_match_ledger_vectors() {
        let (one, other) = (Some(Uuid::from_u128(1)), Some(Uuid::from_u128(2)));
        for row in rows("recordedApart") {
            let pairs = match row["in"][0].as_str().unwrap() {
                "same" => vec![(one, one)],
                "different" => vec![(one, other)],
                "unattested" => vec![(None, None), (one, None), (None, other)],
                other => panic!("unknown sessions {other}"),
            };
            for (recorded, quoted) in pairs {
                let apart = Sessions::of(recorded, quoted).recorded_apart();
                assert_eq!(row["out"], json!(apart.then_some(true)), "{row}");
            }
        }
    }

    #[test]
    fn decision_quotes_match_ledger_vectors() {
        for row in rows("quotedProof") {
            let (stored, answers) = stored_as(row["in"][0].as_str().unwrap());
            let words = as_whole_units(&stored.text, "Make it 15.");
            let found = words.and_then(|words| proven(&stored, words, QUOTING, answers));
            let proof = if found.is_some() { "proven" } else { "noted" };
            assert_eq!(row["out"], proof, "{row}");
        }
    }

    /// The store asks this function about a noted sentence alone, and leaves
    /// a proven or typed one as it is.
    #[test]
    fn decision_arrivals_match_ledger_vectors() {
        for row in rows("arrive") {
            if row["in"][0] != "noted" {
                assert_eq!(row["out"], row["in"][0], "{row}");
                continue;
            }
            // Only the turn after a question can be the wrong one, so that
            // sentence is an answer, and the store hands over no turn.
            let (stored, next) = stored_as(row["in"][1].as_str().unwrap());
            let quotation = Quotation {
                words: "Make it 15.",
                speaker: SentenceSpeaker::Person,
                conversation_id: Some("codex/7f3a"),
                question: if next {
                    Question::None
                } else {
                    Question::AskedIn(MemoryId::new(Uuid::from_u128(7)))
                },
            };
            let turns: Vec<_> = next.then_some(stored).into_iter().collect();
            let proven = quotation
                .stands_in(&turns, QUOTING)
                .and_then(|standing| standing.proven);
            let proof = if proven.is_some() { "proven" } else { "noted" };
            assert_eq!(row["out"], proof, "{row}");
        }
    }

    #[test]
    fn decision_arrival_answers_match_ledger_vectors() {
        for row in rows("answerProof") {
            let question = match row["in"][0].as_str().unwrap() {
                "proven" => Question::AskedIn(MemoryId::new(Uuid::from_u128(7))),
                "noted" | "typed" => Question::Unproven,
                other => panic!("unknown proof {other}"),
            };
            let quotation = Quotation {
                words: "Make it 15.",
                speaker: SentenceSpeaker::Person,
                conversation_id: Some("codex/7f3a"),
                question,
            };
            // The store hands over the next turn or nothing.
            let (stored, next) = stored_as(row["in"][1].as_str().unwrap());
            let turns: Vec<_> = quotation
                .wanted()
                .filter(|_| next)
                .map(|_| stored)
                .into_iter()
                .collect();
            let proof = match quotation.stands_in(&turns, QUOTING) {
                Some(standing) if standing.proven.is_some() => "proven",
                _ => "noted",
            };
            assert_eq!(row["out"], proof, "{row}");
        }
    }

    #[test]
    fn decision_sentence_inside_a_piece_is_whole() {
        let mut piece = turn(
            1,
            SentenceSpeaker::Person,
            0,
            " make it fifteen. We open at ten.\nThanks ",
        );
        piece.may_be_a_piece = true;
        for (anchor, whole) in [
            ("make it", false),
            ("We open", true),
            ("Thanks", false),
            ("fifteen. We", false),
        ] {
            let words = around_anchor(&piece.text, anchor).unwrap();
            assert_eq!(
                proven(&piece, words, QUOTING, true).is_some(),
                whole,
                "{anchor}"
            );
        }
    }
}
