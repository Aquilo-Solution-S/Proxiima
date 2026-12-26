import Proxiima.ErasureExport

/-! # Erased conversations -/

namespace Proxiima.Erased

/-- A process's own clock against the id it has to pass. Each process makes its ids from its own clock, and one process follows another in a home. -/
inductive OwnClock where
  | ahead
  | atOrBehind
  deriving DecidableEq

/-- Where a message's id stands against the id made at the yes. An erase takes exactly the messages below, also when it is repeated after a restore. -/
inductive Stands where
  /-- The message stays. -/
  | above
  /-- The message goes. -/
  | below
  deriving DecidableEq

/-- What an id is made from. -/
inductive MadeFrom where
  /-- The clock of the process that makes it, and nothing else. -/
  | itsClockAlone
  /-- That clock, and at least one above an id read from the store under the owner's fence. -/
  | theStoreAsItsFloor
  deriving DecidableEq

/-- Where an id made after another stands against that one. -/
def standsAgainstTheEarlier : MadeFrom → OwnClock → Stands
  | .itsClockAlone, .ahead => .above
  | .itsClockAlone, .atOrBehind => .below
  | .theStoreAsItsFloor, .ahead => .above
  | .theStoreAsItsFloor, .atOrBehind => .above

/-- The id made at the yes stands above the highest one the store holds. The owner's fence is taken exclusively first, so no write is under way. -/
def idOfTheYes : MadeFrom := .theStoreAsItsFloor

/-- A later message of an erased conversation gets an id above the one of its yes, which the write reads with the conversation's row after taking the owner's fence. -/
def idOfALaterMessage : MadeFrom := .theStoreAsItsFloor

/-- A message stored after the yes stays, however slow the clock of the process that stored it. -/
theorem what_is_stored_after_the_yes_stays (clock : OwnClock) :
    standsAgainstTheEarlier idOfALaterMessage clock = .above := by
  cases clock <;> decide

/-- The id of the yes passes every message stored before it, however slow the clock of the process that makes it, so each of them goes. -/
theorem the_yes_passes_what_was_stored_before (clock : OwnClock) :
    standsAgainstTheEarlier idOfTheYes clock = .above := by
  cases clock <;> decide

/-- Where the time inside `until_t` stands against the database clock at the yes. Another process whose clock ran fast can put the store's highest id ahead of real time, pulling `until_t` ahead with it. -/
inductive IdAgainstClock where
  /-- `until_t`'s embedded time is at or behind the database clock. -/
  | atOrBehind
  /-- `until_t`'s embedded time ran ahead of the database clock because an earlier writer's clock was fast. -/
  | ahead
  deriving DecidableEq

/-- Which clock judges whether a new message in an erased conversation was said before the yes (`said_at < said_until`). -/
inductive YesClock where
  /-- The time embedded inside `until_t`. -/
  | timeInTheId
  /-- The database's `clock_timestamp()` recorded beside `until_t` in `said_until`. -/
  | theStoresClock
  deriving DecidableEq

/-- What a store knows of a message that arrives. -/
inductive Arrives where
  /-- No conversation of this id was erased in this space, and its key is new. -/
  | newInAConversationNeverErased
  /-- Its key stands beside a stored message. -/
  | storedAlready
  /-- Its key is one of an erased message, whatever conversation it now names: a copy that a fork carries has the key of its original. -/
  | underAnErasedMessagesKey
  /-- Its key is new, its conversation was erased, and it was said before the yes: older days sent later, a batch that came too late, or the same words under another key. -/
  | saidBeforeTheYes
  /-- Its key is new, its conversation was erased, and it was said after the yes. -/
  | saidAfterTheYes
  /-- Its key is new, its conversation was erased, and its tool gives no time. -/
  | withNoTimeInAnErasedConversation
  deriving DecidableEq

/-- What the store does with a message that arrives. -/
inductive Answered where
  | stored
  | asStoredBefore
  /-- A word of its own for this one message (`{"erased": true}` without a handle); the rest of its batch is stored. -/
  | erased
  deriving DecidableEq

/-- An erased message is never stored again, and a conversation its person goes on with is stored from there. A message without a time is stored: refusing it would close such a conversation for good. -/
def answers : Arrives → Answered
  | .newInAConversationNeverErased => .stored
  | .storedAlready => .asStoredBefore
  | .underAnErasedMessagesKey => .erased
  | .saidBeforeTheYes => .erased
  | .saidAfterTheYes => .stored
  | .withNoTimeInAnErasedConversation => .stored

/-- Nothing that was said and dated before the yes comes back, whether or not it had arrived by then. -/
theorem what_was_said_before_the_yes_stays_away :
    answers .underAnErasedMessagesKey = .erased ∧ answers .saidBeforeTheYes = .erased := by
  decide

/-- An erased conversation is not closed. -/
theorem an_erased_conversation_can_go_on :
    answers .saidAfterTheYes = .stored ∧ answers .withNoTimeInAnErasedConversation = .stored := by
  decide

/-- Only what an erase reached is refused. -/
theorem no_other_conversation_loses_a_message :
    answers .newInAConversationNeverErased = .stored ∧ answers .storedAlready = .asStoredBefore := by
  decide

/-- Whether a new message genuinely said right after the yes is stored or wrongly refused as pre-yes. -/
def afterYesJudgedBy : YesClock → IdAgainstClock → Answered
  | .timeInTheId, .atOrBehind => .stored
  | .timeInTheId, .ahead => .erased
  | .theStoresClock, .atOrBehind => .stored
  | .theStoresClock, .ahead => .stored

/-- "Said before the yes" is judged against the database clock recorded in `said_until`, never against the time inside `until_t`. -/
def beforeTheYesIsJudgedBy : YesClock := .theStoresClock

/-- A message genuinely said right after the yes is stored even when `until_t` ran ahead of the database clock. -/
theorem a_message_after_the_yes_is_not_refused_by_a_fast_id (idClock : IdAgainstClock) :
    afterYesJudgedBy beforeTheYesIsJudgedBy idClock = .stored := by
  cases idClock <;> decide

/-- What the store keeps of an erase for as long as the space exists. -/
inductive Kept where
  /-- The digest of each erased message's request key, and one row for the conversation with the id and store clock time made at the yes. No words, no title. -/
  | itsKeysAndTheYes
  /-- Its keys alone: a message that had not arrived has none, so older days sent later would bring the conversation back. -/
  | itsKeysAlone
  /-- That the conversation is closed: its person could never take it up again. -/
  | thatItIsClosed
  | nothing
  deriving DecidableEq

/-- Aged turns leave no trace: their person may choose a longer time and send them again, and one sent again before that goes with the next sweep. -/
def keptOfAnErase : Proxiima.ErasureExport.EraseCause → Kept
  | .personDeleted .leave | .personDeleted .takeBack => .itsKeysAndTheYes
  | .aged => .nothing

/-- What a person erased is remembered whole, and what aged is not remembered. -/
theorem only_a_persons_erase_is_remembered (cause : Proxiima.ErasureExport.EraseCause) :
    (keptOfAnErase cause = .itsKeysAndTheYes ↔ cause ≠ .aged)
      ∧ (keptOfAnErase cause = .nothing ↔ cause = .aged) := by
  cases cause with
  | aged => decide
  | personDeleted words => cases words <;> decide

/-- Where an id stands against the erase bound of one conversation (`until`). -/
inductive BoundSide where
  | belowBound
  | fromBoundOn
  deriving DecidableEq

/-- Where the stored turn of a sentence carrying this conversation's id stands against the erase bound, if a turn is recorded on the original row. -/
inductive TurnAgainstBound where
  /-- No turn is recorded yet; only `noted_in` exists. -/
  | noTurn
  /-- The turn's id is below the bound. -/
  | belowBound
  /-- The turn's id is at or above the bound. -/
  | fromBoundOn
  deriving DecidableEq

/-- For "one conversation, below this id", a sentence carrying this conversation's id is judged by the id with which its words first belonged to the conversation: the earlier of its stored turn's id and the memory id in which it was first noted with that conversation's id (`LEAST(turn, noted_in)`), or `noted_in` alone while `turn` is empty. A correction leaves `noted_in` unchanged, and a later proof sets only `turn` without changing `noted_in`. -/
def earlierAgainstBound : TurnAgainstBound → BoundSide → BoundSide
  | .belowBound, .belowBound | .belowBound, .fromBoundOn
  | .fromBoundOn, .belowBound | .noTurn, .belowBound => .belowBound
  | .fromBoundOn, .fromBoundOn | .noTurn, .fromBoundOn => .fromBoundOn

/-- Being proven later moves no sentence into or out of a deletion: a turn stored after the sentence was noted stands at or after `notedIn`. -/
theorem late_proof_moves_no_sentence (notedIn : BoundSide) (laterTurn : TurnAgainstBound)
    (hasTurn : laterTurn ≠ .noTurn)
    (notEarlier : notedIn = .fromBoundOn → laterTurn = .fromBoundOn) :
    earlierAgainstBound laterTurn notedIn = earlierAgainstBound .noTurn notedIn := by
  cases notedIn <;> cases laterTurn <;> simp_all [earlierAgainstBound]

/-- No sentence outlives its erased turn. -/
theorem no_sentence_outlives_its_erased_turn (notedIn : BoundSide) :
    earlierAgainstBound .belowBound notedIn = .belowBound := by
  cases notedIn <;> rfl

/-- A sentence whose turn and first noting are both from the bound on stays. -/
theorem a_sentence_from_the_bound_on_stays (turn : TurnAgainstBound) (after : turn ≠ .belowBound) :
    earlierAgainstBound turn .fromBoundOn = .fromBoundOn := by
  cases turn <;> first | exact absurd rfl after | rfl

end Proxiima.Erased
