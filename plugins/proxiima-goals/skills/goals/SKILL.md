---
name: goals
description: Work with Goals in Proxiima. Frame a goal so its end can be checked, record why it matters and what supports it as Perspectives and evidence, break it into child goals, share or publish it, and close it. Use when the user names an objective to pursue across sessions, asks to track, split, share or finish a goal, or when your work completes one.
---

# Goals

The server's `proxiima://how-to` resource documents `core_goal`'s actions and
fields, and the handles they take. This skill only puts them in order.

1. **Look before you set.** List Active and InProgress Goals through
   `proxiima://goals{?state,space,limit,cursor,include_text}`. Add
   `include_text=true` for full rows with prompt text, evidence and readiness.
   Omit `space` to list every readable goal, shared ones included, or pass
   a `core_memory_spaces` key to narrow to one space. You can also find one
   by a question through `core_recall` with
   `kind: "Goal"` (which then lists the goals assigned to the Perspectives it
   finds in the selected space, and that space's unassigned ones). Read one goal, with its evidence, motivations, children and bound
   work, through `proxiima://goal/{id}`. Walk one hop through
   `proxiima://goal/{id}/surroundings` or request deeper links with
   `proxiima://goal/{id}/surroundings?depth=3`. Judgment: continue an existing goal
   when an open one already names the objective; found by a question, a goal
   can also be finished, which its `state` says. Why: a second goal for the same
   objective splits the evidence and the children between two parents.
2. **Frame the goal so its end can be checked.** The title names the outcome;
   the text says how anyone would know it is done. Judgment: a goal is an
   intent that outlives a session, not a task log, so what happens along the
   way goes into Facts. Example: "Deploys go out on Thursdays" with the text
   "the last three releases shipped on a Thursday", not "work on deploys".
3. **Record why and on what grounds.** The reason for the goal is a stance:
   write it as a Perspective (`core_interpret`, or `core_derive` over
   Abstractions) and pass its exact version in `motivated_by`. What supports
   the goal is observation: pass those Facts or Abstractions as `evidence`.
   Judgment: leave both out when nothing supports them yet, since both are
   optional and a goal can take them later by `modify`; when a later
   Perspective is shaped by an active goal, pass the goal's exact version in
   `guided_by` on `core_interpret` or on `core_derive` with
   `kind: "Perspective"`. Why: a motivation written into the goal's text cannot
   be recalled as a Perspective, and evidence that is not cited cannot be walked
   to.
4. **Decompose only what has independently checkable parts.** Split into child
   goals when the parts can each be finished and verified on their own; do it
   in one `decompose` call with one `idempotency_key`, so a retry replays
   instead of duplicating. Judgment: a goal you can finish in one sitting
   needs no children. Close the children before their parent: the parent only
   closes once every child is Achieved or Abandoned.
5. **Act on the latest head.** Know which handle each call returns. A
   lifecycle change (`set`, `modify`, `start`, `release`, `pause`, `resume`,
   `abandon`, `mark_achieved`) returns the goal's new head handle, and the
   server refuses a stale one. Granting, publishing and binding return the
   stable `goal_handle`, which does not change. `decompose` leaves the parent's
   head as it is and returns one head per child. Take the handle from the last
   reply that changed the goal or from a fresh read (`proxiima://goal/{id}`,
   where it is `goal`), never from earlier in the conversation. Use `start` to claim an Active goal as InProgress and
   `release` to return it to Active if work stops before finishing. Pause
   (`pending=keep` unless the queued work no longer makes sense, with a clear
   `reason` explaining why) when the goal is blocked, and `abandon` one that no
   longer matters rather than leaving it open.
6. **Ask before you disclose.** Granting access, publishing and binding work
   open a goal or memory to collaborators. Confirm with the user who gets
   access, how much they may read and write, and which exact memory version is
   published; start with the narrowest ceilings that serve the purpose, and
   revoke or unpublish when the need ends. Binding a memory with `core_goal`
   `bind_work` (`goal` and `memory`) lets the goal's collaborators read and
   edit its whole series; confirm it like a grant, and `unbind_work` when the
   shared editing ends. Why: granting, publishing and binding are outward
   facing, and the server treats all three as disclosure.
7. **Close with evidence.** When the check from step 2 holds, `mark_achieved`
   and cite the Facts or Abstractions that show it. Judgment: close a goal
   only when its check holds, not when the work merely stopped. Example: cite
   the Fact "release 42 shipped on Thursday" for the goal in step 2, and when
   the work stops without meeting it, abandon the goal with a `reason`.
