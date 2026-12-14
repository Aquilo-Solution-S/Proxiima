import Causa.Prelude
import Causa.Owner
import Causa.Identity
import Causa.Memory
import Proxiima.Goals

/-! Causa — Goals -/

namespace Causa

open Proxiima.Goals (GoalState)

/-- Whitespace trimmed by the stored Goal text constraint. -/
def goalTextBlankChar (c : Char) : Bool :=
  c == ' ' || c == '\t' || c == '\n' || c == '\r' || c == '\x0b' || c == '\x0c'

/-- Admissibility of a present Goal prompt. -/
def GoalTextNonblank (s : Text) : Prop :=
  s.toByteArray.data.any (fun b => !goalTextBlankChar (Char.ofNat b.toNat)) = true

/-- The exact version pins declared by a Goal, distinct from its parent series. -/
structure GoalPins where
  assignment_t  : Option MemoryId
  dependency_t  : List GoalId
  evidence_t    : List MemoryId
  motivated_by  : List MemoryId
  close_fact_t  : Option MemoryId
  write_act_t   : Option MemoryId

structure Goal where
  handle        : Handle
  t             : GoalId
  owner         : Owner
  writer        : WriterAttribution
  title         : Text
  text          : Option Text
  state         : GoalState
  request_id    : Text
  pins          : GoalPins
  parent_handle : Option Handle
  tick          : Instant
  /-- `Proxiima.Goals.GoalState.terminal`. -/
  terminal_close_fact :
    state.terminal = true ↔ pins.close_fact_t.isSome = true
  text_nonblank :
    ∀ s, text = some s → GoalTextNonblank s

def goal_handle : Goal → Handle := Goal.handle
def goal_t : Goal → GoalId := Goal.t
def goal_id : Goal → GoalId := Goal.t
def goal_owner : Goal → Owner := Goal.owner
def goal_state : Goal → GoalState := Goal.state
def goal_close_fact_t : Goal → Option MemoryId := fun g => g.pins.close_fact_t
def goal_assignment : Goal → Option MemoryId := fun g => g.pins.assignment_t
def goal_dependencies : Goal → List GoalId := fun g => g.pins.dependency_t
def goal_evidence : Goal → List MemoryId := fun g => g.pins.evidence_t
def goal_motivated_by : Goal → List MemoryId := fun g => g.pins.motivated_by
def goal_write_act_t : Goal → Option MemoryId := fun g => g.pins.write_act_t

def goal_motivations_valid
    (memories : Set Memory) (goal : Goal) : Prop :=
  ∀ id : MemoryId, id ∈ goal_motivated_by goal →
    ∃ p : Memory,
      p ∈ memories ∧ memory_t p = id ∧
      memory_kind p = .Perspective ∧
      memory_owner p = goal_owner goal

def perspective_guidance_valid
    (_memories : Set Memory) (goals : Set Goal) (p : Memory) : Prop :=
  memory_kind p = .Perspective →
    ∀ id : GoalId, id ∈ memory_guided_by p →
      ∃ g : Goal,
        g ∈ goals ∧ goal_t g = id ∧
        goal_owner g = memory_owner p

def goal_motivations_retained_valid
    (memories : Set Memory) (_goals : Set Goal)
    (targets : Set ErasedPinTarget) (goal : Goal) : Prop :=
  ∀ id : MemoryId, id ∈ goal_motivated_by goal →
    (∃ p : Memory,
      p ∈ memories ∧ memory_t p = id ∧
      memory_kind p = .Perspective ∧
      memory_owner p = goal_owner goal) ∨
    (∃ e : ErasedPinTarget,
      e ∈ targets ∧ erased_pin_target_t e = id ∧
      erased_pin_target_kind e = .Perspective)

def perspective_guidance_retained_valid
    (_memories : Set Memory) (goals : Set Goal)
    (targets : Set ErasedPinTarget) (p : Memory) : Prop :=
  memory_kind p = .Perspective →
    ∀ id : GoalId, id ∈ memory_guided_by p →
      (∃ g : Goal,
        g ∈ goals ∧ goal_t g = id ∧
        goal_owner g = memory_owner p) ∨
      (∃ e : ErasedPinTarget,
        e ∈ targets ∧ erased_pin_target_t e = id ∧
        erased_pin_target_kind e = .Goal)

def ErasedTargetsDisjointGoals
    (targets : Set ErasedPinTarget) (goals : Set Goal) : Prop :=
  ∀ e : ErasedPinTarget, e ∈ targets →
    ∀ g : Goal, g ∈ goals → erased_pin_target_t e ≠ goal_t g

/-- The version identities contained in the Goal's declared pins, one list per field of `Causa.GoalPins`. -/
def goalDeclaredTargetIds (g : Goal) : List Id :=
  g.pins.assignment_t.toList ++ g.pins.dependency_t ++ g.pins.evidence_t ++
    g.pins.motivated_by ++ g.pins.close_fact_t.toList ++ g.pins.write_act_t.toList

def GoalIdUnique (goals : Set Goal) : Prop :=
  ∀ g1 g2 : Goal,
    g1 ∈ goals →
    g2 ∈ goals →
    goal_t g1 = goal_t g2 →
    g1 = g2

instance : AppendOnly Goal := ⟨⟩

/-- The Goal tree at one moment. -/
structure GoalForest where
  state  : Handle → Option GoalState
  parent : Handle → Option Handle
  born   : Handle → Nat
  clock  : Nat

def forestChildOf (F : GoalForest) (c p : Handle) : Prop :=
  (F.state c).isSome = true ∧ F.parent c = some p

/-- The open ancestry invariant of a Goal forest. -/
def NoOpenUnderClosed (F : GoalForest) : Prop :=
  ∀ (c p : Handle) (sc sp : GoalState),
    F.parent c = some p → F.state c = some sc → F.state p = some sp →
    sc.isOpen = true → sp.isOpen = true

/-- The parent existence invariant of a Goal forest. -/
def ParentsExist (F : GoalForest) : Prop :=
  ∀ c p : Handle, (F.state c).isSome = true → F.parent c = some p →
    (F.state p).isSome = true

/-- The creation order invariant for parent and child series. -/
def ParentOlder (F : GoalForest) : Prop :=
  ∀ c p : Handle, forestChildOf F c p → F.born p < F.born c

/-- The birth clock invariant of a Goal forest. -/
def BornBelowClock (F : GoalForest) : Prop :=
  ∀ h : Handle, (F.state h).isSome = true → F.born h < F.clock

structure GoalForestInv (F : GoalForest) : Prop where
  noOpenUnderClosed : NoOpenUnderClosed F
  parentsExist      : ParentsExist F
  parentOlder       : ParentOlder F
  bornBelowClock    : BornBelowClock F

/-- No sub-goal of the series blocks its close: `Proxiima.Goals.GoalState.isOpen`. -/
def NoOpenChild (F : GoalForest) (x : Handle) : Prop :=
  ∀ (c : Handle) (s : GoalState), F.parent c = some x → F.state c = some s →
    Proxiima.Goals.GoalState.isOpen s = false

/-- Creation of a Goal series. -/
structure ForestBirth (F F' : GoalForest) (x : Handle) (parent : Option Handle) : Prop where
  fresh     : F.state x = none
  state_x   : F'.state x = some .Active
  parent_x  : F'.parent x = parent
  born_x    : F'.born x = F.clock
  clock     : F'.clock = F.clock + 1
  state_eq  : ∀ h, h ≠ x → F'.state h = F.state h
  parent_eq : ∀ h, h ≠ x → F'.parent h = F.parent h
  born_eq   : ∀ h, h ≠ x → F'.born h = F.born h

/-- A state change on an existing Goal series. -/
structure ForestRelabel (F F' : GoalForest) (x : Handle) (old new : GoalState) : Prop where
  state_old : F.state x = some old
  state_x   : F'.state x = some new
  state_eq  : ∀ h, h ≠ x → F'.state h = F.state h
  parent    : F'.parent = F.parent
  born      : F'.born = F.born
  clock     : F'.clock = F.clock

/-- A lifecycle step on the Goal forest. -/
inductive GoalStep : GoalForest → GoalForest → Prop where
  | set {F F' : GoalForest} (x : Handle) :
      ForestBirth F F' x none → GoalStep F F'
  | decompose {F F' : GoalForest} (p x : Handle) {ps : GoalState} :
      (ps = .Active ∨ ps = .InProgress) → F.state p = some ps → ForestBirth F F' x (some p) →
      GoalStep F F'
  | start {F F' : GoalForest} (x : Handle) :
      ForestRelabel F F' x .Active .InProgress → GoalStep F F'
  | release {F F' : GoalForest} (x : Handle) :
      ForestRelabel F F' x .InProgress .Active → GoalStep F F'
  | pause {F F' : GoalForest} (x : Handle) {old : GoalState} :
      (old = .Active ∨ old = .InProgress) → ForestRelabel F F' x old .Paused → GoalStep F F'
  | resume {F F' : GoalForest} (x : Handle) :
      ForestRelabel F F' x .Paused .Active → GoalStep F F'
  | modify {F F' : GoalForest} (x : Handle) {old : GoalState} :
      (old = .Active ∨ old = .InProgress) → ForestRelabel F F' x old old → GoalStep F F'
  | achieve {F F' : GoalForest} (x : Handle) {old : GoalState} :
      (old = .Active ∨ old = .InProgress) → NoOpenChild F x → ForestRelabel F F' x old .Achieved →
      GoalStep F F'
  | abandon {F F' : GoalForest} (x : Handle) {old : GoalState} :
      old.isOpen = true → NoOpenChild F x → ForestRelabel F F' x old .Abandoned →
      GoalStep F F'

theorem relabel_isSome {F F' : GoalForest} {x : Handle} {old new : GoalState}
    (r : ForestRelabel F F' x old new) (h : Handle) :
    (F'.state h).isSome = (F.state h).isSome := by
  cases Classical.em (h = x) with
  | inl hx => subst hx; rw [r.state_x, r.state_old]; rfl
  | inr hx => rw [r.state_eq h hx]

/-- The forest shape conditions preserved by relabeling. -/
theorem relabel_keeps_shape {F F' : GoalForest} {x : Handle} {old new : GoalState}
    (inv : GoalForestInv F) (r : ForestRelabel F F' x old new) :
    ParentsExist F' ∧ ParentOlder F' ∧ BornBelowClock F' := by
  refine ⟨?_, ?_, ?_⟩
  · intro c p hc hp
    rw [relabel_isSome r] at hc ⊢
    rw [r.parent] at hp
    exact inv.parentsExist c p hc hp
  · intro c p ⟨hc, hp⟩
    rw [relabel_isSome r] at hc
    rw [r.parent] at hp
    rw [r.born]
    exact inv.parentOlder c p ⟨hc, hp⟩
  · intro h hh
    rw [relabel_isSome r] at hh
    rw [r.born, r.clock]
    exact inv.bornBelowClock h hh

/-- Preservation of forest validity by relabeling to an open state from an open state. -/
theorem open_relabel_preserves {F F' : GoalForest} {x : Handle} {old new : GoalState}
    (inv : GoalForestInv F) (r : ForestRelabel F F' x old new)
    (hold : old.isOpen = true) (hnew : new.isOpen = true) : GoalForestInv F' := by
  obtain ⟨hpe, hpo, hbc⟩ := relabel_keeps_shape inv r
  refine ⟨?_, hpe, hpo, hbc⟩
  intro c p sc sp hp hc hsp hopen
  rw [r.parent] at hp
  cases Classical.em (p = x) with
  | inl hpx =>
    subst hpx
    rw [r.state_x] at hsp
    cases hsp
    exact hnew
  | inr hpx =>
    rw [r.state_eq p hpx] at hsp
    cases Classical.em (c = x) with
    | inl hcx =>
      subst hcx
      exact inv.noOpenUnderClosed c p old sp hp r.state_old hsp hold
    | inr hcx =>
      rw [r.state_eq c hcx] at hc
      exact inv.noOpenUnderClosed c p sc sp hp hc hsp hopen

/-- Preservation of forest validity by closing a series with no open child. -/
theorem closing_relabel_preserves {F F' : GoalForest} {x : Handle} {old new : GoalState}
    (inv : GoalForestInv F) (hchild : NoOpenChild F x) (r : ForestRelabel F F' x old new)
    (hnew : new.isOpen = false) : GoalForestInv F' := by
  obtain ⟨hpe, hpo, hbc⟩ := relabel_keeps_shape inv r
  refine ⟨?_, hpe, hpo, hbc⟩
  intro c p sc sp hp hc hsp hopen
  rw [r.parent] at hp
  cases Classical.em (c = x) with
  | inl hcx =>
    subst hcx
    rw [r.state_x] at hc
    cases hc
    rw [hnew] at hopen
    cases hopen
  | inr hcx =>
    rw [r.state_eq c hcx] at hc
    cases Classical.em (p = x) with
    | inl hpx =>
      subst hpx
      rw [show sc.isOpen = false from hchild c sc hp hc] at hopen
      cases hopen
    | inr hpx =>
      rw [r.state_eq p hpx] at hsp
      exact inv.noOpenUnderClosed c p sc sp hp hc hsp hopen

/-- Preservation of forest validity by creating a root or a child of an open series. -/
theorem birth_preserves {F F' : GoalForest} {x : Handle} {parent : Option Handle}
    (inv : GoalForestInv F) (b : ForestBirth F F' x parent)
    (hparent : ∀ p, parent = some p → ∃ ps, F.state p = some ps ∧ ps.isOpen = true) :
    GoalForestInv F' := by

  have live_ne : ∀ h, (F.state h).isSome = true → h ≠ x := by
    intro h hh hx
    subst hx
    rw [b.fresh] at hh
    cases hh
  have parent_ne : ∀ c p, (F.state c).isSome = true → F.parent c = some p → p ≠ x := by
    intro c p hc hp
    exact live_ne p (inv.parentsExist c p hc hp)
  have isSome' : ∀ h, h ≠ x → (F'.state h).isSome = (F.state h).isSome := by
    intro h hx
    rw [b.state_eq h hx]
  refine ⟨?_, ?_, ?_, ?_⟩
  · intro c p sc sp hp hc hsp hopen
    cases Classical.em (c = x) with
    | inl hcx =>
      subst hcx
      rw [b.parent_x] at hp
      obtain ⟨ps, hpa, hps⟩ := hparent p hp
      have hpx : p ≠ c := live_ne p (by rw [hpa]; rfl)
      rw [b.state_eq p hpx, hpa] at hsp
      cases hsp
      exact hps
    | inr hcx =>
      rw [b.parent_eq c hcx] at hp
      rw [b.state_eq c hcx] at hc
      have hpx := parent_ne c p (by rw [hc]; rfl) hp
      rw [b.state_eq p hpx] at hsp
      exact inv.noOpenUnderClosed c p sc sp hp hc hsp hopen
  · intro c p hc hp
    cases Classical.em (c = x) with
    | inl hcx =>
      subst hcx
      rw [b.parent_x] at hp
      obtain ⟨ps, hpa, _⟩ := hparent p hp
      have hpx : p ≠ c := live_ne p (by rw [hpa]; rfl)
      rw [isSome' p hpx, hpa]
      rfl
    | inr hcx =>
      rw [isSome' c hcx] at hc
      rw [b.parent_eq c hcx] at hp
      have hpx := parent_ne c p hc hp
      rw [isSome' p hpx]
      exact inv.parentsExist c p hc hp
  · intro c p ⟨hc, hp⟩
    cases Classical.em (c = x) with
    | inl hcx =>
      subst hcx
      rw [b.parent_x] at hp
      obtain ⟨ps, hpa, _⟩ := hparent p hp
      have hlive : (F.state p).isSome = true := by rw [hpa]; rfl
      have hpx : p ≠ c := live_ne p hlive
      rw [b.born_eq p hpx, b.born_x]
      exact inv.bornBelowClock p hlive
    | inr hcx =>
      rw [isSome' c hcx] at hc
      rw [b.parent_eq c hcx] at hp
      have hpx := parent_ne c p hc hp
      rw [b.born_eq c hcx, b.born_eq p hpx]
      exact inv.parentOlder c p ⟨hc, hp⟩
  · intro h hh
    rw [b.clock]
    cases Classical.em (h = x) with
    | inl hx =>
      subst hx
      rw [b.born_x]
      exact Nat.lt_succ_self _
    | inr hx =>
      rw [isSome' h hx] at hh
      rw [b.born_eq h hx]
      exact Nat.lt_succ_of_lt (inv.bornBelowClock h hh)

private theorem live_isOpen {s : GoalState} (h : s = .Active ∨ s = .InProgress) :
    s.isOpen = true := by
  rcases h with rfl | rfl <;> rfl

theorem set_preserves {F F' : GoalForest} {x : Handle}
    (inv : GoalForestInv F) (b : ForestBirth F F' x none) : GoalForestInv F' :=
  birth_preserves inv b (fun _ h => by cases h)

theorem decompose_preserves {F F' : GoalForest} {p x : Handle} {ps : GoalState}
    (inv : GoalForestInv F) (hlive : ps = .Active ∨ ps = .InProgress) (hp : F.state p = some ps)
    (b : ForestBirth F F' x (some p)) : GoalForestInv F' :=
  birth_preserves inv b (fun q h => by cases h; exact ⟨ps, hp, live_isOpen hlive⟩)

theorem start_preserves {F F' : GoalForest} {x : Handle}
    (inv : GoalForestInv F) (r : ForestRelabel F F' x .Active .InProgress) : GoalForestInv F' :=
  open_relabel_preserves inv r rfl rfl

theorem release_preserves {F F' : GoalForest} {x : Handle}
    (inv : GoalForestInv F) (r : ForestRelabel F F' x .InProgress .Active) : GoalForestInv F' :=
  open_relabel_preserves inv r rfl rfl

theorem pause_preserves {F F' : GoalForest} {x : Handle} {old : GoalState}
    (inv : GoalForestInv F) (hlive : old = .Active ∨ old = .InProgress)
    (r : ForestRelabel F F' x old .Paused) : GoalForestInv F' :=
  open_relabel_preserves inv r (live_isOpen hlive) rfl

theorem resume_preserves {F F' : GoalForest} {x : Handle}
    (inv : GoalForestInv F) (r : ForestRelabel F F' x .Paused .Active) : GoalForestInv F' :=
  open_relabel_preserves inv r rfl rfl

theorem modify_preserves {F F' : GoalForest} {x : Handle} {old : GoalState}
    (inv : GoalForestInv F) (hlive : old = .Active ∨ old = .InProgress)
    (r : ForestRelabel F F' x old old) : GoalForestInv F' :=
  open_relabel_preserves inv r (live_isOpen hlive) (live_isOpen hlive)

theorem achieve_preserves {F F' : GoalForest} {x : Handle} {old : GoalState}
    (inv : GoalForestInv F) (hchild : NoOpenChild F x)
    (r : ForestRelabel F F' x old .Achieved) : GoalForestInv F' :=
  closing_relabel_preserves inv hchild r rfl

theorem abandon_preserves {F F' : GoalForest} {x : Handle} {old : GoalState}
    (inv : GoalForestInv F) (hchild : NoOpenChild F x)
    (r : ForestRelabel F F' x old .Abandoned) : GoalForestInv F' :=
  closing_relabel_preserves inv hchild r rfl

theorem goalStep_preserves_inv :
    ∀ {F F' : GoalForest}, GoalForestInv F → GoalStep F F' → GoalForestInv F' := by
  intro F F' inv step
  cases step with
  | set _ b => exact set_preserves inv b
  | decompose _ _ hlive hp b => exact decompose_preserves inv hlive hp b
  | start _ r => exact start_preserves inv r
  | release _ r => exact release_preserves inv r
  | pause _ hlive r => exact pause_preserves inv hlive r
  | resume _ r => exact resume_preserves inv r
  | modify _ hlive r => exact modify_preserves inv hlive r
  | achieve _ _ hchild r => exact achieve_preserves inv hchild r
  | abandon _ _ hchild r => exact abandon_preserves inv hchild r

def emptyForest : GoalForest where
  state  := fun _ => none
  parent := fun _ => none
  born   := fun _ => 0
  clock  := 0

inductive GoalForestReachable : GoalForest → Prop where
  | empty : GoalForestReachable emptyForest
  | step {F F' : GoalForest} : GoalForestReachable F → GoalStep F F' → GoalForestReachable F'

theorem emptyForest_inv : GoalForestInv emptyForest := by
  refine ⟨?_, ?_, ?_, ?_⟩
  · intro _ _ _ _ _ hc
    cases hc
  · intro _ _ hc
    cases hc
  · intro _ _ ⟨hc, _⟩
    cases hc
  · intro _ hh
    cases hh

theorem reachable_inv : ∀ {F : GoalForest}, GoalForestReachable F → GoalForestInv F := by
  intro F h
  induction h with
  | empty => exact emptyForest_inv
  | step _ step ih => exact goalStep_preserves_inv ih step

/-- The transitive descendant relation of the Goal tree. -/
inductive GoalDescends (F : GoalForest) : Handle → Handle → Prop where
  | child {d a : Handle} : forestChildOf F d a → GoalDescends F d a
  | trans {d m a : Handle} : forestChildOf F d m → GoalDescends F m a → GoalDescends F d a

/-- Closure of all descendants of a closed Goal. -/
theorem closed_ancestor_closes_descendant :
    ∀ {F : GoalForest} {d a : Handle} {sa : GoalState},
      GoalForestInv F → GoalDescends F d a →
      F.state a = some sa → sa.isOpen = false →
      ∃ sd, F.state d = some sd ∧ sd.isOpen = false := by
  intro F d a sa inv hdesc ha hclosed

  have step : ∀ c p sp, forestChildOf F c p → F.state p = some sp → sp.isOpen = false →
      ∃ sc, F.state c = some sc ∧ sc.isOpen = false := by
    intro c p sp ⟨hc, hp⟩ hsp hpc
    cases hstate : F.state c with
    | none => rw [hstate] at hc; cases hc
    | some sc =>
      refine ⟨sc, rfl, ?_⟩
      cases ho : sc.isOpen with
      | false => rfl
      | true =>
        have := inv.noOpenUnderClosed c p sc sp hp hstate hsp ho
        rw [hpc] at this
        cases this
  induction hdesc with
  | child h => exact step _ _ sa h ha hclosed
  | trans h _ ih =>
    obtain ⟨sm, hm, hmc⟩ := ih ha
    exact step _ _ sm h hm hmc

theorem descends_born_lt :
    ∀ {F : GoalForest} {d a : Handle},
      GoalForestInv F → GoalDescends F d a → F.born a < F.born d := by
  intro F d a inv h
  induction h with
  | child hc => exact inv.parentOlder _ _ hc
  | trans hc _ ih => exact Nat.lt_trans ih (inv.parentOlder _ _ hc)

/-- Acyclicity of the Goal tree. -/
theorem goal_tree_acyclic :
    ∀ {F : GoalForest} {h : Handle}, GoalForestInv F → ¬ GoalDescends F h h := by
  intro F h inv hdesc
  exact Nat.lt_irrefl _ (descends_born_lt inv hdesc)

namespace Prerequisites

/-- `b` is reached from `a` by one or more `edge` steps. -/
inductive Reaches {α : Type} (edge : α → α → Prop) (a : α) : α → Prop where
  | step {b : α} : edge a b → Reaches edge a b
  | tail {b c : α} : Reaches edge a b → edge b c → Reaches edge a c

theorem Reaches.trans {α : Type} {edge : α → α → Prop} {a b c : α}
    (first : Reaches edge a b) (second : Reaches edge b c) : Reaches edge a c := by
  induction second with
  | step h => exact .tail first h
  | tail _ h ih => exact .tail ih h

/-- The waits-on relation `edge` once the Goal `w` also waits on every series `declared` holds. -/
def withPrerequisites {α : Type} (edge : α → α → Prop) (w : α) (declared : α → Prop) : α → α → Prop :=
  fun a b => edge a b ∨ (a = w ∧ declared b)

/-- A path that may use the new edges either avoids them or runs to `w` and on from one declared series. -/
theorem Reaches.through_declaration {α : Type} {edge : α → α → Prop} {w : α} {declared : α → Prop} {a b : α}
    (path : Reaches (withPrerequisites edge w declared) a b) :
    Reaches edge a b ∨
      ((a = w ∨ Reaches edge a w) ∧ ∃ t, declared t ∧ (b = t ∨ Reaches edge t b)) := by
  induction path with
  | step h =>
    rcases h with h | ⟨hw, ht⟩
    · exact .inl (.step h)
    · exact .inr ⟨.inl hw, _, ht, .inl rfl⟩
  | tail _ h ih =>
    rcases h with h | ⟨hw, ht⟩
    · rcases ih with old | ⟨start, t, ht', reach⟩
      · exact .inl (.tail old h)
      · refine .inr ⟨start, t, ht', .inr ?_⟩
        rcases reach with same | longer
        · exact same ▸ .step h
        · exact .tail longer h
    · refine .inr ⟨?_, _, ht, .inl rfl⟩
      rcases ih with old | ⟨start, _⟩
      · exact .inr (hw ▸ old)
      · exact start

/-- `Proxiima.Goals.prerequisiteRelationAdmitted` as a graph property. A declaration the cycle walk admits closes no cycle: when what Goals wait on is acyclic and no declared series is the waiter or reaches it, the relation with the waiter's new prerequisites stays acyclic. -/
theorem admitted_prerequisites_close_no_cycle {α : Type} {edge : α → α → Prop} {w : α} {declared : α → Prop}
    (acyclic : ∀ a, ¬ Reaches edge a a)
    (admitted : ∀ t, declared t → t ≠ w ∧ ¬ Reaches edge t w) :
    ∀ a, ¬ Reaches (withPrerequisites edge w declared) a a := by
  intro a cycle
  rcases Reaches.through_declaration cycle with old | ⟨start, t, ht, back⟩
  · exact acyclic a old
  · have ⟨notOwn, notBack⟩ := admitted t ht
    rcases start with aw | aw <;> rcases back with ta | ta
    · exact notOwn (ta.symm.trans aw)
    · exact notBack (aw ▸ ta)
    · exact notBack (ta ▸ aw)
    · exact notBack (ta.trans aw)

/-- `a` depends on `d` when a path that starts with one of `a`'s prerequisites (`pre`) reaches `d` through what Goals wait on (`edge`): prerequisites and children. A path that starts with a child edge is not a dependency, so siblings may wait on each other. -/
def DependsOn {α : Type} (edge pre : α → α → Prop) (a d : α) : Prop :=
  ∃ t, pre a t ∧ (d = t ∨ Reaches edge t d)

/-- `Proxiima.Goals.prerequisiteRelationAdmitted` for dependencies. When no Goal depends on its own descendant (`below d a`), and nothing a declared series reaches is a descendant of the waiter `w` or of a Goal that already depends on `w`, no Goal depends on its own descendant once `w` also waits on the declared series: every new dependency runs through `w`'s new edges. -/
theorem admitted_prerequisites_depend_on_no_descendant {α : Type} {edge pre below : α → α → Prop}
    {w : α} {declared : α → Prop}
    (before : ∀ a d, DependsOn edge pre a d → ¬ below d a)
    (admitted : ∀ a t d, (a = w ∨ DependsOn edge pre a w) → declared t →
      (d = t ∨ Reaches edge t d) → ¬ below d a) :
    ∀ a d, DependsOn (withPrerequisites edge w declared) (withPrerequisites pre w declared) a d →
      ¬ below d a := by
  intro a d ⟨t₀, first, rest⟩
  -- What a path from `t₀` reaches once the declared edges exist: an old path, or
  -- one that runs to `w` and on from one declared series.
  have onward : d = t₀ ∨ Reaches edge t₀ d ∨
      ((t₀ = w ∨ Reaches edge t₀ w) ∧ ∃ t, declared t ∧ (d = t ∨ Reaches edge t d)) := by
    rcases rest with same | path
    · exact .inl same
    · rcases Reaches.through_declaration path with old | via
      · exact .inr (.inl old)
      · exact .inr (.inr via)
  rcases first with old | ⟨aw, ht₀⟩
  · rcases onward with same | path | ⟨toW, t, ht, fromT⟩
    · exact before a d ⟨t₀, old, .inl same⟩
    · exact before a d ⟨t₀, old, .inr path⟩
    · exact admitted a t d (.inr ⟨t₀, old, toW.elim (fun e => .inl e.symm) .inr⟩) ht fromT
  · rcases onward with same | path | ⟨_, t, ht, fromT⟩
    · exact admitted a t₀ d (.inl aw) ht₀ (.inl same)
    · exact admitted a t₀ d (.inl aw) ht₀ (.inr path)
    · exact admitted a t d (.inl aw) ht fromT

/-- A walk over fewer edges reaches no more: a history judge that counts only the waits its order forces to stand where a declaration read reaches only what the writer's walk there reached, so its refusal is the writer's (`Proxiima.Goals.prerequisiteRelationAdmitted`). -/
theorem Reaches.mono {α : Type} {fewer more : α → α → Prop} (sub : ∀ a b, fewer a b → more a b)
    {a b : α} (path : Reaches fewer a b) : Reaches more a b := by
  induction path with
  | step h => exact .step (sub _ _ h)
  | tail _ h ih => exact .tail ih (sub _ _ h)

/-- A dependency over fewer edges is one over more: a declaration such a judge refuses for a Goal depending on its own descendant was refused where it was walked. -/
theorem DependsOn.mono {α : Type} {fewer more fewerPre morePre : α → α → Prop}
    (sub : ∀ a b, fewer a b → more a b) (subPre : ∀ a b, fewerPre a b → morePre a b)
    {a d : α} (dep : DependsOn fewer fewerPre a d) : DependsOn more morePre a d := by
  obtain ⟨t, first, rest⟩ := dep
  exact ⟨t, subPre _ _ first, rest.imp_right (Reaches.mono sub)⟩

/-- What Goals wait on: their prerequisites `pre` and their children `child`. -/
def waitsOn {α : Type} (pre child : α → α → Prop) : α → α → Prop :=
  fun a b => pre a b ∨ child a b

/-- The prerequisites `pre` without the waiter `w`'s list; every child edge, `w`'s included, is in `child`. -/
def dropList {α : Type} (pre : α → α → Prop) (w : α) : α → α → Prop :=
  fun a b => pre a b ∧ a ≠ w

/-- Declared prerequisites join what Goals wait on as they join the prerequisites. -/
theorem waitsOn_withPrerequisites {α : Type} {pre child : α → α → Prop} {w : α} {declared : α → Prop}
    {a b : α} : waitsOn (withPrerequisites pre w declared) child a b →
      withPrerequisites (waitsOn pre child) w declared a b
  | .inl (.inl h) => .inl (.inl h)
  | .inl (.inr h) => .inr h
  | .inr h => .inl (.inr h)

/-- A path starts with an edge out of its source. -/
theorem Reaches.first {α : Type} {edge : α → α → Prop} {a b : α} (path : Reaches edge a b) :
    ∃ c, edge a c := by
  induction path with
  | step h => exact ⟨_, h⟩
  | tail _ _ ih => exact ih

/-- An edit replaces its waiter's list and nothing else: `w`'s prerequisites are dropped, its children stay and the declared series are added. Walked against what stood with `w`'s children and without its old list, it keeps what Goals wait on acyclic, so every committed state does. -/
theorem revised_prerequisites_close_no_cycle {α : Type} {pre child : α → α → Prop} {w : α}
    {declared : α → Prop}
    (acyclic : ∀ a, ¬ Reaches (waitsOn pre child) a a)
    (admitted : ∀ t, declared t → t ≠ w ∧ ¬ Reaches (waitsOn (dropList pre w) child) t w) :
    ∀ a, ¬ Reaches (waitsOn (withPrerequisites (dropList pre w) w declared) child) a a := by
  intro a cycle
  exact admitted_prerequisites_close_no_cycle
    (fun a old => acyclic a (Reaches.mono (fun _ _ h => h.imp_left And.left) old)) admitted a
    (Reaches.mono (fun _ _ h => waitsOn_withPrerequisites h) cycle)

/-- An edit that keeps its waiter's children leaves no Goal depending on its own descendant (`below d a`) when its walk, against what stood with `w`'s children and without its old list, finds no descendant of `w` or of a Goal depending on `w` past a declared series. -/
theorem revised_prerequisites_depend_on_no_descendant {α : Type} {pre child below : α → α → Prop}
    {w : α} {declared : α → Prop}
    (before : ∀ a d, DependsOn (waitsOn pre child) pre a d → ¬ below d a)
    (admitted : ∀ a t d,
      (a = w ∨ DependsOn (waitsOn (dropList pre w) child) (dropList pre w) a w) → declared t →
      (d = t ∨ Reaches (waitsOn (dropList pre w) child) t d) → ¬ below d a) :
    ∀ a d, DependsOn (waitsOn (withPrerequisites (dropList pre w) w declared) child)
      (withPrerequisites (dropList pre w) w declared) a d → ¬ below d a := by
  intro a d dep
  exact admitted_prerequisites_depend_on_no_descendant
    (edge := waitsOn (dropList pre w) child) (pre := dropList pre w)
    (fun a d old =>
      before a d (DependsOn.mono (fun _ _ h => h.imp_left And.left) (fun _ _ h => h.1) old))
    admitted a d (DependsOn.mono (fun _ _ h => waitsOn_withPrerequisites h) (fun _ _ h => h) dep)

/-- A Goal `k` born under `p` waits on nothing yet, so its parent's edge to it closes no cycle; its own list is then walked against what stands with that edge, through which every ancestor of `p` reaches `k`. -/
theorem born_child_closes_no_cycle {α : Type} {edge : α → α → Prop} {p k : α} {declared : α → Prop}
    (acyclic : ∀ a, ¬ Reaches edge a a)
    (newborn : p ≠ k ∧ ∀ b, ¬ edge k b)
    (admitted : ∀ t, declared t → t ≠ k ∧ ¬ Reaches (withPrerequisites edge p (· = k)) t k) :
    ∀ a, ¬ Reaches (withPrerequisites (withPrerequisites edge p (· = k)) k declared) a a :=
  admitted_prerequisites_close_no_cycle
    (admitted_prerequisites_close_no_cycle acyclic fun t born => by
      subst born
      exact ⟨newborn.1.symm, fun path => (path.first.elim fun _ h => newborn.2 _ h)⟩)
    admitted

/-- A wait of a Goal history: `w` waits on `t` through its list, or `w` is the parent of its child `t`. -/
inductive Wait (α : Type) where
  | listed (w t : α)
  | parent (w t : α)

/-- The prerequisites of the waits `held`. -/
def heldLists {σ α : Type} (link : σ → Wait α) (held : σ → Prop) (a b : α) : Prop :=
  ∃ x, held x ∧ link x = .listed a b

/-- The child edges of the waits `held`. -/
def heldChildren {σ α : Type} (link : σ → Wait α) (held : σ → Prop) (a b : α) : Prop :=
  ∃ x, held x ∧ link x = .parent a b

/-- The waits `held` break the rule every committed state keeps (`Proxiima.Goals.prerequisiteRelationAdmitted`): a cycle through prerequisites and children, or a Goal depending on its own descendant, which needs no cycle. -/
def BreaksHeads {σ α : Type} (link : σ → Wait α) (held : σ → Prop) : Prop :=
  (∃ a, Reaches (waitsOn (heldLists link held) (heldChildren link held)) a a) ∨
  ∃ a d, DependsOn (waitsOn (heldLists link held) (heldChildren link held)) (heldLists link held) a d ∧
    Reaches (heldChildren link held) a d

/-- More waits break the rule wherever fewer do (`Causa.Prerequisites.Reaches.mono`, `Causa.Prerequisites.DependsOn.mono`). -/
theorem BreaksHeads.mono {σ α : Type} {link : σ → Wait α} {fewer more : σ → Prop}
    (sub : ∀ x, fewer x → more x) (broken : BreaksHeads link fewer) : BreaksHeads link more := by
  have lists : ∀ a b, heldLists link fewer a b → heldLists link more a b :=
    fun _ _ ⟨x, held, linked⟩ => ⟨x, sub x held, linked⟩
  have children : ∀ a b, heldChildren link fewer a b → heldChildren link more a b :=
    fun _ _ ⟨x, held, linked⟩ => ⟨x, sub x held, linked⟩
  have edges : ∀ a b, waitsOn (heldLists link fewer) (heldChildren link fewer) a b →
      waitsOn (heldLists link more) (heldChildren link more) a b :=
    fun _ _ h => h.imp (lists _ _) (children _ _)
  rcases broken with ⟨a, cycle⟩ | ⟨a, d, dep, desc⟩
  · exact .inl ⟨a, Reaches.mono edges cycle⟩
  · exact .inr ⟨a, d, DependsOn.mono edges lists dep, Reaches.mono children desc⟩

/-- A Goal depends on its own descendant with no cycle: `0` is the parent of `2` and waits on `1`, which waits on `2`. -/
theorem descendant_dependency_needs_no_cycle :
    let held := fun x : Wait Nat => x = .parent 0 2 ∨ x = .listed 0 1 ∨ x = .listed 1 2
    BreaksHeads id held ∧
      ∀ a, ¬ Reaches (waitsOn (heldLists id held) (heldChildren id held)) a a := by
  intro held
  have rising : ∀ a b, waitsOn (heldLists id held) (heldChildren id held) a b → a < b := by
    intro a b edge
    rcases edge with ⟨x, hx, linked⟩ | ⟨x, hx, linked⟩ <;>
      rcases hx with rfl | rfl | rfl <;> cases linked <;> decide
  refine ⟨.inr ⟨0, 2, ⟨1, ⟨_, .inr (.inl rfl), rfl⟩, .inr (.step (.inl ⟨_, .inr (.inr rfl), rfl⟩))⟩,
    .step ⟨_, .inl rfl, rfl⟩⟩, fun a cycle => ?_⟩
  have : ∀ b, Reaches (waitsOn (heldLists id held) (heldChildren id held)) a b → a < b := by
    intro b path
    induction path with
    | step h => exact rising _ _ h
    | tail _ h ih => exact Nat.lt_trans ih (rising _ _ h)
  exact Nat.lt_irrefl a (this a cycle)

/-- Where one order of commits placed each wait of a history: the commit that set it, and the commit that ended it, if any. A child edge, set at its child's birth, never ends. -/
structure Placed (σ : Type) where
  start : σ → Nat
  stop : σ → Option Nat

/-- The wait `x` stood in the state the commit at `t` found. -/
def Placed.stoodBefore {σ : Type} (h : Placed σ) (x : σ) (t : Nat) : Prop :=
  h.start x < t ∧ ∀ s, h.stop x = some s → t ≤ s

/-- A nonempty list has an element whose `key` is least. -/
theorem exists_earliest {σ : Type} (key : σ → Nat) :
    ∀ (l : List σ), l ≠ [] → ∃ e, e ∈ l ∧ ∀ x, x ∈ l → key e ≤ key x
  | [], h => absurd rfl h
  | [a], _ => ⟨a, List.mem_cons_self .., fun x hx => by
      rcases List.mem_cons.mp hx with rfl | hx
      · exact Nat.le_refl _
      · cases hx⟩
  | a :: b :: rest, _ => by
    obtain ⟨m, hm, hmin⟩ := exists_earliest key (b :: rest) (List.cons_ne_nil _ _)
    by_cases h : key a ≤ key m
    · refine ⟨a, List.mem_cons_self .., fun x hx => ?_⟩
      rcases List.mem_cons.mp hx with rfl | hx
      · exact Nat.le_refl _
      · exact Nat.le_trans h (hmin x hx)
    · refine ⟨m, List.mem_cons_of_mem _ hm, fun x hx => ?_⟩
      rcases List.mem_cons.mp hx with rfl | hx
      · exact Nat.le_of_lt (Nat.lt_of_not_le h)
      · exact hmin x hx

/-- What the history judge does: discard an ended wait whose predecessors among the waits still held keep the rule, until no ended wait is left. -/
inductive Discards {σ : Type} [DecidableEq σ] (Bad : (σ → Prop) → Prop) (before : σ → σ → Prop) :
    (σ → Prop) → List σ → Prop where
  | done (R : σ → Prop) : Discards Bad before R []
  | discard {R : σ → Prop} {ends : List σ} (e : σ) : e ∈ ends →
      ¬ Bad (fun x => R x ∧ before x e) →
      Discards Bad before (fun x => R x ∧ x ≠ e) (ends.erase e) → Discards Bad before R ends

/-- Among the ended waits still held, the one that ended first can be discarded: the waits the before-facts put before its end, never-ending ones included, all stood in the state that end found, which kept the rule, and fewer waits keep it too. -/
theorem earliest_end_is_discarded {σ : Type} (h : Placed σ) {Bad : (σ → Prop) → Prop}
    (mono : ∀ S T : σ → Prop, (∀ x, S x → T x) → Bad S → Bad T)
    (written : ∀ t, ¬ Bad (fun x => h.stoodBefore x t)) {before : σ → σ → Prop}
    (forced : ∀ x e t, before x e → h.stop e = some t → h.start x < t)
    (R : σ → Prop) (ends : List σ) (some_left : ends ≠ [])
    (ended : ∀ x, x ∈ ends → ∃ t, h.stop x = some t)
    (listed : ∀ x t, R x → h.stop x = some t → x ∈ ends) :
    ∃ e, e ∈ ends ∧ ¬ Bad (fun x => R x ∧ before x e) := by
  obtain ⟨e, he, earliest⟩ := exists_earliest (fun x => (h.stop x).getD 0) ends some_left
  obtain ⟨te, hte⟩ := ended e he
  refine ⟨e, he, fun bad => written te (mono _ _ ?_ bad)⟩
  intro x ⟨held, precedes⟩
  refine ⟨forced x e te precedes hte, fun s hs => ?_⟩
  have := earliest x (listed x s held hs)
  simpa [hte, hs] using this

/-- Whatever was discarded before, a history some order of commits wrote lets the judge discard every ended wait it still holds, for any rule that more waits break wherever fewer do. -/
theorem ended_waits_are_discarded {σ : Type} [DecidableEq σ] (h : Placed σ)
    {Bad : (σ → Prop) → Prop} (mono : ∀ S T : σ → Prop, (∀ x, S x → T x) → Bad S → Bad T)
    (written : ∀ t, ¬ Bad (fun x => h.stoodBefore x t)) {before : σ → σ → Prop}
    (forced : ∀ x e t, before x e → h.stop e = some t → h.start x < t) :
    ∀ (n : Nat) (ends : List σ) (R : σ → Prop), ends.length = n →
      (∀ x, x ∈ ends → ∃ t, h.stop x = some t) →
      (∀ x t, R x → h.stop x = some t → x ∈ ends) →
      Discards Bad before R ends
  | 0, ends, R, len, _, _ => by
    have : ends = [] := List.length_eq_zero_iff.mp len
    subst this
    exact .done R
  | n + 1, ends, R, len, ended, listed => by
    have some_left : ends ≠ [] := by
      intro empty
      rw [empty] at len
      cases len
    obtain ⟨e, he, safe⟩ :=
      earliest_end_is_discarded h mono written forced R ends some_left ended listed
    refine .discard e he safe ?_
    apply ended_waits_are_discarded h mono written forced n
    · rw [List.length_erase_of_mem he, len]; rfl
    · exact fun x hx => ended x (List.mem_of_mem_erase hx)
    · intro x t ⟨held, ne⟩ hs
      exact (List.mem_erase_of_ne ne).mpr (listed x t held hs)

/-- `Proxiima.Goals.carriedHistory`: a carried history that some order of commits wrote, each commit finding a state that kept the heads rule (`Causa.Prerequisites.revised_prerequisites_close_no_cycle`, `Causa.Prerequisites.revised_prerequisites_depend_on_no_descendant`, `Causa.Prerequisites.born_child_closes_no_cycle`), is never refused by discarding ended waits one by one, given before-facts that hold in that order: a refusal proves that no such order leaves the rows, and a pass certifies no order. -/
theorem written_history_discards_every_end {σ α : Type} [DecidableEq σ] (link : σ → Wait α)
    (h : Placed σ) (written : ∀ t, ¬ BreaksHeads link (fun x => h.stoodBefore x t))
    (before : σ → σ → Prop) (forced : ∀ x e t, before x e → h.stop e = some t → h.start x < t)
    (ends : List σ) (R : σ → Prop) (ended : ∀ x, x ∈ ends → ∃ t, h.stop x = some t)
    (listed : ∀ x t, R x → h.stop x = some t → x ∈ ends) :
    Discards (BreaksHeads link) before R ends :=
  ended_waits_are_discarded h (fun _ _ sub => BreaksHeads.mono sub) written forced _ ends R rfl
    ended listed

end Prerequisites

/-- The candidate pool for situated Self. -/
def ownerPerspectives (memories : Set Memory) (o : Owner) : Set Memory :=
  fun m => m ∈ memories ∧ memory_owner m = o ∧ memory_kind m = .Perspective

/-- The cue names the admission or one of its Memory pins, including read influence and fork lineage. -/
def cueTouches (m : Memory) (cue : Cue) : Prop :=
  memory_t m ∈ cue ∨
  ∃ id : MemoryId, id ∈ cue ∧
    (id ∈ memory_origins m ∨ id ∈ memory_refs m ∨ id ∈ memory_reads m ∨
      memory_forked_from m = some id)

/-- The owner's live, readable Perspective heads touched by the cue or matched by the question. -/
def situatedSelf
    (readable goalVisible : Set Memory) (heads : Set MemoryHead)
    (o : Owner) (cue : Cue) (questionMatches : Set Memory) : Set Memory :=
  fun m =>
    m ∈ ownerPerspectives readable o ∧ memory_forgotten m = false ∧
    (memoryIsHead readable heads m ∨
      (m ∈ goalVisible ∧ ∀ later : Memory,
        later ∈ readable → memory_forgotten later = false →
        memory_handle later = memory_handle m →
        (later ∈ goalVisible ∨ memoryIsHead readable heads later) →
        memory_tick m ≥ memory_tick later)) ∧
    (cueTouches m cue ∨ m ∈ questionMatches)

def RetainedGoalAssignmentValid
    (goals : Set Goal) (memories : Set Memory)
  (targets : Set ErasedPinTarget) : Prop :=
  ∀ g : Goal, g ∈ goals →
    goal_assignment g = none ∨
    (∃ m : Memory,
      m ∈ memories ∧
      goal_assignment g = some (memory_t m) ∧
      memory_kind m = .Perspective ∧
      memory_owner m = goal_owner g) ∨
    (∃ e : ErasedPinTarget,
      e ∈ targets ∧
      ∃ id : MemoryId,
        goal_assignment g = some id ∧
        erased_pin_target_t e = id ∧
      erased_pin_target_kind e = .Perspective)

def RetainedGoalEvidenceValid
    (goals : Set Goal) (memories : Set Memory)
    (targets : Set ErasedPinTarget) : Prop :=
  ∀ g : Goal, g ∈ goals → ∀ i : MemoryId, i ∈ goal_evidence g →
    (∃ m : Memory, m ∈ memories ∧ memory_t m = i ∧
      (memory_kind m = .Fact ∨ memory_kind m = .Abstraction)) ∨
    (∃ e : ErasedPinTarget, e ∈ targets ∧ erased_pin_target_t e = i ∧
      (erased_pin_target_kind e = .Fact ∨ erased_pin_target_kind e = .Abstraction))

def RetainedGoalTerminalCloseFactValid
    (goals : Set Goal) (memories : Set Memory)
    (targets : Set ErasedPinTarget) : Prop :=
  ∀ g : Goal, g ∈ goals → (goal_state g).terminal = true →
    (∃ m : Memory,
      m ∈ memories ∧
      goal_close_fact_t g = some (memory_t m) ∧
      memory_kind m = .Fact ∧
      memory_owner m = goal_owner g) ∨
    (∃ e : ErasedPinTarget,
      e ∈ targets ∧
      goal_close_fact_t g = some (erased_pin_target_t e) ∧
      erased_pin_target_kind e = .Fact)

section EvidenceReplay

open Proxiima.Goals (Event EvidenceStatement evidenceStatement rowStatement mayDeclareEvidence)

/-- One Goal version's evidence: the statement its row makes and the list it declared. -/
structure VersionEvidence (α : Type) where
  statement : EvidenceStatement
  declared : List α

variable {α : Type} [DecidableEq α]

/-- The evidence in force after one more version. -/
def replayStep (inForce : List α) (v : VersionEvidence α) : List α :=
  match v.statement with
  | .silent => inForce
  | .revise => v.declared
  | .append => inForce ++ v.declared.filter (fun id => !inForce.contains id)

/-- The evidence a read of a version shows: the replay of its series up to it (`Proxiima.Goals.evidenceDeclaration`). -/
def replayEvidence (versions : List (VersionEvidence α)) : List α :=
  versions.foldl replayStep []

/-- What a version's row persists: the list its own request declared and nothing of the evidence in force. -/
def persistedEvidence (e : Event) (_inForce : List α) (declared : Option (List α)) : List α :=
  if mayDeclareEvidence e then declared.getD [] else []

/-- The version a change writes, as the rule states it. -/
def versionOf (e : Event) (inForce : List α) (declared : Option (List α)) : VersionEvidence α :=
  ⟨evidenceStatement e declared.isSome, persistedEvidence e inForce declared⟩

/-- A lifecycle change neither drops nor copies evidence: its row holds no pin and the replay after it equals the replay before it. -/
theorem lifecycle_change_neither_drops_nor_copies_evidence
    (e : Event) (h : mayDeclareEvidence e = false)
    (history : List (VersionEvidence α)) (declared : Option (List α)) :
    (versionOf e (replayEvidence history) declared).declared = [] ∧
    replayEvidence (history ++ [versionOf e (replayEvidence history) declared]) =
      replayEvidence history := by
  cases e with
  | pause pending =>
    cases pending <;> cases hd : declared.isSome <;>
      simp [versionOf, persistedEvidence, mayDeclareEvidence, evidenceStatement,
        replayEvidence, replayStep, hd]
  | set | decompose | modify | achieve => simp [mayDeclareEvidence] at h
  | start | release | resume | abandon =>
    cases hd : declared.isSome <;>
      simp [versionOf, persistedEvidence, mayDeclareEvidence, evidenceStatement,
        replayEvidence, replayStep, hd]

/-- Achieve keeps every handle in force and puts its completion evidence after them. -/
theorem achieve_appends_completion_evidence
    (history : List (VersionEvidence α)) (declared : Option (List α)) :
    ∃ added, replayEvidence (history ++ [versionOf .achieve (replayEvidence history) declared]) =
      replayEvidence history ++ added := by
  refine ⟨(declared.getD []).filter (fun id => !(replayEvidence history).contains id), ?_⟩
  cases hd : declared.isSome <;>
    simp [versionOf, persistedEvidence, mayDeclareEvidence, evidenceStatement,
      replayEvidence, replayStep, hd]

/-- Only a modify that supplies a list takes a handle out of an existing Goal's evidence. -/
theorem only_supplied_modify_removes_evidence
    (e : Event) (history : List (VersionEvidence α)) (declared : Option (List α)) (id : α)
    (was : id ∈ replayEvidence history)
    (gone : id ∉ replayEvidence (history ++ [versionOf e (replayEvidence history) declared]))
    (edit : e ≠ .set ∧ e ≠ .decompose) :
    e = .modify ∧ declared.isSome = true := by
  cases e with
  | set | decompose => simp_all
  | modify =>
    cases declared <;>
      simp_all [versionOf, persistedEvidence, mayDeclareEvidence, evidenceStatement,
        replayEvidence, replayStep]
  | achieve =>
    cases hd : declared.isSome <;>
      simp_all [versionOf, persistedEvidence, mayDeclareEvidence, evidenceStatement,
        replayEvidence, replayStep]
  | pause pending =>
    cases pending <;> cases hd : declared.isSome <;>
      simp_all [versionOf, persistedEvidence, mayDeclareEvidence, evidenceStatement,
        replayEvidence, replayStep]
  | start | release | resume | abandon =>
    cases hd : declared.isSome <;>
      simp_all [versionOf, persistedEvidence, mayDeclareEvidence, evidenceStatement,
        replayEvidence, replayStep]

/-- What a Goal row stores of its evidence: the Achieved state, its own list and the mark that the row revises to nothing. Two writers set the mark: a modify that supplies an empty list (`storedRow`), and a schema evolution that leaves a revising row without a pin (`evolvedStoredRow`). -/
structure StoredRow (α : Type) where
  achieved : Bool
  list : List α
  cleared : Bool

/-- The row a change writes. -/
def storedRow (e : Event) (declared : Option (List α)) : StoredRow α :=
  ⟨decide (e = .achieve), persistedEvidence e ([] : List α) declared,
   decide (e = .modify) && decide (declared = some [])⟩

/-- A row read back as a version, through `Proxiima.Goals.rowStatement` and nothing else. -/
def decodeRow (r : StoredRow α) : VersionEvidence α :=
  ⟨rowStatement r.achieved (!r.list.isEmpty) r.cleared, r.list⟩

/-- A later version's row, decoded alone, replays exactly as the change it records states. -/
theorem decoded_row_replays_as_stated
    (e : Event) (later : e ≠ .set ∧ e ≠ .decompose)
    (inForce : List α) (declared : Option (List α)) :
    replayStep inForce (decodeRow (storedRow e declared)) =
      replayStep inForce (versionOf e inForce declared) := by
  cases e with
  | set | decompose => simp at later
  | modify =>
    rcases declared with _ | ⟨_ | ⟨x, xs⟩⟩ <;>
      simp (config := { decide := true }) [decodeRow, storedRow, rowStatement, versionOf, persistedEvidence,
        evidenceStatement, replayStep]
  | achieve =>
    rcases declared with _ | ⟨_ | ⟨x, xs⟩⟩ <;>
      simp (config := { decide := true }) [decodeRow, storedRow, rowStatement, versionOf, persistedEvidence,
        evidenceStatement, replayStep]
  | pause p =>
    cases p <;> rcases declared with _ | ⟨_ | ⟨x, xs⟩⟩ <;>
      simp (config := { decide := true }) [decodeRow, storedRow, rowStatement, versionOf, persistedEvidence,
        evidenceStatement, replayStep]
  | start | release | resume | abandon =>
    rcases declared with _ | ⟨_ | ⟨x, xs⟩⟩ <;>
      simp (config := { decide := true }) [decodeRow, storedRow, rowStatement, versionOf, persistedEvidence,
        evidenceStatement, replayStep]

/-- A series' first row, decoded alone, replays exactly as the set or decompose it records states. -/
theorem decoded_first_row_replays_as_stated
    (e : Event) (first : e = .set ∨ e = .decompose) (declared : Option (List α)) :
    replayStep [] (decodeRow (storedRow e declared)) = replayStep [] (versionOf e [] declared) := by
  rcases first with rfl | rfl <;>
    rcases declared with _ | ⟨_ | ⟨x, xs⟩⟩ <;>
      simp (config := { decide := true }) [decodeRow, storedRow, rowStatement, versionOf, persistedEvidence,
        evidenceStatement, replayStep]

end EvidenceReplay


/-! ## Goal head moves -/

namespace HeadMoves

/-- One head move of one series, as prior and current version. -/
structure HeadMove (α : Type) where
  prior : Option α
  current : Option α

/-- Moves of one series in commit order chain: each names as prior the head the move before it left. The head row stays locked from the move to its commit (`Proxiima.Goals.headPortCalled`). -/
def chained {α : Type} [DecidableEq α] : Option α → List (HeadMove α) → Bool
  | _, [] => true
  | head, m :: ms => decide (m.prior = head) && chained m.current ms

/-- The head a host keeps after applying moves in the order it saw them. -/
def keptHead {α : Type} : Option α → List (HeadMove α) → Option α
  | head, [] => head
  | _, m :: ms => keptHead m.current ms

/-- Appending one move to a chained sequence keeps the chain exactly when the move names, as prior, the head a host keeps after the sequence: comparing a move's prior with the kept head orders it without a clock. -/
theorem chained_append {α : Type} [DecidableEq α] (head : Option α) (ms : List (HeadMove α))
    (m : HeadMove α) :
    chained head (ms ++ [m]) = (chained head ms && decide (m.prior = keptHead head ms)) := by
  induction ms generalizing head with
  | nil => cases head <;> cases h : m.prior <;> simp [chained, keptHead, h]
  | cons x xs ih => rw [List.cons_append, chained, ih, chained, keptHead, Bool.and_assoc]

/-- Two moves of one series seen out of commit order do not chain, so a host sees the swap. -/
theorem swapped_moves_do_not_chain (a b c : Nat) (hab : a ≠ b) :
    chained (some a) [⟨some b, some c⟩, ⟨some a, some b⟩] = false := by
  simp [chained, Ne.symm hab]

end HeadMoves

end Causa
