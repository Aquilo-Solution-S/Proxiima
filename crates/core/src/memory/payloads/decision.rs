use crate::{
    ConversationTool, DurablePayloadBuilder, FactPayload, KeyField, MemoryId, PayloadDisplay,
    PayloadKeyBuilder, PayloadProjection, Speaker,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// A decision, with the sentences it rests on.
///
/// Every reader of the memory gets the statement. The sentences are read apart,
/// by the why and by a recall, which show each reader the ones they may read, so
/// [`Self::basis`] never leaves with the payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DecisionV1 {
    /// What was decided.
    pub statement: String,
    /// What a write stores beside the statement. Empty on every read.
    #[serde(skip)]
    pub basis: DecisionBasis,
}

/// What a version of a decision rests on, as its write stores it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DecisionBasis {
    /// The group's version a private correction names.
    pub corrects: Option<MemoryId>,
    /// The sentences kept from the version this one follows, by slot.
    pub kept: Vec<uuid::Uuid>,
    pub new: Vec<NewSentence>,
}

/// A sentence this version introduces. Its slot is random and names it for
/// good, so no id tells when it was said or written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSentence {
    pub slot: uuid::Uuid,
    /// For the original alone.
    pub place: SentencePlace,
    pub sentence: Sentence,
    /// The stored turn the words were read in, whether it proves them or not.
    /// It must still stand when the decision commits.
    pub turn: Option<MemoryId>,
    /// The conversation the words were said in, for the original alone.
    pub conversation_id: Option<String>,
}

impl NewSentence {
    /// The stored turn that proves the words, for the original alone.
    #[must_use]
    pub const fn proving_turn(&self) -> Option<MemoryId> {
        match self.sentence.proof {
            SentenceProof::Proven => self.turn,
            SentenceProof::Noted | SentenceProof::Typed => None,
        }
    }
}

/// Where a sentence stands in the order said: its time, its turn and the byte
/// it starts at. It is kept with the original for good and is the sayer's
/// alone, for it tells when the sentence was said and in which turn. The row
/// that follows the decision has a plain number instead.
///
/// The parts have one width each and sort as their bytes do, so Rust and a
/// `bytea` column agree, and a longer place stands behind its own beginning
/// (`Causa.Decisions.place`, `Causa.Decisions.an_earlier_turn_comes_first`,
/// `Causa.Decisions.a_turn_reads_in_its_own_order`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct SentencePlace(Vec<u8>);

impl SentencePlace {
    /// `turn` is the stored turn that proves the words, and `start` the byte
    /// of it they start at. Without one, `moment` is when they were written
    /// down and `start` their number in the call
    /// (`Proxiima.Decisions.placedBy`). Two calls of one microsecond can give
    /// one place, and such sentences stand by their slots.
    ///
    /// # Panics
    ///
    /// Panics for a start behind four gigabytes, which no turn has.
    #[must_use]
    pub fn new(moment: time::OffsetDateTime, turn: Option<MemoryId>, start: usize) -> Self {
        // The time as PostgreSQL counts it, in microseconds since 2000, so
        // every stored one fits. The turned sign bit sorts the times before
        // 2000 first.
        const EPOCH: i128 = 946_684_800_000_000;
        let moment = (moment.unix_timestamp_nanos().div_euclid(1000) - EPOCH)
            .clamp(i64::MIN.into(), i64::MAX.into());
        let moment = i64::try_from(moment).expect("clamped").cast_unsigned() ^ (1 << 63);
        let turn = turn.map_or(uuid::Uuid::nil(), MemoryId::into_inner);
        let start = u32::try_from(start).expect("a turn is shorter");
        let parts = [
            &moment.to_be_bytes()[..],
            turn.as_bytes(),
            &start.to_be_bytes(),
        ];
        Self(parts.concat())
    }

    /// The place of an answer that would stand here by itself: directly behind
    /// its question where that is not earlier
    /// (`Causa.Decisions.an_answer_follows_its_question`,
    /// `Causa.Decisions.only_answers_stand_between`).
    #[must_use]
    pub fn answering(self, question: &Self) -> Self {
        if self > *question {
            self
        } else {
            Self([&question.0[..], &self.0].concat())
        }
    }

    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

/// One sentence, as a reader who may read it gets it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sentence {
    pub words: String,
    pub speaker: SentenceSpeaker,
    pub proof: SentenceProof,
    /// When it was said, or `None` where nobody supplied the time.
    pub said_at: Option<time::OffsetDateTime>,
    pub tool: ConversationTool,
    /// The slot of the question it answers.
    pub answers: Option<uuid::Uuid>,
    /// Whether two attested sessions recorded and quoted it.
    pub recorded_apart: bool,
}

/// Who said a sentence, as the recorder of its turn declared it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SentenceSpeaker {
    Person,
    Agent,
}

impl SentenceSpeaker {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Agent => "agent",
        }
    }

    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        [Self::Person, Self::Agent]
            .into_iter()
            .find(|speaker| speaker.as_str() == name)
    }
}

impl From<&Speaker> for SentenceSpeaker {
    fn from(speaker: &Speaker) -> Self {
        match speaker {
            Speaker::User => Self::Person,
            Speaker::Agent => Self::Agent,
        }
    }
}

/// `Proxiima.Decisions.Proof`. It never says who said the sentence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SentenceProof {
    /// The sentence stands in a stored turn.
    Proven,
    /// The agent wrote it down and no stored turn holds it.
    Noted,
    /// The person typed it into the card, attested by the host.
    Typed,
}

impl SentenceProof {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Proven => "proven",
            Self::Noted => "noted",
            Self::Typed => "typed",
        }
    }

    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        [Self::Proven, Self::Noted, Self::Typed]
            .into_iter()
            .find(|proof| proof.as_str() == name)
    }
}

impl FactPayload for DecisionV1 {
    const SCHEMA_ID: &'static str = "core/decision-v1";
    const SCHEMA_VERSION: u32 = 1;

    fn receipt_key(&self) -> Vec<u8> {
        let mut key = PayloadKeyBuilder::new(Self::SCHEMA_ID, Self::SCHEMA_VERSION);
        key.field_str("statement", &self.statement);
        key.finish()
    }

    fn render(&self) -> String {
        self.statement.clone()
    }

    fn sidecar_table() -> Option<&'static str> {
        Some("proxiima_core.decision_v1")
    }
}

impl PayloadProjection for DecisionV1 {
    const KEY_FIELDS: &'static [KeyField<Self>] = &[];

    /// The statement alone: a sentence reaches neither a sketch nor a hit.
    fn display(&self) -> PayloadDisplay {
        PayloadDisplay {
            title: Some(crate::cut_title(&self.statement)),
            body: Some(self.statement.clone()),
            sketch: Some(self.statement.clone()),
            ..PayloadDisplay::default()
        }
    }

    fn durable(&self) -> Result<crate::DurablePayload, String> {
        let mut fields = DurablePayloadBuilder::new();
        fields.field("statement", &self.statement)?;
        Ok(fields.finish())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decision_payload_holds_no_sentence_and_no_corrected_version() {
        let value = DecisionV1 {
            statement: "Pickup slots are 15 minutes".into(),
            basis: DecisionBasis {
                corrects: Some(MemoryId::new(uuid::Uuid::from_u128(7))),
                kept: vec![uuid::Uuid::from_u128(8)],
                new: Vec::new(),
            },
        };
        let wire = serde_json::json!({"statement": "Pickup slots are 15 minutes"});
        assert_eq!(serde_json::to_value(&value).unwrap(), wire);
        assert_eq!(
            value.durable().unwrap().canonical_bytes(),
            crate::canonical_json_bytes(&wire)
        );
        let read: DecisionV1 = serde_json::from_value(wire).unwrap();
        assert_eq!(read.basis, DecisionBasis::default());
    }

    /// The bytes of a place sort as its time, its turn and its start do, over
    /// every date a stored turn can have.
    #[test]
    fn decision_places_sort_by_time_turn_and_start() {
        use time::{Duration, OffsetDateTime};
        // What a `timestamptz` holds.
        let [first, last] = [-210_866_803_200, 9_224_318_015_999]
            .map(|second| OffsetDateTime::from_unix_timestamp(second).unwrap());
        let said = OffsetDateTime::from_unix_timestamp(1_772_442_060).unwrap();
        let one = Duration::microseconds(1);
        let mut sorted = Vec::new();
        for moment in [
            first,
            first + one,
            OffsetDateTime::UNIX_EPOCH - one,
            OffsetDateTime::UNIX_EPOCH,
            said,
            said + one,
            said + one * 2,
            last - one,
            last,
        ] {
            for turn in [None, Some(1), Some(2), Some(u128::MAX)] {
                let turn = turn.map(|turn| MemoryId::new(uuid::Uuid::from_u128(turn)));
                for start in [0, 1, 255, 256, 80_000] {
                    sorted.push(SentencePlace::new(moment, turn, start));
                }
            }
        }
        assert!(sorted.is_sorted_by(|one, other| one < other));

        // Every place that comes earlier follows its question directly.
        for (at, question) in sorted.iter().enumerate() {
            let next = sorted.get(at + 1);
            for own in &sorted {
                let place = own.clone().answering(question);
                assert!(*question < place);
                if own <= question {
                    assert!(next.is_none_or(|next| place < *next));
                } else {
                    assert_eq!(place, *own);
                }
            }
        }
    }

    #[test]
    fn decision_proofs_match_ledger_vectors() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../tests/ledger_vectors.json")).unwrap();
        for row in vectors["Proxiima.Decisions.quotedProof"]
            .as_array()
            .unwrap()
        {
            let name = row["out"].as_str().unwrap();
            assert_eq!(
                SentenceProof::parse(name).map(SentenceProof::as_str),
                Some(name)
            );
        }
    }
}
