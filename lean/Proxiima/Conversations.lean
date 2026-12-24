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

/-- What the `no` rules of the settings say of a turn. Where a rule by text and one by folder both leave it out, a message counts as `byText`, since it stays without the other too, and an answer as `byFolder`, since only that holds its question back. -/
inductive Excluded where
  | byNoRule
  /-- The first rule that matches it, those that leave out a folder set aside, is a `no` rule. -/
  | byText
  /-- Of the rules that match it and name a folder, the first is a `no` rule, which matches any folder its session was in since its exchange opened, or started in. -/
  | byFolder
  deriving DecidableEq

/-- What becomes of a turn whose folder is unknown. -/
inductive UnknownFolders where
  | send
  /-- What holds where the settings do not say and a rule names a folder. -/
  | hold
  deriving DecidableEq

/-- What holds a turn back, or that nothing does. -/
inductive Verdict where
  | leaves
  | toolNotChosen
  | toolNotStarted
  | earlier
  | excludedByText
  | undated
  | excludedByFolder
  | folderUnknown
  deriving DecidableEq

/-- What holds a turn back, by itself. The first reason that holds is the one a person is told: the tool and the moment, which are known before its text is looked at, then what no choice of folders changes, and its folder last. `takesUndated` is the person's word that turns without a time go too. -/
def turnStays (tool : Tool) (moment : Moment) (excluded : Excluded) (folderKnown : Bool) (unknown : UnknownFolders) (takesUndated : Bool) : Verdict :=
  match tool with
  | .notChosen => .toolNotChosen
  | .notStarted => .toolNotStarted
  | .ready =>
    match moment, excluded with
    | .earlier, .byNoRule | .earlier, .byText | .earlier, .byFolder => .earlier
    | .since, .byText | .unknown, .byText => .excludedByText
    | .since, .byFolder => .excludedByFolder
    | .unknown, .byFolder =>
      match takesUndated with
      | true => .excludedByFolder
      | false => .undated
    | .since, .byNoRule =>
      match folderKnown, unknown with
      | false, .hold => .folderUnknown
      | true, .send | true, .hold | false, .send => .leaves
    | .unknown, .byNoRule =>
      match takesUndated, folderKnown, unknown with
      | false, true, .send | false, true, .hold | false, false, .send | false, false, .hold => .undated
      | true, false, .hold => .folderUnknown
      | true, true, .send | true, true, .hold | true, false, .send => .leaves

/-- What holds two turns of one exchange back together: the first of their reasons, in the order `Proxiima.Conversations.turnStays` tells them. -/
def heldTogether (one other : Verdict) : Verdict :=
  match one with
  | .leaves => other
  | .toolNotChosen => .toolNotChosen
  | .toolNotStarted =>
    match other with
    | .toolNotChosen => .toolNotChosen
    | .leaves | .toolNotStarted | .earlier | .excludedByText | .undated | .excludedByFolder | .folderUnknown => .toolNotStarted
  | .earlier =>
    match other with
    | .toolNotChosen => .toolNotChosen
    | .toolNotStarted => .toolNotStarted
    | .leaves | .earlier | .excludedByText | .undated | .excludedByFolder | .folderUnknown => .earlier
  | .excludedByText =>
    match other with
    | .toolNotChosen => .toolNotChosen
    | .toolNotStarted => .toolNotStarted
    | .earlier => .earlier
    | .leaves | .excludedByText | .undated | .excludedByFolder | .folderUnknown => .excludedByText
  | .undated =>
    match other with
    | .toolNotChosen => .toolNotChosen
    | .toolNotStarted => .toolNotStarted
    | .earlier => .earlier
    | .excludedByText => .excludedByText
    | .leaves | .undated | .excludedByFolder | .folderUnknown => .undated
  | .excludedByFolder =>
    match other with
    | .toolNotChosen => .toolNotChosen
    | .toolNotStarted => .toolNotStarted
    | .earlier => .earlier
    | .excludedByText => .excludedByText
    | .undated => .undated
    | .leaves | .excludedByFolder | .folderUnknown => .excludedByFolder
  | .folderUnknown =>
    match other with
    | .toolNotChosen => .toolNotChosen
    | .toolNotStarted => .toolNotStarted
    | .earlier => .earlier
    | .excludedByText => .excludedByText
    | .undated => .undated
    | .excludedByFolder => .excludedByFolder
    | .leaves | .folderUnknown => .folderUnknown

/-- What holds two parts of one answer back together, where an app writes it as several lines. An answer is one thing: what holds one part back holds the other too. The two reasons that hold back the answer alone come last, since the others hold its question back as well. -/
def answerTogether (one other : Verdict) : Verdict :=
  match one with
  | .leaves => other
  | .earlier =>
    match other with
    | .leaves | .earlier | .excludedByText => .earlier
    | .toolNotChosen => .toolNotChosen
    | .toolNotStarted => .toolNotStarted
    | .undated => .undated
    | .excludedByFolder => .excludedByFolder
    | .folderUnknown => .folderUnknown
  | .excludedByText =>
    match other with
    | .leaves | .excludedByText => .excludedByText
    | .earlier => .earlier
    | .toolNotChosen => .toolNotChosen
    | .toolNotStarted => .toolNotStarted
    | .undated => .undated
    | .excludedByFolder => .excludedByFolder
    | .folderUnknown => .folderUnknown
  | .toolNotChosen | .toolNotStarted | .undated | .excludedByFolder | .folderUnknown =>
    match other with
    | .earlier | .excludedByText => one
    | .leaves | .toolNotChosen | .toolNotStarted | .undated | .excludedByFolder | .folderUnknown => heldTogether one other

/-- Who wrote the messages of an exchange. -/
inductive Writer where
  /-- The person wrote at least one of them. -/
  | person
  /-- The person wrote none, and the session file says that another program wrote in the person's place. -/
  | program
  /-- The person wrote none: other agents, tools or the app wrote them. -/
  | other
  deriving DecidableEq

/-- How the agent's work on an exchange stands. -/
inductive Ending where
  /-- The session file does not show that it ended. -/
  | atWork
  | answered
  /-- It was stopped or failed. -/
  | withoutAnswer
  deriving DecidableEq

/-- What becomes of an exchange. -/
inductive Exchange where
  /-- Its person's messages and the answer leave, and nothing else in it. -/
  | leaves
  /-- Its person's messages leave alone: there is no answer, or a `no` rule by speaker or text leaves the answer out, or it was written before the start. -/
  | leavesWithoutAnswer
  | toolNotChosen
  | toolNotStarted
  | earlier
  | anotherProgramWrote
  | personDidNotWrite
  | stillAtWork
  | excludedByText
  | undated
  | excludedByFolder
  | folderUnknown
  deriving DecidableEq

/-- What a verdict on its turns makes of an exchange that would otherwise become `otherwise`. -/
def heldBack (verdict : Verdict) (otherwise : Exchange) : Exchange :=
  match verdict with
  | .leaves => otherwise
  | .toolNotChosen => .toolNotChosen
  | .toolNotStarted => .toolNotStarted
  | .earlier => .earlier
  | .excludedByText => .excludedByText
  | .undated => .undated
  | .excludedByFolder => .excludedByFolder
  | .folderUnknown => .folderUnknown

/-- An exchange is what a person wrote to an agent and the answer they got. It opens with the first message after the exchange before it, whoever wrote that message, and closes when the agent's work on it ends, with an answer or without one. It is sent only when its person wrote in it and nothing they chose holds it back. Then their messages and the answer go, and nothing else in it: what other agents, tools or the app wrote stays, and so does what the agent said before the switch was on. An answer is never sent without its question. `messages` is what holds its messages back together, of which only the person's are asked when they were written, or, where the person wrote none, the one it opened with; `answer` is what holds the answer back, and counts only where there is one; written before the start, it stays alone. -/
def exchangeStays (writer : Writer) (ending : Ending) (messages answer : Verdict) : Exchange :=
  match messages with
  | .toolNotChosen => .toolNotChosen
  | .toolNotStarted => .toolNotStarted
  | .earlier => .earlier
  | .leaves | .excludedByText | .undated | .excludedByFolder | .folderUnknown =>
    match writer with
    | .program => .anotherProgramWrote
    | .other => .personDidNotWrite
    | .person =>
      match ending with
      | .atWork => .stillAtWork
      | .withoutAnswer => heldBack messages .leavesWithoutAnswer
      | .answered =>
        match answer with
        | .excludedByText | .earlier => heldBack messages .leavesWithoutAnswer
        | .leaves | .toolNotChosen | .toolNotStarted | .undated | .excludedByFolder | .folderUnknown =>
          heldBack (heldTogether messages answer) .leaves

/-- Nothing holds a turn back only when its tool is chosen and started, no rule excludes it, its folder is known or such turns may go, and it was written since the start or the person takes turns without a time. -/
theorem only_what_was_chosen_leaves (tool : Tool) (moment : Moment) (excluded : Excluded) (folderKnown takesUndated : Bool)
    (unknown : UnknownFolders) :
    turnStays tool moment excluded folderKnown unknown takesUndated = .leaves ↔
      tool = .ready ∧ excluded = .byNoRule ∧ (folderKnown = true ∨ unknown = .send) ∧
      (moment = .since ∨ (moment = .unknown ∧ takesUndated = true)) := by
  cases tool <;> cases moment <;> cases excluded <;> cases folderKnown <;> cases unknown <;> cases takesUndated <;> decide

/-- An answer leaves only with its question: the person wrote in its exchange, and nothing holds their messages back. -/
theorem an_answer_leaves_only_with_its_question (writer : Writer) (ending : Ending) (messages answer : Verdict) :
    exchangeStays writer ending messages answer = .leaves ↔
      writer = .person ∧ ending = .answered ∧ messages = .leaves ∧ answer = .leaves := by
  cases writer <;> cases ending <;> cases messages <;> cases answer <;> decide

/-- An exchange in which the person did not write sends nothing. -/
theorem without_the_person_nothing_leaves (writer : Writer) (ending : Ending) (messages answer : Verdict) :
    exchangeStays writer ending messages answer = .leaves ∨ exchangeStays writer ending messages answer = .leavesWithoutAnswer →
      writer = .person := by
  cases writer <;> cases ending <;> cases messages <;> cases answer <;> decide

/-- One message held back keeps the exchange, whatever holds for the others: `one` and `other` are any two parts of its messages. -/
theorem one_message_held_back_keeps_the_exchange (writer : Writer) (ending : Ending) (one other answer : Verdict) :
    exchangeStays writer ending (heldTogether one other) answer = .leaves ∨
      exchangeStays writer ending (heldTogether one other) answer = .leavesWithoutAnswer →
      one = .leaves ∧ other = .leaves := by
  cases writer <;> cases ending <;> cases one <;> cases other <;> cases answer <;> decide

/-- One part held back keeps the whole answer: `one` and `other` are any two parts of it. -/
theorem one_part_held_back_keeps_the_answer (writer : Writer) (ending : Ending) (messages one other : Verdict) :
    exchangeStays writer ending messages (answerTogether one other) = .leaves → one = .leaves ∧ other = .leaves := by
  cases writer <;> cases ending <;> cases messages <;> cases one <;> cases other <;> decide

/-- Nothing of an exchange leaves while the agent is at work on it. -/
theorem an_exchange_waits_for_its_end (writer : Writer) (messages answer : Verdict) :
    exchangeStays writer .atWork messages answer ≠ .leaves ∧ exchangeStays writer .atWork messages answer ≠ .leavesWithoutAnswer := by
  cases writer <;> cases messages <;> cases answer <;> decide

end Proxiima.Conversations
