import Proxiima.Edges
import Proxiima.Memory
import Proxiima.OwnerAuthority
import Proxiima.Search

/-! # Decisions -/

namespace Proxiima.Decisions

/-- The most sentences one version of a decision rests on, the kept ones included. -/
def sentenceMax : Nat := 8

/-- The longest sentence in characters. -/
def sentenceMaxChars : Nat := 1000

/-- The most stored turns of one conversation a quoted sentence is looked for in. -/
def conversationWindow : Nat := 500

/-- The most later uses of a memory one why answer lists. A longer list is cut and says so. -/
def cameOfMax : Nat := 20

/-- The words after which a full stop is no sure end, in lower case and with a space between two. -/
def shortForms : String :=
  "approx ca etc vs dr mr mrs ms prof st fr hr nr bzw evtl ggf inkl max min usw tel str"

/-- What stands before a full stop, back to white space or an opening bracket. -/
inductive WordBefore where
  | plain
  /-- It has a full stop inside, as "e.g". -/
  | innerStop
  /-- One character, or none. -/
  | oneCharacter
  /-- A number of at most three digits, as in a date or a long list. -/
  | shortNumber
  /-- A word of `shortForms`. -/
  | shortForm
  deriving DecidableEq

/-- The mark that may end a sentence. -/
inductive EndMark where
  /-- An exclamation mark, a question mark or an ellipsis. -/
  | sure
  | fullStop (word : WordBefore)
  deriving DecidableEq

/-- What follows the mark and its closing quotes and brackets. -/
inductive TextAfter where
  /-- No white space. The end of the text needs no mark. -/
  | noSpace
  /-- White space and nothing else. -/
  | nothing
  | lowercase
  | digit
  /-- The start of a list item: a sign that opens no sentence, or a number or letter with a full stop, a colon or a bracket after it. -/
  | listItem
  | other
  deriving DecidableEq

/-- Whether a unit of quotation ends at a mark. A doubtful full stop ends none, and a list item stays with the sentence that introduces its list. -/
def endsUnit : EndMark → TextAfter → Bool
  | .sure, .nothing | .sure, .digit | .sure, .other => true
  | .fullStop .plain, .nothing | .fullStop .plain, .other => true
  | .fullStop .innerStop, .nothing | .fullStop .oneCharacter, .nothing
  | .fullStop .shortNumber, .nothing | .fullStop .shortForm, .nothing => true
  | .sure, .noSpace | .sure, .lowercase | .sure, .listItem => false
  | .fullStop .plain, .noSpace | .fullStop .plain, .lowercase | .fullStop .plain, .digit
  | .fullStop .plain, .listItem => false
  | .fullStop .innerStop, .noSpace | .fullStop .innerStop, .lowercase | .fullStop .innerStop, .digit
  | .fullStop .innerStop, .listItem | .fullStop .innerStop, .other => false
  | .fullStop .oneCharacter, .noSpace | .fullStop .oneCharacter, .lowercase
  | .fullStop .oneCharacter, .digit | .fullStop .oneCharacter, .listItem
  | .fullStop .oneCharacter, .other => false
  | .fullStop .shortNumber, .noSpace | .fullStop .shortNumber, .lowercase
  | .fullStop .shortNumber, .digit | .fullStop .shortNumber, .listItem
  | .fullStop .shortNumber, .other => false
  | .fullStop .shortForm, .noSpace | .fullStop .shortForm, .lowercase | .fullStop .shortForm, .digit
  | .fullStop .shortForm, .listItem | .fullStop .shortForm, .other => false

/-- A full stop ends a unit only where a sure mark would, so doubt can join sentences and never cut one. -/
theorem doubt_only_joins (word : WordBefore) (after : TextAfter) :
    endsUnit (.fullStop word) after = true → endsUnit .sure after = true := by
  cases word <;> cases after <;> decide

/-- A list is never quoted without the sentence that introduces it. -/
theorem a_list_stays_with_its_introduction (mark : EndMark) : endsUnit mark .listItem = false := by
  cases mark with
  | sure => rfl
  | fullStop word => cases word <;> rfl

/-- When another turn of the conversation was said, seen from a stored turn. -/
inductive OtherTurn where
  /-- At the same supplied time, as the pieces of one long message are stored. -/
  | sameTime
  /-- Next to it in the order said, and one of the two has no supplied time. -/
  | nextToItUntimed
  | apart
  deriving DecidableEq

/-- Whether the other turn may hold the rest of the message. A forgotten turn counts like a stored one, and so does one the caller recorded that another space they read holds now. The pieces may be stored in any order. -/
def mayHoldTheRest : (sameSpeaker : Bool) → OtherTurn → Bool
  | true, .sameTime | true, .nextToItUntimed => true
  | true, .apart | false, .sameTime | false, .nextToItUntimed | false, .apart => false

/-- Without the two times nobody can tell that a message is complete. -/
theorem an_unknown_time_leaves_a_doubt : mayHoldTheRest true .nextToItUntimed = true := rfl

/-- What a reader is told about where a sentence comes from. It never says who said it. -/
inductive Proof where
  /-- The words stand in a stored turn. -/
  | proven
  /-- An agent wrote the words down and no stored turn holds them. -/
  | noted
  /-- The person typed the words into a card, attested by the host. -/
  | typed
  deriving DecidableEq

/-- How a sentence an agent quotes stands to the stored turns. -/
inductive Quoted where
  /-- Whole units inside one turn of the caller's own space, which the caller recorded. -/
  | standsInOwnTurn
  /-- No such turn holds the words as whole units. -/
  | inNoTurn
  /-- They touch an edge of their turn, and another turn may hold the rest (`mayHoldTheRest`). -/
  | mayGoOnElsewhere
  /-- The turn was recorded by the attested session that quotes it. -/
  | recordedByQuotingSession
  /-- An answer from another turn than the person's directly after its question. Any other turn between them breaks the link, also an agent's turn with the same time as the answer, a forgotten one and one the caller recorded that another space they read holds now. -/
  | notTheNextTurn
  deriving DecidableEq

/-- The proof an agent's sentence gets. -/
def quotedProof : Quoted → Proof
  | .standsInOwnTurn => .proven
  | .inNoTurn | .mayGoOnElsewhere | .recordedByQuotingSession | .notTheNextTurn => .noted

/-- Only a stored unit is proven: what may go on in another turn, a turn the quoting session recorded itself and a "Yes." to another question all prove nothing. -/
theorem only_a_stored_unit_is_proven (quoted : Quoted) :
    quotedProof quoted = .proven ↔ quoted = .standsInOwnTurn := by
  cases quoted <;> decide

/-- No agent can pass its own words off as typed by the person. -/
theorem an_agent_cannot_mark_typed (quoted : Quoted) : quotedProof quoted ≠ .typed := by
  cases quoted <;> decide

/-- What became of a stored turn between the moment a sentence was read in it and the commit of the decision. -/
inductive TurnAtCommit where
  | stands
  | forgotten
  /-- The turn is erased, by its person or by age. -/
  | erased
  deriving DecidableEq

/-- What the write does with a sentence that was read in a stored turn, whether the turn proves it or not. -/
inductive ReadSentenceEnd where
  | writtenAsRead
  | writtenAsNoted
  /-- The whole call is refused with `turn_not_usable` and stores nothing. -/
  | callRefused
  deriving DecidableEq

/-- Words read in a turn are written only while that turn stands. -/
def readSentenceEnd : TurnAtCommit → ReadSentenceEnd
  | .stands => .writtenAsRead
  | .forgotten | .erased => .callRefused

/-- The words of a turn that was deleted meanwhile come back in no form, as noted ones neither. -/
theorem a_lost_turn_stores_nothing (turn : TurnAtCommit) (lost : turn ≠ .stands) :
    readSentenceEnd turn = .callRefused := by
  cases turn <;> first | exact absurd rfl lost | rfl

/-- The look before the commit takes nothing from a sentence whose turn stands. -/
theorem a_standing_turn_changes_nothing : readSentenceEnd .stands = .writtenAsRead := rfl

/-- The steps of `core_decide` that touch the turns it quotes. -/
inductive DecideStep where
  /-- Before the write transaction, without a lock. -/
  | readTurns
  /-- The person's owner fence, shared. An erase of a conversation's turns holds it exclusively until it commits. -/
  | holdOwnerFence
  /-- Read again which of the turns stand, and hold those until the commit (`readSentenceEnd`). An erase by source holds the fence only shared, so this step waits for it. -/
  | holdTurns
  | writeSentences
  deriving DecidableEq

/-- Steps of a decision's write, in order. All but the first are one transaction. -/
def decideOrder : List DecideStep := [.readTurns, .holdOwnerFence, .holdTurns, .writeSentences]

/-- The attested sessions of the call that recorded a turn and the call that quotes it. -/
inductive Sessions where
  | same
  | different
  /-- A host attested one of them or none. -/
  | unattested
  deriving DecidableEq

/-- What a reader is told about the two sessions: `true`, or nothing. -/
def recordedApart : Sessions → Option Bool
  | .different => some true
  | .same | .unattested => none

/-- Without two attested sessions the reader is told nothing. -/
theorem an_unattested_session_is_not_called_apart : recordedApart .unattested = none := rfl

/-- The moment a sentence has its place by. It is kept with the original from the write on and never changes. -/
inductive Moment where
  /-- When its stored turn was said. -/
  | said
  /-- When it was written down. Nobody knows when it was said. -/
  | noted
  deriving DecidableEq

/-- What places a sentence among the others. An answer never stands before its question. -/
def placedBy : Proof → Moment
  | .proven => .said
  | .noted | .typed => .noted

/-- Words that no stored turn holds take their place when they are written down, and never one before something said earlier. -/
theorem only_a_stored_turn_dates_a_sentence (proof : Proof) :
    placedBy proof = .said ↔ proof = .proven := by
  cases proof <;> decide

/-- What `supersedes` names in a decision write. -/
inductive Superseded where
  | nothing
  | ownHead
  | ownOlder
  | groupHead
  | groupOlder
  deriving DecidableEq

/-- What a decision write does. Every row it writes belongs to the caller's own space. -/
inductive DecisionWrite where
  | startSeries
  | appendToOwnSeries
  /-- Start a private series that names the group's version it corrects. The group's series stays as it is. -/
  | correctPrivately
  | refuseMovedHead
  deriving DecidableEq

/-- A decision of a group is corrected privately, and a version that is no longer the head is not corrected at all. -/
def decisionWrite : Superseded → DecisionWrite
  | .nothing => .startSeries
  | .ownHead => .appendToOwnSeries
  | .groupHead => .correctPrivately
  | .ownOlder | .groupOlder => .refuseMovedHead

/-- Only the caller's own series gets another version, so a group reads nothing new before somebody shares. -/
theorem a_write_without_a_share_changes_nothing_a_group_reads (named : Superseded) :
    decisionWrite named = .appendToOwnSeries → named = .ownHead := by
  cases named <;> decide

/-- Whether a version may keep an answer with or without the question it answers. -/
def keepsAnswer : (question answer : Bool) → Bool
  | true, true | true, false | false, false => true
  | false, true => false

/-- A "yes" is never kept without what it answers. -/
theorem a_yes_keeps_its_question : keepsAnswer false true = false := rfl

/-- One sentence of a decision, in the row that follows the decision's owner. -/
inductive Sentence where
  /-- The row holds the words. -/
  | filled
  /-- The row holds nothing. Only the original with its sayer has the words. -/
  | blank
  deriving DecidableEq

/-- The row of a sentence that stays with the person who said it. -/
inductive Original where
  | held
  /-- The mark of a deleted sentence. The row holds nothing but its place, and that only while a group still has the words, so their order stays. The place still tells when the sentence was said and names the deleted turn. That of an answer put behind its question tells the time and the turn of the question too. It is in the person's own row, and no read, search or export shows it to a group. -/
  | deleted
  deriving DecidableEq

/-- Who reads a decision. -/
inductive Reader where
  /-- The person whose space holds the original of the sentence. -/
  | sayer
  /-- A reader of the space that holds the decision. -/
  | spaceReader
  /-- A reader who sees the decision through a Goal it is published to. -/
  | goalAudience
  deriving DecidableEq

/-- What a reader learns of one sentence. -/
inductive Shown where
  | words
  /-- One of a number of sentences the reader deleted. -/
  | deleted
  /-- One of a bare number of sentences that cannot be read. -/
  | countOnly
  deriving DecidableEq

/-- What the why read shows of a sentence. -/
def shows : Sentence → Original → Reader → Shown
  | .filled, .held, .sayer | .filled, .deleted, .sayer | .blank, .held, .sayer => .words
  | .blank, .deleted, .sayer => .deleted
  | .filled, .held, .spaceReader | .filled, .deleted, .spaceReader => .words
  | .blank, .held, .spaceReader | .blank, .deleted, .spaceReader => .countOnly
  | .filled, .held, .goalAudience | .filled, .deleted, .goalAudience
  | .blank, .held, .goalAudience | .blank, .deleted, .goalAudience => .countOnly

/-- Of a blank sentence everybody but its sayer learns that there is one, and nothing else: not even whether it was deleted. -/
theorem others_learn_only_a_count (original : Original) (reader : Reader) (other : reader ≠ .sayer) :
    shows .blank original reader = .countOnly := by
  cases original <;> cases reader <;> first | rfl | exact absurd rfl other

/-- Whether a text search finds the decision by the words of a sentence. -/
def foundByWords : Sentence → Reader → Bool
  | .filled, .sayer | .filled, .spaceReader => true
  | .filled, .goalAudience | .blank, .sayer | .blank, .spaceReader | .blank, .goalAudience => false

/-- Nobody finds a decision by words the read would not show them. -/
theorem a_found_word_is_a_shown_word (sentence : Sentence) (original : Original) (reader : Reader) :
    foundByWords sentence reader = true → shows sentence original reader = .words := by
  cases sentence <;> cases original <;> cases reader <;> decide

/-- What a move of the decision to another owner leaves of a sentence, by the owner it leaves. -/
def afterMove : Proxiima.OwnerAuthority.OwnerKind → Sentence → Sentence
  | .personal, .filled | .personal, .blank | .group, .blank => .blank
  | .group, .filled => .filled

/-- A decision that leaves a person's space takes no word along, however it moves. -/
theorem a_move_out_of_a_personal_space_gives_nothing (sentence : Sentence) :
    afterMove .personal sentence = .blank := by
  cases sentence <;> rfl

/-- A decision that leaves a group keeps what the group had, and nothing more. -/
theorem leaving_a_group_changes_no_sentence (sentence : Sentence) :
    afterMove .group sentence = sentence := by
  cases sentence <;> rfl

/-- Whose space a decision arrives in, for one of its sentences. -/
inductive Arrival where
  /-- The person who said the sentence. -/
  | atItsSayer
  | elsewhere
  deriving DecidableEq

/-- What the arrival in the new space leaves of a sentence, after `afterMove`. A person's own decisions hold no sentence of a conversation they deleted. -/
def afterArrival : Arrival → Original → Sentence → Sentence
  | .atItsSayer, .deleted, .filled | .atItsSayer, .deleted, .blank => .blank
  | .atItsSayer, .held, .filled | .elsewhere, .held, .filled | .elsewhere, .deleted, .filled => .filled
  | .atItsSayer, .held, .blank | .elsewhere, .held, .blank | .elsewhere, .deleted, .blank => .blank

/-- A sentence a person deleted and left with a group does not come back to them with the decision. -/
theorem a_deleted_sentence_never_comes_back (sentence : Sentence) :
    afterArrival .atItsSayer .deleted sentence = .blank := by
  cases sentence <;> rfl

/-- The sentences of others, and those the person still holds, arrive as they left. -/
theorem an_arrival_takes_nothing_else (arrival : Arrival) (original : Original) (sentence : Sentence)
    (other : ¬(arrival = .atItsSayer ∧ original = .deleted)) :
    afterArrival arrival original sentence = sentence := by
  cases arrival <;> cases original <;> cases sentence <;> first | rfl | exact absurd ⟨rfl, rfl⟩ other

/-- A decision, seen from an act that changes who has the words of a sentence: a take back, a move, an erase. -/
inductive Listing where
  /-- The act is about this decision, and it lists the sentence. -/
  | named
  /-- Another decision of the space that lists the sentence too, as a correction does once it is moved there. -/
  | besideIt
  | listsItNot
  deriving DecidableEq

/-- Whether the act makes the search text of the decision anew. -/
def textFollows : Listing → Bool
  | .named | .besideIt => true
  | .listsItNot => false

/-- The act reaches every decision that lists the sentence, not only the one it is about (`Causa.Decisions.no_search_text_keeps_a_blanked_sentence`). -/
theorem every_decision_that_lists_it_follows (listing : Listing) :
    textFollows listing = true ↔ listing ≠ .listsItNot := by
  cases listing <;> decide

/-- A sentence somebody takes back, as the store finds it. -/
inductive TakeBackCase where
  /-- The caller said it and gave it to the group that holds the decision. -/
  | given
  /-- Given, and the caller has no role in the group now, or never had one. -/
  | givenWithoutRole
  /-- Given, and an admin moved the decision into their own space since. -/
  | givenAndMovedOn
  | givenAndForgotten
  /-- Given, and the caller deleted the words from their own space since. -/
  | givenAndDeleted
  | neverGiven
  /-- The decision is erased, and the original of the sentence with it. -/
  | erased
  | anothers
  deriving DecidableEq

/-- What a take back does. -/
inductive TakeBack where
  /-- The words are gone from every version and from the search text. -/
  | cleared
  /-- The same answer with nothing changed. It does not say why. -/
  | nothingToDo
  | refused
  deriving DecidableEq

/-- Whoever said a sentence takes it back. No role and no state of the decision counts. -/
def takeBack : TakeBackCase → TakeBack
  | .given | .givenWithoutRole | .givenAndMovedOn | .givenAndForgotten | .givenAndDeleted => .cleared
  | .neverGiven | .erased | .anothers => .nothingToDo

/-- Nothing stands between a person and the words they gave. -/
theorem the_sayers_take_back_is_never_refused (found : TakeBackCase) :
    takeBack found ≠ .refused := by
  cases found <;> decide

/-- A take back that is repeated, or comes after an erase, is answered and changes nothing. -/
theorem a_take_back_with_nothing_left_answers_done :
    takeBack .erased = .nothingToDo ∧ takeBack .neverGiven = .nothingToDo := by decide

/-- Nobody clears the words of another person, an admin of the group included. -/
theorem only_the_sayer_takes_back : takeBack .anothers ≠ .cleared := by decide

/-- Whether an original keeps its place in the order said, by whether the holder of the decision has the words. -/
def keepsPlace : Original → (givenElsewhere : Bool) → Bool
  | .held, true | .held, false | .deleted, true => true
  | .deleted, false => false

/-- The place goes with the last words. Once a deleted sentence is taken back, or its decision moves on without it, its row says nothing of when it was said or in which turn. -/
theorem a_sentence_nobody_has_leaves_no_place : keepsPlace .deleted false = false := rfl

/-- Its sayer still reads a sentence they hold, given or not, so it keeps its place. -/
theorem a_held_sentence_keeps_its_place (given : Bool) : keepsPlace .held given = true := by
  cases given <;> rfl

/-- Which of a question and its answer is taken back. -/
inductive Withdrawn where
  | question
  | answer
  deriving DecidableEq

/-- What a group has of a question and its answer. -/
inductive Exchange where
  | both
  | questionAlone
  | answerAlone
  | neither
  deriving DecidableEq

/-- What the group has left. The answers of a question go with it, in the same transaction. -/
def afterTakeBack : Withdrawn → Exchange → Exchange
  | .question, .both | .question, .questionAlone | .question, .answerAlone | .question, .neither => .neither
  | .answer, .both | .answer, .questionAlone => .questionAlone
  | .answer, .answerAlone | .answer, .neither => .neither

/-- No take back leaves the group a "yes" without what it answers. -/
theorem a_question_taken_back_takes_its_answers (withdrawn : Withdrawn) (had : Exchange) :
    afterTakeBack withdrawn had ≠ .answerAlone := by
  cases withdrawn <;> cases had <;> decide

end Proxiima.Decisions
