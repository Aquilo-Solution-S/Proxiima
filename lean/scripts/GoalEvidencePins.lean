import Causa

/-!
Evidence pin lists generated from the ledger, for the evidence check of a
schema evolution (`validate_goal_evidence` in
`crates/storage-pg/src/sidecars/evolution/validate.rs`) and the cleared mark
the runner derives (`GoalTarget::evidence_cleared` in
`crates/storage-pg/src/sidecars/evolution/plan.rs`).

`pins`: two evidence memories, 1 and 2. Every source list of up to two of
them, repeats included; every fate of the two (each keeps its id, gets the new
id 11 or 12, or keeps it and gains the new one; or both merge into 11); and
every target list of up to two of the four ids, repeats included, each with
`Causa.admitsEvidencePins`'s answer. `successors` lists where memory 1 and
memory 2 are after the step.

`marks`: for each Achieved state, source list, source mark and target list,
the mark of `Causa.evolvedStoredRow`.

Regenerate from `lean/`:

    lake env lean --run scripts/GoalEvidencePins.lean \
      > ../crates/storage-pg/tests/golden/goal_evidence_pins.json
-/

open Causa

namespace GoalEvidencePins

/-- Every list of exactly `n` of `ids`, repeats included. -/
def lists (ids : List Nat) : Nat → List (List Nat)
  | 0 => [[]]
  | n + 1 => (lists ids n).flatMap fun l => ids.map (l ++ [·])

/-- Every list of up to two of `ids`. -/
def upToTwo (ids : List Nat) : List (List Nat) :=
  (List.range 3).flatMap (lists ids)

/-- Where one memory may be after the step, given its new id. -/
def fatesOf (p new : Nat) : List (List Nat) := [[p], [new], [p, new]]

/-- Where memories 1 and 2 are after the step. -/
def fates : List (List Nat × List Nat) :=
  (fatesOf 1 11).flatMap (fun one => (fatesOf 2 12).map (one, ·)) ++ [([11], [11])]

def successorsOf (fate : List Nat × List Nat) : Nat → List Nat
  | 1 => fate.1
  | 2 => fate.2
  | p => [p]

def list (l : List Nat) : String := s!"[{",".intercalate (l.map toString)}]"

def pinVectors : List String :=
  (upToTwo [1, 2]).flatMap fun source => fates.flatMap fun fate =>
    (upToTwo [1, 2, 11, 12]).map fun target =>
      s!"\{\"source\":{list source},\"successors\":[{list fate.1},{list fate.2}],\"target\":{list target},\"admitted\":{admitsEvidencePins (successorsOf fate) source target}}"

def markVectors : List String :=
  [false, true].flatMap fun achieved => [[], [1]].flatMap fun source =>
    [false, true].flatMap fun cleared => [[], [1]].map fun target =>
      let row : StoredRow Nat := ⟨achieved, source, cleared⟩
      s!"\{\"achieved\":{achieved},\"source\":{list source},\"cleared\":{cleared},\"target\":{list target},\"mark\":{(evolvedStoredRow row target).cleared}}"

end GoalEvidencePins

def main : IO Unit :=
  IO.println ("{\"generator\":\"lean/scripts/GoalEvidencePins.lean\",\"pins\":[\n" ++
    ",\n".intercalate GoalEvidencePins.pinVectors ++ "\n],\"marks\":[\n" ++
    ",\n".intercalate GoalEvidencePins.markVectors ++ "\n]}")
