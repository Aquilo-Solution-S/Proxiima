import Proxiima.Memory

/-! # Edges -/

namespace Proxiima.Edges

open Proxiima.Memory (EntityKind)

/-- The kinds of pins, in projection order. -/
inductive PinKind where
  | origin
  | reference
  | read
  deriving DecidableEq

/-- The wire and cross-store storage label of a pin kind. -/
def pinLabel : PinKind → String
  | .origin => "origin"
  | .reference => "reference"
  | .read => "read"

/-- The relationship fields of a Memory admission. -/
inductive PinField where
  | origins
  | refs
  | goalRefs
  | guidedBy
  | reads
  | forkedFrom
  deriving DecidableEq

/-- How a pin field stores its targets. -/
inductive PinShape where
  | array
  | scalar
  deriving DecidableEq

/-- The role, storage shape and target layers of a pin field. -/
structure PinFieldSpec where
  column : String
  kind : PinKind
  shape : PinShape
  fact : List EntityKind
  abstraction : List EntityKind
  perspective : List EntityKind

/-- Each pin field's role, storage shape and admitted target kinds. -/
def pinField : PinField → PinFieldSpec
  | .origins => ⟨"origins", .origin, .array, [], [.Fact, .Abstraction], [.Abstraction]⟩
  | .refs => ⟨"refs", .reference, .array, [.Fact, .Abstraction, .Perspective],
      [.Fact, .Abstraction, .Perspective], [.Fact, .Abstraction, .Perspective]⟩
  | .goalRefs => ⟨"goal_refs", .reference, .array, [.Goal], [.Goal], [.Goal]⟩
  | .guidedBy => ⟨"guided_by", .reference, .array, [], [], [.Goal]⟩
  | .reads => ⟨"reads", .read, .array, [.Fact, .Abstraction, .Perspective],
      [.Fact, .Abstraction, .Perspective], [.Fact, .Abstraction, .Perspective]⟩
  | .forkedFrom => ⟨"forked_from", .reference, .scalar, [.Fact, .Abstraction, .Perspective],
      [.Fact, .Abstraction, .Perspective], [.Fact, .Abstraction, .Perspective]⟩

/-- Local storage fields that can ground a derived Memory, per `Causa.GroundsInFact`. -/
def groundingFields : List PinField := [.origins, .refs]

/-- The order of pin kinds in a projection. -/
def pinOrder : List PinKind := [.origin, .reference, .read]

/-- The precedence of exact target states when a pin's source is readable. -/
inductive TargetProjection where
  | visible
  | forgotten
  | erased
  | redacted
  deriving DecidableEq

/-- Live wins over readable forgotten or erased witnesses, and other targets are redacted. -/
def projectTarget : (live forgotten erased : Bool) → TargetProjection
  | true, true, true | true, true, false | true, false, true | true, false, false => .visible
  | false, true, true | false, true, false => .forgotten
  | false, false, true => .erased
  | false, false, false => .redacted

/-- A page cursor names a target only where its reader reads it, or would were it not forgotten, or where the request named it: an erased or redacted target ends no page that leaves edges for the next. -/
def TargetProjection.named : TargetProjection → Bool
  | .visible | .forgotten => true
  | .erased | .redacted => false

/-- How a direct ground's target projection is reported in retracted-grounds views. -/
inductive RetractedGround where
  /-- Not retracted, or unreadable to the caller. -/
  | none
  /-- Readable forgotten ground, named by its exact version UUID. -/
  | forgottenId
  /-- Witnessed hard-erased ground, counted without naming a UUID. -/
  | erasedCount
  deriving DecidableEq

/-- Classify a direct ground target projection for retracted-grounds reporting: forgotten grounds are named, erased grounds are counted without identities, and live or redacted grounds are omitted. -/
def retractedGround : TargetProjection → RetractedGround
  | .visible | .redacted => .none
  | .forgotten => .forgottenId
  | .erased => .erasedCount

/-- Live and redacted grounds carry no retraction report. -/
theorem retractedGround_omits_live_and_redacted :
    retractedGround .visible = .none ∧ retractedGround .redacted = .none := by
  decide

/-- Only derived Memory layers (Abstractions and Perspectives) carry direct grounding debt; Facts and Goals do not. -/
def derivedMemoryKind : EntityKind → Bool
  | .Abstraction | .Perspective => true
  | .Fact | .Goal => false

/-- The origin or subject declaration a schema contributes to ancestor traversal. -/
inductive Provenance where
  | undeclared
  | originEdges
  | payloadOnly
  | none
  deriving DecidableEq

/-- Which pin kinds a graph read includes. -/
inductive EdgeScope where
  /-- Authored provenance and references (`origin`, `reference`), excluding session `read` pins. -/
  | structural
  /-- Structural pins plus session `read` pins (`origin`, `reference`, `read`). -/
  | all
  deriving DecidableEq

/-- Whether and which one-hop pins a memory read or search returns. -/
inductive NeighborEdges where
  /-- Return no neighbor edges. -/
  | none
  /-- Return authored `origin` and `reference` pins, excluding `read` pins. -/
  | structural
  /-- Return structural pins first, filling any remaining cap with `read` pins. -/
  | all
  deriving DecidableEq

/-- The edge scope a neighbor-edges setting requests, or none when disabled. -/
def neighborEdgeScope : NeighborEdges → Option EdgeScope
  | .none => .none
  | .structural => .some .structural
  | .all => .some .all

/-- Whether an edge scope includes a pin kind. -/
def edgeScopeIncludes : EdgeScope → PinKind → Bool
  | .structural, .origin => true
  | .structural, .reference => true
  | .structural, .read => false
  | .all, .origin => true
  | .all, .reference => true
  | .all, .read => true

/-- A structural graph read excludes session read pins. -/
theorem structural_excludes_read : edgeScopeIncludes .structural .read = false := by
  decide

/-- Local ancestor pin kinds by edge scope and schema provenance. -/
def localAncestorKinds : EdgeScope → Provenance → List PinKind
  | .structural, .undeclared | .structural, .originEdges => [.origin]
  | .structural, .payloadOnly => [.reference]
  | .structural, .none => []
  | .all, .undeclared | .all, .originEdges => [.origin, .read]
  | .all, .payloadOnly => [.reference, .read]
  | .all, .none => [.read]

/-- Structural ancestor traversal follows only authored origin or reference pins. -/
theorem structural_ancestors_exclude_read (p : Provenance) :
    localAncestorKinds .structural p = [.origin] ∨
    localAncestorKinds .structural p = [.reference] ∨
    localAncestorKinds .structural p = [] := by
  cases p <;> decide

/-- Local descendant pin kinds by edge scope. -/
def localDescendantKinds : EdgeScope → List PinKind
  | .structural => [.origin]
  | .all => [.origin, .read]

/-- Structural descendant traversal follows only authored origin pins. -/
theorem structural_descendants_exclude_read :
    localDescendantKinds .structural = [.origin] := rfl

/-- Read pins yield to an origin, reference or fork anchor to the same target. -/
def keepReadPin : (origin reference forkAnchor : Bool) → Bool
  | false, false, false => true
  | true, true, true | true, true, false | true, false, true | true, false, false
  | false, true, true | false, true, false | false, false, true => false

/-- The components of a pin-page continuation key. -/
inductive PageKey where
  | sourceTime
  | sourceId
  | targetId
  | kind
  deriving DecidableEq

/-- The pin page key in comparison order. -/
def pageKey : List PageKey := [.sourceTime, .sourceId, .targetId, .kind]

/-- How a pin is presented at admission. -/
inductive Admission where
  | fresh
  | forkRevision
  | schemaEvolution
  /-- A fork copies the pins its source row holds. -/
  | forkCopy
  deriving DecidableEq

/-- What witnesses an exact pin during admission. -/
inductive AdmissionWitness where
  | liveReadableTarget
  | capturedSourcePin
  deriving DecidableEq

/-- Fresh pins require a live readable target, while a retained pin requires an exact captured source pin. -/
def pinAdmissionWitness : Admission → AdmissionWitness
  | .fresh => .liveReadableTarget
  | .forkRevision | .schemaEvolution | .forkCopy => .capturedSourcePin

/-- The pin kinds compared for external-edge replay. -/
def externalReplayKinds : List PinKind := [.origin, .reference]

/-- The host's binding for a write's read set, applied in the write transaction. -/
inductive ReadSetPolicy where
  /-- Refuse the write if any local pin is no longer live and readable in its named space. -/
  | strict
  /-- Omit each local pin that is no longer live and readable in its named space. -/
  | replay
  deriving DecidableEq

/-- The outcome of checking a local read pin inside a write. -/
inductive LocalReadAdmission where
  | keep
  | omit
  | refuse
  deriving DecidableEq

/-- A write keeps live readable local pins. Replay alone can omit an unavailable local pin. -/
def admitLocalRead : ReadSetPolicy → (liveReadableInSpace : Bool) → LocalReadAdmission
  | .strict, true | .replay, true => .keep
  | .strict, false => .refuse
  | .replay, false => .omit

/-- What the write's own transaction finds behind a handle a fresh pin names. -/
inductive SourceState where
  /-- A live memory its writer reads. -/
  | liveReadable
  /-- A memory its writer would read were it not forgotten. -/
  | forgotten
  /-- A memory that was erased; only its witness remains. -/
  | erased
  /-- A live memory outside what its writer reads. -/
  | unreadable
  /-- No memory, in this store or the store the handle's number names. -/
  | unknown
  deriving DecidableEq

/-- Whether the state is the witness a fresh pin needs (`pinAdmissionWitness .fresh`). -/
def SourceState.liveReadableTarget : SourceState → Bool
  | .liveReadable => true
  | .forgotten | .erased | .unreadable | .unknown => false

/-- Who names a source to a write. -/
inductive SourceBinding where
  /-- The caller, in a tool argument. -/
  | declared
  /-- The host, in its read set. -/
  | certified (policy : ReadSetPolicy)
  deriving DecidableEq

/-- The `.fresh` case of `pinAdmissionWitness`, per binding: a declared source without the witness refuses the write, and a certified read is admitted as `admitLocalRead` admits it. -/
def admitSource : SourceBinding → SourceState → LocalReadAdmission
  | .declared, .liveReadable => .keep
  | .declared, .forgotten | .declared, .erased | .declared, .unreadable
  | .declared, .unknown => .refuse
  | .certified .strict, .liveReadable | .certified .replay, .liveReadable => .keep
  | .certified .strict, .forgotten | .certified .strict, .erased
  | .certified .strict, .unreadable | .certified .strict, .unknown => .refuse
  | .certified .replay, .forgotten | .certified .replay, .erased
  | .certified .replay, .unreadable | .certified .replay, .unknown => .omit

/-- A named source is kept exactly when the fresh pin's witness holds, and a certified read follows `admitLocalRead`: `admitSource` is no second rule. -/
theorem a_named_source_is_kept_on_the_fresh_witness (binding : SourceBinding)
    (state : SourceState) (policy : ReadSetPolicy) :
    pinAdmissionWitness .fresh = .liveReadableTarget
      ∧ (admitSource binding state = .keep ↔ state.liveReadableTarget = true)
      ∧ admitSource (.certified policy) state = admitLocalRead policy state.liveReadableTarget := by
  cases binding with
  | declared => cases state <;> cases policy <;> decide
  | certified bound => cases bound <;> cases state <;> cases policy <;> decide

/-- A declared source its writer cannot read is refused, not kept as an opaque pointer. -/
theorem declared_unreadable_source_is_refused :
    admitSource .declared .unreadable = .refuse := by
  decide

/-- Only a replayed read set leaves a source out; every other unavailable source refuses the write. -/
theorem only_a_replayed_read_is_omitted (binding : SourceBinding) (state : SourceState) :
    admitSource binding state = .omit → binding = .certified .replay := by
  cases binding with
  | declared => cases state <;> decide
  | certified policy => cases policy <;> cases state <;> decide

/-- A refused source does not tell a memory that does not exist from one its writer may not read, one that was erased or one that was forgotten: all four get one admission. That they get one answer, naming the handle, is checked by the source-refusal matrix against the tools. -/
theorem refusal_discloses_no_existence :
    admitSource .declared .unknown = admitSource .declared .unreadable
      ∧ admitSource .declared .unknown = admitSource .declared .erased
      ∧ admitSource .declared .unknown = admitSource .declared .forgotten := by
  decide

/-- The largest host read set, counted in distinct exact versions. -/
def maxReadPins : Nat := 1024

/-- The maximum number of raw sources in one derive declaration. -/
def maxDeriveSources : Nat := 256

/-- The maximum number of seeds in a Think request. -/
def maxThinkSeeds : Nat := 8

/-- The default number of hops in a walk. -/
def defaultWalkDepth : Nat := 3

/-- The maximum number of hops in a walk. -/
def maxWalkDepth : Nat := 8

/-- The maximum number of distinct remote leaves read per lineage page. -/
def maxRemoteLeaves : Nat := 64

/-- The character ceiling for a remote walk sketch. -/
def maxRemoteSketchChars : Nat := 200

/-- The maximum number of hydrated pins per neighbor read. -/
def maxNeighborPins : Nat := 200

/-- The minimum number of candidate source rows in an inbound page read. -/
def inboundSourceFloor : Nat := 256

/-- The source limit for an inbound probe requesting just one edge. -/
def singlePinProbeRows : Nat := 2

/-- The edge ceiling of a query snapshot, independent of its node window. -/
def maxSnapshotEdges : Nat := 50000

/-- Pin target requests attempted before coarse locking is considered. -/
def finePinLockBudget : Nat := 256

end Proxiima.Edges
