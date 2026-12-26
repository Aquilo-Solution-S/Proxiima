import Proxiima.Decisions
import Proxiima.OwnerAuthority
import Proxiima.Search

/-! Causa — Decisions: the quote of a sentence, over the rule of `Proxiima.Decisions.endsUnit` -/

namespace Causa.Decisions

open Proxiima.Decisions

/-- Every sentence one person has in a version fits the text one answer may carry, so a version grows by no more than that with each person who corrects it. -/
theorem all_sentences_of_a_person_fit_one_answer :
    sentenceMax * sentenceMaxChars ≤ Proxiima.Search.textMaxChars := by decide

open Proxiima.OwnerAuthority in
/-- A transfer withholds the sentences of a decision right after it moved the series, before it checks the roles and commits. -/
theorem a_transfer_withholds_before_it_commits :
    transferOrder.idxOf .withholdSentences = transferOrder.idxOf .moveSeries + 1 := by decide

/-- A page reads what other spaces were given only once the originals are locked, and deletes nothing before it has read it. A share that commits first is seen, and one that comes later waits. -/
theorem a_deletion_reads_the_given_words_under_its_locks :
    deletionOrder.takeWhile (· ≠ .clearWords) = [.holdOwnerFence, .lockOriginals, .readGiven] := by
  decide

/-- A deleted sentence is in no version of a decision of the person, a forgotten one included, and no search finds it. -/
theorem no_copy_outlives_a_deletion (place : WordsKeptIn) : place ∈ clearedWords := by
  cases place <;> decide

/-- A decision looks again whether its turns stand once it holds the fence, and before it writes a word. A deletion that committed first is seen, and one that comes later finds the decision. -/
theorem a_decision_checks_its_turns_under_the_fence :
    decideOrder.takeWhile (· ≠ .writeSentences) = [.readTurns, .holdOwnerFence, .holdTurns] := by
  decide

open Proxiima.OwnerAuthority in
/-- The host is asked about a share that may happen, and before anything moves. -/
theorem the_host_is_asked_before_the_move :
    shareOrder.takeWhile (· ≠ .resolveDestinationEmbeddings) =
      [.findOwnDecision, .authorizeDestination, .checkSentences, .applyVetoes] := by decide

open Proxiima.OwnerAuthority in
/-- A share blanks what is not named before it fills what is, both after the move and before the role is checked for the last time. -/
theorem a_share_withholds_before_it_gives :
    shareOrder.dropWhile (· ≠ .moveOrJoin) =
      [.moveOrJoin, .withholdSentences, .giveNamed, .recheckCurrentRole] := by decide

/-- The private correction is erased in the transaction that appends it, so one decision is left and not two. -/
theorem a_correction_leaves_one_series :
    joinOrder.head? = some .appendVersion ∧ joinOrder.getLast? = some .erasePrivateSeries := by decide

/-- The private series is erased after its sentences belong to the group's new version, so none of them goes with it, and none is given before the group holds it. -/
theorem a_join_keeps_every_sentence :
    joinOrder.dropWhile (· ≠ .rekeySentences) = [.rekeySentences, .setSentences, .erasePrivateSeries] := by
  decide

def closes (c : Char) : Bool := "\"')”’“]".toList.contains c

def wordBefore (word : List Char) : WordBefore :=
  if word.contains '.' then .innerStop
  else if word.length ≤ 1 then .oneCharacter
  else if word.length ≤ 3 && word.all Char.isDigit then .shortNumber
  else if (shortForms.splitOn " ").contains (String.ofList (word.map Char.toLower)) then .shortForm
  else .plain

/-- The mark that ends the text read so far, given last character first. -/
def endMark (before : List Char) : Option EndMark :=
  match before.dropWhile closes with
  | '.' :: word =>
    some (.fullStop (wordBefore (word.takeWhile (fun c => !c.isWhitespace && c != '(')).reverse))
  | c :: _ => if "!?…".toList.contains c then some .sure else none
  | [] => none

/-- Whether the text starts as a list item: with a sign, or with a counter as "2.", "1:", "b)" or "(3)". -/
def startsItem (text : List Char) : Bool :=
  let inner := match text with
    | '(' :: rest => rest
    | _ => text
  let counter := inner.takeWhile Char.isAlphanum
  let counts := !counter.isEmpty && match inner.drop counter.length with
    | ')' :: _ => true
    | '.' :: _ | ':' :: _ => counter.length == 1 || counter.all Char.isDigit
    | _ => false
  counts || (text.take 1).any "-*•·‣+–—".toList.contains

def textAfter : List Char → TextAfter
  | [] => .noSpace
  | c :: rest =>
    if !c.isWhitespace then .noSpace
    else match rest.dropWhile Char.isWhitespace with
      | [] => .nothing
      | n :: more =>
        if startsItem (n :: more) then .listItem
        else if n.isLower then .lowercase
        else if n.isDigit then .digit
        else .other

def ends (before rest : List Char) : Bool :=
  match endMark before with
  | some mark => endsUnit mark (textAfter rest)
  | none => false

/-- Cut a turn into its units of quotation. `seen` is the text before it, last character first. -/
def units (seen : List Char) : List Char → List (List Char)
  | [] => []
  | c :: rest =>
    if ends (c :: seen) rest then [c] :: units (c :: seen) rest
    else match units (c :: seen) rest with
      | [] => [[c]]
      | u :: us => (c :: u) :: us

-- An item of a list is never cut from the sentence that introduces it.
#guard ["Please do none of these!\n1. Make it 15.\n2. Close early.",
    "Please do none of these!\n1) Make it 15.", "Please do none of these!\n(1) Make it 15.",
    "Please do none of these!\nA) Make it 15.\nB) Close early.",
    "Please do none of these!\n+ Make it 15.", "Please do none of these.\n– Make it 15.",
    "Please do none of these.\n— Make it 15.", "Please do none of these!\n100. Make it 15.",
    "Please do none of these!\n1: Make it 15.", "Please do none of these!\n· Make it 15.",
    "Please do none of these!\n‣ Make it 15."].all fun text => (units [] text.toList).length == 1

#guard (units [] "Stop! Make it 15.".toList).length == 2

/-- Nothing of the turn is lost or changed by cutting it. -/
theorem units_flatten (seen turn : List Char) : (units seen turn).flatten = turn := by
  induction turn generalizing seen with
  | nil => rfl
  | cons c rest ih =>
    have h := ih (c :: seen)
    simp only [units]
    split
    · simp [h]
    · split <;> rename_i heq <;> rw [heq] at h <;> simp_all

/-- The stored quote: `n` units from unit `i` on. -/
def quote (us : List (List Char)) (i n : Nat) : List (List Char) := (us.drop i).take n

theorem a_quote_is_whole_units (us : List (List Char)) (i n : Nat) :
    ∃ pre post, us = pre ++ quote us i n ++ post :=
  ⟨us.take i, (us.drop i).drop n, by
    rw [quote, List.append_assoc, List.take_append_drop, List.take_append_drop]⟩

/-- The stored words stand in the turn as one piece. -/
theorem a_quote_stands_in_its_turn (seen turn : List Char) (i n : Nat) :
    ∃ before after, turn = before ++ (quote (units seen turn) i n).flatten ++ after := by
  obtain ⟨pre, post, h⟩ := a_quote_is_whole_units (units seen turn) i n
  refine ⟨pre.flatten, post.flatten, ?_⟩
  have h2 := congrArg List.flatten h
  simp only [units_flatten, List.flatten_append] at h2
  exact h2

/-- Whether a sentence is proven after `later` arrived one by one on top of `stored`. `proves` is the lookup over the turns stored so far. -/
def provenAfter {Turn : Type} (proves : List Turn → Bool) (stored : List Turn) : List Turn → Bool
  | [] => proves stored
  | turn :: later => proves stored || provenAfter proves (stored ++ [turn]) later

/-- Whatever the order of arrival, a sentence is proven when a decision recorded after the last turn would have it proven. -/
theorem arrival_misses_nothing {Turn : Type} (proves : List Turn → Bool)
    (stored later : List Turn) (atTheEnd : proves (stored ++ later) = true) :
    provenAfter proves stored later = true := by
  induction later generalizing stored with
  | nil => simpa [provenAfter] using atTheEnd
  | cons turn rest ih =>
    have := ih (stored ++ [turn]) (by simpa using atTheEnd)
    simp [provenAfter, this]

/-- A noted sentence and the two calls it has to do with. -/
structure NotedSentence (Call : Type) where
  /-- The call that noted it. The original keeps its writer and session (`StoredWith.notedBy`). -/
  notedBy : Call
  /-- The call that wrote the version which holds the sentence now. -/
  heldBy : Call

/-- A private correction joins the group's decision. The version of the sharing call takes the sentence over (`JoinStep.rekeySentences`), and the version that noted it is erased. -/
def join {Call : Type} (sharing : Call) (sentence : NotedSentence Call) : NotedSentence Call :=
  { sentence with heldBy := sharing }

/-- The proof of a noted sentence once a turn is stored that stands to each call as `seen` says. -/
def lateProof {Call : Type} (seen : Call → Quoted) (sentence : NotedSentence Call) : Proof :=
  arrive .noted (seen sentence.notedBy)

/-- A share before the turn is stored changes no proof. A turn the quoting session recorded itself proves nothing, also when another session of the person shared. -/
theorem sharing_first_changes_no_proof {Call : Type} (seen : Call → Quoted) (sharing : Call)
    (sentence : NotedSentence Call) :
    lateProof seen (join sharing sentence) = lateProof seen sentence := rfl

/-- When a writer did each step, in the order of `Proxiima.Decisions.proofOrder`. -/
structure Writer where
  stepAt : ProofStep → Nat
  inOrder : proofOrder.Pairwise fun before after => stepAt before < stepAt after

/-- Of a decision and a turn written at the same time, the one that gets the lock second looks after the first committed, so no sentence is missed by both. -/
theorem one_of_two_writers_sees_the_other (decision turn : Writer)
    (alone : decision.stepAt .commit < turn.stepAt .holdConversations ∨
      turn.stepAt .commit < decision.stepAt .holdConversations) :
    decision.stepAt .commit < turn.stepAt .lookForNotedSentences ∨
      turn.stepAt .commit < decision.stepAt .lookForNotedSentences := by
  have := decision.inOrder
  have := turn.inOrder
  simp [proofOrder] at *
  omega

/-- What a write finds it proves before it commits, so nobody reads its turn beside a sentence it left `noted`. -/
theorem a_write_proves_what_it_finds_before_it_commits (writer : Writer) :
    writer.stepAt .lookForNotedSentences < writer.stepAt .prove ∧
      writer.stepAt .prove < writer.stepAt .commit := by
  have := writer.inOrder
  simp [proofOrder] at *
  omega

/-- A decision waits for its conversations while it holds no row a proof writes. A turn that proves a sentence the decision keeps holds the conversation and then waits for that row, and the two never wait for each other. -/
theorem a_decision_holds_its_conversations_first :
    proofLockOrder.idxOf .conversations < proofLockOrder.idxOf .listedRows := by decide

/-- What may happen to a noted sentence at the same time. The fence of its person puts one after the other. -/
inductive Meeting where
  /-- The person deletes the conversation. -/
  | deletion
  /-- A turn of the conversation is stored. -/
  | arrival

/-- What an act leaves of the original. A proof gives it no words. -/
def afterMeeting : Meeting → Original → Original
  | .deletion, .held | .deletion, .deleted | .arrival, .deleted => .deleted
  | .arrival, .held => .held

/-- A deletion and an arriving turn leave no word of the sentence, whichever comes first. -/
theorem no_word_comes_back_in_either_order (before : Original) :
    afterMeeting .arrival (afterMeeting .deletion before) = .deleted ∧
      afterMeeting .deletion (afterMeeting .arrival before) = .deleted := by
  cases before <;> exact ⟨rfl, rfl⟩

/-- A sentence a reader gets, by its slot, or one the reader only gets counted. -/
abbrev Item (Slot : Type) := Option Slot

/-- The position of a question among the sentences the reader gets. -/
def answersAt {Slot : Type} [DecidableEq Slot] (question : Slot) (items : List (Item Slot)) :
    Option Nat :=
  (items.filterMap id).idxOf? question

/-- A withheld sentence changes no position, so the position never shows where one is missing. -/
theorem a_withheld_sentence_moves_no_position {Slot : Type} [DecidableEq Slot] (question : Slot)
    (before after : List (Item Slot)) :
    answersAt question (before ++ none :: after) = answersAt question (before ++ after) := by
  simp [answersAt]

/-- The sentences the next version of a decision rests on: those of the version it follows, but the ones the write drops by name, and its new ones. What the writer may read of a sentence is no input. -/
def nextSentences {Slot : Type} [DecidableEq Slot] (before dropped new : List Slot) : List Slot :=
  before.filter (· ∉ dropped) ++ new

/-- A correction loses no sentence in silence: each one stays, or the write dropped it by name. -/
theorem no_sentence_is_lost_in_silence {Slot : Type} [DecidableEq Slot]
    (before dropped new : List Slot) (sentence : Slot) (stood : sentence ∈ before) :
    sentence ∈ nextSentences before dropped new ∨ sentence ∈ dropped := by
  by_cases named : sentence ∈ dropped
  · exact .inr named
  · exact .inl (by simp [nextSentences, stood, named])

/-- The place of a sentence in the order said: numbers compared from the first on, and a longer place stands behind its own beginning. A sentence stands by its time (`Proxiima.Decisions.placedBy`), its turn and where it starts there. One an agent noted has no turn, and its number in the call that notes it. An answer whose own place is not behind its question stands directly behind the question, by its own place. Nothing else of the version is an input, so no other sentence moves a place. -/
def place (time turn start : Nat) (question : Option (List Nat)) : List Nat :=
  match question with
  | none => [time, turn, start]
  | some question =>
    if question < [time, turn, start] then [time, turn, start] else question ++ [time, turn, start]

theorem beginning_first (place : List Nat) (n : Nat) (more : List Nat) : place < place ++ n :: more := by
  induction place with
  | nil => exact List.nil_lt_cons ..
  | cons a rest ih => simpa [List.cons_lt_cons_iff] using ih

theorem an_answer_follows_its_question (time turn start : Nat) (question : List Nat) :
    question < place time turn start (some question) := by
  simp only [place]
  split
  · assumption
  · exact beginning_first ..

theorem never_before_its_own_place (time turn start : Nat) (question : Option (List Nat)) :
    [time, turn, start] ≤ place time turn start question := by
  unfold place
  split
  · exact List.le_refl _
  · rename_i q
    split
    · exact List.le_refl _
    · rename_i h
      exact List.le_of_lt (List.lt_of_le_of_lt (List.not_lt.mp h) (beginning_first q _ _))

/-- What stands in an earlier turn comes first, also among turns of one time, wherever in its turn it starts. -/
theorem an_earlier_turn_comes_first (time turn start later other byte : Nat)
    (question : Option (List Nat)) (earlier : time < later ∨ time = later ∧ turn < other) :
    place time turn start none < place later other byte question := by
  have own : [time, turn, start] < [later, other, byte] := by
    simp only [List.cons_lt_cons_iff]
    omega
  exact Decidable.byContradiction fun behind =>
    never_before_its_own_place later other byte question
      (List.lt_of_le_of_lt (List.not_lt.mp behind) own)

/-- Two sentences of one turn stand as the turn has them when they answer the same question or none. When only one of them answers a question and had to move behind it, that one can stand after a sentence the turn has later. In "Yes. Until five." from a turn before the question, only "Yes." answers it: the order is then "Until five.", the question, "Yes." -/
theorem a_turn_reads_in_its_own_order (time turn start later : Nat) (question : Option (List Nat))
    (before : start < later) : place time turn start question < place time turn later question := by
  have own : [time, turn, start] < [time, turn, later] := by simp [List.cons_lt_cons_iff, before]
  match question with
  | none => exact own
  | some q =>
    simp only [place]
    split
    · rename_i h
      rw [ite_eq_left (List.lt_trans h own)]
      exact own
    · rename_i h
      split
      · rename_i h2
        have h1 := List.not_lt.mp h
        match q with
        | [] => simp at h
        | [a] => simp [List.cons_lt_cons_iff] at h h2 ⊢; omega
        | [a, b] => simp [List.cons_lt_cons_iff] at h h2 ⊢; omega
        | a :: b :: c :: d => simp [List.cons_lt_cons_iff] at h h2 ⊢; omega
      · exact List.append_left_lt own

/-- Every place between a question and an answer that had to move begins with the question's place, so it was moved behind that question too. A rule that puts the answer a fixed distance behind its question breaks this: a later sentence of the question's turn then stands between the two. -/
theorem only_answers_stand_between (time turn start : Nat) (question between : List Nat)
    (moved : ¬question < [time, turn, start]) (behind : question < between)
    (before : between < place time turn start (some question)) : question <+: between := by
  simp only [place, ite_eq_right moved] at before
  clear moved
  induction question generalizing between with
  | nil => exact List.nil_prefix
  | cons a rest ih =>
    match between with
    | [] => simp at behind
    | b :: tail =>
      simp only [List.cons_append, List.cons_lt_cons_iff] at behind before
      have : a = b := by omega
      subst this
      simp only [Nat.lt_irrefl, true_and, false_or] at behind before
      exact List.cons_prefix_cons.mpr ⟨rfl, ih tail behind before⟩

/-- What a group reads of one version: the sentences it lists whose one row holds the words. -/
def readOf {Slot : Type} (row : Slot → Sentence) (version : List Slot) : List Slot :=
  version.filter fun slot => row slot == .filled

/-- The sentences a version lists, by the place each has from its write on (`place`, and the slot where two have one place). -/
def inOrder {Slot : Type} (place : Slot → Nat) (listed : List Slot) : List Slot :=
  listed.mergeSort fun a b => decide (place a ≤ place b)

theorem inOrder_sorted {Slot : Type} (place : Slot → Nat) (listed : List Slot) :
    (inOrder place listed).Pairwise fun a b => place a ≤ place b := by
  have h := List.pairwise_mergeSort (le := fun a b => decide (place a ≤ place b))
    (by intro a b c; simp; omega) (by intro a b; simp; omega) listed
  exact h.imp (by simp)

/-- Whoever reads a decision reads it in the order said, whatever the group has now and had before. -/
theorem every_read_is_in_the_order_said {Slot : Type} (place : Slot → Nat) (row : Slot → Sentence)
    (listed : List Slot) :
    (readOf row (inOrder place listed)).Pairwise fun a b => place a ≤ place b :=
  (inOrder_sorted place listed).sublist List.filter_sublist

/-- The numbers a holder stores with the sentences it has. They follow from the places and are never an input. -/
def numbers {Slot : Type} (place : Slot → Nat) (row : Slot → Sentence) (listed : List Slot) :
    List (Slot × Nat) :=
  (readOf row (inOrder place listed)).zipIdx 1

/-- What the group holds is the same without a withheld sentence, wherever that stands. -/
theorem a_withheld_sentence_moves_no_number {Slot : Type} (place : Slot → Nat)
    (apart : ∀ a b, place a = place b → a = b) (row : Slot → Sentence) (slot : Slot)
    (withheld : row slot = .blank) (listed : List Slot) :
    numbers place row (slot :: listed) = numbers place row listed := by
  unfold numbers
  congr 1
  refine List.Perm.eq_of_pairwise (le := fun a b => place a ≤ place b)
    (fun a b _ _ ab ba => apart a b (Nat.le_antisymm ab ba))
    (every_read_is_in_the_order_said ..) (every_read_is_in_the_order_said ..) ?_
  refine (((List.mergeSort_perm _ _).filter _).trans ?_).trans
    ((List.mergeSort_perm _ _).filter _).symm
  simp [withheld]

/-- What the rows of a group stand by when they are numbered again, in the order of the numbers they have. A row whose sayer was erased with the original has no place, and stands behind the last one before it that has one. -/
def standing (last : Nat) : List (Option Nat) → List Nat
  | [] => []
  | none :: rest => last :: standing last rest
  | some place :: rest => place :: standing place rest

/-- Nothing turns round when a row has no place any more: what the rows are sorted by rises along the numbers they have, and a sort leaves equals as they were. -/
theorem a_row_without_a_place_keeps_its_order (last : Nat) (numbered : List (Option Nat))
    (sorted : (last :: numbered.filterMap id).Pairwise (· ≤ ·)) :
    (last :: standing last numbered).Pairwise (· ≤ ·) := by
  induction numbered generalizing last with
  | nil => simp [standing]
  | cons row rest ih =>
    cases row with
    | none =>
      have h := ih last (by simpa using sorted)
      simp only [standing, List.pairwise_cons] at h ⊢
      exact ⟨by intro a m; cases List.mem_cons.mp m with
        | inl e => omega
        | inr m => exact h.1 a m, h⟩
    | some place =>
      simp only [List.filterMap_cons, id, List.pairwise_cons] at sorted
      have h := ih place (List.pairwise_cons.mpr sorted.2)
      have le : last ≤ place := sorted.1 place (by simp)
      simp only [standing, List.pairwise_cons] at h ⊢
      exact ⟨by intro a m; cases List.mem_cons.mp m with
        | inl e => omega
        | inr m => exact Nat.le_trans le (h.1 a m), h⟩

/-- Blank the row of one sentence. -/
def blanked {Slot : Type} [DecidableEq Slot] (slot : Slot) (row : Slot → Sentence) : Slot → Sentence :=
  fun other => if other = slot then .blank else row other

/-- A version lists its sentences and copies none, so a sentence taken back is gone from every version at once. -/
theorem a_sentence_taken_back_is_in_no_version {Slot : Type} [DecidableEq Slot] (slot : Slot)
    (row : Slot → Sentence) (version : List Slot) : slot ∉ readOf (blanked slot row) version := by
  simp [readOf, blanked]

/-- The decisions of one space: the row of every sentence, what each decision lists, and the sentences its search text holds. -/
structure Space (Decision Slot : Type) where
  row : Slot → Sentence
  lists : Decision → List Slot
  text : Decision → List Slot

/-- Every search text says what the read of its decision shows. -/
def Space.textIsRead {Decision Slot : Type} (space : Space Decision Slot) : Prop :=
  ∀ decision, space.text decision = readOf space.row (space.lists decision)

/-- How `decision` stands to an act about `named` that blanks `slot`. -/
def listing {Decision Slot : Type} [DecidableEq Decision] [DecidableEq Slot]
    (space : Space Decision Slot) (named : Decision) (slot : Slot) (decision : Decision) : Listing :=
  if slot ∈ space.lists decision then if decision = named then .named else .besideIt else .listsItNot

/-- Blank the row of `slot` for `named`, and make the texts anew that `Proxiima.Decisions.textFollows` names. -/
def withdraw {Decision Slot : Type} [DecidableEq Decision] [DecidableEq Slot]
    (space : Space Decision Slot) (named : Decision) (slot : Slot) : Space Decision Slot :=
  { space with
    row := blanked slot space.row
    text := fun decision =>
      if textFollows (listing space named slot decision) then
        readOf (blanked slot space.row) (space.lists decision)
      else space.text decision }

/-- Whichever decision of a space an act is about, the search text of none keeps a sentence the act blanked. Making only the text of the named one anew does not hold this. -/
theorem no_search_text_keeps_a_blanked_sentence {Decision Slot : Type} [DecidableEq Decision]
    [DecidableEq Slot] (space : Space Decision Slot) (named : Decision) (slot : Slot)
    (before : space.textIsRead) :
    (withdraw space named slot).textIsRead ∧
      ∀ decision, slot ∉ (withdraw space named slot).text decision := by
  have read : (withdraw space named slot).textIsRead := by
    intro decision
    simp only [withdraw, listing]
    split
    · split <;> simp [textFollows]
    · rename_i absent
      simp only [textFollows, Bool.false_eq_true, ite_false, before decision, readOf]
      refine List.filter_congr fun other listed => ?_
      have : other ≠ slot := fun same => absent (same ▸ listed)
      simp [blanked, this]
  refine ⟨read, fun decision => ?_⟩
  rw [read decision]
  exact a_sentence_taken_back_is_in_no_version slot space.row _

/-- One decision over time. `place` is kept with the originals, `row` says what the holder has, and `listed` is what the newest version lists. -/
structure Kept (Slot : Type) where
  place : Slot → Nat
  row : Slot → Sentence
  listed : List Slot

/-- What anybody can do to a decision, one act after the other. -/
inductive Act (Slot : Type) where
  | give (slot : Slot)
  | takeBack (slot : Slot)
  /-- A correction joins, however long it waited, with its own sentences withheld until they are given. -/
  | join (new : List Slot)
  /-- It leaves an owner (`Proxiima.Decisions.afterMove`). -/
  | move (kind : Proxiima.OwnerAuthority.OwnerKind)

/-- The decision after one act. -/
def after {Slot : Type} [DecidableEq Slot] (kept : Kept Slot) : Act Slot → Kept Slot
  | .give slot => { kept with row := fun other => if other = slot then .filled else kept.row other }
  | .takeBack slot => { kept with row := blanked slot kept.row }
  | .join new => { kept with
      row := fun other => if other ∈ new then .blank else kept.row other
      listed := kept.listed ++ new }
  | .move kind => { kept with row := fun slot => afterMove kind (kept.row slot) }

/-- What the holder reads. -/
def Kept.read {Slot : Type} (kept : Kept Slot) : List Slot :=
  readOf kept.row (inOrder kept.place kept.listed)

/-- A correction that joins gives none of its sentences by that. -/
theorem a_join_gives_nothing {Slot : Type} [DecidableEq Slot] (kept : Kept Slot)
    (new : List Slot) (slot : Slot) (joins : slot ∈ new) :
    slot ∉ (after kept (.join new)).read := by
  simp [Kept.read, readOf, after, joins]

/-- What is taken back is read no more. -/
theorem a_take_back_is_read_no_more {Slot : Type} [DecidableEq Slot] (kept : Kept Slot)
    (slot : Slot) : slot ∉ (after kept (.takeBack slot)).read := by
  simp [Kept.read, readOf, after, blanked]

/-- A decision that leaves a person's space arrives with none of its sentences. -/
theorem a_move_from_a_person_gives_nothing {Slot : Type} [DecidableEq Slot] (kept : Kept Slot) :
    (after kept (.move .personal)).read = [] := by
  rw [Kept.read, readOf, List.filter_eq_nil_iff]
  intro slot _
  simp only [after]
  cases kept.row slot <;> decide

theorem no_act_changes_a_place {Slot : Type} [DecidableEq Slot] (kept : Kept Slot)
    (acts : List (Act Slot)) : (acts.foldl after kept).place = kept.place := by
  induction acts generalizing kept with
  | nil => rfl
  | cons act rest ih => rw [List.foldl_cons, ih]; cases act <;> rfl

/-- After any sequence of acts, by whoever and however often, the holder reads in the order the sentences were written in. -/
theorem no_sequence_changes_the_order_said {Slot : Type} [DecidableEq Slot] (kept : Kept Slot)
    (acts : List (Act Slot)) :
    (acts.foldl after kept).read.Pairwise fun a b => kept.place a ≤ kept.place b := by
  have h := every_read_is_in_the_order_said (acts.foldl after kept).place
    (acts.foldl after kept).row (acts.foldl after kept).listed
  simpa only [Kept.read, no_act_changes_a_place] using h

-- A correction waits while three earlier sentences are given, and joins as the last.
#guard ([.give 4, .give 1, .give 2, .give 3, .join [5], .give 5].foldl after
  { place := id, row := fun _ => .blank, listed := [1, 2, 3, 4] } : Kept Nat).read = [1, 2, 3, 4, 5]

-- Two sentences are taken back and given again.
#guard ([.give 1, .give 2, .takeBack 1, .takeBack 2, .give 2, .give 1].foldl after
  { place := id, row := fun _ => .blank, listed := [2, 1] } : Kept Nat).read = [1, 2]

end Causa.Decisions
