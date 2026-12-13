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

end Causa
