---
name: recall
description: Recall what Proxiima already holds before you act. Find the spaces to read, choose the cheapest read that answers the question, read the hits whole, and walk back to the Facts under a conclusion. Use before a decision, before debugging unfamiliar code, or when the user asks what you remember.
---

# Recall

The server's `proxiima://how-to` resource documents the tools and handles
named here, and what each search argument does. This skill only puts them in
order.

1. **Name a space only to leave the others out.** A `core_recall` `query`
   without `space` is asked in every space you may read, and each match names
   its own. `core_search_memories` does the same with `all_spaces: true`.
   Judgment: when the question is about one space, name its key from
   `core_memory_spaces`. Why: with several spaces, the matches of one can push
   out those of another. Example: "what did the team decide" is a recall in
   the team's space. A match `written_by` another member is that member's:
   say so, and do not take its "I" and "my" for your user's.
2. **Choose the read by what you hold.**
   - A question or a situation, and no handle yet: `core_recall`. It returns
     what the situation is about, each memory by a short sketch and the start
     of its text, or the passage of a long one that matches, with up to two newer ones near the best two and two that
     share a name with the best, the Perspectives about it, the Goals
     nearest to it, in any state, and other Active or InProgress ones. It is
     how your own stance comes back. What was said in a conversation stands apart in
     `conversations`: the best matching turns, up to two said later that are
     near to the talk of the best one, and up to two that a shown turn names
     in `said_later_near_this`, newest first, each cut short.
   - What your user is working on, should do next, has open, paused or
     finished: the list `proxiima://goals?state=…` with the states asked for.
     Such a question names no Goal, so a recall shows a few by chance.
   - Words, a tag, a schema or a time range: `core_search_memories`, one
     call per `kind`. Why: Abstractions and Perspectives match a question's
     words more broadly than the dated Facts under them, so in one small
     `limit` they push those Facts out. A search with a `query` answers
     conversation turns apart, in `conversations.turns`, and they take no
     memory's place. To page them, pass `schema_id: "core/utterance-v1"`.
   - A turn that comes close and does not hold the answer:
     `proxiima://conversation?from=<memory>` reads the conversation on from
     that turn. Example: the turn that matched asks the question, and the next
     one answers it.
   - A memory you already hold: `core_think` walks its provenance (ancestors,
     descendants, episode siblings) page by page. It is not a search.

   Judgment: start with `core_recall`, and search when it names the subject
   but not the detail you need. Example: "how do we deploy" starts with a
   recall; "which release moved to Thursdays" is a search over Facts.
3. **Read what you will rely on whole.** A recall cuts a long `text` (`…`), a
   search body is cut at its cap, and a search without `include_body` shows a
   short snippet. Read the few of these you will act on
   through `proxiima://memories?ids=…` (or `proxiima://memory/{id}`
   where only the single read exists), a Goal through `proxiima://goal/{id}`,
   which answers its current version, or an earlier one through its
   `/versions`. A hit whose `store` is not this one's lies in another store:
   its memory is read the same way, its conversation and its Goal only by a
   session there.
   Judgment: hydrate only those. Why: a
   cut body can drop the number, name or date the answer needs.
4. **Walk down to the Facts under a conclusion.** An Abstraction keeps a
   conclusion and often drops the exact names, numbers and dates of its
   Facts, and a similarity search misses them. For a multi-step or
   detail-sensitive question, read
   `proxiima://memory/{id}/lineage?direction=ancestors&depth=1` of the top two
   or three Abstractions and hydrate the Fact targets of their `origin`
   edges that the search did not return, about five to ten in all. Ignore
   `read` pins: they are what the writer had read, and they ground nothing.
   When time matters, read those Facts in the order they occurred: a later
   Fact may change what an earlier one said.
5. **Name the tool and the day of what was said elsewhere.** In search
   results, `schema_id: "core/utterance-v1"` identifies a turn. Check
   `omitted`. If `turn` is missing, follow the hit's `uri` for that exact
   version before attributing the words. If unavailable, report the gap and
   leave the words unattributed. When your answer rests on a turn, name its
   `tool` and the day from `said_at` in the same sentence. Why: the
   person remembers the conversation, not the memory, and can go back to it.
   Example: "You told Codex on 16 December to renew the passport in March."
   A `null` is not known: leave that part out and do not put `created_at` or
   `occurred_at` in its place, which then say only when the turn was stored.
   Where two turns disagree, the one with the latest `said_at` holds; say what
   it replaced when that matters. Do not save what you read again, and let your
   last message be the whole answer, not a report on the memory. Why: it is
   stored already, and a second note of it loses the tool and the day. A
   conclusion you draw over several memories, or something new the person tells
   you, is not a second note. When the person asks you to save it, or the
   `learn` skill has you write notes from turns, save it.
6. **Say what the memory did not answer.** If nothing found bears on the
   question, say so and carry on without it. Why: a guess presented as a
   recalled decision is worse than no recall. Example: "memory holds nothing
   on the retry policy" beats a plausible policy.
