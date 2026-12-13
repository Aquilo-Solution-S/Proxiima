import Causa.Provenance
import Proxiima.SchemaEvolution

/-! Causa — Schema evolution -/

namespace Causa

open Proxiima.Edges (PinField)
open Proxiima.SchemaEvolution (GoalPinRole)

/-- The identity space a migration pin names. -/
inductive MigrationPinTarget where
  | memory
  | goal

structure MigrationPins where
  target : MigrationPinTarget
  ids : List Id

/-- Exact targets of each Memory pin field, including context-only fields. -/
def memoryMigrationPins (m : Memory) : PinField → MigrationPins
  | .origins => ⟨.memory, memory_origins m⟩
  | .refs => ⟨.memory, memory_refs m⟩
  | .goalRefs => ⟨.goal, memory_goal_refs m⟩
  | .guidedBy => ⟨.goal, memory_guided_by m⟩
  | .reads => ⟨.memory, memory_reads m⟩
  | .forkedFrom => ⟨.memory, (memory_forked_from m).toList⟩

/-- Exact targets of each Goal pin field. -/
def goalMigrationPins (g : Goal) : GoalPinRole → MigrationPins
  | .assignment => ⟨.memory, (goal_assignment g).toList⟩
  | .dependency => ⟨.goal, goal_dependencies g⟩
  | .evidence => ⟨.memory, goal_evidence g⟩
  | .motivation => ⟨.memory, goal_motivated_by g⟩
  | .closeFact => ⟨.memory, (goal_close_fact_t g).toList⟩
  | .writeAct => ⟨.memory, (goal_write_act_t g).toList⟩

/-- A declared conversion and the premises for validity of its retained graph. -/
structure SchemaMigrationWitness where
  oldMemories : Set Memory
  newMemories : Set Memory
  oldGoals : Set Goal
  newGoals : Set Goal
  oldHeads : Set MemoryHead
  newHeads : Set MemoryHead
  /-- Erase witnesses the new store may pin. -/
  retainedTargets : Set ErasedPinTarget
  memoryMap : Memory → Memory → Prop
  goalMap : Goal → Goal → Prop
  /-- Every source Memory has a mapped target admission, independently of the erase witnesses. -/
  sourceMemoryCoverage : ∀ old, old ∈ oldMemories →
    ∃ new, new ∈ newMemories ∧ memoryMap old new
  sourceGoalCoverage : ∀ old, old ∈ oldGoals →
    ∃ new, new ∈ newGoals ∧ goalMap old new
  targetMemoryDeclaration : ∀ new, new ∈ newMemories →
    ∃ old, old ∈ oldMemories ∧ memoryMap old new
  targetGoalDeclaration : ∀ new, new ∈ newGoals →
    ∃ old, old ∈ oldGoals ∧ goalMap old new
  mappedMemoryOwner : ∀ old new, memoryMap old new →
    memory_owner old = memory_owner new
  mappedGoalOwner : ∀ old new, goalMap old new →
    goal_owner old = goal_owner new
  /-- Admission identities removed at cutover, indexed by their identity space. -/
  removedIdentities : MigrationPinTarget → Set Id
  /-- Surviving Memory pins avoid the identities removed at cutover. -/
  memoryPinsAvoidRemoved : ∀ m, m ∈ newMemories → ∀ role id,
    id ∈ (memoryMigrationPins m role).ids →
    id ∉ removedIdentities (memoryMigrationPins m role).target
  /-- Surviving Goal pins avoid the identities removed at cutover. -/
  goalPinsAvoidRemoved : ∀ g, g ∈ newGoals → ∀ role id,
    id ∈ (goalMigrationPins g role).ids →
    id ∉ removedIdentities (goalMigrationPins g role).target
  /-- Read context resolves to a retained Memory target without adding grounding. -/
  retainedReadTargetsExist : ∀ m, m ∈ newMemories → ∀ id, id ∈ memory_reads m →
    retainedMemoryReferenceTargetExists newMemories retainedTargets id
  newMemoryIdUnique : MemoryIdUnique newMemories
  newGoalIdUnique : GoalIdUnique newGoals
  retainedTargetIdUnique : ErasedPinTargetIdUnique retainedTargets
  newHeadAligned : MemoryHeadAligned newMemories newHeads
  newForkAnchorAligned : ForkAnchorAligned newMemories
  retainedPinTargetsExist : ∀ m, m ∈ newMemories →
    (∀ id, id ∈ memory_origins m →
      retainedOriginTargetExists newMemories retainedTargets id) ∧
    (∀ id, id ∈ memory_refs m →
      retainedMemoryReferenceTargetExists newMemories retainedTargets id) ∧
    (∀ id, memory_forked_from m = some id →
      retainedMemoryReferenceTargetExists newMemories retainedTargets id) ∧
    (∀ id, id ∈ memory_goal_refs m →
      retainedGoalReferenceTargetExists newGoals retainedTargets id)
  retainedMotivationsValid : ∀ g, g ∈ newGoals →
    goal_motivations_retained_valid newMemories newGoals retainedTargets g
  retainedGuidanceValid : ∀ m, m ∈ newMemories →
    perspective_guidance_retained_valid newMemories newGoals retainedTargets m
  retainedOriginKind : ∀ m, m ∈ newMemories →
    RetainedOriginKindValid newMemories retainedTargets m
  memoryGoalIdsDisjoint : ∀ m g, m ∈ newMemories → g ∈ newGoals →
    memory_t m ≠ goal_t g
  erasedMemoryDisjoint : ErasedTargetsDisjointMemories retainedTargets newMemories
  erasedGoalDisjoint : ErasedTargetsDisjointGoals retainedTargets newGoals
  abstractionHasOrigins : ∀ m, m ∈ newMemories →
    memory_kind m = .Abstraction → memory_origins m ≠ []
  derivedProvenance : ∀ m, m ∈ newMemories → memory_kind m ≠ .Fact →
    memory_origins m ≠ [] ∨ memory_refs m ≠ []
  pinTimeStrict : ∀ m target, m ∈ newMemories → target ∈ newMemories →
    pinFrom m target → memory_tick target < memory_tick m
  assignmentsValid : RetainedGoalAssignmentValid newGoals newMemories retainedTargets
  /-- Evidence in the retained graph resolves locally. -/
  evidenceValid : RetainedGoalEvidenceValid newGoals newMemories retainedTargets
  terminalCloseValid :
    RetainedGoalTerminalCloseFactValid newGoals newMemories retainedTargets
  /-- Dependencies resolve to retained Goal identities. -/
  retainedDependencyTargetsExist : ∀ g, g ∈ newGoals → ∀ id, id ∈ goal_dependencies g →
    retainedGoalReferenceTargetExists newGoals retainedTargets id
  /-- Write acts resolve to retained Memory identities. -/
  retainedWriteActTargetsExist : ∀ g, g ∈ newGoals → ∀ id, goal_write_act_t g = some id →
    retainedMemoryReferenceTargetExists newMemories retainedTargets id

/-- A pin resolves to an admission or erase witness in its own identity space. -/
def SchemaMigrationWitness.pinTargetExists (migration : SchemaMigrationWitness)
    (id : Id) : MigrationPinTarget → Prop
  | .memory => retainedMemoryReferenceTargetExists migration.newMemories migration.retainedTargets id
  | .goal => retainedGoalReferenceTargetExists migration.newGoals migration.retainedTargets id

/-- Every Memory and Goal pin in the retained migration graph resolves in its identity space and avoids removed identities. -/
theorem schema_migration_pins_resolve (migration : SchemaMigrationWitness) :
    (∀ m, m ∈ migration.newMemories → ∀ role id,
      id ∈ (memoryMigrationPins m role).ids →
      migration.pinTargetExists id (memoryMigrationPins m role).target ∧
      id ∉ migration.removedIdentities (memoryMigrationPins m role).target) ∧
    (∀ g, g ∈ migration.newGoals → ∀ role id,
      id ∈ (goalMigrationPins g role).ids →
      migration.pinTargetExists id (goalMigrationPins g role).target ∧
      id ∉ migration.removedIdentities (goalMigrationPins g role).target) := by
  constructor
  · intro m hm role id hpin
    refine ⟨?_, migration.memoryPinsAvoidRemoved m hm role id hpin⟩
    obtain ⟨origins, refs, forks, goalRefs⟩ := migration.retainedPinTargetsExist m hm
    cases role with
    | origins => exact origins id hpin
    | refs => exact refs id hpin
    | forkedFrom => exact forks id (Option.mem_toList.mp hpin)
    | goalRefs => exact goalRefs id hpin
    | reads => exact migration.retainedReadTargetsExist m hm id hpin
    | guidedBy =>
      have guided : id ∈ memory_guided_by m := hpin
      have perspective : memory_kind m = .Perspective := by
        by_cases perspective : memory_kind m = .Perspective
        · exact perspective
        · simp [memory_guided_by, m.guided_by_only_perspective perspective] at guided
      rcases migration.retainedGuidanceValid m hm perspective id guided with
        ⟨g, hg, target, _⟩ | witness
      · exact Or.inl ⟨g, hg, target⟩
      · exact Or.inr witness
  · intro g hg role id hpin
    refine ⟨?_, migration.goalPinsAvoidRemoved g hg role id hpin⟩
    cases role with
    | assignment =>
      have assigned : goal_assignment g = some id := Option.mem_toList.mp hpin
      rcases migration.assignmentsValid g hg with absent | ⟨m, hm, target, _⟩ |
        ⟨witness, hw, i, assignment, identity, kind⟩
      · simp [assigned] at absent
      · exact Or.inl ⟨m, hm, Option.some.inj (target.symm.trans assigned)⟩
      · exact Or.inr ⟨.Perspective, witness, hw,
          identity.trans (Option.some.inj (assignment.symm.trans assigned)), kind⟩
    | dependency => exact migration.retainedDependencyTargetsExist g hg id hpin
    | evidence =>
      rcases migration.evidenceValid g hg id hpin with ⟨m, hm, target, _⟩ |
        ⟨witness, hw, target, kind⟩
      · exact Or.inl ⟨m, hm, target⟩
      · rcases kind with fact | abstraction
        · exact Or.inr ⟨.Fact, witness, hw, target, fact⟩
        · exact Or.inr ⟨.Abstraction, witness, hw, target, abstraction⟩
    | motivation =>
      rcases migration.retainedMotivationsValid g hg id hpin with ⟨m, hm, target, _⟩ |
        ⟨witness, hw, target, kind⟩
      · exact Or.inl ⟨m, hm, target⟩
      · exact Or.inr ⟨.Perspective, witness, hw, target, kind⟩
    | closeFact =>
      have closed : goal_close_fact_t g = some id := Option.mem_toList.mp hpin
      have terminal : (goal_state g).terminal = true := by
        apply g.terminal_close_fact.mpr
        change (goal_close_fact_t g).isSome = true
        rw [closed]
        rfl
      rcases migration.terminalCloseValid g hg terminal with ⟨m, hm, target, _⟩ |
        ⟨witness, hw, target, kind⟩
      · exact Or.inl ⟨m, hm, Option.some.inj (target.symm.trans closed)⟩
      · exact Or.inr ⟨.Fact, witness, hw, Option.some.inj (target.symm.trans closed), kind⟩
    | writeAct => exact migration.retainedWriteActTargetsExist g hg id (Option.mem_toList.mp hpin)

theorem schema_migration_validates_retained_store
    (migration : SchemaMigrationWitness) :
    RetainedCommittedStoreValid migration.newMemories migration.newGoals
      migration.newHeads migration.retainedTargets := by
  exact {
    graph := {
      memoryIdUnique := migration.newMemoryIdUnique
      goalIdUnique := migration.newGoalIdUnique
      erasedPinIdUnique := migration.retainedTargetIdUnique
      headAligned := migration.newHeadAligned
      forkAnchorAligned := migration.newForkAnchorAligned
      pinTargetsExist := migration.retainedPinTargetsExist
      motivationsValid := migration.retainedMotivationsValid
      guidanceValid := migration.retainedGuidanceValid
      originKind := migration.retainedOriginKind
      memoryGoalIdsDisjoint := migration.memoryGoalIdsDisjoint
      erasedMemoryDisjoint := migration.erasedMemoryDisjoint
      erasedGoalDisjoint := migration.erasedGoalDisjoint
      abstractionHasOrigins := migration.abstractionHasOrigins
      derivedProvenance := migration.derivedProvenance
      pinTimeStrict := migration.pinTimeStrict
    }
    assignments := migration.assignmentsValid
    evidence := migration.evidenceValid
    terminalClose := migration.terminalCloseValid
  }

section EvolvedReplay

/-- The Goal series check is one of the plan's mapping checks, made before a row is written. -/
theorem goal_series_checked_with_the_mapping :
    Proxiima.SchemaEvolution.MappingCheck.goalSeriesWholeInOrder ∈
      Proxiima.SchemaEvolution.mappingChecks := by
  decide

/-- One Goal version a cutover writes: the series it is placed in, the source series its row comes from and its position there. A plan lists them in ascending target id, the order a read replays. -/
structure PlacedVersion where
  series : Nat
  fromSeries : Nat
  version : Nat
  deriving DecidableEq

/-- The versions a plan places in one target series, in replay order. -/
def placedIn (plan : List PlacedVersion) (series : Nat) : List PlacedVersion :=
  plan.filter (·.series == series)

/-- A target series holds one source series whole and in order: its versions are that series' versions, each once, first to last. -/
def holdsWholeSeries (sourceLength : Nat → Nat) : List PlacedVersion → Bool
  | [] => true
  | p :: rest =>
    (p :: rest).map (fun q => (q.fromSeries, q.version)) ==
      (List.range (sourceLength p.fromSeries)).map (fun i => (p.fromSeries, i))

/-- `Proxiima.SchemaEvolution.MappingCheck.goalSeriesWholeInOrder`: a cutover is admitted only when every target series it writes holds one source series whole and in order. A series may move, and it may be copied whole into several successors; its versions may not part, mix with another series' or change places. -/
def admitsGoalPlacement (sourceLength : Nat → Nat) (plan : List PlacedVersion) : Bool :=
  plan.all fun p => holdsWholeSeries sourceLength (placedIn plan p.series)

variable {α : Type}

/-- The row a placed version keeps: its source version's statement and declared list. -/
def keptRow (sources : Nat → List (VersionEvidence α)) (p : PlacedVersion) :
    Option (VersionEvidence α) :=
  (sources p.fromSeries)[p.version]?

/-- The rows a read replays for a target series after the cutover. -/
def evolvedSeries (sources : Nat → List (VersionEvidence α)) (plan : List PlacedVersion)
    (series : Nat) : List (VersionEvidence α) :=
  (placedIn plan series).filterMap (keptRow sources)

variable [DecidableEq α]

/-- The evidence a read shows at the version in position `k` of a target series (`replayEvidence` up to it). -/
def readAt (sources : Nat → List (VersionEvidence α)) (plan : List PlacedVersion)
    (series k : Nat) : List α :=
  replayEvidence ((evolvedSeries sources plan series).take (k + 1))

omit [DecidableEq α] in
private theorem filterMap_getElem?_range (l : List α) :
    (List.range l.length).filterMap (fun i => l[i]?) = l := by
  induction l with
  | nil => rfl
  | cons a t ih =>
    rw [List.length_cons, List.range_succ_eq_map, List.filterMap_cons]
    simp only [List.getElem?_cons_zero, List.filterMap_map]
    congr 1

omit [DecidableEq α] in
/-- An admitted cutover leaves each target series equal, row for row and in order, to the source series of each version in it, and each version at the position it had. -/
theorem admitted_placement_keeps_the_series
    (sources : Nat → List (VersionEvidence α)) (plan : List PlacedVersion)
    (admitted : admitsGoalPlacement (fun s => (sources s).length) plan = true)
    (p : PlacedVersion) (placed : p ∈ plan) :
    evolvedSeries sources plan p.series = sources p.fromSeries ∧
    (placedIn plan p.series)[p.version]? = some p := by
  have whole := List.all_eq_true.mp admitted p placed
  have here : p ∈ placedIn plan p.series := by
    simp [placedIn, placed]
  generalize rowsEq : placedIn plan p.series = rows at whole here
  cases rows with
  | nil => cases here
  | cons hd tl =>
    simp only [holdsWholeSeries, beq_iff_eq] at whole
    obtain ⟨j, hj, at_j⟩ := List.getElem_of_mem here
    have keyed := congrArg (fun l => l[j]?) whole
    simp only [List.getElem?_map, List.getElem?_eq_getElem hj, at_j, Option.map_some] at keyed
    have inRange : j < (sources hd.fromSeries).length := by
      have len := congrArg List.length whole
      simp only [List.length_map, List.length_range] at len
      omega
    rw [List.getElem?_range inRange] at keyed
    simp only [Option.map_some, Option.some.injEq, Prod.mk.injEq] at keyed
    obtain ⟨fromEq, versionEq⟩ := keyed
    refine ⟨?_, ?_⟩
    · have rows : (hd :: tl).filterMap (keptRow sources) =
          ((hd :: tl).map (fun q => (q.fromSeries, q.version))).filterMap
            (fun k => (sources k.1)[k.2]?) := by
        rw [List.filterMap_map]; rfl
      simp only [evolvedSeries, rowsEq]
      rw [rows, whole, List.filterMap_map, fromEq]
      exact filterMap_getElem?_range (sources hd.fromSeries)
    · rw [versionEq, List.getElem?_eq_getElem hj, at_j]

/-- The decision: after an admitted cutover a read of any version shows the evidence a read of its source version showed. -/
theorem admitted_placement_keeps_every_read
    (sources : Nat → List (VersionEvidence α)) (plan : List PlacedVersion)
    (admitted : admitsGoalPlacement (fun s => (sources s).length) plan = true)
    (p : PlacedVersion) (placed : p ∈ plan) :
    readAt sources plan p.series p.version =
      replayEvidence ((sources p.fromSeries).take (p.version + 1)) := by
  rw [readAt, (admitted_placement_keeps_the_series sources plan admitted p placed).1]

end EvolvedReplay

/-! ## The issue's series, and the placements the decision separates -/

namespace SplitSeries

open Proxiima.Goals (Event)

/-- The issue's series: a set that declares evidence 1, then a start. -/
def setThenStart : List (VersionEvidence Nat) :=
  [versionOf .set [] (some [1]), versionOf .start [1] none]

/-- A second Goal: a set that declares evidence 2, then a pause. -/
def setThenPause : List (VersionEvidence Nat) :=
  [versionOf .set [] (some [2]), versionOf (.pause .keep) [2] none]

/-- Source series 0 and 1. -/
def sources : Nat → List (VersionEvidence Nat)
  | 0 => setThenStart
  | 1 => setThenPause
  | _ => []

def lengths (s : Nat) : Nat := (sources s).length

/-- `MigrationSeries::New` for each version: the set in series 10, the start in series 11. -/
def partedVersions : List PlacedVersion := [⟨10, 0, 0⟩, ⟨11, 0, 1⟩]

/-- Both versions into one fresh series. -/
def movedWhole : List PlacedVersion := [⟨10, 0, 0⟩, ⟨10, 0, 1⟩]

/-- The series copied whole into two successor series. -/
def splitWhole : List PlacedVersion := [⟨10, 0, 0⟩, ⟨11, 0, 0⟩, ⟨10, 0, 1⟩, ⟨11, 0, 1⟩]

/-- One series, the start before the set. -/
def changedPlaces : List PlacedVersion := [⟨10, 0, 1⟩, ⟨10, 0, 0⟩]

/-- Two Goals' versions in one series. -/
def mixedSeries : List PlacedVersion := [⟨10, 0, 0⟩, ⟨10, 1, 0⟩, ⟨10, 0, 1⟩, ⟨10, 1, 1⟩]

/-- Before the cutover a read of the started Goal shows the evidence its set declared. -/
theorem the_started_goal_reads_its_evidence : replayEvidence setThenStart = [1] := by decide

/-- The hole: with its versions parted, the start is the head of its own series and reads no evidence. -/
theorem parted_versions_read_no_evidence : readAt sources partedVersions 11 0 = [] := by decide

/-- The wrong decision, shown false: not every placement keeps every read. -/
theorem not_every_placement_keeps_every_read :
    ¬ ∀ (plan : List PlacedVersion) (p : PlacedVersion), p ∈ plan →
      readAt sources plan p.series p.version =
        replayEvidence ((sources p.fromSeries).take (p.version + 1)) := by
  intro every
  exact absurd (every partedVersions ⟨11, 0, 1⟩ (by decide)) (by decide)

theorem parted_versions_are_refused : admitsGoalPlacement lengths partedVersions = false := by
  decide

theorem a_series_moved_whole_is_admitted : admitsGoalPlacement lengths movedWhole = true := by
  decide

/-- The rule does not refuse a split: a series copied whole into two successors is admitted, and each successor's head reads the evidence. -/
theorem a_series_split_whole_is_admitted :
    admitsGoalPlacement lengths splitWhole = true ∧
    readAt sources splitWhole 10 1 = [1] ∧ readAt sources splitWhole 11 1 = [1] := by decide

/-- Versions that change places are refused: the start would read nothing. -/
theorem versions_that_change_places_are_refused :
    admitsGoalPlacement lengths changedPlaces = false ∧
    readAt sources changedPlaces 10 0 = [] := by decide

/-- Two Goals in one series are refused: the started Goal would read the other Goal's evidence. -/
theorem mixed_series_are_refused :
    admitsGoalPlacement lengths mixedSeries = false ∧
    readAt sources mixedSeries 10 2 = [2] := by decide

/-! ## Carrying instead of refusing -/

/-- Carrying by copy: the first version a cutover places in a series is rewritten to state the evidence in force at it. -/
def carriedRow (inForce : List Nat) (v : VersionEvidence Nat) : VersionEvidence Nat :=
  ⟨.revise, replayStep inForce v⟩

/-- Carrying by copy keeps the read of the parted start, and makes its row declare evidence its change did not: what `lifecycle_change_neither_drops_nor_copies_evidence` rules out. -/
theorem a_carried_row_declares_what_its_change_did_not :
    replayEvidence [carriedRow [1] (versionOf .start [1] none)] = [1] ∧
    (carriedRow [1] (versionOf .start [1] none)).declared ≠
      (versionOf .start [1] none).declared := by decide

/-- The rule refuses more than the evidence alone needs: a series parted at a version that revises keeps every read. Such a part still starts a series without a set or decompose, the premise of `decoded_first_row_replays_as_stated`. -/
theorem a_part_that_starts_by_revising_keeps_its_read_and_is_refused :
    let revised : Nat → List (VersionEvidence Nat) := fun _ =>
      [versionOf .set [] (some [1]), versionOf .modify [1] (some [2])]
    readAt revised partedVersions 11 0 = replayEvidence (revised 0) ∧
    admitsGoalPlacement (fun s => (revised s).length) partedVersions = false := by decide

end SplitSeries

end Causa
