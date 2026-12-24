import Proxiima.Query

/-! Causa — Turns shown once -/

namespace Causa

/-- Put a turn with the first message all of whose turns it copies, or let it start one. -/
def placeTurn {α : Type} (same : α → α → Bool) (x : α) : List (List α) → List (List α)
  | [] => [[x]]
  | g :: groups =>
    if !g.isEmpty && g.all (same · x) then (g ++ [x]) :: groups
    else g :: placeTurn same x groups

/-- The messages of a page, each with every turn that stores it, in the order their best turn came. -/
def mergeCopies {α : Type} (same : α → α → Bool) (page : List α) : List (List α) :=
  page.foldl (fun groups x => placeTurn same x groups) []

theorem place_perm {α : Type} (same : α → α → Bool) (x : α) (groups : List (List α)) :
    (placeTurn same x groups).flatten.Perm (x :: groups.flatten) := by
  induction groups with
  | nil => simp [placeTurn]
  | cons g rest ih =>
    by_cases h : (!g.isEmpty && g.all (same · x)) = true
    · simp only [placeTurn, h, ite_true, List.flatten_cons, List.append_assoc]
      exact List.perm_middle
    · simp only [placeTurn, h, List.flatten_cons]
      exact (List.Perm.append_left g ih).trans List.perm_middle

/-- Merging loses no turn and invents none: the messages hold the page's turns, each once. -/
theorem merge_is_a_rearrangement {α : Type} (same : α → α → Bool) (page : List α) :
    (mergeCopies same page).flatten.Perm page := by
  suffices h : ∀ groups : List (List α),
      (page.foldl (fun gs x => placeTurn same x gs) groups).flatten.Perm (groups.flatten ++ page) by
    simpa [mergeCopies] using h []
  induction page with
  | nil => intro groups; simp
  | cons x rest ih =>
    intro groups
    refine (ih (placeTurn same x groups)).trans ?_
    refine (List.Perm.append_right rest (place_perm same x groups)).trans ?_
    simpa using (List.perm_middle (a := x) (l₁ := groups.flatten) (l₂ := rest)).symm

/-- Every turn of a message is the same message as each turn that joined after it. -/
def Copies {α : Type} (same : α → α → Bool) (g : List α) : Prop :=
  g.Pairwise (fun a b => same a b = true)

theorem place_keeps_copies {α : Type} (same : α → α → Bool) (x : α) (groups : List (List α))
    (h : ∀ g ∈ groups, Copies same g) : ∀ g ∈ placeTurn same x groups, Copies same g := by
  induction groups with
  | nil =>
    intro g hg
    simp only [placeTurn, List.mem_singleton] at hg
    subst hg
    simp [Copies]
  | cons g rest ih =>
    intro g' hg'
    by_cases hjoin : (!g.isEmpty && g.all (same · x)) = true
    · simp only [placeTurn, hjoin, ite_true, List.mem_cons] at hg'
      rcases hg' with rfl | hg'
      · have hall : ∀ a ∈ g, same a x = true := by
          simp only [Bool.and_eq_true, List.all_eq_true] at hjoin
          exact hjoin.2
        have hg := h g (List.mem_cons_self ..)
        unfold Copies at hg ⊢
        rw [List.pairwise_append]
        exact ⟨hg, by simp, fun a ha b hb => by
          simp only [List.mem_singleton] at hb; subst hb; exact hall a ha⟩
      · exact h g' (List.mem_cons_of_mem _ hg')
    · have hstay : placeTurn same x (g :: rest) = g :: placeTurn same x rest := by
        simp [placeTurn, hjoin]
      rw [hstay] at hg'
      rcases List.mem_cons.mp hg' with heq | hg'
      · exact heq ▸ h g (List.mem_cons_self ..)
      · exact ih (fun g hg => h g (List.mem_cons_of_mem _ hg)) g' hg'

/-- A message holds only copies of one another, in whatever order the page came. -/
theorem groups_hold_only_copies {α : Type} (same : α → α → Bool) (page : List α) :
    ∀ g ∈ mergeCopies same page, Copies same g := by
  suffices h : ∀ groups : List (List α), (∀ g ∈ groups, Copies same g) →
      ∀ g ∈ page.foldl (fun gs x => placeTurn same x gs) groups, Copies same g by
    exact h [] (by simp)
  induction page with
  | nil => intro groups h; simpa using h
  | cons x rest ih =>
    intro groups h
    exact ih _ (place_keeps_copies same x groups h)

/-- The turn that stands for its copies is the one stored first, by admission. -/
def shownTurn (first : Nat) (copies : List Nat) : Nat := copies.foldl min first

/-- No copy was stored before the turn that stands for them. -/
theorem shown_is_stored_first (first : Nat) (copies : List Nat) :
    shownTurn first copies ≤ first ∧ ∀ c ∈ copies, shownTurn first copies ≤ c := by
  induction copies generalizing first with
  | nil => simp [shownTurn]
  | cons c rest ih =>
    have h := ih (min first c)
    simp only [shownTurn, List.foldl_cons] at h ⊢
    refine ⟨Nat.le_trans h.1 (Nat.min_le_left _ _), ?_⟩
    intro d hd
    rcases List.mem_cons.mp hd with rfl | hd
    · exact Nat.le_trans h.1 (Nat.min_le_right _ _)
    · exact h.2 d hd

/-- What two stored turns are to each other, as `Proxiima.Query.sameMessage` asks it. -/
structure Likeness where
  sameOwner : Bool
  sameTool : Bool
  otherConversation : Bool
  sameSpeaker : Bool
  sameText : Bool
  bothTimesKnown : Bool
  sameInstant : Bool

/-- `Proxiima.Query.sameMessage` over the likeness of two turns. -/
def Likeness.same (l : Likeness) : Bool :=
  Proxiima.Query.sameMessage l.sameOwner l.sameTool l.otherConversation l.sameSpeaker l.sameText
    l.bothTimesKnown l.sameInstant

/-- Two turns of one conversation never stand in one message, in whatever order the page came. -/
theorem one_conversation_never_shares_a_message {α : Type} (like : α → α → Likeness) (page : List α) :
    ∀ g ∈ mergeCopies (fun a b => (like a b).same) page,
      g.Pairwise (fun a b => (like a b).otherConversation = true) := by
  intro g hg
  refine (groups_hold_only_copies _ page g hg).imp ?_
  intro a b h
  cases ho : (like a b).otherConversation with
  | true => rfl
  | false =>
    simp [Likeness.same, ho, Proxiima.Query.one_conversation_keeps_both] at h

end Causa
