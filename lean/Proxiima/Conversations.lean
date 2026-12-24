/-! # Conversations -/

namespace Proxiima.Conversations

/-- How a command of the conversations processor stands to an agent app whose session files it could read. -/
inductive Tool where
  /-- The person did not choose it, or this command was asked for others only. -/
  | notChosen
  /-- Chosen, but the stream has recorded no start for it. -/
  | notStarted
  /-- Chosen, and what it wrote since its start may be read. -/
  | ready
  deriving DecidableEq

/-- When a turn was written, against the start asked for: the day a person names, or the moment the stream started the turn's tool. -/
inductive Moment where
  /-- Its own time says so. A turn without one is shown to be new only by its place in a file whose content before it is still what was read. -/
  | since
  | earlier
  /-- Its file gives no time, or one that was still to come when the file was looked at, and nothing shows that it was written since. -/
  | unknown
  deriving DecidableEq

/-- What becomes of a turn whose folder is unknown. -/
inductive UnknownFolders where
  | send
  /-- What holds where the settings do not say and a rule names a folder. -/
  | hold
  deriving DecidableEq

/-- Why a turn stays on the person's machine, or that it leaves. -/
inductive Verdict where
  | leaves
  | toolNotChosen
  | toolNotStarted
  | earlier
  /-- A `no` rule leaves it out: the first rule that matches it, or, whatever stands before, the first that matches it and names a folder. A `no` rule matches any folder its session was in from the typed prompt on, or started in. -/
  | excluded
  | folderUnknown
  | undated
  deriving DecidableEq

/-- Whether a turn leaves the machine. The first reason that holds is the one a person is told, and the tool and the moment come first: they are known before a turn's text and folders are looked at. `takesUndated` is the person's word that turns without a time go too. -/
def turnStays (tool : Tool) (moment : Moment) (excluded folderKnown : Bool) (unknown : UnknownFolders) (takesUndated : Bool) : Verdict :=
  match tool with
  | .notChosen => .toolNotChosen
  | .notStarted => .toolNotStarted
  | .ready =>
    match moment, excluded with
    | .earlier, true | .earlier, false => .earlier
    | .since, true | .unknown, true => .excluded
    | .since, false =>
      match folderKnown, unknown with
      | false, .hold => .folderUnknown
      | true, .send | true, .hold | false, .send => .leaves
    | .unknown, false =>
      match folderKnown, unknown, takesUndated with
      | false, .hold, true | false, .hold, false => .folderUnknown
      | true, .send, true | true, .hold, true | false, .send, true => .leaves
      | true, .send, false | true, .hold, false | false, .send, false => .undated

/-- A turn leaves only when its tool is chosen and started, no rule excludes it, its folder is known or such turns may go, and it was written since the start or the person takes turns without a time. -/
theorem only_what_was_chosen_leaves (tool : Tool) (moment : Moment) (excluded folderKnown takesUndated : Bool)
    (unknown : UnknownFolders) :
    turnStays tool moment excluded folderKnown unknown takesUndated = .leaves ↔
      tool = .ready ∧ excluded = false ∧ (folderKnown = true ∨ unknown = .send) ∧
      (moment = .since ∨ (moment = .unknown ∧ takesUndated = true)) := by
  cases tool <;> cases moment <;> cases excluded <;> cases folderKnown <;> cases unknown <;> cases takesUndated <;> decide

end Proxiima.Conversations
