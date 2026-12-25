import Proxiima.Decisions
import Proxiima.OwnerAuthority
import Proxiima.Search

/-! Causa — Decisions: the quote of a sentence, over the rule of `Proxiima.Decisions.endsUnit` -/

namespace Causa.Decisions

open Proxiima.Decisions

/-- Every sentence of a version fits the text one answer may carry, so no reader is told of a sentence that was cut away. -/
theorem all_sentences_fit_one_answer :
    sentenceMax * sentenceMaxChars ≤ Proxiima.Search.textMaxChars := by decide

open Proxiima.OwnerAuthority in
/-- A transfer withholds the sentences of a decision right after it moved the series, before it checks the roles and commits. -/
theorem a_transfer_withholds_before_it_commits :
    transferOrder.idxOf .withholdSentences = transferOrder.idxOf .moveSeries + 1 := by decide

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

end Causa.Decisions
