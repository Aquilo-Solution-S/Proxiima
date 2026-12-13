import Causa

/-!
Goal placements generated from the ledger, for the series check of a schema
evolution (`validate_goal_series` in
`crates/storage-pg/src/sidecars/evolution/validate.rs`).

Two source series of two versions each (series 0 and 1). Every plan of up to
three placed versions over two target series (10 and 11), plus the issue's
four placements, each with `Causa.admitsGoalPlacement`'s answer. A placed
version is `[target series, source series, source version]`, listed in
ascending target id.

Regenerate from `lean/`:

    lake env lean --run scripts/GoalSeriesPlacements.lean \
      > ../crates/storage-pg/tests/golden/goal_series_placements.json
-/

open Causa

namespace GoalSeriesPlacements

def placed : List PlacedVersion :=
  [10, 11].flatMap fun series => [0, 1].flatMap fun fromSeries =>
    [0, 1].map fun version => ⟨series, fromSeries, version⟩

/-- Every plan of exactly `n` placed versions. -/
def plans : Nat → List (List PlacedVersion)
  | 0 => [[]]
  | n + 1 => (plans n).flatMap fun plan => placed.map (plan ++ [·])

def vectors : List (List PlacedVersion) :=
  (List.range 4).flatMap plans ++
    [SplitSeries.movedWhole, SplitSeries.splitWhole, SplitSeries.changedPlaces,
     SplitSeries.mixedSeries]

def render (plan : List PlacedVersion) : String :=
  let versions := plan.map fun p => s!"[{p.series},{p.fromSeries},{p.version}]"
  s!"\{\"plan\":[{",".intercalate versions}],\"admitted\":{admitsGoalPlacement SplitSeries.lengths plan}}"

end GoalSeriesPlacements

def main : IO Unit :=
  IO.println ("{\"generator\":\"lean/scripts/GoalSeriesPlacements.lean\",\"source_lengths\":[2,2],\"placements\":[\n" ++
    ",\n".intercalate (GoalSeriesPlacements.vectors.map GoalSeriesPlacements.render) ++ "\n]}")
