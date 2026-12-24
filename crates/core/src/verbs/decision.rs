//! What a decision's write and its why read take from the store beside the
//! memory itself.

use crate::{MemoryId, Sentence, SentenceSpeaker, WriterAttribution};

/// The most turns of one conversation a quote is looked for in.
pub const CONVERSATION_WINDOW: u32 = crate::ledger!(Proxiima.Decisions.conversationWindow);

/// The stored turns a quote is looked for in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnsWanted<'a> {
    /// The newest turns of this conversation.
    Newest(&'a str),
    Turn(MemoryId),
    /// The one turn directly after this one in its conversation, an agent's
    /// turn before a person's of the same time. None when
    /// that turn is forgotten, in another space, or recorded by somebody else.
    Next(MemoryId),
}

/// A live conversation turn the caller recorded in their own space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredTurn {
    pub memory: MemoryId,
    pub writer: WriterAttribution,
    pub speaker: SentenceSpeaker,
    pub conversation_id: String,
    pub text: String,
    pub occurred_at: time::OffsetDateTime,
    pub created_at: time::OffsetDateTime,
    /// Whether another turn, a forgotten one or one the caller moved to
    /// another space included, may hold the rest of the message
    /// (`Proxiima.Decisions.mayHoldTheRest`).
    pub may_be_a_piece: bool,
}

/// What the store holds around one memory a reader was admitted to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WhyRows {
    /// The space that holds it, `None` when the reader sees the memory only
    /// through a Goal.
    pub space: Option<SpaceKind>,
    /// The version before it. Never read without the space.
    pub previous: Option<PreviousVersion>,
    /// `None` for a memory that is no decision.
    pub decision: Option<DecisionRows>,
    /// The reader's own private correction of this version, newest first.
    pub correction: Option<OwnCorrection>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpaceKind {
    Personal,
    Group,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviousVersion {
    Live(MemoryId),
    Forgotten,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnCorrection {
    pub memory: MemoryId,
    pub statement: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DecisionRows {
    pub corrects: Option<MemoryId>,
    /// How many sentences the version rests on.
    pub sentence_count: usize,
    /// Every one of them, in no order. Empty for a reader who sees the
    /// decision through a Goal alone.
    pub sentences: Vec<SentenceRow>,
}

/// One sentence of a decision, with what the reader may read of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentenceRow {
    pub slot: uuid::Uuid,
    /// The row that follows the decision, `None` when it is blank or the
    /// reader does not read the space that holds it.
    pub given: Option<Sentence>,
    /// The original, for its sayer alone.
    pub original: Option<Original>,
}

// `Proxiima.Decisions.Original`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Original {
    Held(SentenceOriginal),
    Deleted,
}

// `Proxiima.Decisions.Shown`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown<'a> {
    Words(&'a Sentence),
    Deleted,
    CountOnly,
}

impl<'a> Shown<'a> {
    #[must_use]
    pub const fn words(self) -> Option<&'a Sentence> {
        match self {
            Self::Words(sentence) => Some(sentence),
            Self::Deleted | Self::CountOnly => None,
        }
    }
}

impl SentenceRow {
    /// The sentence as this reader gets it. `Proxiima.Decisions.shows`,
    /// `Proxiima.Decisions.others_learn_only_a_count`.
    #[must_use]
    pub const fn shown(&self) -> Shown<'_> {
        match (&self.original, &self.given) {
            (Some(Original::Held(original)), _) => Shown::Words(&original.sentence),
            (_, Some(given)) => Shown::Words(given),
            (Some(Original::Deleted), None) => Shown::Deleted,
            (None, None) => Shown::CountOnly,
        }
    }

    /// The original its sayer still holds.
    #[must_use]
    pub const fn held(&self) -> Option<&SentenceOriginal> {
        match &self.original {
            Some(Original::Held(original)) => Some(original),
            Some(Original::Deleted) | None => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentenceOriginal {
    pub sentence: Sentence,
    pub given: bool,
    pub turn: Option<MemoryId>,
    pub conversation_id: Option<String>,
    pub turn_stored: bool,
}
