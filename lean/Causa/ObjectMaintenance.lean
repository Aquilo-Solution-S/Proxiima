import Proxiima.ObjectMaintenance

/-! # Object maintenance retry arithmetic -/

namespace Causa

/-- Retry delay in whole units with a capped exponent and a configured ceiling. -/
def purgeRetryDelay (attempts base ceiling : Nat) : Nat :=
  min (base * 2 ^ min attempts Proxiima.ObjectMaintenance.purgeBackoffExponentMax) ceiling

/-- Additional failures past the exponent cap do not increase the delay. -/
theorem purgeRetryDelay_saturates (attempts base ceiling : Nat)
    (pastCap : Proxiima.ObjectMaintenance.purgeBackoffExponentMax ≤ attempts) :
    purgeRetryDelay attempts base ceiling =
      purgeRetryDelay Proxiima.ObjectMaintenance.purgeBackoffExponentMax base ceiling := by
  simp [purgeRetryDelay, Nat.min_eq_right pastCap]

/-- A receipt as reclamation and completion read it: who holds it, in which object store, for which cited file, which upload minted its bytes, and whether it completed. -/
structure Receipt where
  id : Nat
  owner : Nat
  store : Nat
  blob : Nat
  mint : Nat
  completed : Bool
  deriving DecidableEq, Repr

/-- The physical object a receipt claims: its mint's canonical key in its store. -/
def Receipt.key (receipt : Receipt) : Nat × Nat := (receipt.store, receipt.mint)

/-- Keys, each once. -/
def keySet : List (Nat × Nat) → List (Nat × Nat)
  | [] => []
  | key :: keys => if key ∈ keySet keys then keySet keys else key :: keySet keys

theorem mem_keySet {key : Nat × Nat} : ∀ {keys : List (Nat × Nat)}, key ∈ keySet keys ↔ key ∈ keys
  | [] => by simp [keySet]
  | first :: keys => by
    have ih := @mem_keySet key keys
    unfold keySet
    split
    · constructor
      · intro h; exact List.mem_cons_of_mem _ (ih.mp h)
      · intro h
        rcases List.mem_cons.mp h with rfl | h
        · assumption
        · exact ih.mpr h
    · simp [ih]

theorem keySet_nodup : ∀ (keys : List (Nat × Nat)), (keySet keys).Nodup
  | [] => List.nodup_nil
  | _ :: keys => by
    unfold keySet
    split
    · exact keySet_nodup keys
    · exact List.nodup_cons.mpr ⟨by assumption, keySet_nodup keys⟩

/-- The debts a removal owes, in one transaction: each object a leaving receipt claims, once, unless a receipt of any owner that stays claims it. `Proxiima.ObjectMaintenance.owesAtEnd` and `Proxiima.ObjectMaintenance.claims` say which keys a receipt owes and claims. -/
def release (receipts : List Receipt) (leaves : Receipt → Bool) : List (Nat × Nat) :=
  (keySet ((receipts.filter leaves).map Receipt.key)).filter
    (fun key => !(receipts.filter (fun r => !leaves r)).any (fun s => s.key == key))

/-- A receipt that stays, whoever holds it, keeps its object unowed. -/
theorem a_survivor_blocks_the_debt (receipts : List Receipt) (leaves : Receipt → Bool)
    (survivor : Receipt) (kept : survivor ∈ receipts) (stays : leaves survivor = false) :
    survivor.key ∉ release receipts leaves := by
  intro h
  have := (List.mem_filter.mp h).2
  simp only [Bool.not_eq_true', List.any_eq_false, List.mem_filter] at this
  exact this survivor ⟨kept, by simp [stays]⟩ (by simp)

/-- An object is owed exactly when its last claiming receipts leave, and once even when several leave together. -/
theorem the_last_release_owes_once (receipts : List Receipt) (leaves : Receipt → Bool)
    (key : Nat × Nat) :
    (release receipts leaves).Nodup ∧
      (key ∈ release receipts leaves ↔
        (∃ r ∈ receipts, leaves r = true ∧ r.key = key) ∧
          ∀ s ∈ receipts, leaves s = false → s.key ≠ key) := by
  refine ⟨List.Pairwise.filter _ (keySet_nodup _), ?_⟩
  simp only [release, List.mem_filter, mem_keySet, List.mem_map, Bool.not_eq_true',
    List.any_eq_false, beq_iff_eq]
  constructor
  · rintro ⟨⟨r, hr, rfl⟩, none⟩
    refine ⟨⟨r, hr.1, hr.2, rfl⟩, ?_⟩
    intro s hs stays
    exact none s ⟨hs, stays⟩
  · rintro ⟨⟨r, hr, lv, rfl⟩, none⟩
    exact ⟨⟨r, ⟨hr, lv⟩, rfl⟩, fun s hs => none s hs.1 hs.2⟩

end Causa
