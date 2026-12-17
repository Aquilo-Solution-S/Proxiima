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

/-- What the object store proposes before the completing transaction: mount a held payload, or keep the upload's own object having seen `failed` fail. Byte verification is a hypothesis of the model: a receipt it matches holds the same bytes. -/
inductive ReuseProposal where
  | mount (mint : Nat)
  | own (failed : List Nat)
  deriving DecidableEq, Repr

/-- A completed receipt holding the same file as `p` in the same owner and store. -/
def holdsSameFile (p r : Receipt) : Bool :=
  r.completed && r.owner == p.owner && r.store == p.store && r.blob == p.blob

/-- The proposal made from the receipts the store sees: the first held payload of the file, else its own object. -/
def proposeReuse (held : List Receipt) (p : Receipt) : ReuseProposal :=
  match held.find? (holdsSameFile p) with
  | some r => .mount r.mint
  | none => .own []

/-- Settle `p` under the locks: a completed receipt is a replay and changes nothing; a mount needs a held payload with that mint; keeping its own object needs every held payload to be one the proposal saw fail. `none` is the refresh. -/
def settleReuse (held : List Receipt) (p : Receipt) : ReuseProposal → Option Receipt
  | .mount mint =>
    if p.completed then some p
    else if held.any (fun r => holdsSameFile p r && r.mint == mint) then
      some { p with mint := mint, completed := true }
    else none
  | .own failed =>
    if p.completed then some p
    else if held.all (fun r => !holdsSameFile p r || failed.contains r.mint) then
      some { p with completed := true }
    else none

/-- Complete with the proposal in hand, and on a refresh with a fresh one. -/
def complete (held : List Receipt) (p : Receipt) (proposal : ReuseProposal) : Receipt :=
  match settleReuse held p proposal with
  | some done => done
  | none => (settleReuse held p (proposeReuse held p)).getD p

/-- The debt a completion owes: its own object, once it mounted another payload. -/
def completionDebt (p done : Receipt) : List (Nat × Nat) :=
  if done.mint == p.mint then [] else [(p.store, p.mint)]

theorem settle_keeps_identity {held : List Receipt} {p done : Receipt} {proposal : ReuseProposal}
    (h : settleReuse held p proposal = some done) :
    done.id = p.id ∧ done.owner = p.owner ∧ done.store = p.store ∧ done.blob = p.blob ∧
      (done.mint = p.mint ∨
        ∃ r ∈ held, r.owner = p.owner ∧ r.store = p.store ∧ r.mint = done.mint) := by
  cases proposal with
  | mount mint =>
    simp only [settleReuse] at h
    split at h
    · cases h; simp
    · split at h
      · rename_i witness
        cases h
        obtain ⟨r, hr, hm⟩ := List.any_eq_true.mp witness
        simp only [holdsSameFile, Bool.and_eq_true, beq_iff_eq] at hm
        exact ⟨rfl, rfl, rfl, rfl, Or.inr ⟨r, hr, hm.1.1.1.2, hm.1.1.2, hm.2⟩⟩
      · cases h
  | own failed =>
    simp only [settleReuse] at h
    split at h
    · cases h; simp
    · split at h
      · cases h; simp
      · cases h

theorem complete_keeps_identity (held : List Receipt) (p : Receipt) (proposal : ReuseProposal) :
    let done := complete held p proposal
    done.id = p.id ∧ done.owner = p.owner ∧ done.store = p.store ∧ done.blob = p.blob ∧
      (done.mint = p.mint ∨
        ∃ r ∈ held, r.owner = p.owner ∧ r.store = p.store ∧ r.mint = done.mint) := by
  simp only [complete]
  split
  · rename_i done h; exact settle_keeps_identity h
  · cases h : settleReuse held p (proposeReuse held p) with
    | none => simp
    | some done => simpa using settle_keeps_identity h

/-- Two pending uploads of one file by one owner into one store, with no payload yet, both proposing their own object: whichever completes first keeps its own, the second refreshes and mounts it. Both receipts remain, and they name one payload. -/
theorem two_completions_share_one_mint (p₁ p₂ : Receipt)
    (owner : p₂.owner = p₁.owner) (store : p₂.store = p₁.store) (blob : p₂.blob = p₁.blob)
    (pending₁ : p₁.completed = false) (pending₂ : p₂.completed = false) :
    let first := complete [] p₁ (.own [])
    let second := complete [first] p₂ (.own [])
    first.id = p₁.id ∧ second.id = p₂.id ∧ first.completed ∧ second.completed ∧
      second.mint = first.mint := by
  simp [complete, settleReuse, proposeReuse, holdsSameFile, pending₁, pending₂, owner, store, blob,
    List.find?]

/-- A completion replayed on a completed receipt writes nothing and owes nothing. -/
theorem a_replayed_completion_changes_nothing (held : List Receipt) (p : Receipt)
    (proposal : ReuseProposal) (done : p.completed = true) :
    complete held p proposal = p ∧ completionDebt p (complete held p proposal) = [] := by
  cases proposal <;> simp [complete, settleReuse, done, completionDebt]

/-- A completion mounts only a payload a receipt of the same owner already holds in the same store: reuse adds no owner to an object. -/
theorem reuse_adds_no_owner (held : List Receipt) (p : Receipt) (proposal : ReuseProposal)
    :
    (complete held p proposal).mint = p.mint ∨
      ∃ r ∈ held, r.owner = p.owner ∧ r.store = p.store ∧ r.mint = (complete held p proposal).mint :=
  (complete_keeps_identity held p proposal).2.2.2.2

/-- Reuse keeps what quota counts: the receipt's id, owner, store and cited file are those of a completion with its own object. -/
theorem reuse_keeps_charges (held : List Receipt) (p : Receipt) (proposal : ReuseProposal) :
    let done := complete held p proposal
    done.id = p.id ∧ done.owner = p.owner ∧ done.store = p.store ∧ done.blob = p.blob :=
  let h := complete_keeps_identity held p proposal
  ⟨h.1, h.2.1, h.2.2.1, h.2.2.2.1⟩
end Causa
