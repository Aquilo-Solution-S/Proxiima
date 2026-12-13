import Proxiima.ToolSurface

/-! # Goals -/

namespace Proxiima.Goals

/-- The lifecycle state of a Goal version. -/
inductive GoalState where
  | Active
  | InProgress
  | Paused
  | Achieved
  | Abandoned
  deriving DecidableEq

/-- Whether the series can take another version. -/
def GoalState.isOpen : GoalState → Bool
  | .Active => true
  | .InProgress => true
  | .Paused => true
  | .Achieved => false
  | .Abandoned => false

/-- Whether a Goal version requires a close Fact and ends its series. -/
def GoalState.terminal : GoalState → Bool
  | .Active | .InProgress | .Paused => false
  | .Achieved | .Abandoned => true

/-- The host's pause disposition for queued work, with running work allowed to finish. -/
inductive PendingWork where
  /-- Hold queued work for resume. -/
  | keep
  /-- Drop queued and retryable work. -/
  | discard
  deriving DecidableEq

/-- The operation that writes a Goal version. -/
inductive Event where
  | set
  | decompose
  | modify
  | start
  | release
  | pause (pending : PendingWork)
  | resume
  | achieve
  | abandon
  deriving DecidableEq

/-- Set and decomposition start each new series here. -/
def birthState : GoalState := .Active

/-- Why an operation cannot use the named series head. -/
inductive LifecycleRefusal where
  | wrongState
  deriving DecidableEq

/-- Admission by existing head state, returning the new version state or the new child state for decomposition. -/
def lifecycle : GoalState → Event → Except LifecycleRefusal GoalState
  | .Active, .set => .error .wrongState
  | .Active, .decompose => .ok birthState
  | .Active, .modify => .ok .Active
  | .Active, .start => .ok .InProgress
  | .Active, .release => .error .wrongState
  | .Active, .pause .keep | .Active, .pause .discard => .ok .Paused
  | .Active, .resume => .error .wrongState
  | .Active, .achieve => .ok .Achieved
  | .Active, .abandon => .ok .Abandoned
  | .InProgress, .set => .error .wrongState
  | .InProgress, .decompose => .ok birthState
  | .InProgress, .modify => .ok .InProgress
  | .InProgress, .start => .error .wrongState
  | .InProgress, .release => .ok .Active
  | .InProgress, .pause .keep | .InProgress, .pause .discard => .ok .Paused
  | .InProgress, .resume => .error .wrongState
  | .InProgress, .achieve => .ok .Achieved
  | .InProgress, .abandon => .ok .Abandoned
  | .Paused, .set => .error .wrongState
  | .Paused, .decompose => .error .wrongState
  | .Paused, .modify => .error .wrongState
  | .Paused, .start => .error .wrongState
  | .Paused, .release => .error .wrongState
  | .Paused, .pause .keep | .Paused, .pause .discard => .error .wrongState
  | .Paused, .resume => .ok .Active
  | .Paused, .achieve => .error .wrongState
  | .Paused, .abandon => .ok .Abandoned
  | .Achieved, .set | .Achieved, .decompose | .Achieved, .modify
  | .Achieved, .start | .Achieved, .release
  | .Achieved, .pause .keep | .Achieved, .pause .discard
  | .Achieved, .resume | .Achieved, .achieve | .Achieved, .abandon => .error .wrongState
  | .Abandoned, .set | .Abandoned, .decompose | .Abandoned, .modify
  | .Abandoned, .start | .Abandoned, .release
  | .Abandoned, .pause .keep | .Abandoned, .pause .discard
  | .Abandoned, .resume | .Abandoned, .achieve | .Abandoned, .abandon => .error .wrongState

/-- The label projected on Goal reads. -/
def stateLabel : GoalState → String
  | .Active => "Active"
  | .InProgress => "InProgress"
  | .Paused => "Paused"
  | .Achieved => "Achieved"
  | .Abandoned => "Abandoned"

/-- The effect each Goal command declares as its own tool action: pause may drop queued work and abandon ends the series, so both are destructive; only decomposition, whose key is required, replays a keyless resend. -/
def commandEffect : Event → ToolSurface.Effect
  | .set | .modify | .start | .release | .resume | .achieve => .additive .nonIdempotent
  | .decompose => .additive .idempotent
  | .pause .keep | .pause .discard | .abandon => .destructive .nonIdempotent

/-- An abandoned child leaves the parent free to close. -/
theorem not_achieve_needs_an_achieved_child : GoalState.isOpen .Abandoned = false := by decide

/-- The largest trimmed Goal title in characters. -/
def titleMax : Nat := 240

/-- The largest trimmed Goal prompt in characters. -/
def textMax : Nat := 20000

/-- The largest trimmed Goal pause reason in characters. -/
def pauseReasonMax : Nat := 1000

/-- The largest number of children in one decompose request. -/
def decomposeChildMax : Nat := 50

/-- The root key character ceiling that leaves room for the child prefix, separators and largest index. -/
def decomposeRootKeyMax : Nat := 162

/-- The prefix of each child request key, followed by the root key and zero-based index. -/
def decomposeChildPrefix : String := "goal_decompose"

/-- Whether a revision retains or replaces a declaration. -/
inductive RevisionField where
  | carry
  | replace
  deriving DecidableEq

/-- Declaring writes supply a prompt and lifecycle changes carry the stored prompt byte for byte. -/
def promptRevision : Event → RevisionField
  | .set | .decompose | .modify => .replace
  | .start | .release | .pause .keep | .pause .discard | .resume | .achieve | .abandon => .carry

/-- A child keeps the parent series chosen at birth alongside its exact parent dependency under `Causa.GoalStep`. -/
def parentRevision : Event → RevisionField
  | .set | .decompose => .replace
  | .modify | .start | .release | .pause .keep | .pause .discard | .resume | .achieve | .abandon => .carry

/-- Which Goal operations can supply an evidence statement, always optional. -/
def mayDeclareEvidence : Event → Bool
  | .set | .decompose | .modify | .achieve => true
  | .start | .release | .pause .keep | .pause .discard | .resume | .abandon => false

/-- Each Goal version's row pins only the evidence its own request declared, as `Causa.goal_evidence` and `Causa.goalDeclaredTargetIds` project it; a read of a version shows `Causa.replayEvidence` over its series up to that version. -/
def evidenceDeclaration : String := "goal.evidence_t"

/-- What a Goal version states about the evidence of its series. -/
inductive EvidenceStatement where
  /-- Names nothing: the evidence in force stays. -/
  | silent
  /-- Its list is the evidence from this version on. -/
  | revise
  /-- Its list follows the evidence in force, without repeating a handle already in force. -/
  | append
  deriving DecidableEq

/-- The statement each Goal change makes; `supplied` says the request carries an evidence list, an empty one included. -/
def evidenceStatement : Event → (supplied : Bool) → EvidenceStatement
  | .set, false | .set, true | .decompose, false | .decompose, true => .revise
  | .modify, true => .revise
  | .modify, false => .silent
  | .achieve, false | .achieve, true => .append
  | .start, false | .start, true | .release, false | .release, true => .silent
  | .pause .keep, false | .pause .keep, true | .pause .discard, false | .pause .discard, true => .silent
  | .resume, false | .resume, true | .abandon, false | .abandon, true => .silent

/-- The statement a stored row makes, read from the row alone: an Achieved row appends; otherwise a non-empty list or a cleared mark revises, and anything else is silent. -/
def rowStatement : (achieved : Bool) → (nonEmpty : Bool) → (cleared : Bool) → EvidenceStatement
  | true, false, false | true, false, true | true, true, false | true, true, true => .append
  | false, true, false | false, true, true | false, false, true => .revise
  | false, false, false => .silent

/-- Only a change that may declare evidence states any. -/
theorem evidence_stated_only_where_declarable (e : Event) (supplied : Bool) :
    evidenceStatement e supplied ≠ .silent → mayDeclareEvidence e = true := by
  cases e with
  | pause pending => cases pending <;> cases supplied <;> decide
  | _ => cases supplied <;> decide

/-- The authoritative field behind the reverse index, with targets governed by `Causa.goal_motivations_valid`. -/
def motivationDeclaration : String := "goal.motivated_by"

/-- Operators use their authorship category in the durable command and its replay identity. -/
def operatorAuthorship : String := "system_operator"

/-- The durable request comparison made under the owner and request key. An edit's key is scoped to the Goal it edits, in a key space of its own, so no caller's key meets it; it is the same whichever authority admits the caller: authority is checked, not keyed. -/
inductive RequestMatch where
  | fresh
  | exact
  | different
  | missingDeclaration
  | earlierRelease
  deriving DecidableEq

/-- Whether the replay may be returned, must be refused, or needs fresh admission. -/
inductive ReplayAction where
  | freshAdmission
  | returnOriginal
  | conflict
  | refuse
  deriving DecidableEq

/-- Fresh requests enter admission, exact replays return the original, and differing or undeclared requests conflict. A declaration of the same verb an earlier release stored in another shape cannot be compared, so its request is refused: neither replayed nor a conflict. Another verb under the key is a different request. -/
def requestReplay : RequestMatch → ReplayAction
  | .fresh => .freshAdmission
  | .exact => .returnOriginal
  | .different => .conflict
  | .missingDeclaration => .conflict
  | .earlierRelease => .refuse

/-- The replay status across a decomposition's complete request set. Each child's declaration names the whole ordered set, so children of different requests are never exact together. -/
inductive DecomposeReplay where
  | allFresh
  | allExact
  | mixed
  | conflicting
  | earlierRelease
  deriving DecidableEq

/-- Decomposition admits the whole request set or answers its whole replay; a child an earlier release stored refuses the set. -/
def decomposeReplay : DecomposeReplay → ReplayAction
  | .allFresh => .freshAdmission
  | .allExact => .returnOriginal
  | .mixed => .conflict
  | .conflicting => .conflict
  | .earlierRelease => .refuse

/-- The durable parts compared for replay, separate from an episode's write-act binding. -/
inductive ReplayField where
  | command
  | expectedHead
  | authorCategory
  | sessionSelf
  | writeAct
  deriving DecidableEq

/-- Replay seals the command, including any pause disposition and reason, and excludes attempt attribution. -/
def replayIdentity : ReplayField → Bool
  | .command | .expectedHead | .authorCategory => true
  | .sessionSelf | .writeAct => false

/-- The outcomes of comparing the predecessor under the locked Goal head. -/
inductive HeadComparison where
  | unchanged
  | namedStale
  | unnamedDrift
  deriving DecidableEq

/-- The commit decision after comparing the predecessor. -/
inductive CommitDecision where
  | proceed
  | conflict
  | retry
  deriving DecidableEq

/-- A stale named predecessor conflicts and unnamed prediction drift retries the complete transaction. -/
def predecessorArbitration : HeadComparison → CommitDecision
  | .unchanged => .proceed
  | .namedStale => .conflict
  | .unnamedDrift => .retry

/-- The steps of Goal revision persistence, from owner fencing to target revalidation. -/
inductive AdmissionStep where
  | fenceOwners
  | reserveFactIdentity
  | lockMemoryHandles
  | lockLifecycleUnion
  | lockGoalHeads
  | revalidateTargets
  deriving DecidableEq

/-- Goal revision persistence steps, in order. -/
def admissionOrder : List AdmissionStep :=
  [.fenceOwners, .reserveFactIdentity, .lockMemoryHandles, .lockLifecycleUnion,
   .lockGoalHeads, .revalidateTargets]

/-- The publication admission for a fresh Goal revision. -/
inductive ChangeFactAdmission where
  | skip
  | publish
  | missingStamp
  deriving DecidableEq

/-- A listenable fresh revision emits a change Fact when stamped and is refused without a stamp. -/
def publishChangeFact : (listenable : Bool) → (stamped : Bool) → ChangeFactAdmission
  | false, false | false, true => .skip
  | true, false => .missingStamp
  | true, true => .publish

/-- A goal-change Fact names Goal versions, so it is read where its owner's Facts and Goals both are; it is written at its Goal's owner and, like the Goal, never transfers. It is no pin target, so no row stored under this rule names it to a reader this rule refuses, after an erase or from another owner or store: an origin, reference, fork anchor or Goal evidence naming one is refused, whether declared, carried into a revision or copied by a fork or a migration, and a certified read of one is not kept. Only a row stored before this rule keeps such a pin, as that original row and in the field that held it. -/
def changeFactRead : (readsFacts readsGoals : Bool) → Bool
  | true, true => true
  | true, false | false, true | false, false => false

/-- The variant-specific payload fields of a Goal change. -/
inductive ChangeFields where
  | plain
  | parent
  | pause
  deriving DecidableEq

/-- Decomposition alone carries the parent revision and pause alone carries a pending disposition and reason. -/
def changeFields : Event → ChangeFields
  | .set | .modify | .start | .release | .resume | .achieve | .abandon => .plain
  | .decompose => .parent
  | .pause .keep | .pause .discard => .pause

/-- The title or prompt’s length after trimming surrounding Unicode White_Space. -/
inductive TrimmedDisplayLength where
  | blank
  | withinBound
  | oversized
  deriving DecidableEq

/-- The Rust input boundary uses str::trim, counts the remaining Unicode scalar values and admits a title, prompt or pause reason with length from one through its field limit. -/
def displayAdmitted : TrimmedDisplayLength → Bool
  | .withinBound => true
  | .blank | .oversized => false

/-- An edit uses the named Goal's owner and an explicit space can only narrow that selection. -/
def editSpaceMatches : (explicitSpace : Bool) → (sameOwner : Bool) → Bool
  | false, false | false, true | true, true => true
  | true, false => false

/-- Goal queries select every state when the filter is omitted, otherwise the union of the supplied labels. -/
def stateFilter : (filterOmitted : Bool) → (inCanonicalSet : Bool) → Bool
  | true, false | true, true | false, true => true
  | false, false => false

/-- Recall includes unmotivated Active or InProgress Goals and Active or InProgress Goals motivated by a recalled Perspective head. -/
def recallActiveGoal : (hasMotivation : Bool) → (perspectiveMatches : Bool) → Bool
  | false, true | false, false | true, true => true
  | true, false => false

end Proxiima.Goals
