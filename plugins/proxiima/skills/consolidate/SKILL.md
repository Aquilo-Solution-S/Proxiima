---
name: consolidate
description: Store this session's work in Proxiima. Decide what it established, remember the observations no Fact holds yet, then derive an Abstraction for each conclusion they support. Use when work is done or the user ends the session, after the context was compacted, or when the user asks to consolidate.
---

# Consolidate

The server's `proxiima://how-to` resource documents the tools and handles
named here. This skill only puts them in order. Skip a step whose tool the
server does not offer.

1. **Decide what is new before writing anything.** If your context was
   compacted, first find the session's earlier memories again: the summary
   names what the session worked on, and `core_search_memories` finds what it
   stored, with their handles. Keep only the results whose specifics (names,
   ids, numbers) match the summary: the search also returns other sessions'
   memories that merely resemble them, such as another build's failures. Then
   name what the session established that no memory you read already states:
   observations (a finding with its numbers, an error and its cause, an option that was
   ruled out and why, who does what, what is still open and by when), decisions
   and the conclusions they support together, drawn now if nobody drew them yet;
   Facts the session stored that no Abstraction covers are the usual source. A
   conclusion says what none of its observations says alone; observations that
   only happened in the same session support none. If there is nothing, write
   nothing and say so. Why: restatements and lists bury what matters. Example:
   that a test fails only when run in parallel is a conclusion; that the
   session fixed a typo and bumped a dependency is a list; that the repository
   is written in Rust is not new.
2. **Remember what is missing.** For each new observation that no Fact holds
   yet, call `core_remember`. Judgment: store what a later session could not
   re-derive from the repository. Example: "the user retired agent-memory in
   favour of the Proxiima plugins", not "edited run.py".

   Record a decision the user made that is not stored yet with `core_decide`
   when it is advertised, not with `core_remember`, without asking first. A
   new rule or a change of the user's own that holds from now on or from a
   date is a decision too, even if they never said "decide". Give the decision
   in one sentence as it holds, and in `rests_on` the exact sentences with the
   choice and its reason, word for word, an agent's question before the "yes"
   that answers it. The reason often stands in an earlier message than the
   choice. When it replaces a stored decision, name that one in `supersedes`;
   a decision the user took back is replaced too, by what holds now. Why:
   later the user sees what was decided and also what they said that led to
   it. An idea, a wish, an open question, a supposition, an exception for one
   time, a task being done, what somebody else decided, a preference about
   style and something already recorded are no decisions. Example: "Pickup
   slots are 15 minutes", resting on "With 30 minutes the queue goes out the
   door." and "Make it 15."
3. **Derive one Abstraction per conclusion, superseding contradicted ones.**
   For each conclusion from step 1, first search with `core_search_memories`
   (`kind: "Abstraction"`, `schema_id: "core/agent-derivation-v1"`,
   `include_body: true`, `spaces: [<destination space>]`, and when advertised
   `stores: [<current store>]`) for an earlier head on the same subject,
   reading `proxiima://memory/{id}` if a body is truncated. Then take one of
   three actions: if an existing Abstraction already states the same
   conclusion, skip it; if the conclusion it states no longer holds — a state
   or policy changed, said outright or implied by a new state that cannot
   stand beside the old one, even without anyone saying "we stopped doing X"
   — revise it with `core_derive` (`kind: "Abstraction"`, same destination
   `space`), passing its `memory` UUID as `supersedes` with a new
   `idempotency_key` and stating both the current valid conclusion and the
   earlier state or premise it replaces; otherwise, evidence that only adds
   to an existing conclusion included, derive a new Abstraction in the same
   destination `space`. Judgment: supersede only a real change, since the
   superseded head drops out of default search. In either write, pass the Facts and Abstractions the conclusion rests on as `source_handles`: those
   from step 2, and those from step 1 that the session read or wrote earlier.
   Judgment: one conclusion per Abstraction, so a later session can cite or
   supersede each on its own. Why: raw Facts are immutable and still match
   queries framed around an old premise; default heads-only search excludes
   the superseded Abstraction, and naming the earlier premise in the
   replacement helps queries framed around the old premise match and rank it.
   Example: "the service now runs on Postgres 18 (supersedes Postgres 16;
   Postgres 16 is retired)" with `supersedes` set to the Postgres 16
   Abstraction's `memory` UUID, not a second standalone Abstraction beside it.
   The server accepts only Facts and Abstractions as origins and refuses an
   Abstraction without any, so a conclusion with nothing under it goes back to
   step 2.
4. **Give many categories one Abstraction each and one Perspective over
   them.** When the session established many distinct categories, rules or
   entities, step 3 derives one Abstraction per category from the Facts that
   define or exemplify it; then derive one compact Perspective
   (`core_derive`, `kind: "Perspective"`) over those Abstractions as their
   overview. Why: a search finds each category on its own, and the overview
   leads to all of them; one Abstraction listing every category is found for
   any of them and grounds none. Example: five review rules the user set
   become five Abstractions and one Perspective on how this team reviews, not
   one Abstraction listing the five.
