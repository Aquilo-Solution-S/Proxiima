import Proxiima.Migrations

/-! Causa — Migrations -/

namespace Causa

open Proxiima.Migrations (StepAnswer TransactionState transactionAfter)

/-- Once closed, a migration transaction stays closed whatever steps follow. -/
theorem migration_closed_is_terminal (answers : List StepAnswer) :
    answers.foldl transactionAfter .closed = .closed := by
  induction answers with
  | nil => rfl
  | cons answer rest ih => cases answer <;> simpa [List.foldl, transactionAfter] using ih

/-- From its begin, a migration transaction is still open, and so may commit, exactly when none of its steps refused. -/
theorem migration_stays_open_iff_no_step_refused (answers : List StepAnswer) :
    answers.foldl transactionAfter .open = .open ↔ StepAnswer.refused ∉ answers := by
  induction answers with
  | nil => simp
  | cons answer rest ih =>
    cases answer with
    | done => simpa [List.foldl, transactionAfter] using ih
    | refused => simp [List.foldl, transactionAfter, migration_closed_is_terminal]

end Causa
