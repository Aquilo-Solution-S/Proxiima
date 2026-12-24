/-! # Memory -/

namespace Proxiima.Memory

/-- The three layers of the Memory spine. -/
inductive Kind where
  /-- An admitted observation. -/
  | Fact
  /-- A typed pattern derived from admitted inputs. -/
  | Abstraction
  /-- A derived stance or an interpretation. -/
  | Perspective
  deriving DecidableEq

/-- The layers of Memory and the separate Goal spine. -/
inductive EntityKind where
  | Fact
  | Abstraction
  | Perspective
  | Goal
  deriving DecidableEq

/-- The Memory layer of an entity, with Goals on their own spine. -/
def memoryKind : EntityKind → Option Kind
  | .Fact => some .Fact
  | .Abstraction => some .Abstraction
  | .Perspective => some .Perspective
  | .Goal => none

/-- The lifecycle surfaces that can change a stored admission or its equivalent storage pointers. -/
inductive VersionChange where
  | observationOrRevision
  | forgetOrRestore
  | ownerTransfer
  | capturedSchemaEvolution
  deriving DecidableEq

/-- How each operation acts on the stored admission. -/
inductive VersionAction where
  | appendVersion
  | updateLifecycle
  | updateOwnerAndEquivalentPointers
  | applyCapturedMapping
  deriving DecidableEq

/-- Observations and revisions append, and in-place changes are limited to the lifecycle, transfer and captured-evolution paths. -/
def versionAction : VersionChange → VersionAction
  | .observationOrRevision => .appendVersion
  | .forgetOrRestore => .updateLifecycle
  | .ownerTransfer => .updateOwnerAndEquivalentPointers
  | .capturedSchemaEvolution => .applyCapturedMapping

/-- What a revision that names a version of its series does. -/
inductive RevisionAction where
  | replayStoredVersion
  /-- Write nothing and name the version that is the head. -/
  | refuseMovedHead
  | appendVersion
  deriving DecidableEq

/-- A committed request key replays its answer, whatever the head is now. Otherwise a revision that requires the head is refused when the version it names is not the head, and every other revision appends. The head is compared under its lock. -/
def revisionAction : (keyCommitted : Bool) → (requiresHead : Bool) → (namedIsHead : Bool) →
    RevisionAction
  | true, false, false | true, false, true | true, true, false | true, true, true =>
    .replayStoredVersion
  | false, true, false => .refuseMovedHead
  | false, false, false | false, false, true | false, true, true => .appendVersion

/-- A lost reply is safe to repeat: the key answers however far the head has moved. -/
theorem a_committed_key_replays (requiresHead namedIsHead : Bool) :
    revisionAction true requiresHead namedIsHead = .replayStoredVersion := by
  cases requiresHead <;> cases namedIsHead <;> rfl

/-- A revision is refused only when it requires the head and names another version. -/
theorem only_a_required_head_refuses (keyCommitted requiresHead namedIsHead : Bool) :
    revisionAction keyCommitted requiresHead namedIsHead = .refuseMovedHead →
      requiresHead = true ∧ namedIsHead = false := by
  cases keyCommitted <;> cases requiresHead <;> cases namedIsHead <;> decide

/-- The action for a deterministic derived-series head probe. -/
inductive DerivedHeadAction where
  | replayStoredVersion
  | refuseReferenceDrift
  | appendVersion
  | probeForgotten
  deriving DecidableEq

/-- Equal origins and references replay the stored version when guidance agrees, while changed origins permit a new revision after the forgotten-version probe. -/
def derivedHeadAction : (originsMatch : Bool) → (referencesMatch : Bool) →
    (guidanceMatches : Bool) → DerivedHeadAction
  | false, false, false | false, false, true | false, true, false | false, true, true =>
    .probeForgotten
  | true, false, false | true, false, true => .refuseReferenceDrift
  | true, true, false => .appendVersion
  | true, true, true => .replayStoredVersion

/-- Where an admission's occurrence time comes from when it has one. -/
inductive OccurrenceSource where
  | supplied
  | admissionTime
  deriving DecidableEq

/-- Facts use the supplied occurrence or the write time encoded by their admission ID, and derived Memory has no occurrence time. -/
def occurrenceSource : Kind → (supplied : Bool) → Option OccurrenceSource
  | .Fact, true => some .supplied
  | .Fact, false => some .admissionTime
  | .Abstraction, true | .Abstraction, false | .Perspective, true | .Perspective, false => none

/-- When a stored Fact was said: the supplied time, and unknown where the store filled in the time of storing. -/
def saidAt : OccurrenceSource → Option OccurrenceSource
  | .supplied => some .supplied
  | .admissionTime => none

/-- A reader is never told the time of storing as the time something was said. -/
theorem storing_time_is_never_a_said_time (source : OccurrenceSource) :
    saidAt source ≠ some .admissionTime := by
  cases source <;> decide

/-- The tool a conversation turn was typed in. -/
inductive ConversationTool where
  | claudeCode | codex | grok | t3Code | unknown
  deriving DecidableEq

/-- What stands before the first slash of a conversation ID. -/
inductive ConversationPrefix where
  | claudeCode | codex | grok | t3Code
  /-- A name that `conversationTools` does not list. -/
  | unlisted
  /-- The ID has no slash. -/
  | absent
  deriving DecidableEq

/-- The prefixes that name a tool, spelled as the senders of its conversations write them. -/
def conversationTools : List String := ["claude-code", "codex", "grok", "t3-code"]

/-- The tool a conversation ID names by its prefix. -/
def conversationTool : ConversationPrefix → ConversationTool
  | .claudeCode => .claudeCode
  | .codex => .codex
  | .grok => .grok
  | .t3Code => .t3Code
  | .unlisted | .absent => .unknown

/-- An ID without a prefix names no tool. -/
theorem no_prefix_is_unknown : conversationTool .absent = .unknown := rfl

/-- A prefix that is not listed names no tool, so a host's own IDs are never read as one of the listed tools. -/
theorem unlisted_prefix_is_unknown : conversationTool .unlisted = .unknown := rfl

/-- The greatest allowed future occurrence offset, in minutes relative to the admission clock. -/
def futureOccurrenceMinutes : Nat := 5

/-- The UTC occurrence precision in nanoseconds per stored tick. -/
def occurrenceQuantumNanoseconds : Nat := 1000

/-- Version states in the caller's readable view of a series. -/
inductive StatefulVersion where
  | latestReadable
  | latestReadableTombstone
  | forgotten
  | olderReadable
  deriving DecidableEq

/-- Stateful reads select the latest readable version, including a tombstone. -/
def statefulHeadVisible : StatefulVersion → Bool
  | .latestReadable | .latestReadableTombstone => true
  | .forgotten | .olderReadable => false

/-- The largest trimmed title in characters for remembered notes and core derivations. -/
def titleMax : Nat := 240

/-- The largest trimmed body in characters for remembered notes, core derivations and recorded utterances. -/
def bodyMax : Nat := 20000

/-- The largest trimmed interpretation claim in characters. -/
def claimMax : Nat := 1000

/-- The largest raw interpretation subject list. -/
def subjectMax : Nat := 64

/-- The highest admitted confidence on the inclusive interpretation scale. -/
def confidenceMax : Nat := 100

/-- The interpretation confidence used when the tool receives no score. -/
def confidenceDefault : Nat := 80

/-- The ordered components of the deterministic interpretation handle. -/
inductive InterpretationKeyField where
  | destinationNamespace
  | operatorLabel
  | claim
  | confidence
  | localSubjectVersions
  | sortedRemoteSubjectHandles
  deriving DecidableEq

/-- The ordered components of the deterministic interpretation handle. -/
def interpretationKey : List InterpretationKeyField :=
  [.destinationNamespace, .operatorLabel, .claim, .confidence, .localSubjectVersions,
   .sortedRemoteSubjectHandles]

/-- Stages that derive a Memory or a Goal from admitted inputs. -/
inductive OperatorPhase where
  | ToA
  | AtoP
  | AtoGoal
  deriving DecidableEq

/-- The admissible input layers for an operator invocation. -/
def operatorAdmitsInput : OperatorPhase → EntityKind → Bool
  | .ToA, .Fact | .ToA, .Abstraction | .AtoP, .Abstraction | .AtoGoal, .Abstraction => true
  | .ToA, .Perspective | .ToA, .Goal
  | .AtoP, .Fact | .AtoP, .Perspective | .AtoP, .Goal
  | .AtoGoal, .Fact | .AtoGoal, .Perspective | .AtoGoal, .Goal => false

/-- The layer or spine of each operator phase's output. -/
def operatorOutput : OperatorPhase → EntityKind
  | .ToA => .Abstraction
  | .AtoP => .Perspective
  | .AtoGoal => .Goal

end Proxiima.Memory
