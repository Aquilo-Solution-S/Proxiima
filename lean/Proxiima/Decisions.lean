import Proxiima.Edges
import Proxiima.ErasureExport
import Proxiima.Memory
import Proxiima.OwnerAuthority
import Proxiima.Search

/-! # Decisions -/

namespace Proxiima.Decisions

/-- The most sentences one person has in one version of a decision, the kept ones included. -/
def sentenceMax : Nat := 8

/-- A sentence a version keeps, for the person who writes it. -/
inductive KeptSentence where
  | own
  /-- The writer said it and deleted its words since. -/
  | ownDeleted
  | anothers
  deriving DecidableEq

/-- Whether the writer has its id, to leave it out of the next version. -/
def droppable : KeptSentence → Bool
  | .own => true
  | .ownDeleted | .anothers => false

/-- Whether a kept sentence counts against `sentenceMax`. -/
def countsForWriter : KeptSentence → Bool
  | .own => true
  | .ownDeleted | .anothers => false

/-- Nobody is stopped by a sentence they cannot leave out, and a refusal tells them only of their own. -/
theorem only_a_droppable_sentence_counts (kept : KeptSentence) :
    countsForWriter kept = droppable kept := by cases kept <;> rfl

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

/-- Where two turns with the same time have it from. -/
inductive SameTime where
  /-- Somebody supplied it for at least one of them, as for the pieces of one long message. -/
  | supplied
  /-- Nobody supplied one, and the store filled in the moment it stored both, as for turns sent in one batch. -/
  | storing
  deriving DecidableEq

/-- Whether a turn with the same time as this one may come next after it. Ids follow the order of storing, and a batch is stored in the order it was sent. So `laterId` decides between turns without a supplied time. Turns of one speaker with one supplied time may be the pieces of one message, stored in any order. -/
def mayComeNext : (sameSpeaker laterId : Bool) → SameTime → Bool
  | true, true, .supplied | true, false, .supplied | false, true, .supplied
  | true, true, .storing | false, true, .storing => true
  | false, false, .supplied | true, false, .storing | false, false, .storing => false

/-- An answer sent after its question in one batch follows it, and never the other way round. -/
theorem storing_keeps_the_order_sent (sameSpeaker laterId : Bool) :
    mayComeNext sameSpeaker laterId .storing = laterId := by
  cases sameSpeaker <;> cases laterId <;> rfl

/-- When another turn of the conversation was said, seen from a stored turn. -/
inductive OtherTurn where
  /-- At the same time, and not next to it if the time is that of storing. -/
  | sameTime (time : SameTime)
  /-- Next to it in the order said, and one of the two has no supplied time. -/
  | nextToItUntimed
  | apart
  deriving DecidableEq

/-- Whether the other turn may hold the rest of the message. A forgotten turn counts like a stored one, and so does one the caller recorded that another space they read holds now. The pieces may be stored in any order. -/
def mayHoldTheRest : (sameSpeaker : Bool) → OtherTurn → Bool
  | true, .sameTime .supplied | true, .nextToItUntimed => true
  | true, .sameTime .storing | true, .apart | false, .sameTime .supplied
  | false, .sameTime .storing | false, .nextToItUntimed | false, .apart => false

/-- Without the two times nobody can tell that a message is complete. -/
theorem an_unknown_time_leaves_a_doubt : mayHoldTheRest true .nextToItUntimed = true := rfl

/-- The moment of storing is no time somebody spoke at. That two turns share it makes them no pieces of one message. -/
theorem a_shared_moment_of_storing_joins_nothing (sameSpeaker : Bool) :
    mayHoldTheRest sameSpeaker (.sameTime .storing) = false := by
  cases sameSpeaker <;> rfl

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
  /-- An answer from another turn than the person's directly after its question. Any other turn between them breaks the link, also an agent's turn with the same supplied time as the answer, a forgotten one and one the caller recorded that another space they read holds now. -/
  | notTheNextTurn
  /-- A turn said later than the decision, by more than `Proxiima.Memory.futureOccurrenceMinutes`. A turn without a supplied time counts as said when it was stored. -/
  | saidAfterTheDecision
  deriving DecidableEq

/-- The proof an agent's sentence gets. -/
def quotedProof : Quoted → Proof
  | .standsInOwnTurn => .proven
  | .inNoTurn | .mayGoOnElsewhere | .recordedByQuotingSession | .notTheNextTurn
  | .saidAfterTheDecision => .noted

/-- Only a stored unit is proven: what may go on in another turn, a turn the quoting session recorded itself, a "Yes." to another question and what was said later all prove nothing. -/
theorem only_a_stored_unit_is_proven (quoted : Quoted) :
    quotedProof quoted = .proven ↔ quoted = .standsInOwnTurn := by
  cases quoted <;> decide

/-- No agent can pass its own words off as typed by the person. -/
theorem an_agent_cannot_mark_typed (quoted : Quoted) : quotedProof quoted ≠ .typed := by
  cases quoted <;> decide

/-- The proof of a sentence that answers a question. It is looked up only when a stored turn proves the question, so a question whose turn arrives last proves both. -/
def answerProof : (question : Proof) → Quoted → Proof
  | .proven, .standsInOwnTurn => .proven
  | .proven, .inNoTurn | .proven, .mayGoOnElsewhere | .proven, .recordedByQuotingSession
  | .proven, .notTheNextTurn | .proven, .saidAfterTheDecision | .noted, .standsInOwnTurn
  | .noted, .inNoTurn | .noted, .mayGoOnElsewhere | .noted, .recordedByQuotingSession
  | .noted, .notTheNextTurn | .noted, .saidAfterTheDecision | .typed, .standsInOwnTurn
  | .typed, .inNoTurn | .typed, .mayGoOnElsewhere | .typed, .recordedByQuotingSession
  | .typed, .notTheNextTurn | .typed, .saidAfterTheDecision => .noted

/-- After its proven question, an answer is proven like any sentence. -/
theorem an_answer_is_quoted_like_any_sentence (quoted : Quoted) :
    answerProof .proven quoted = quotedProof quoted := by
  cases quoted <;> rfl

/-- A "yes" proves nothing before its question is proven. -/
theorem a_yes_waits_for_its_question (quoted : Quoted) : answerProof .noted quoted = .noted := by
  cases quoted <;> rfl

/-- The proof of a sentence once a turn of its conversation is stored. A noted sentence is looked up again as a decision recorded now would look it up, and nothing else changes. -/
def arrive : Proof → Quoted → Proof
  | .noted, .standsInOwnTurn | .proven, .standsInOwnTurn | .proven, .inNoTurn
  | .proven, .mayGoOnElsewhere | .proven, .recordedByQuotingSession | .proven, .notTheNextTurn
  | .proven, .saidAfterTheDecision => .proven
  | .noted, .inNoTurn | .noted, .mayGoOnElsewhere | .noted, .recordedByQuotingSession
  | .noted, .notTheNextTurn | .noted, .saidAfterTheDecision => .noted
  | .typed, .standsInOwnTurn | .typed, .inNoTurn | .typed, .mayGoOnElsewhere
  | .typed, .recordedByQuotingSession | .typed, .notTheNextTurn | .typed, .saidAfterTheDecision => .typed

/-- A turn that is stored late proves what a decision recorded after it would prove, and nothing more. -/
theorem a_late_turn_proves_what_a_late_decision_would (quoted : Quoted) :
    arrive .noted quoted = quotedProof quoted := by
  cases quoted <;> rfl

/-- No turn takes a proof away. -/
theorem a_proof_never_weakens (proof : Proof) (quoted : Quoted) :
    arrive proof quoted = .noted → proof = .noted := by
  cases proof <;> cases quoted <;> decide

/-- What is stored of a noted sentence, apart from its words. -/
inductive StoredWith where
  | proof
  /-- The turn that proves it. -/
  | turn
  | saidAt
  | tool
  | recordedApart
  /-- Its place among the sentences stays, so nobody reads them in another order (`Moment`). -/
  | place
  /-- The conversation it was noted in. A deletion finds it by this. -/
  | conversation
  /-- The version it was noted in. A deletion with a bound asks it, and so does the limit of `Quoted.saidAfterTheDecision`. -/
  | notedIn
  /-- Who noted it, and in which session. A proof that arrives compares its turn with both. -/
  | notedBy
  deriving DecidableEq

/-- What a proof that arrives writes. The words and all else stay as they were noted. -/
def arrivalWrites : StoredWith → Bool
  | .proof | .turn | .saidAt | .tool | .recordedApart => true
  | .place | .conversation | .notedIn | .notedBy => false

/-- What finds a sentence for a deletion, and what orders it, no arrival changes. -/
theorem a_proof_leaves_the_sentence_where_it_was :
    arrivalWrites .place = false ∧ arrivalWrites .conversation = false ∧
      arrivalWrites .notedIn = false ∧ arrivalWrites .notedBy = false := ⟨rfl, rfl, rfl, rfl⟩

/-- Where a turn is looked for that proves a noted sentence. -/
inductive NotedWith where
  /-- The agent named its conversation, or that of its question. -/
  | conversation
  /-- The conversation is named, and nobody knows any more who noted the sentence. Its version was erased before the original kept the writer. -/
  | writerUnknown
  | noConversation
  deriving DecidableEq

/-- Whether an arriving turn can prove the sentence. -/
def awaitsATurn : NotedWith → Proof → Bool
  | .conversation, .noted => true
  | .conversation, .proven | .conversation, .typed
  | .writerUnknown, .noted | .writerUnknown, .proven | .writerUnknown, .typed
  | .noConversation, .noted | .noConversation, .proven | .noConversation, .typed => false

/-- Words that name no conversation are never proven later, since nothing says which turn to ask. -/
theorem an_unnamed_conversation_is_never_searched (proof : Proof) :
    awaitsATurn .noConversation proof = false := by
  cases proof <;> rfl

/-- The locks of the two writes that meet in a conversation: the one that records a decision and the one that stores a turn. -/
inductive ProofLock where
  /-- All that any write takes for its own memory: the request key, the fences and the series. An erase of a conversation holds the person's fence exclusively, so it meets neither write behind this lock. -/
  | admission
  /-- The conversations it touched, in the order of their IDs. -/
  | conversations
  /-- A decision alone: the rows in its own space whose words it copies into its search text. -/
  | listedRows
  /-- The originals of the noted sentences, by version and slot. -/
  | originals
  /-- The rows of those sentences that follow their decisions, by slot, as a decision holds the ones it lists. -/
  | followingRows
  deriving DecidableEq

/-- Each lock is taken after the ones before it. Of two writes that meet in a conversation, one waits for it and holds nothing behind it. -/
def proofLockOrder : List ProofLock :=
  [.admission, .conversations, .listedRows, .originals, .followingRows]

/-- What both writes do in their one transaction, once their own turn or sentences are stored. -/
inductive ProofStep where
  | holdConversations
  | lookForNotedSentences
  | prove
  | commit
  deriving DecidableEq

/-- Both writes look only once they hold the conversation, and hold it until they commit. `Causa.Decisions.one_of_two_writers_sees_the_other` says what for. -/
def proofOrder : List ProofStep :=
  [.holdConversations, .lookForNotedSentences, .prove, .commit]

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

/-- The moment a sentence has its place by, from the proof it is written with. It is kept with the original from then on and never changes, also when a turn proves the sentence later. -/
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

/-- When a version of a decision happened. -/
inductive DecisionTime where
  /-- The day its last new sentence was said, without the time of day. -/
  | daySaid
  /-- The moment it is written down. -/
  | noted
  deriving DecidableEq

/-- When a version of a decision happened. Where the turns stored when its write looks the sentences up tell when each of its new sentences was said, and the last of them was said before today (UTC), it is that day. Otherwise it is the moment the version is written down, and so for one that brings no new sentence. A decision found later in stored conversations thus counts on the day it was taken, and whoever reads it learns the day, not the time of day. A turn that arrives after that still proves its sentence and changes no day. -/
def decidedAt : (bringsSentences : Bool) → (everyTimeKnown : Bool) → (lastBeforeToday : Bool) → DecisionTime
  | true, true, true => .daySaid
  | true, true, false | true, false, true | true, false, false
  | false, true, true | false, true, false | false, false, true | false, false, false => .noted

/-- A sentence said at no known time dates no decision back. -/
theorem an_unknown_time_dates_no_decision (bringsSentences lastBeforeToday : Bool) :
    decidedAt bringsSentences false lastBeforeToday = .noted := by
  cases bringsSentences <;> cases lastBeforeToday <;> rfl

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

/-- Of a blank sentence everybody but its sayer learns that there is one, and nothing else: not even whether it was deleted. What the version itself shows, its writer, its time (`decidedAt`) and its statement, stands beside that. -/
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

/-- A sentence somebody gives to the group that holds the decision, or names in a share, as the store finds it. -/
inductive GiveCase where
  | mine
  /-- The caller said it, and their role in the group reads and does not write. -/
  | mineAsViewer
  /-- The caller said it, and reads the decision no more. -/
  | mineAndUnreadable
  /-- A person's space holds the decision, so nobody would get the words. -/
  | withAPerson
  /-- The caller said it, and it belongs to a decision another space holds, as after an admin moved a correction. It is given there. -/
  | heldElsewhere
  | hostVeto
  /-- It answers a question the group would not have (`keepsAnswer`). -/
  | questionWithheld
  /-- The caller deleted the words. -/
  | wordsDeleted
  /-- The words are a stored note that names another conversation. -/
  | namesOtherConversation
  | anothers
  deriving DecidableEq

/-- Whether the sentence is given. -/
def give : GiveCase → Bool
  | .mine | .mineAsViewer => true
  | .mineAndUnreadable | .withAPerson | .heldElsewhere | .hostVeto | .questionWithheld | .wordsDeleted
  | .namesOtherConversation | .anothers => false

/-- A person gives what they said, still hold and read with the group that would get it. No role in that group is asked. -/
theorem only_ones_own_words_are_given (found : GiveCase) :
    give found = true ↔ found = .mine ∨ found = .mineAsViewer := by
  cases found <;> decide

/-- Nobody gives the words of another person, an admin of the group included. -/
theorem only_the_sayer_gives : give .anothers = false := rfl

/-- A group never has an answer without the question it answers. -/
theorem an_answer_waits_for_its_question : give .questionWithheld = false := rfl

/-- What the row of a sentence holds after a share, given what it held after the decision left the person's space (`afterMove`). A share names every sentence of the caller's that the group has afterwards, and one that names a sentence of somebody else is refused. -/
def afterShare : (callersOwn named : Bool) → Sentence → Option Sentence
  | true, true, .filled | true, true, .blank => some .filled
  | true, false, .filled | true, false, .blank => some .blank
  | false, false, .filled => some .filled
  | false, false, .blank => some .blank
  | false, true, .filled | false, true, .blank => none

/-- A sentence the caller does not name stays with them, also one the group had before. -/
theorem an_unnamed_sentence_is_withheld (sentence : Sentence) :
    afterShare true false sentence = some .blank := by
  cases sentence <;> rfl

/-- A share changes nothing about the sentences of others. -/
theorem a_share_leaves_the_words_of_others (sentence : Sentence) :
    afterShare false false sentence = some sentence := by
  cases sentence <;> rfl

/-- What the person ticks, the group has afterwards. -/
theorem a_named_sentence_is_given (sentence : Sentence) :
    afterShare true true sentence = some .filled := by
  cases sentence <;> rfl

/-- Nobody shares the words of another person by naming them. -/
theorem a_named_sentence_of_another_is_refused (sentence : Sentence) :
    afterShare false true sentence = none := by
  cases sentence <;> rfl

/-- A share out of a person's space takes no words of others along, also ones an admin holds there from a group. -/
theorem the_words_of_others_stay_out_of_a_share (sentence : Sentence) :
    afterShare false false (afterMove .personal sentence) = some .blank := by
  cases sentence <;> rfl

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

/-- What a request that takes a sentence back is answered, by what the store does. `writesOwn` says that it acts for a person and may write in their own space (`Proxiima.OwnerAuthority.writesOwnSpace`); that person is then the caller, and otherwise the store is not asked. -/
def takeBackAnswer : (writesOwn : Bool) → TakeBack → TakeBack
  | true, .cleared => .cleared
  | true, .nothingToDo => .nothingToDo
  | true, .refused | false, .cleared | false, .nothingToDo | false, .refused => .refused

/-- When the request acts for the sayer and may write in their own space, nothing stands between them and the words they gave. -/
theorem the_sayers_take_back_is_never_refused (found : TakeBackCase) :
    takeBackAnswer true (takeBack found) ≠ .refused := by
  cases found <;> decide

/-- A request for a group, and one that may not write in the person's own space, clears nothing and is told so. -/
theorem no_own_space_takes_nothing_back (answer : TakeBack) :
    takeBackAnswer false answer = .refused := by
  cases answer <;> decide

/-- Whoever may take back is told what the store did: that words were cleared, or that there was nothing to clear. -/
theorem a_take_back_is_answered_as_it_went (answer : TakeBack) :
    takeBackAnswer true answer = answer := by
  cases answer <;> decide

/-- Whatever the caller gave is cleared, wherever the decision is now, and nothing else is. -/
theorem all_that_was_given_is_cleared (found : TakeBackCase) :
    takeBack found = .cleared ↔
      found = .given ∨ found = .givenWithoutRole ∨ found = .givenAndMovedOn ∨
      found = .givenAndForgotten ∨ found = .givenAndDeleted := by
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

/-- A question taken back is gone, and so is an answer, which leaves its question where it was. -/
theorem a_take_back_removes_what_it_names (had : Exchange) :
    afterTakeBack .question had = .neither ∧ afterTakeBack .answer had ≠ .both ∧
      (afterTakeBack .answer had = .questionAlone ↔ had = .both ∨ had = .questionAlone) := by
  cases had <;> decide

/-- The newest version of a group's decision, seen by the share of a private correction. -/
inductive JoinHead where
  /-- The version the correction names. -/
  | corrected
  /-- A newer one, which the share names in `over`. -/
  | namedInOver
  /-- A newer one the person has not seen. -/
  | unseen
  /-- The decision is gone, or the person no longer reads it. -/
  | none
  deriving DecidableEq

/-- What the share of a private correction does to the group's decision. -/
inductive Join where
  | appendVersion
  | refuseMovedHead
  | refuseNothingToCorrect
  deriving DecidableEq

/-- A correction becomes the next version of the decision it corrects, over a head the person has seen. The head is compared when the version is written. -/
def join : JoinHead → Join
  | .corrected | .namedInOver => .appendVersion
  | .unseen => .refuseMovedHead
  | .none => .refuseNothingToCorrect

/-- Nobody replaces a version they have not seen. -/
theorem a_moved_head_refuses_the_join : join .unseen = .refuseMovedHead := rfl

/-- A correction goes only over a head the person has seen. -/
theorem only_a_seen_head_takes_a_version (head : JoinHead) :
    join head = .appendVersion ↔ head = .corrected ∨ head = .namedInOver := by
  cases head <;> decide

/-- A decision that is gone is not brought back by its correction. -/
theorem a_correction_of_nothing_is_refused : join .none = .refuseNothingToCorrect := rfl

/-- The writes of a join, all in one transaction. -/
inductive JoinStep where
  /-- Under a request key made from the private version, so that a repeated share finds what the first one wrote. -/
  | appendVersion
  /-- The new sentences and their originals belong to the new version from now on. -/
  | rekeySentences
  | setSentences
  | erasePrivateSeries
  deriving DecidableEq

/-- Join steps, in order. -/
def joinOrder : List JoinStep := [.appendVersion, .rekeySentences, .setSentences, .erasePrivateSeries]
/-- The most shared decisions one page of `given_words_of` names, and the most sentences one page of `take_back_given_words` starts from. -/
def givenWordsPage : Nat := 100

/-- The stored turn of a sentence, seen from one page of an erase. -/
inductive SentenceTurn where
  /-- The page erases the turn. -/
  | onThisPage
  /-- The turn still stands in the person's space after the page. -/
  | stands
  /-- The turn that proved the words no longer stands there. It may have aged out before. -/
  | gone
  /-- The sentence is noted: no stored turn holds it. -/
  | noTurn
  deriving DecidableEq

/-- What the selection of an erase says about the conversation a sentence was said in. A bound is a memory id. It is compared with the id of the turn, or with the id of the version a noted sentence was first noted in. -/
inductive ConversationNamed where
  /-- The selection names turns or an age, and no conversation of this sentence. -/
  | notNamed
  /-- All of the conversation. -/
  | whole
  /-- The conversation up to a bound, and the id is below it. -/
  | belowBound
  /-- The conversation up to a bound, and the id is the bound or a later one. -/
  | fromBoundOn
  deriving DecidableEq

/-- Whether a sentence goes when the person deletes what the selection names. The time it was shared plays no part. -/
def goesWithPage : SentenceTurn → ConversationNamed → Bool
  | .onThisPage, .notNamed | .onThisPage, .whole | .onThisPage, .belowBound
  | .onThisPage, .fromBoundOn => true
  | .stands, .notNamed | .stands, .whole | .stands, .belowBound | .stands, .fromBoundOn => false
  | .gone, .whole | .gone, .belowBound | .noTurn, .whole | .noTurn, .belowBound => true
  | .gone, .notNamed | .gone, .fromBoundOn | .noTurn, .notNamed | .noTurn, .fromBoundOn => false

/-- A proven sentence goes exactly in the commit that erases its turn, whatever the selection. -/
theorem a_proven_sentence_follows_its_turn (named : ConversationNamed) :
    goesWithPage .onThisPage named = true ∧ goesWithPage .stands named = false := by
  cases named <;> decide

/-- A noted sentence goes with its conversation, up to the bound where there is one. -/
theorem a_noted_sentence_goes_below_the_bound (named : ConversationNamed) :
    goesWithPage .noTurn named = true ↔ named = .whole ∨ named = .belowBound := by
  cases named <;> decide

/-- A sentence whose turn aged out before is not forgotten when the person deletes the conversation later. -/
theorem an_aged_out_turn_leaves_no_sentence_behind : goesWithPage .gone .whole = true := rfl

/-- A sentence whose turn no longer stands goes as a noted one does, with its conversation and up to the bound. -/
theorem a_gone_turn_counts_as_none (named : ConversationNamed) :
    goesWithPage .gone named = goesWithPage .noTurn named := by
  cases named <;> rfl

/-- An answer goes with its question, by the link between the two and not by its own turn. -/
def goesWithQuestion : (questionGoes answerGoes : Bool) → Bool
  | true, true | true, false | false, true => true
  | false, false => false

/-- No commit leaves an answer without its question, also when the two turns are erased on different pages. -/
theorem a_cleared_question_clears_its_answers (questionGoes answerGoes : Bool) :
    keepsAnswer (!questionGoes) (!goesWithQuestion questionGoes answerGoes) = true := by
  cases questionGoes <;> cases answerGoes <;> rfl

/-- An answer whose question stays goes when its own turn does, and not before. -/
theorem an_answer_alone_follows_its_own_turn (answerGoes : Bool) :
    goesWithQuestion false answerGoes = answerGoes := by
  cases answerGoes <;> rfl

/-- What a page of an erase of turns does with one sentence of the person. -/
inductive SentenceEnd where
  | keep
  /-- The original becomes the mark of a deleted sentence, and the row in the person's own space holds nothing. -/
  | clear
  /-- The original becomes the mark and keeps its place (`keepsPlace`). The row another space holds stays as that space was given it. -/
  | clearOriginalAlone
  /-- The whole page refuses with `given_words_remain` and names the decision. -/
  | refuseGivenWordsRemain
  deriving DecidableEq

/-- What the page does, by the cause the host states, the original, whether the sentence goes with the page (`goesWithPage`, `goesWithQuestion`), and whether another space holds its words. -/
def erasePage : Proxiima.ErasureExport.EraseCause → Original → (goes givenElsewhere : Bool) → SentenceEnd
  | .aged, .held, true, true | .aged, .held, true, false | .aged, .held, false, true
  | .aged, .held, false, false | .aged, .deleted, true, true | .aged, .deleted, true, false
  | .aged, .deleted, false, true | .aged, .deleted, false, false => .keep
  | .personDeleted .leave, .held, true, false | .personDeleted .takeBack, .held, true, false => .clear
  | .personDeleted .leave, .held, true, true => .clearOriginalAlone
  | .personDeleted .takeBack, .held, true, true => .refuseGivenWordsRemain
  | .personDeleted .leave, .held, false, true | .personDeleted .leave, .held, false, false
  | .personDeleted .leave, .deleted, true, true | .personDeleted .leave, .deleted, true, false
  | .personDeleted .leave, .deleted, false, true | .personDeleted .leave, .deleted, false, false
  | .personDeleted .takeBack, .held, false, true | .personDeleted .takeBack, .held, false, false
  | .personDeleted .takeBack, .deleted, true, true | .personDeleted .takeBack, .deleted, true, false
  | .personDeleted .takeBack, .deleted, false, true
  | .personDeleted .takeBack, .deleted, false, false => .keep

/-- A decision keeps its sentences when their turns age out. -/
theorem ageing_out_keeps_every_sentence (original : Original) (goes givenElsewhere : Bool) :
    erasePage .aged original goes givenElsewhere = .keep := by
  cases original <;> cases goes <;> cases givenElsewhere <;> rfl

/-- When the person deletes the conversation, no page keeps a sentence that goes with it. -/
theorem a_deleted_conversation_leaves_no_word (words : Proxiima.ErasureExport.GivenWords)
    (givenElsewhere : Bool) :
    erasePage (.personDeleted words) .held true givenElsewhere ≠ .keep := by
  cases words <;> cases givenElsewhere <;> decide

/-- A page leaves every sentence alone that does not go with it. -/
theorem what_does_not_go_stays (cause : Proxiima.ErasureExport.EraseCause)
    (original : Original) (givenElsewhere : Bool) :
    erasePage cause original false givenElsewhere = .keep := by
  cases cause with
  | aged => cases original <;> cases givenElsewhere <;> rfl
  | personDeleted words => cases words <;> cases original <;> cases givenElsewhere <;> rfl

/-- A page refuses exactly when the person wants the words back and another space still holds some that go. -/
theorem a_page_refuses_while_given_words_remain (cause : Proxiima.ErasureExport.EraseCause)
    (original : Original) (goes givenElsewhere : Bool) :
    erasePage cause original goes givenElsewhere = .refuseGivenWordsRemain ↔
      cause = .personDeleted .takeBack ∧ original = .held ∧ goes = true ∧ givenElsewhere = true := by
  cases cause with
  | aged => cases original <;> cases goes <;> cases givenElsewhere <;> decide
  | personDeleted words =>
    cases words <;> cases original <;> cases goes <;> cases givenElsewhere <;> decide

/-- A page that cleared the original leaves its place exactly where it left the words to another space, so the order stays there. The place tells the person, and nobody else, the time and the turn. -/
theorem a_page_leaves_a_place_only_beside_given_words (words : Proxiima.ErasureExport.GivenWords)
    (givenElsewhere : Bool)
    (passed : erasePage (.personDeleted words) .held true givenElsewhere ≠ .refuseGivenWordsRemain) :
    keepsPlace .deleted givenElsewhere = true ↔
      erasePage (.personDeleted words) .held true givenElsewhere = .clearOriginalAlone := by
  cases words <;> cases givenElsewhere <;> first | exact absurd rfl passed | decide

/-- What the row that follows the decision holds after the page. -/
def rowAfterErase : SentenceEnd → Sentence → Sentence
  | .keep, .filled | .clearOriginalAlone, .filled | .refuseGivenWordsRemain, .filled => .filled
  | .keep, .blank | .clearOriginalAlone, .blank | .refuseGivenWordsRemain, .blank
  | .clear, .filled | .clear, .blank => .blank

/-- No erase of a person's turns changes what a space that was given a sentence reads. -/
theorem an_erase_leaves_the_given_words (cause : Proxiima.ErasureExport.EraseCause)
    (original : Original) (goes : Bool) :
    rowAfterErase (erasePage cause original goes true) .filled = .filled := by
  cases cause with
  | aged => cases original <;> cases goes <;> rfl
  | personDeleted words => cases words <;> cases original <;> cases goes <;> rfl

/-- A deletion blanks the row in the person's own space, whatever they chose for the words a group was given. -/
theorem a_deletion_blanks_the_persons_own_row (words : Proxiima.ErasureExport.GivenWords)
    (row : Sentence) :
    rowAfterErase (erasePage (.personDeleted words) .held true false) row = .blank := by
  cases words <;> cases row <;> rfl

/-- No erase brings words into a row that held none. -/
theorem no_erase_fills_a_row (did : SentenceEnd) : rowAfterErase did .blank = .blank := by
  cases did <;> rfl

/-- The host repeats an erase after a restore or a lost reply, and the repeat finds nothing to do. -/
theorem a_repeated_erase_changes_no_sentence (words : Proxiima.ErasureExport.GivenWords)
    (goes givenElsewhere : Bool) :
    erasePage (.personDeleted words) .deleted goes givenElsewhere = .keep := by
  cases words <;> cases goes <;> cases givenElsewhere <;> rfl

/-- Whether `given_words_of` counts a sentence and `take_back_given_words` takes it back, before anything is erased. -/
def namedBeforehand : Original → (goes givenElsewhere : Bool) → Bool
  | .held, true, true => true
  | .held, true, false | .held, false, true | .held, false, false
  | .deleted, true, true | .deleted, true, false | .deleted, false, true
  | .deleted, false, false => false

/-- The read names exactly the words that would make an erase refuse, so a host that takes back what it read is refused only for a sentence given since. -/
theorem the_read_names_what_would_refuse (original : Original) (goes givenElsewhere : Bool) :
    namedBeforehand original goes givenElsewhere = true ↔
      erasePage (.personDeleted .takeBack) original goes givenElsewhere = .refuseGivenWordsRemain := by
  cases original <;> cases goes <;> cases givenElsewhere <;> decide

/-- Where the person's store holds the words of a sentence. -/
inductive WordsKeptIn where
  | original
  /-- The row that follows the decision, while the decision is in the person's space. -/
  | ownRow
  /-- The text a search reads, which every version that lists the sentence has of its own. -/
  | searchedText
  | searchedTextOfForgottenVersion
  | searchEntry
  deriving DecidableEq

/-- What a deletion clears, all in the commit that erases the turn. -/
def clearedWords : List WordsKeptIn :=
  [.original, .ownRow, .searchedText, .searchedTextOfForgottenVersion, .searchEntry]

/-- The steps of one page that carries out a person's deletion. -/
inductive DeletionStep where
  /-- The person's owner fence, exclusive. A new decision and a move of one out of their space take it too, so neither runs beside the page. A take back holds the fence of the space that has the decision instead, and meets the page at the originals. -/
  | holdOwnerFence
  /-- The originals, in the order of their ids. Whoever fills or blanks a group's row locks the original first, in the same order, so the two wait for each other and never cross. -/
  | lockOriginals
  /-- Whether another space holds the words now, which refuses the page before anything is deleted. -/
  | readGiven
  | clearWords
  | eraseTurns
  deriving DecidableEq

/-- Deletion steps, in order, all in one transaction. -/
def deletionOrder : List DeletionStep :=
  [.holdOwnerFence, .lockOriginals, .readGiven, .clearWords, .eraseTurns]

/-- Who holds the words of one sentence that goes with the conversation, the person's own copies or a group's. -/
inductive WordsHeldBy where
  | both
  | person
  | group
  | nobody
  deriving DecidableEq

/-- The two calls of a deletion that takes the words back, each repeated until nothing is left for it. Each page of either is a commit of its own, so the host can stop after any. -/
inductive DeletionCall where
  | takeBackGivenWords
  | eraseTurns
  deriving DecidableEq

/-- Who holds the words after a call reached the sentence. An erase that finds them with a group too refuses and changes nothing. The read names no sentence the person deleted before, so the group keeps what it was left then. -/
def heldAfterCall : DeletionCall → WordsHeldBy → WordsHeldBy
  | .takeBackGivenWords, .both | .takeBackGivenWords, .person => .person
  | .eraseTurns, .both => .both
  | .takeBackGivenWords, .group | .eraseTurns, .group => .group
  | .takeBackGivenWords, .nobody | .eraseTurns, .person | .eraseTurns, .nobody => .nobody

/-- The two calls do what the read names and what a page answers: words are taken back where the read counts them, the erase holds where the page refuses, and it clears where the page clears. -/
theorem the_calls_follow_the_read_and_the_page :
    (namedBeforehand .held true true = true ∧ heldAfterCall .takeBackGivenWords .both = .person) ∧
      (erasePage (.personDeleted .takeBack) .held true true = .refuseGivenWordsRemain ∧
        heldAfterCall .eraseTurns .both = .both) ∧
      (erasePage (.personDeleted .takeBack) .held true false = .clear ∧
        heldAfterCall .eraseTurns .person = .nobody) := by decide

/-- A call changes nothing where it has nothing to do: words the person left with a group before stay there, deleted ones stay deleted, and a take back leaves the person their own copy. -/
theorem a_call_with_nothing_to_do_changes_nothing (call : DeletionCall) :
    heldAfterCall call .group = .group ∧ heldAfterCall call .nobody = .nobody ∧
      heldAfterCall .takeBackGivenWords .person = .person := by
  cases call <;> decide

/-- No call leaves the words with the group alone, where the person could no longer name them. So the host can stop after any call, or make them in the wrong order, and still take back what is left. -/
theorem no_stop_leaves_the_words_with_the_group (call : DeletionCall) (held : WordsHeldBy)
    (reachable : held ≠ .group) : heldAfterCall call held ≠ .group := by
  cases call <;> cases held <;> first | exact absurd rfl reachable | decide

/-- Take back and then erase leave the words with nobody, from wherever an earlier attempt stopped. -/
theorem a_deletion_takes_the_words_back (held : WordsHeldBy) (reachable : held ≠ .group) :
    heldAfterCall .eraseTurns (heldAfterCall .takeBackGivenWords held) = .nobody := by
  cases held <;> first | exact absurd rfl reachable | decide

end Proxiima.Decisions
