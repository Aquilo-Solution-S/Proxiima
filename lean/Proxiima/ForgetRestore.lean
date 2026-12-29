import Proxiima.Goals

/-! # Forget and restore -/

namespace Proxiima.ForgetRestore

/-- The parts retained when a Memory is forgotten. -/
inductive RetainedPart where
  | admission
  | stampedSidecars
  | sketch
  | requestReceipt
  | externalOrigins
  | citedObjects
  deriving DecidableEq

/-- Forget leaves the original admission and the data needed to restore or replay it in place. -/
def retainedOnForget : List RetainedPart :=
  [.admission, .stampedSidecars, .sketch, .requestReceipt, .externalOrigins, .citedObjects]

/-- Whether a Memory or a Goal version is visible in the selected owner scope given its forgotten mark. -/
def visibleInScope : (lifecycle forgotten : Bool) → Bool
  | true, true | true, false | false, false => true
  | false, true => false

/-- A forgotten Memory or Goal version is read in the lifecycle scope alone. -/
theorem forgotten_is_hidden_outside_lifecycle (lifecycle : Bool) :
    visibleInScope lifecycle true = true ↔ lifecycle = true := by
  cases lifecycle <;> decide

/-- Whether the list of what was forgotten names an entry, with its title and when it was forgotten. `mayRestore` is what a restore by this caller would be admitted to now. It rules this list alone: a live Memory that was made from a forgotten one names it by UUID as a forgotten ground (`Proxiima.Edges.retractedGround`), to whoever may read both. -/
def namedAfterForget : (readsSpace mayRestore : Bool) → Bool
  | true, true => true
  | true, false | false, true | false, false => false

/-- The list tells nobody of an entry they may not bring back. -/
theorem only_who_restores_is_told (readsSpace mayRestore : Bool)
    (named : namedAfterForget readsSpace mayRestore = true) : mayRestore = true := by
  cases readsSpace <;> cases mayRestore <;> first | rfl | cases named

/-- What carries the mark of a forgotten Goal. -/
inductive GoalMarkHolder where
  | series
  /-- A version is read without its series, so each one tells by itself. -/
  | everyVersion
  /-- A Fact that tells of a change of the Goal: the one of a pause holds its reason. -/
  | everyChangeFact
  deriving DecidableEq

/-- A Goal is forgotten and comes back whole: the series, each version of it and the Facts that tell of its changes share one mark. A change Fact somebody forgot before has a mark of its own and keeps it, and none comes back alone while its Goal is forgotten. The Fact that closes a Goal names no word of it and stays. -/
def goalMark : List GoalMarkHolder := [.series, .everyVersion, .everyChangeFact]

/-- Why a Goal is not forgotten. -/
inductive GoalForgetRefusal where
  | goalIsOpen
  | openGoalWaits
  deriving DecidableEq

/-- Whether a Goal in this state is refused a forget, where `awaited` says that the current version of an open Goal waits on it. An open Goal is achieved or abandoned first, and an open Goal that waits is modified first. -/
def goalForgetAdmission : Goals.GoalState → (awaited : Bool) → Option GoalForgetRefusal
  | .Active, true | .Active, false
  | .InProgress, true | .InProgress, false
  | .Paused, true | .Paused, false => some .goalIsOpen
  | .Achieved, true | .Abandoned, true => some .openGoalWaits
  | .Achieved, false | .Abandoned, false => none

/-- A forgotten Goal is closed. -/
theorem only_a_closed_goal_is_forgotten (state : Goals.GoalState) (awaited : Bool)
    (admitted : goalForgetAdmission state awaited = none) : state.isOpen = false := by
  cases state <;> cases awaited <;> first | rfl | cases admitted

/-- No version arrives while a Goal is forgotten. -/
theorem no_version_follows_a_forget (state : Goals.GoalState) (awaited : Bool) (event : Goals.Event)
    (admitted : goalForgetAdmission state awaited = none) :
    Goals.lifecycle state event = .error .wrongState := by
  cases state <;> cases awaited <;> first
    | (cases event <;> first | rfl | (rename_i pending; cases pending <;> rfl))
    | cases admitted

/-- No open Goal waits on a Goal that is forgotten. -/
theorem no_open_goal_waits_on_a_forgotten_one (state : Goals.GoalState) :
    goalForgetAdmission state true ≠ none := by
  cases state <;> decide

/-- Restore refuses a retired Fact schema. -/
inductive RestoreRefusal where
  | retiredSchema
  deriving DecidableEq

/-- The effect of restore on an admission that passed the schema check. -/
inductive RestoreAction where
  | unchanged
  | rebuild
  deriving DecidableEq

/-- Schema retirement refuses restore before the live-row no-op or the forgotten-row rebuild. -/
def restoreAdmission : (retired forgotten : Bool) → Except RestoreRefusal RestoreAction
  | true, true | true, false => .error .retiredSchema
  | false, false => .ok .unchanged
  | false, true => .ok .rebuild

/-- The steps of restoring a forgotten admission after admission checks. -/
inductive RestoreStep where
  | clearMark
  | rebuildStampedProjectionsInStoredLanguage
  /-- Queue embedding work for routed spaces. -/
  | enqueueRoutedEmbeddings
  | repairHead
  deriving DecidableEq

/-- The mark, projection, embedding and head steps of restoring a forgotten admission. -/
def restoreSteps : List RestoreStep :=
  [.clearMark, .rebuildStampedProjectionsInStoredLanguage, .enqueueRoutedEmbeddings, .repairHead]

/-- Which surviving version is the head after a lifecycle change. -/
inductive HeadChoice where
  | newestLive
  | newestForgotten
  deriving DecidableEq

/-- Prefer the newest live head, keep a forgotten head while only forgotten versions remain, and remove an empty series head. -/
def repairHead : (hasLive hasForgotten : Bool) → Option HeadChoice
  | true, true | true, false => some .newestLive
  | false, true => some .newestForgotten
  | false, false => none

/-- The locks a forget, a restore and an erase of one version hold. -/
inductive FootprintStep where
  | lockSeries
  | lockVersion
  deriving DecidableEq

/-- The series before the version, the order of every write that names a version. A write that pins the version waits for its lock, and one that appends to the series for the series lock. What was derived from the version keeps its rows, its pins and its grounds, so nothing of it is looked up or locked. -/
def footprintOrder : List FootprintStep := [.lockSeries, .lockVersion]

/-- The order of derived-state deletes during forget. -/
inductive DerivedDelete where
  | searchProjections
  | embeddingJobs
  | otherGeneratedLegs
  deriving DecidableEq

/-- Forget deletes linked search projections and takes embedding jobs before the other generated deletes. -/
def derivedDeleteOrder : List DerivedDelete := [.searchProjections, .embeddingJobs, .otherGeneratedLegs]

/-- Surface declarations as classified by their Memory key and cascade evidence. -/
inductive SurfaceRule where
  | keep
  | retain (keyed : Bool)
  | retainCascadedDetail (matchingMemoryCascade : Bool)
  | delete (hasCascade keyed : Bool)
  deriving DecidableEq

/-- The leg resolved from a declared forget rule. -/
inductive SurfaceLeg where
  | kept
  | marked
  | cascaded
  | deleted
  | unreachable
  deriving DecidableEq

/-- Retained surfaces require a reachable key or matching Memory cascade. A declared delete with cascade evidence is classified as cascaded, with no generated delete. -/
def classifySurface : SurfaceRule → SurfaceLeg
  | .keep => .kept
  | .retain true | .retainCascadedDetail true => .marked
  | .retain false | .retainCascadedDetail false | .delete false false => .unreachable
  | .delete true true | .delete true false => .cascaded
  | .delete false true => .deleted

end Proxiima.ForgetRestore
