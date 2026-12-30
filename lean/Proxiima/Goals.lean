import Proxiima.Edges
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

/-- The Goal series a version waits on before it starts, named by stable series handles of its own owner: set and decomposition declare them at birth (none when omitted), a modify that supplies a list replaces them (`[]` clears), and a modify that omits them and every lifecycle change carry them. -/
def prerequisiteRevision : Event → (supplied : Bool) → RevisionField
  | .set, false | .set, true | .decompose, false | .decompose, true => .replace
  | .modify, true => .replace
  | .modify, false => .carry
  | .start, false | .start, true | .release, false | .release, true => .carry
  | .pause .keep, false | .pause .keep, true | .pause .discard, false | .pause .discard, true => .carry
  | .resume, false | .resume, true | .achieve, false | .achieve, true => .carry
  | .abandon, false | .abandon, true => .carry

/-- What a prerequisite's current head shows its dependent's reader or writer: a state, or nothing for a series that is gone, of another owner, or that the reader cannot read. -/
inductive PrerequisiteHead where
  | state (s : GoalState)
  | unreadable
  deriving DecidableEq

/-- Whether explicit prerequisites let a Goal start, kept apart from its own lifecycle state. -/
inductive Readiness where
  /-- Every prerequisite is Achieved, or none is declared. -/
  | ready
  /-- A prerequisite is still Active, InProgress or Paused. -/
  | waiting
  /-- A prerequisite is Abandoned, gone or unreadable: only a revision that removes or replaces it lets the Goal start. -/
  | blocked
  deriving DecidableEq

/-- Only Achieved satisfies a prerequisite. -/
def prerequisiteReadiness : PrerequisiteHead → Readiness
  | .state .Achieved => .ready
  | .state .Active | .state .InProgress | .state .Paused => .waiting
  | .state .Abandoned | .unreadable => .blocked

/-- All-of readiness, folded from `ready` over each prerequisite's readiness: a blocked prerequisite outweighs a waiting one. -/
def combineReadiness : Readiness → Readiness → Readiness
  | .blocked, .ready | .blocked, .waiting | .blocked, .blocked => .blocked
  | .ready, .blocked | .waiting, .blocked => .blocked
  | .waiting, .ready | .waiting, .waiting | .ready, .waiting => .waiting
  | .ready, .ready => .ready

/-- `start` admits a Goal only when its prerequisites are ready, checked against current heads where the start commits; set, decompose, modify and the other changes ignore readiness. -/
def startAdmitted : Readiness → Bool
  | .ready => true
  | .waiting | .blocked => false

/-- The readiness label projected on Goal reads. -/
def readinessLabel : Readiness → String
  | .ready => "Ready"
  | .waiting => "Waiting"
  | .blocked => "Blocked"

/-- A declaration may name a series whose head is open or Achieved; an Abandoned, gone or unreadable one is refused, so only a deliberate revision removes or replaces it. -/
def prerequisiteDeclarable : PrerequisiteHead → Bool
  | .state .Active | .state .InProgress | .state .Paused | .state .Achieved => true
  | .state .Abandoned | .unreadable => false

/-- An Abandoned prerequisite keeps its dependent from starting whatever the others say. -/
theorem abandoned_prerequisite_never_starts (r : Readiness) :
    startAdmitted (combineReadiness r (prerequisiteReadiness (.state .Abandoned))) = false := by
  cases r <;> decide

/-- How a declared prerequisite stands to the Goal that would wait on it, read from the owner's current heads: the Goal's own series, one of its descendants through decomposition, a series that reaches the Goal through what each series waits on (its prerequisites and its children), or none of these. -/
inductive PrerequisiteRelation where
  | own
  | descendant
  | reachesWaiter
  | unrelated
  deriving DecidableEq

/-- A declaration names neither the Goal's own series, nor a series that reaches the Goal, which would close a cycle (an ancestor reaches it through its children), nor one through which the Goal, or a Goal already depending on it, would depend on its own descendant, directly or through other Goals (`Causa.Prerequisites.admitted_prerequisites_depend_on_no_descendant`); only an unrelated series is admitted. -/
def prerequisiteRelationAdmitted : PrerequisiteRelation → Bool
  | .own | .descendant | .reachesWaiter => false
  | .unrelated => true

/-- What an owner import or a schema evolution checks of an owner's Goal rows, beside rows, references and pins. -/
inductive CarriedCheck where
  /-- The heads the rows leave, exactly as a live write keeps them (`prerequisiteRelationAdmitted`). -/
  | heads
  /-- Each version's recorded change against its state (`changeLeaves`). -/
  | revisions
  /-- Each version's series, parent and follow-up. -/
  | lineage
  /-- Some order of commits meets the before-facts: what the rows prove committed before what. -/
  | beforeFacts
  /-- While ended waits are held, one of them has predecessors that keep the heads rule, and is discarded (`Causa.Prerequisites.written_history_discards_every_end`). -/
  | endedWaits
  /-- Each recorded start found its prerequisites Achieved (`startAdmitted`). -/
  | starts
  /-- Every forgotten series is closed at its head, and no open head waits on one (`ForgetRestore.goalForgetAdmission`). -/
  | forgotten
  /-- No open head stands under an Achieved or Abandoned parent head (`Causa.GoalForestInv.noOpenUnderClosed`), read from the heads alone. -/
  | forest
  deriving DecidableEq

/-- An owner import judges the owner it imports, and a schema evolution each owner it touches, by these checks in this order, the first refusal refusing the whole: the heads exactly, and the history the rows carry by checks necessary for some order of commits to have left them, the ended waits judged only once the heads passed; a refusal proves no order of commits leaves the rows, and a pass certifies neither an order nor that a store wrote them. An evolution first checks every Goal's parent and lifecycle, and that no open head stands under a closed one, over the whole store, a precondition beside these per-owner checks. -/
def carriedHistory : List CarriedCheck :=
  [.heads, .revisions, .lineage, .beforeFacts, .endedWaits, .starts, .forgotten, .forest]

/-- The largest trimmed note on an achieve or an abandon in characters. -/
def changeNoteMax : Nat := 1000

/-- Only an achieve or an abandon may carry a note. The note belongs to the version that change writes; it names nothing, pins nothing and is never evidence. -/
def mayCarryNote : Event → Bool
  | .achieve | .abandon => true
  | .set | .decompose | .modify | .start | .release | .pause .keep | .pause .discard | .resume => false

/-- A note closes its series: only a terminal change carries one. -/
theorem noted_changes_are_terminal (e : Event) :
    mayCarryNote e = true → e = .achieve ∨ e = .abandon := by
  cases e with
  | pause pending => cases pending <;> decide
  | _ => decide

/-- Each Goal version records the change that wrote it, with a pause's disposition and reason and a closing note, in its own row and in the transaction that writes it, whether or not a change Fact is published, so its history needs no event consumer. A version stored before this rule reads as unrecorded: its change is not guessed and no text is copied into it from elsewhere. -/
def changeRecord : String := "goal.change_kind"

/-- The states a version a change wrote can stand in: those the lifecycle admits that change into from some state, a decomposition's being its child's. A stored change and its version's state agree on this wherever the version comes from, a write, an import or a schema evolution, so a recorded `start` stands only on an InProgress version and a recorded `pause` only on a Paused one. An unrecorded version names no change and is held to nothing here. -/
def changeLeaves : Event → GoalState → Bool
  | .set, .Active | .decompose, .Active | .modify, .Active | .modify, .InProgress
  | .start, .InProgress | .release, .Active | .pause .keep, .Paused | .pause .discard, .Paused
  | .resume, .Active | .achieve, .Achieved | .abandon, .Abandoned => true
  | .set, .InProgress | .set, .Paused | .set, .Achieved | .set, .Abandoned
  | .decompose, .InProgress | .decompose, .Paused | .decompose, .Achieved
  | .decompose, .Abandoned
  | .modify, .Paused | .modify, .Achieved | .modify, .Abandoned
  | .start, .Active | .start, .Paused | .start, .Achieved | .start, .Abandoned
  | .release, .InProgress | .release, .Paused | .release, .Achieved | .release, .Abandoned
  | .pause .keep, .Active | .pause .keep, .InProgress | .pause .keep, .Achieved
  | .pause .keep, .Abandoned
  | .pause .discard, .Active | .pause .discard, .InProgress | .pause .discard, .Achieved
  | .pause .discard, .Abandoned
  | .resume, .InProgress | .resume, .Paused | .resume, .Achieved | .resume, .Abandoned
  | .achieve, .Active | .achieve, .InProgress | .achieve, .Paused | .achieve, .Abandoned
  | .abandon, .Active | .abandon, .InProgress | .abandon, .Paused | .abandon, .Achieved => false

/-- The table is the lifecycle's: a set stands where a series starts, and any other change in a state exactly when some state admits it into that one. -/
theorem changeLeaves_is_lifecycle (e : Event) (s : GoalState) :
    changeLeaves e s = true ↔
      (e = .set ∧ s = birthState) ∨ lifecycle .Active e = .ok s ∨
        lifecycle .InProgress e = .ok s ∨ lifecycle .Paused e = .ok s ∨
        lifecycle .Achieved e = .ok s ∨ lifecycle .Abandoned e = .ok s := by
  cases e with
  | pause p => cases p <;> cases s <;> simp [changeLeaves, lifecycle, birthState]
  | _ => cases s <;> simp [changeLeaves, lifecycle, birthState]

/-- A recorded `start` never stands on an Active version. -/
theorem start_never_leaves_active : changeLeaves .start .Active = false := by decide

/-- A Goal follows up at most one Goal series, named at its set: a decomposition's child names none, and every later version keeps what the set named, so no change can add, move or drop it. -/
def followRevision : Event → RevisionField
  | .set | .decompose => .replace
  | .modify | .start | .release | .pause .keep | .pause .discard | .resume | .achieve | .abandon => .carry

/-- A set may follow up a series of its own owner whose current head is Achieved, read in the set's admission before the series it waits on (`prerequisiteDeclarable`), so both hold at their later read; an open, Abandoned, gone or unreadable one is refused. Following up grants nothing, waits on nothing and reopens nothing. -/
def followDeclarable : PrerequisiteHead → Bool
  | .state .Achieved => true
  | .state .Active | .state .InProgress | .state .Paused | .state .Abandoned | .unreadable => false

/-- A follow-up read declarable stays so through any change its series can take, since Achieved takes none: a set that reads it before its prerequisites holds both where they are read. -/
theorem followDeclarable_outlasts_lifecycle (s s' : GoalState) (e : Event) :
    followDeclarable (.state s) = true → lifecycle s e = .ok s' →
      followDeclarable (.state s') = true := by
  cases s <;> cases e <;> (try (rename_i pending; cases pending)) <;>
    simp [followDeclarable, lifecycle]

/-- A relation between two Goal series reaches a reader only when the reader reads both ends: a read shows the other end of a follow-up, in either direction, only when it can read that series, and says nothing about one it cannot. -/
def relationShown : (readsThis readsOther : Bool) → Bool
  | true, true => true
  | true, false | false, true | false, false => false

/-- Whether a Goal version can be closed by achievement now: it is its series' current head, Active or InProgress, and every child series is closed, those its reader cannot see included. -/
def closable : GoalState → (head childrenClosed : Bool) → Bool
  | .Active, true, true | .InProgress, true, true => true
  | .Active, true, false | .Active, false, true | .Active, false, false => false
  | .InProgress, true, false | .InProgress, false, true | .InProgress, false, false => false
  | .Paused, true, true | .Paused, true, false | .Paused, false, true | .Paused, false, false => false
  | .Achieved, true, true | .Achieved, true, false | .Achieved, false, true | .Achieved, false, false => false
  | .Abandoned, true, true | .Abandoned, true, false | .Abandoned, false, true | .Abandoned, false, false => false

/-- A closable version is one the lifecycle lets an achieve close. -/
theorem closable_admits_achieve (s : GoalState) :
    closable s true true = true → lifecycle s .achieve = .ok .Achieved := by
  cases s <;> simp [closable, lifecycle]

/-- A paused Goal is never closable, whatever its children. -/
theorem paused_never_closable (head childrenClosed : Bool) :
    closable .Paused head childrenClosed = false := by
  cases head <;> cases childrenClosed <;> decide

/-- The rule an achievement is admitted by for its writer: administration of the owner, which the write takes whenever the writer holds it, or else the writer's own Goal route. -/
inductive AchieveRoute where
  | owner
  | goal
  deriving DecidableEq

/-- A Goal read offers its reader the achievement of the exact version it shows when that version is closable and the route the write would take admits the reader: on the owner route the owner gate and, for a role held through stored Group membership, that membership met with the sealed role still administering the owner, as the write reads it again where it commits (`Proxiima.OwnerAuthority.recheckedAtCommit`); on the Goal route an admitted principal holding a current Goal grant that works the Goal. Nothing is read per Goal and no new right is made: `false` names no reason, no hidden child and no count, and `true` authorizes nothing, since the write checks every condition again where it commits. -/
def completionOffered : (closable : Bool) → AchieveRoute → (admitted grantWorks : Bool) → Bool
  | true, .owner, true, true | true, .owner, true, false | true, .goal, true, true => true
  | true, .owner, false, true | true, .owner, false, false => false
  | true, .goal, true, false | true, .goal, false, true | true, .goal, false, false => false
  | false, .owner, true, true | false, .owner, true, false => false
  | false, .owner, false, true | false, .owner, false, false => false
  | false, .goal, true, true | false, .goal, true, false => false
  | false, .goal, false, true | false, .goal, false, false => false

/-- Completion is offered only for a closable version. -/
theorem offered_only_when_closable (c : Bool) (r : AchieveRoute) (a g : Bool) :
    completionOffered c r a g = true → c = true := by
  cases c <;> cases r <;> cases a <;> cases g <;> decide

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

/-- What an edit calls its Goal. -/
inductive EditName where
  | version
  | series
  deriving DecidableEq

/-- The version an edit is made from. -/
inductive EditedVersion where
  | named
  | ofStoredRequest
  | head
  deriving DecidableEq

/-- An edit that names a version is made from that one, and a request not stored before is refused unless that is the head. One that names the series is made from the head as it stands; where its key is stored for an edit of that series (`keyStored`), it is made from the version that request was, so that a repeated request meets its own answer and not a changed one. -/
def editedVersion : EditName → (keyStored : Bool) → EditedVersion
  | .version, true | .version, false => .named
  | .series, true => .ofStoredRequest
  | .series, false => .head

/-- The steps of Goal revision persistence, from owner fencing to target revalidation. The owner fence comes before a set, modify or decomposition admits the series it names as prerequisites, so a whole-owner erase either commits before the admission reads the heads or waits for the write's commit and erases what it wrote. -/
inductive AdmissionStep where
  | fenceOwners
  | admitRelations
  | reserveFactIdentity
  | lockLifecycleUnion
  | lockGoalHeads
  | revalidateTargets
  deriving DecidableEq

/-- Goal revision persistence steps, in order. -/
def admissionOrder : List AdmissionStep :=
  [.fenceOwners, .admitRelations, .reserveFactIdentity, .lockLifecycleUnion, .lockGoalHeads,
   .revalidateTargets]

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

/-- The number of hops from a Goal when the reader omits depth. Explicit depths keep the walk bounds. -/
def defaultSurroundingsDepth : Nat := 1

/-- The three requests a Goal list accepts for its head rows. -/
inductive ListText where
  | omitted
  | withoutText
  | withText
  deriving DecidableEq

/-- Of the same readable heads, only an explicit request for text gives the complete rows. -/
def fullListRows : ListText → Bool
  | .omitted | .withoutText => false
  | .withText => true

/-- By default the list leaves out detail and surroundings reach direct neighbours only. A deeper walk remains available. -/
theorem short_reads_by_default :
    fullListRows .omitted = false ∧ defaultSurroundingsDepth = 1 ∧
      defaultSurroundingsDepth < Proxiima.Edges.maxWalkDepth := by
  decide

/-- Goal queries select every state when the filter is omitted, otherwise the union of the supplied labels. -/
def stateFilter : (filterOmitted : Bool) → (inCanonicalSet : Bool) → Bool
  | true, false | true, true | false, true => true
  | false, false => false

/-- What brings a Goal that is no subject of its own into a recall. -/
inductive GoalCue where
  /-- The question finds it as it finds a memory. -/
  | question
  /-- It has no motivation. -/
  | unassigned
  /-- A recalled Perspective head motivates it. -/
  | assigned
  /-- Another Perspective motivates it. -/
  | none
  deriving DecidableEq

/-- Besides its subjects, a recall includes a Goal the question finds in any state, and the others only while they are Active or InProgress. -/
def recallGoal : GoalCue → (live : Bool) → Bool
  | .question, true | .question, false | .unassigned, true | .assigned, true => true
  | .unassigned, false | .assigned, false | .none, true | .none, false => false

/-- Why a Goal series' current head moved, as the host's goal-head port receives it: an ordinary write names its event; an import, a schema evolution and an erasure are told apart from every write. -/
inductive HeadCause where
  | write (e : Event)
  | import
  | evolution
  | erasure
  deriving DecidableEq

/-- Whether a head move of a cause may name a prior head and a current head. A set or a decomposition starts a series and an import brings one in, so neither has a prior; every other write moves a head that stays; an erasure removes whole series only, so it never leaves a head; an evolution replaces a head, starts a target series or retires a source one. No move names neither. -/
def headMoveShape : HeadCause → (prior current : Bool) → Bool
  | .write .set, false, true => true
  | .write .set, false, false | .write .set, true, false | .write .set, true, true => false
  | .write .decompose, false, true => true
  | .write .decompose, false, false | .write .decompose, true, false | .write .decompose, true, true => false
  | .write .modify, true, true => true
  | .write .modify, false, false | .write .modify, false, true | .write .modify, true, false => false
  | .write .start, true, true => true
  | .write .start, false, false | .write .start, false, true | .write .start, true, false => false
  | .write .release, true, true => true
  | .write .release, false, false | .write .release, false, true | .write .release, true, false => false
  | .write (.pause .keep), true, true => true
  | .write (.pause .keep), false, false | .write (.pause .keep), false, true | .write (.pause .keep), true, false => false
  | .write (.pause .discard), true, true => true
  | .write (.pause .discard), false, false | .write (.pause .discard), false, true | .write (.pause .discard), true, false => false
  | .write .resume, true, true => true
  | .write .resume, false, false | .write .resume, false, true | .write .resume, true, false => false
  | .write .achieve, true, true => true
  | .write .achieve, false, false | .write .achieve, false, true | .write .achieve, true, false => false
  | .write .abandon, true, true => true
  | .write .abandon, false, false | .write .abandon, false, true | .write .abandon, true, false => false
  | .import, false, true => true
  | .import, false, false | .import, true, false | .import, true, true => false
  | .evolution, false, true | .evolution, true, false | .evolution, true, true => true
  | .evolution, false, false => false
  | .erasure, true, false => true
  | .erasure, true, true | .erasure, false, false | .erasure, false, true => false

/-- No admitted move names neither a prior nor a current head. -/
theorem every_head_move_names_a_head (c : HeadCause) : headMoveShape c false false = false := by
  cases c with
  | write e => cases e with
    | pause pending => cases pending <;> rfl
    | _ => rfl
  | _ => rfl

/-- How a head-moving step ends before its transaction commits. -/
inductive HeadStep where
  /-- Admitted, with the head row written and every guard passed. -/
  | moved
  /-- An idempotent replay answers the original write and moves nothing. -/
  | replay
  /-- A guard refused the step, which rolls back. -/
  | refused
  deriving DecidableEq

/-- The goal-head port runs once for a step that moved a head, on that step's own transaction after its guards and before its commit, so a refusal, inserts the engine cannot run or a later failure roll back the move and the host's rows together (`Proxiima.Goals.headPortEnd`); a replay or a guard's refusal never asks it, while a port's refusal ends a step that had moved, and no outbox, delivery or clock stands between the move and the host. Moves of one series commit in a chain, each naming as prior the head the one before it left, so a host orders each against its own log by comparing its prior with the head it keeps (`Causa.HeadMoves.chained_append`, `Causa.HeadMoves.swapped_moves_do_not_chain`). -/
def headPortCalled : HeadStep → Bool
  | .moved => true
  | .replay | .refused => false

/-- The course of a step that moved a head once its goal-head port was asked. The port is handed the step's moves alone, a value only storage builds, and holds no transaction; it answers with rows for the engine to insert or with a refusal. -/
inductive HeadPortAnswer where
  /-- The port accepted, the engine ran every insert it asked for, and the rest of the step and its commit succeeded. -/
  | recorded
  /-- The port accepted and the engine ran every insert, then a later check of the step or its commit failed. -/
  | rolledBack
  /-- The port accepted and the engine could not run the inserts: a table the participant does not declare, or a statement the store refused or failed. -/
  | unrecorded
  /-- The port refused the step from its moves; it asks for no row. -/
  | refused
  deriving DecidableEq

/-- How a step that asked its goal-head port ends. -/
inductive HeadStepEnd where
  /-- The head move and the host's rows commit together. -/
  | committed
  /-- Nothing commits and the step's caller is refused by name. -/
  | refused
  /-- Nothing commits and the step's caller meets the failure, never the host's refusal: inserts the engine could not run as an unavailable store naming their SQLSTATE alone, which no step retries; a later check or the commit with its own error. -/
  | failed
  deriving DecidableEq

/-- A step commits only when the port accepted, the engine ran every insert and nothing after it failed; a refusal ends it refused; inserts the engine could not run, or a later failure, fail it. A lost reply to the commit leaves the outcome unknown to the caller and is outside this decision. -/
def headPortEnd : HeadPortAnswer → HeadStepEnd
  | .recorded => .committed
  | .rolledBack | .unrecorded => .failed
  | .refused => .refused

/-- Whether a step's end commits its head move. -/
def HeadStepEnd.commits : HeadStepEnd → Bool
  | .committed => true
  | .refused | .failed => false

/-- The transaction a write of a head-moving step runs on. -/
inductive HeadTransaction where
  /-- The transaction that moves the head. -/
  | step
  /-- Any other transaction, connection or store. -/
  | elsewhere
  deriving DecidableEq

/-- The engine runs an accepted answer's inserts itself, on the transaction that moves the head; a refusal runs none. -/
def headRecordingRuns : HeadPortAnswer → Option HeadTransaction
  | .recorded | .rolledBack | .unrecorded => some .step
  | .refused => none

/-- Whether a write is durable once the step ends: on the step's transaction it shares the step's fate, elsewhere it outlives a rollback. -/
def survivesStep : HeadTransaction → (stepCommits : Bool) → Bool
  | .step, true => true
  | .step, false => false
  | .elsewhere, true | .elsewhere, false => true

/-- The recording never leaves the step's transaction. -/
theorem head_recording_stays_on_the_step (a : HeadPortAnswer) :
    headRecordingRuns a ≠ some .elsewhere := by
  cases a <;> simp [headRecordingRuns]

/-- Every accepted answer's inserts run; only a refusal runs none. -/
theorem only_a_head_refusal_records_nothing (a : HeadPortAnswer) :
    headRecordingRuns a = none ↔ a = .refused := by
  cases a <;> simp [headRecordingRuns]

/-- What the host's inserts wrote is durable exactly when the head move is, so nothing of them survives a refused or failed step. -/
theorem head_recording_shares_the_moves_fate (a : HeadPortAnswer) (t : HeadTransaction)
    (h : headRecordingRuns a = some t) :
    survivesStep t (headPortEnd a).commits = (headPortEnd a).commits := by
  cases a <;> simp [headRecordingRuns] at h <;> subst h <;> rfl

/-- A write elsewhere would outlive a step that rolled back after recording, which is what the theorems above exclude. -/
theorem a_write_elsewhere_outlives_a_rolled_back_step :
    survivesStep .elsewhere (headPortEnd .rolledBack).commits = true := rfl

/-- A step commits exactly when the port accepted, every insert ran and nothing after it failed. -/
theorem a_head_step_commits_only_recorded (a : HeadPortAnswer) :
    (headPortEnd a).commits = true ↔ a = .recorded := by
  cases a <;> simp [headPortEnd, HeadStepEnd.commits]

/-- The caller is refused by name exactly when the port refused: a store failure never reads as the host's refusal, and the host's refusal never as a store failure. -/
theorem only_a_head_refusal_ends_refused (a : HeadPortAnswer) :
    headPortEnd a = .refused ↔ a = .refused := by
  cases a <;> simp [headPortEnd]

/-- What storage answers the caller of a step whose port refused. -/
inductive HeadRefusalAnswer where
  /-- The storage rule `goal_head_refused` with the host's sentence, which the protocol answers as `invalid_argument`. -/
  | rule
  /-- The import's own named refusal, carrying the host's sentence. -/
  | importRefusal
  /-- An internal storage fault, which no step answers a refusal with. -/
  | internal
  deriving DecidableEq

/-- A port's refusal reaches the caller of every head-moving step by name: an import names it among its own refusals, and a Goal write, a schema evolution and an erasure answer the storage rule. -/
def headRefusalAnswer : HeadCause → HeadRefusalAnswer
  | .write .set | .write .decompose | .write .modify | .write .start | .write .release => .rule
  | .write (.pause .keep) | .write (.pause .discard) | .write .resume | .write .achieve | .write .abandon => .rule
  | .evolution | .erasure => .rule
  | .import => .importRefusal

/-- No step answers a port's refusal as an internal fault. -/
theorem no_head_refusal_is_internal (c : HeadCause) : headRefusalAnswer c ≠ .internal := by
  cases c with
  | write e => cases e with
    | pause pending => cases pending <;> simp [headRefusalAnswer]
    | _ => simp [headRefusalAnswer]
  | _ => simp [headRefusalAnswer]

/-- An import, and only an import, answers in the import's own refusals. -/
theorem only_an_import_names_the_refusal_its_own (c : HeadCause) :
    headRefusalAnswer c = .importRefusal ↔ c = .import := by
  cases c with
  | write e => cases e with
    | pause pending => cases pending <;> simp [headRefusalAnswer]
    | _ => simp [headRefusalAnswer]
  | _ => simp [headRefusalAnswer]

end Proxiima.Goals
