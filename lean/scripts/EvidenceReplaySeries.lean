import Causa

/-!
Goal series generated from the ledger, for the replay test of
`proxiima_core.goal_evidence_in_force`
(`crates/storage-pg/tests/integration/goal_evidence.rs`).

Every series is a set or decompose followed by three later changes the
lifecycle admits (`Proxiima.Goals.lifecycle`), or fewer when one closes it;
a read of each version covers every shorter series. Each version carries the row
its change stores (`Causa.storedRow`) and the evidence a read of it shows
(`Causa.replayEvidence` over the changes as stated by `Causa.versionOf`),
with the version that declared each handle. Handles are 1, 2 and 3.

Regenerate from `lean/`:

    lake env lean --run scripts/EvidenceReplaySeries.lean \
      > ../crates/storage-pg/tests/golden/evidence_replay_series.json
-/

open Proxiima.Goals

namespace EvidenceReplaySeries

/-- One change of a series: its event and the list its request carries, `none` when it carries none. -/
structure Change where
  event : Event
  declared : Option (List Nat)

def firsts : List Change :=
  [Event.set, Event.decompose].flatMap fun e => [[], [1], [1, 2]].map fun d => ⟨e, some d⟩

def later : List Change :=
  [⟨.modify, none⟩, ⟨.modify, some []⟩, ⟨.modify, some [2]⟩, ⟨.modify, some [3, 1]⟩,
   ⟨.start, none⟩, ⟨.release, none⟩, ⟨.pause .keep, none⟩, ⟨.resume, none⟩,
   ⟨.achieve, none⟩, ⟨.achieve, some [1, 3]⟩, ⟨.abandon, none⟩]

/-- Every admitted continuation of a series in `state` by `depth` later changes, or fewer when one closes it. Shorter series are prefixes, read version by version. -/
def continuations : Nat → GoalState → List (List (Change × GoalState))
  | 0, _ => [[]]
  | depth + 1, state =>
    if state.isOpen then
      later.flatMap fun c =>
        match lifecycle state c.event with
        | .ok next => (continuations depth next).map ((c, next) :: ·)
        | .error _ => []
    else [[]]

def series : List (List (Change × GoalState)) :=
  firsts.flatMap fun c => (continuations 3 birthState).map ((c, birthState) :: ·)

/-- The evidence in force after one more version, each handle with the index of the version that declared it. -/
def stepDeclared (k : Nat) (inForce : List (Nat × Nat)) (v : Causa.VersionEvidence Nat) :
    List (Nat × Nat) :=
  match v.statement with
  | .silent => inForce
  | .revise => v.declared.map (·, k)
  | .append => inForce ++ (v.declared.filter fun id => !(inForce.map Prod.fst).contains id).map (·, k)

def stateLabel : GoalState → String
  | .Active => "Active"
  | .InProgress => "InProgress"
  | .Paused => "Paused"
  | .Achieved => "Achieved"
  | .Abandoned => "Abandoned"

def nats (xs : List Nat) : String := "[" ++ ",".intercalate (xs.map toString) ++ "]"

/-- One series as JSON rows `[state, list, cleared, replay, declared_by]`, or the version where the declared-by fold leaves the ledger's replay. -/
def render (s : List (Change × GoalState)) : Except String String := do
  let mut versions : List (Causa.VersionEvidence Nat) := []
  let mut declared : List (Nat × Nat) := []
  let mut rows : List String := []
  for (c, state) in s do
    let inForce := Causa.replayEvidence versions
    let v := Causa.versionOf c.event inForce c.declared
    declared := stepDeclared versions.length declared v
    versions := versions ++ [v]
    let replay := Causa.replayEvidence versions
    if declared.map Prod.fst != replay then
      throw s!"declared-by fold leaves the replay at version {versions.length}"
    let row := Causa.storedRow c.event c.declared
    rows := rows ++ [s!"[\"{stateLabel state}\",{nats row.list},{row.cleared},{nats replay},{nats (declared.map Prod.snd)}]"]
  return "[" ++ ",".intercalate rows ++ "]"

end EvidenceReplaySeries

def main : IO UInt32 := do
  let mut out : List String := []
  for s in EvidenceReplaySeries.series do
    match EvidenceReplaySeries.render s with
    | .ok row => out := out ++ [row]
    | .error e => IO.eprintln e; return 1
  IO.println ("{\"generator\":\"lean/scripts/EvidenceReplaySeries.lean\",\"series\":[\n" ++
    ",\n".intercalate out ++ "\n]}")
  return 0
