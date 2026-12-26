//! What a decision's write and its why read take from the store beside the
//! memory itself.

use crate::{MemoryId, OwnerId, Sentence, SentenceSpeaker, WriterAttribution};

pub use crate::memory::proof::{Proven, Question, Quotation, Quoting, Standing};

/// The most turns of one conversation a quote is looked for in.
pub const CONVERSATION_WINDOW: u32 = crate::ledger!(Proxiima.Decisions.conversationWindow);

/// The stored turns a quote is looked for in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnsWanted<'a> {
    /// The newest turns of this conversation.
    Newest(&'a str),
    Turn(MemoryId),
    /// The one turn directly after this one in its conversation, an agent's
    /// turn before a person's of the same supplied time. None when that turn
    /// is forgotten, in another space, or recorded by somebody else.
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
    /// Every sentence the version rests on, also those the reader may not
    /// read. Those they have words of stand first and in the order said
    /// (`Causa.Decisions.every_read_is_in_the_order_said`).
    pub sentences: Vec<SentenceRow>,
}

/// One sentence of a decision, with what the reader may read of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentenceRow {
    pub slot: uuid::Uuid,
    /// The decision that holds the sentence, `None` when the reader does not
    /// read its space. Another decision can list the sentence too.
    pub home: Option<SentenceHome>,
    /// The row that follows the decision, `None` when it is blank or the
    /// reader does not read the space that holds it.
    pub given: Option<Sentence>,
    /// The original, for its sayer alone.
    pub original: Option<Original>,
}

/// Where the row of a sentence is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SentenceHome {
    pub space: OwnerId,
    pub series: uuid::Uuid,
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

/// How a stored turn points at an answer another agent gave elsewhere. The
/// words name a conversation, so a sentence with one of them stays with its
/// sayer.
const OTHER_CONVERSATION: &str = "[copy of an answer in ";

/// Why a sentence cannot be given to a group.
// `Proxiima.Decisions.give`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GiveRefusal {
    /// The caller did not say it, or the decision has no such sentence.
    NotTheSayer,
    /// It belongs to a decision that another space holds, and is given there.
    HeldElsewhere,
    /// The caller deleted its words.
    SentenceGone,
    /// Its words name another conversation.
    NamesOtherConversation,
    /// The group would not have the question it answers.
    QuestionNotGiven,
}

/// Whether a sentence can be given, from its original as the caller holds it,
/// whether the group holds its row, or gets it with the decision, and whether
/// the group has, or gets with it, the question it answers. The preview, the
/// share and the later giving all ask here.
/// `Proxiima.Decisions.only_ones_own_words_are_given`,
/// `Proxiima.Decisions.only_the_sayer_gives`,
/// `Proxiima.Decisions.an_answer_waits_for_its_question`.
///
/// # Errors
///
/// What stands in the way.
pub fn may_give(
    original: Option<&Original>,
    held_there: bool,
    question_given: impl FnOnce(uuid::Uuid) -> bool,
) -> Result<(), GiveRefusal> {
    match original {
        None => Err(GiveRefusal::NotTheSayer),
        Some(_) if !held_there => Err(GiveRefusal::HeldElsewhere),
        Some(Original::Deleted) => Err(GiveRefusal::SentenceGone),
        Some(Original::Held(original)) => {
            if original.sentence.words.contains(OTHER_CONVERSATION) {
                return Err(GiveRefusal::NamesOtherConversation);
            }
            match original.sentence.answers {
                // `Proxiima.Decisions.keepsAnswer`.
                Some(question) if !question_given(question) => Err(GiveRefusal::QuestionNotGiven),
                _ => Ok(()),
            }
        }
    }
}

/// Which of a caller's sentences of one version its group has from now on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GivenChange<'a> {
    /// These and no other. `Proxiima.Decisions.afterShare`.
    Exactly(&'a [uuid::Uuid]),
    /// These beside the ones it has.
    Also(&'a [uuid::Uuid]),
}

/// One sentence that cannot be given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GiveRefused {
    pub sentence: uuid::Uuid,
    pub why: GiveRefusal,
}

/// What a group has of a caller's sentences of one version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Given {
    pub given: usize,
    pub withheld: usize,
    /// Whether the call changed it.
    pub changed: bool,
}

/// What the store did with a [`GivenChange`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GiveOutcome {
    Set(Given),
    /// Nothing was written.
    Refused(Vec<GiveRefused>),
    /// No group holds the decision, so there is nobody to give to.
    NotWithAGroup,
}

/// What the store did with a share of a decision out of the caller's space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareOutcome {
    Shared(Given),
    /// Nothing was written.
    Refused(Vec<GiveRefused>),
    /// The version named is no longer the newest one.
    HeadMoved(MemoryId),
    /// The decision left the caller's space meanwhile.
    NotInOwnSpace,
    /// The destination is no group the store knows.
    NotAGroup,
    /// A current Goal rests on a version of the private correction, which
    /// the group's decision would replace.
    GoalRestsOnIt,
}

/// What a preview of a share tells beside the sentences.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShareFacts {
    /// The statements of the versions before the named one, the newest first,
    /// `None` for a forgotten one. All of them go along.
    pub earlier: Vec<Option<String>>,
    /// Whether a current Goal names a version of the series as its evidence.
    pub goal_rests_on_it: bool,
    /// Whether the destination holds as many memories as its cap allows.
    pub space_full: bool,
}

/// A private correction that joined the series of the group's decision it
/// corrects (`Proxiima.Decisions.joinOrder`).
#[derive(Debug, Clone, Copy)]
pub struct CorrectionJoin<'a> {
    /// The newest version of the private correction.
    pub private: MemoryId,
    /// The version the group's series got from it in the same transaction.
    pub joined: MemoryId,
    pub give: &'a [uuid::Uuid],
}
