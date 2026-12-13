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

section EvolvedEvidence

/-- The evidence check is one of the plan's mapping checks, made before a row is written. -/
theorem goal_evidence_checked_with_the_mapping :
    Proxiima.SchemaEvolution.MappingCheck.goalEvidenceGoesWithItsMemory ∈
      Proxiima.SchemaEvolution.mappingChecks := by
  decide

variable {α : Type} [DecidableEq α]

/-- Whether a memory keeps its id through the cutover. `successors p` is where the memory `p` is afterwards: `[p]` for a memory the transaction does not move, its mapped targets for one it does. A memory whose targets do not hold its own id retires that id. -/
def keepsId (successors : α → List α) (p : α) : Bool :=
  (successors p).contains p

/-- Whether a pin of a target list is one its source holds and whose memory keeps its id. -/
def keptPin (successors : α → List α) (source : List α) (q : α) : Bool :=
  source.contains q && keepsId successors q

/-- `Proxiima.SchemaEvolution.MappingCheck.goalEvidenceGoesWithItsMemory`: a pin goes only with its memory. The pins of a version whose memories keep their id stay, as often as and in the order the source names them; every pin the target holds is where a memory its source pinned is afterwards; and every other pin is named once, as every Goal write names each pin. So a pin may be left out or re-pointed only when its memory's id retires, a version gains no evidence its source did not declare, and two pins whose memories merge become one. A pin the stored source already names twice stays twice, so such a version can still evolve. -/
def admitsEvidencePins (successors : α → List α) (source target : List α) : Bool :=
  (target.filter (keptPin successors source) == source.filter (keepsId successors)) &&
    (target.all fun q => source.any fun p => (successors p).contains q) &&
    decide (target.filter (fun q => !keptPin successors source q)).Nodup

/-- An evidence list follows another through a cutover: it keeps every handle whose memory keeps its id, and each of its handles is where a memory of the other is afterwards. -/
def Follows (successors : α → List α) (before after : List α) : Prop :=
  (∀ p, p ∈ before → keepsId successors p = true → p ∈ after) ∧
  (∀ q, q ∈ after → ∃ p, p ∈ before ∧ q ∈ successors p)

/-- An admitted pin list follows its source's. -/
theorem admitted_pins_follow (successors : α → List α) (source target : List α)
    (admitted : admitsEvidencePins successors source target = true) :
    Follows successors source target := by
  simp only [admitsEvidencePins, Bool.and_eq_true, beq_iff_eq, List.all_eq_true,
    List.any_eq_true, List.contains_iff_mem] at admitted
  obtain ⟨⟨kept, origin⟩, _⟩ := admitted
  refine ⟨fun p hp keeps => ?_, fun q hq => ?_⟩
  · have here : p ∈ source.filter (keepsId successors) := List.mem_filter.mpr ⟨hp, keeps⟩
    rw [← kept] at here
    exact (List.mem_filter.mp here).1
  · obtain ⟨p, hp, there⟩ := origin q hq
    exact ⟨p, hp, there⟩

/-- Where the source names each pin once, an admitted list does too, so no read lists a handle twice because two pins were re-pointed to one memory. -/
theorem an_admitted_list_names_each_pin_once (successors : α → List α) (source target : List α)
    (sourceOnce : source.Nodup)
    (admitted : admitsEvidencePins successors source target = true) : target.Nodup := by
  simp only [admitsEvidencePins, Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at admitted
  obtain ⟨⟨kept, _⟩, once⟩ := admitted
  have keptOnce : (target.filter (keptPin successors source)).Nodup := by
    rw [kept]
    exact sourceOnce.filter _
  refine (List.filter_append_perm (keptPin successors source) target).nodup_iff.mp
    (List.nodup_append.mpr ⟨keptOnce, once, ?_⟩)
  intro a ha b hb same
  subst same
  have yes := (List.mem_filter.mp ha).2
  have no := (List.mem_filter.mp hb).2
  simp [yes] at no

/-- Pins never change unless a memory does: where every memory a version pins keeps its place, the admitted pin list is the source's. -/
theorem untouched_pins_stay_as_they_are (successors : α → List α) (source target : List α)
    (untouched : ∀ p, p ∈ source → successors p = [p])
    (admitted : admitsEvidencePins successors source target = true) :
    target = source := by
  simp only [admitsEvidencePins, Bool.and_eq_true, beq_iff_eq, List.all_eq_true,
    List.any_eq_true, List.contains_iff_mem] at admitted
  obtain ⟨⟨kept, origin⟩, _⟩ := admitted
  have sourceKeeps : ∀ p, p ∈ source → keepsId successors p = true := by
    intro p hp
    simp [keepsId, untouched p hp]
  have targetKept : ∀ q, q ∈ target → keptPin successors source q = true := by
    intro q hq
    obtain ⟨p, hp, there⟩ := origin q hq
    rw [untouched p hp] at there
    have same : q = p := by simpa using there
    subst same
    simp [keptPin, hp, sourceKeeps q hp]
  rw [List.filter_eq_self.mpr targetKept, List.filter_eq_self.mpr sourceKeeps] at kept
  exact kept

/-- A version that declares no evidence is given none. -/
theorem a_row_without_pins_gains_none (successors : α → List α) (target : List α)
    (admitted : admitsEvidencePins successors [] target = true) : target = [] := by
  cases target with
  | nil => rfl
  | cons q rest => simp [admitsEvidencePins] at admitted

/-- The version a cutover writes: its source's statement, and the pins the plan supplies. -/
def evolvedVersion (v : VersionEvidence α) (pins : List α) : VersionEvidence α :=
  ⟨v.statement, pins⟩

/-- The rows a read replays for a series after the cutover, given the pin list the plan supplies for each version. -/
def evolvedRows (rows : List (VersionEvidence α)) (pins : List (List α)) :
    List (VersionEvidence α) :=
  List.zipWith evolvedVersion rows pins

/-- The check over one series: a pin list for every version, each admitted against its source's. -/
def admitsEvidencePlan (successors : α → List α) (rows : List (VersionEvidence α))
    (pins : List (List α)) : Bool :=
  rows.length == pins.length &&
    (List.zipWith (fun v p => admitsEvidencePins successors v.declared p) rows pins).all id

private theorem mem_appended (inForce declared : List α) (x : α) :
    x ∈ inForce ++ declared.filter (fun id => !inForce.contains id) ↔
      x ∈ inForce ∨ x ∈ declared := by
  simp only [List.mem_append, List.mem_filter]
  constructor
  · rintro (h | ⟨h, _⟩)
    · exact Or.inl h
    · exact Or.inr h
  · intro h
    by_cases here : x ∈ inForce
    · exact Or.inl here
    · rcases h with h | h
      · exact Or.inl h
      · exact Or.inr ⟨h, by simpa using here⟩

/-- One more version keeps the relation: the evidence in force follows, whichever statement the version makes. -/
theorem follows_one_more_version (successors : α → List α)
    (statement : Proxiima.Goals.EvidenceStatement) {inForce inForce' declared declared' : List α}
    (before : Follows successors inForce inForce')
    (row : Follows successors declared declared') :
    Follows successors (replayStep inForce ⟨statement, declared⟩)
      (replayStep inForce' ⟨statement, declared'⟩) := by
  cases statement with
  | silent => exact before
  | revise => exact row
  | append =>
    simp only [replayStep]
    refine ⟨fun p hp keeps => ?_, fun q hq => ?_⟩
    · rw [mem_appended] at hp ⊢
      exact hp.imp (fun h => before.1 p h keeps) (fun h => row.1 p h keeps)
    · rw [mem_appended] at hq
      rcases hq with h | h
      · obtain ⟨p, hp, there⟩ := before.2 q h
        exact ⟨p, (mem_appended ..).mpr (Or.inl hp), there⟩
      · obtain ⟨p, hp, there⟩ := row.2 q h
        exact ⟨p, (mem_appended ..).mpr (Or.inr hp), there⟩

private theorem follows_replay (successors : α → List α) :
    ∀ (rows : List (VersionEvidence α)) (pins : List (List α)) (inForce inForce' : List α),
      Follows successors inForce inForce' → rows.length = pins.length →
      (List.zipWith (fun v p => admitsEvidencePins successors v.declared p) rows pins).all id =
        true →
      ∀ k, Follows successors ((rows.take k).foldl replayStep inForce)
        (((evolvedRows rows pins).take k).foldl replayStep inForce')
  | [], [], _, _, before, _, _, k => by simpa [evolvedRows] using before
  | [], _ :: _, _, _, _, lengths, _, _ => by simp at lengths
  | _ :: _, [], _, _, _, lengths, _, _ => by simp at lengths
  | v :: rows, p :: pins, inForce, inForce', before, lengths, admitted, k => by
    cases k with
    | zero => simpa [evolvedRows] using before
    | succ k =>
      simp only [List.zipWith_cons_cons, List.all_cons, Bool.and_eq_true, id_eq] at admitted
      simp only [evolvedRows, List.zipWith_cons_cons, List.take_succ_cons, List.foldl_cons]
      exact follows_replay successors rows pins _ _
        (follows_one_more_version successors v.statement before
          (admitted_pins_follow successors v.declared p admitted.1))
        (by simpa using lengths) admitted.2 k

/-- The decision: after an admitted cutover a read of any version follows the read of its source version. It shows every handle whose memory keeps its id, and each handle it shows is where a memory of the earlier read is afterwards. -/
theorem admitted_pins_keep_every_read (successors : α → List α)
    (rows : List (VersionEvidence α)) (pins : List (List α))
    (admitted : admitsEvidencePlan successors rows pins = true) (k : Nat) :
    Follows successors (replayEvidence (rows.take k))
      (replayEvidence ((evolvedRows rows pins).take k)) := by
  simp only [admitsEvidencePlan, Bool.and_eq_true, beq_iff_eq] at admitted
  exact follows_replay successors rows pins [] []
    ⟨fun _ h => absurd h List.not_mem_nil, fun _ h => absurd h List.not_mem_nil⟩
    admitted.1 admitted.2 k

omit [DecidableEq α] in
private theorem evolvedVersion_declared (v : VersionEvidence α) :
    evolvedVersion v v.declared = v := by
  cases v; rfl

/-- A series none of whose evidence memories the evolution touches keeps its rows, so every read of it is the read before the cutover. -/
theorem an_untouched_series_keeps_its_rows (successors : α → List α) :
    ∀ (rows : List (VersionEvidence α)) (pins : List (List α)),
      (∀ v, v ∈ rows → ∀ p, p ∈ v.declared → successors p = [p]) →
      admitsEvidencePlan successors rows pins = true → evolvedRows rows pins = rows
  | [], [], _, _ => rfl
  | [], _ :: _, _, admitted => by simp [admitsEvidencePlan] at admitted
  | _ :: _, [], _, admitted => by simp [admitsEvidencePlan] at admitted
  | v :: rows, p :: pins, untouched, admitted => by
    simp only [admitsEvidencePlan, List.length_cons, Bool.and_eq_true, beq_iff_eq,
      List.zipWith_cons_cons, List.all_cons, id_eq] at admitted
    have same : p = v.declared :=
      untouched_pins_stay_as_they_are successors v.declared p
        (untouched v List.mem_cons_self) admitted.2.1
    have rest := an_untouched_series_keeps_its_rows successors rows pins
      (fun w hw => untouched w (List.mem_cons_of_mem _ hw))
      (by simp [admitsEvidencePlan, admitted.2.2, Nat.succ.inj admitted.1])
    simp only [evolvedRows, List.zipWith_cons_cons] at rest ⊢
    rw [rest, same, evolvedVersion_declared]

/-- The row a cutover stores for a version: the Achieved state of its source, the pins the plan supplies, and the cleared mark. The mark is the source's, and is also set where a row that revised keeps no pin, so that it still revises: a row is silent only if its source was. -/
def evolvedStoredRow (r : StoredRow α) (pins : List α) : StoredRow α :=
  ⟨r.achieved, pins, r.cleared || (!r.achieved && !r.list.isEmpty && pins.isEmpty)⟩

/-- The rows a cutover stores for a series. -/
def evolvedStoredRows (rows : List (StoredRow α)) (pins : List (List α)) : List (StoredRow α) :=
  List.zipWith evolvedStoredRow rows pins

omit [DecidableEq α] in
/-- The stored row reads back with its source's statement (`Proxiima.Goals.rowStatement`), whatever became of its pins. -/
theorem evolved_row_keeps_its_statement (r : StoredRow α) (pins : List α)
    (gainsNone : r.list = [] → pins = []) :
    decodeRow (evolvedStoredRow r pins) = evolvedVersion (decodeRow r) pins := by
  obtain ⟨achieved, list, cleared⟩ := r
  cases achieved <;> cases cleared <;> cases list <;> cases pins <;>
    simp_all [decodeRow, evolvedStoredRow, evolvedVersion, Proxiima.Goals.rowStatement]

private theorem decoded_evolved_rows (successors : α → List α) :
    ∀ (rows : List (StoredRow α)) (pins : List (List α)),
      (List.zipWith (fun v p => admitsEvidencePins successors v.declared p)
        (rows.map decodeRow) pins).all id = true →
      (evolvedStoredRows rows pins).map decodeRow = evolvedRows (rows.map decodeRow) pins
  | [], _, _ => by simp [evolvedStoredRows, evolvedRows]
  | _ :: _, [], _ => by simp [evolvedStoredRows, evolvedRows]
  | r :: rows, p :: pins, admitted => by
    simp only [List.map_cons, List.zipWith_cons_cons, List.all_cons, Bool.and_eq_true,
      id_eq] at admitted
    have rest := decoded_evolved_rows successors rows pins admitted.2
    simp only [evolvedStoredRows, evolvedRows, List.zipWith_cons_cons, List.map_cons] at rest ⊢
    rw [rest, evolved_row_keeps_its_statement r p
      (fun empty => a_row_without_pins_gains_none successors p (by
        have declared : (decodeRow r).declared = [] := empty
        rw [declared] at admitted
        exact admitted.1))]

/-- The decision on the stored rows: after an admitted cutover, a read of any version, decoded from the rows the cutover stores, follows the read of its source version. -/
theorem admitted_cutover_reads_follow_the_memories (successors : α → List α)
    (rows : List (StoredRow α)) (pins : List (List α))
    (admitted : admitsEvidencePlan successors (rows.map decodeRow) pins = true) (k : Nat) :
    Follows successors (replayEvidence ((rows.map decodeRow).take k))
      (replayEvidence (((evolvedStoredRows rows pins).map decodeRow).take k)) := by
  have stored := admitted
  simp only [admitsEvidencePlan, Bool.and_eq_true] at stored
  rw [decoded_evolved_rows successors rows pins stored.2]
  exact admitted_pins_keep_every_read successors (rows.map decodeRow) pins admitted k

/-- Both checks together: after a cutover that `admitsGoalPlacement` and `admitsEvidencePins` admit, a read of any placed version follows the read of its source version, along the memories. -/
theorem admitted_cutover_keeps_every_read_along_the_memories
    (successors : α → List α) (sources : Nat → List (VersionEvidence α))
    (plan : List PlacedVersion) (pinsOf : PlacedVersion → List α)
    (placement : admitsGoalPlacement (fun s => (sources s).length) plan = true)
    (p : PlacedVersion) (placed : p ∈ plan)
    (pins : admitsEvidencePlan successors (sources p.fromSeries)
      ((placedIn plan p.series).map pinsOf) = true) :
    Follows successors (replayEvidence ((sources p.fromSeries).take (p.version + 1)))
      (replayEvidence ((evolvedRows (evolvedSeries sources plan p.series)
        ((placedIn plan p.series).map pinsOf)).take (p.version + 1))) := by
  rw [(admitted_placement_keeps_the_series sources plan placement p placed).1]
  exact admitted_pins_keep_every_read successors (sources p.fromSeries) _ pins (p.version + 1)

end EvolvedEvidence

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

/-! ## The evidence pins of #847, and the pin lists the decision separates -/

namespace EvidencePins

/-- No evidence memory is touched: each is where it was. -/
def untouched : Nat → List Nat := fun p => [p]

/-- The evolution gives memory 2 the new id 20. Every other memory keeps its id. -/
def readmitted : Nat → List Nat
  | 2 => [20]
  | p => [p]

/-- The evolution merges memories 1 and 2 into the new memory 11. -/
def merged : Nat → List Nat
  | 1 => [11]
  | 2 => [11]
  | p => [p]

/-- The read of each version of a series, first to last, decoded from its stored rows. -/
def reads (rows : List (StoredRow Nat)) : List (List Nat) :=
  (List.range rows.length).map fun k => replayEvidence ((rows.map decodeRow).take (k + 1))

/-- Whether a plan's pin lists are admitted for a stored series. -/
def admits (successors : Nat → List Nat) (rows : List (StoredRow Nat))
    (pins : List (List Nat)) : Bool :=
  admitsEvidencePlan successors (rows.map decodeRow) pins

/-- The issue's series: a set that declares evidence 1, then a start. -/
def setThenStart : List (StoredRow Nat) :=
  [storedRow .set (some [1]), storedRow .start none]

/-- The same series on memory 2, which the evolution readmits. -/
def setOnTwoThenStart : List (StoredRow Nat) :=
  [storedRow .set (some [2]), storedRow .start none]

/-- A set that declares evidence 1 and 2, then a start. -/
def setOnBothThenStart : List (StoredRow Nat) :=
  [storedRow .set (some [1, 2]), storedRow .start none]

/-- A set that declares evidence 1 and 3, then a start. -/
def setOnTwoStayingThenStart : List (StoredRow Nat) :=
  [storedRow .set (some [1, 3]), storedRow .start none]

/-- A set that declares evidence 1, a modify that replaces it with 2, then a start. -/
def setModifyStart : List (StoredRow Nat) :=
  [storedRow .set (some [1]), storedRow .modify (some [2]), storedRow .start none]

/-- A set whose stored list names memory `p` twice, then a start. No Goal write stores such a list; a cutover before `admitsEvidencePins` could. -/
def setTwiceThenStart (p : Nat) : List (StoredRow Nat) :=
  [storedRow .set (some [p, p]), storedRow .start none]

/-- Before the cutover every version of the issue's series reads the evidence its set declared. -/
theorem the_started_goal_reads_its_evidence : reads setThenStart = [[1], [1]] := by decide

/-- The hole: the plan leaves the pin out while its memory stays, and every version reads no evidence. -/
theorem dropped_pins_read_no_evidence :
    reads (evolvedStoredRows setThenStart [[], []]) = [[], []] := by decide

/-- The wrong decision, shown false: not every pin list a plan supplies keeps the reads. -/
theorem not_every_pin_list_keeps_every_read :
    ¬ ∀ pins : List (List Nat), pins.length = 2 →
      Follows untouched (replayEvidence (setThenStart.map decodeRow))
        (replayEvidence ((evolvedStoredRows setThenStart pins).map decodeRow)) := by
  intro every
  exact absurd ((every [[], []] rfl).1 1 (by decide) (by decide)) (by decide)

/-- Dropping a pin whose memory stays is refused. -/
theorem a_pin_whose_memory_stays_is_kept : admits untouched setThenStart [[], []] = false := by
  decide

/-- The same pins, unchanged, are admitted. -/
theorem unchanged_pins_are_admitted : admits untouched setThenStart [[1], []] = true := by
  decide

/-- Dropping a pin whose memory the same evolution retires is admitted, and no version reads the retired id. -/
theorem a_pin_goes_with_its_memory :
    admits readmitted setOnTwoThenStart [[], []] = true ∧
    reads (evolvedStoredRows setOnTwoThenStart [[], []]) = [[], []] := by decide

/-- Re-pointing a pin to its memory's new id is admitted, and every version reads the new id. -/
theorem a_pin_follows_its_memory_to_a_new_id :
    admits readmitted setOnTwoThenStart [[20], []] = true ∧
    reads (evolvedStoredRows setOnTwoThenStart [[20], []]) = [[20], [20]] := by decide

/-- A pin left on a retired id is refused, before `finish` would find it dangling. -/
theorem a_pin_left_on_a_retired_id_is_refused :
    admits readmitted setOnTwoThenStart [[2], []] = false := by decide

/-- The retirement is what admits the drop: the same plan is refused while memory 2 keeps its id. -/
theorem the_same_drop_is_refused_while_the_memory_stays :
    admits untouched setOnTwoThenStart [[], []] = false := by decide

/-- Beside a retired pin, the pin whose memory stays is kept: with it the plan is admitted, re-pointed or not, and without it refused. -/
theorem a_survivor_beside_a_retired_pin_stays :
    admits readmitted setOnBothThenStart [[1], []] = true ∧
    admits readmitted setOnBothThenStart [[1, 20], []] = true ∧
    admits readmitted setOnBothThenStart [[20], []] = false := by decide

/-- Two pins whose memories merge are named once: re-pointing each to the merged memory is refused, where every read would list it twice, and the one pin is admitted and read once. -/
theorem a_merged_pin_is_named_once :
    admits merged setOnBothThenStart [[11, 11], []] = false ∧
    reads (evolvedStoredRows setOnBothThenStart [[11, 11], []]) = [[11, 11], [11, 11]] ∧
    admits merged setOnBothThenStart [[11], []] = true ∧
    reads (evolvedStoredRows setOnBothThenStart [[11], []]) = [[11], [11]] := by decide

/-- A pin the stored source already names twice stays twice, so the version evolves and every read is the read before; the cutover does not repair it. A pin whose memory moves is still named once. -/
theorem a_repeat_the_source_had_stays :
    admits untouched (setTwiceThenStart 1) [[1, 1], []] = true ∧
    reads (evolvedStoredRows (setTwiceThenStart 1) [[1, 1], []]) =
      reads (setTwiceThenStart 1) ∧
    admits untouched (setTwiceThenStart 1) [[1], []] = false ∧
    admits readmitted (setTwiceThenStart 2) [[20, 20], []] = false ∧
    admits readmitted (setTwiceThenStart 2) [[20], []] = true := by decide

/-- A version that states nothing is given no pin: the start would revise, and read one handle where it read two. -/
theorem a_silent_version_is_given_no_pin :
    admits untouched setOnTwoStayingThenStart [[1, 3], [1]] = false ∧
    reads (evolvedStoredRows setOnTwoStayingThenStart [[1, 3], [1]]) = [[1, 3], [1]] := by
  decide

/-- Pins whose memories stay keep their order: the reads would list them the other way round. -/
theorem surviving_pins_keep_their_order :
    admits untouched setOnTwoStayingThenStart [[3, 1], []] = false ∧
    reads (evolvedStoredRows setOnTwoStayingThenStart [[3, 1], []]) = [[3, 1], [3, 1]] := by
  decide

/-- A modify whose only pin goes with its memory still revises: it and the start read no evidence, and the evidence it replaced does not return. -/
theorem an_emptied_revision_still_revises :
    admits readmitted setModifyStart [[1], [], []] = true ∧
    reads setModifyStart = [[1], [2], [2]] ∧
    reads (evolvedStoredRows setModifyStart [[1], [], []]) = [[1], [], []] := by decide

/-! ### Copying the mark instead of deriving it -/

/-- The runner before #847: the stored row keeps its source's cleared mark, whatever became of its pins. -/
def copiedMarkRow (r : StoredRow Nat) (pins : List Nat) : StoredRow Nat :=
  ⟨r.achieved, pins, r.cleared⟩

/-- With the mark copied, the emptied modify reads as silent and the evidence it replaced is in force again: a read shows handle 1, which no memory of the earlier read leads to. -/
theorem with_a_copied_mark_replaced_evidence_returns :
    reads (List.zipWith copiedMarkRow setModifyStart [[1], [], []]) = [[1], [1], [1]] ∧
    ¬ Follows readmitted (replayEvidence (setModifyStart.map decodeRow))
      (replayEvidence ((List.zipWith copiedMarkRow setModifyStart [[1], [], []]).map
        decodeRow)) := by
  refine ⟨by decide, fun follows => ?_⟩
  obtain ⟨p, before, there⟩ := follows.2 1 (by decide)
  have two : p = 2 := by
    have : p ∈ [2] := before
    simpa using this
  subst two
  exact absurd there (by decide)

end EvidencePins


end Causa
