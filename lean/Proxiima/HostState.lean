/-! # Host state -/

namespace Proxiima.HostState

/-- Participant registration accumulated across runtime configuration layers. -/
inductive Registration where
  | absent
  | single
  | duplicate
  deriving DecidableEq

/-- A participant is optional, and a second registration anywhere is a duplicate. -/
def mergeRegistration : Registration → Registration → Registration
  | .absent, .absent => .absent
  | .single, .absent | .absent, .single => .single
  | .single, .single
  | .duplicate, .absent | .duplicate, .single | .duplicate, .duplicate
  | .absent, .duplicate | .single, .duplicate => .duplicate

/-- The unit's authority at the ordinary host-state entry point. -/
inductive UnitKind where
  | ordinary
  | maintenance
  | goalWork
  | system
  deriving DecidableEq

/-- The gate used by the ordinary host-state entry point. -/
inductive Admission where
  | factWrite
  | fixedOwner
  | erasedOwner
  | refuse
  deriving DecidableEq

/-- Ordinary commands require Fact-write authority, maintenance commands require the fixed owner, and goal work uses its own verbs. A system unit admits commands only after its series erase kept its transaction, and only of the owner it erased, so a host deletes its own rows about the erased series in the erase's transaction. -/
def commandAdmission : UnitKind → Admission
  | .ordinary => .factWrite
  | .maintenance => .fixedOwner
  | .system => .erasedOwner
  | .goalWork => .refuse

/-- Results of dispatch after the write session has opened. -/
inductive DispatchResult where
  | permitted
  | alreadyApplied
  | refused
  | storageFault
  | invalidReply
  | cancelled
  deriving DecidableEq

/-- Business outcomes leave the shared unit usable; storage faults, a malformed reply or cancellation poison it. -/
def dispatchLeavesUnitUsable : DispatchResult → Bool
  | .permitted | .alreadyApplied | .refused => true
  | .storageFault | .invalidReply | .cancelled => false

/-- Where a unit meets the database. -/
inductive UnitSessionStep where
  | begin
  | write
  | readOrLock
  | hostStateCallback
  | commit
  deriving DecidableEq

/-- A unit commits once and cannot replay its writes, so a transient conflict the database detects on its session, a deadlock (`40P01`), a serialization failure (`40001`) or a lock wait past its bound (`55P03`), answers `capacity_exhausted` at every one of these steps, a series erase's write included; the unit itself is not run again, and a fresh unit runs the work again only if the caller retries. Any other storage failure keeps the step's own answer. A unit that two lock orders cross, such as a first registration after an authority read (`Proxiima.SchemaEvolution.eraseFenceOrder`) or an origin check after the unit's own fence (`Proxiima.Publication.originCheckOrder`), costs its caller one such retry. -/
def unitRetriedWhole : List UnitSessionStep := [.begin, .write, .readOrLock, .hostStateCallback, .commit]

end Proxiima.HostState
