---
name: learn
description: Go through the conversation turns Proxiima has stored since the last time and keep what matters as notes. Use when the user asks to learn from, consolidate or remember their conversations.
---

# Learn from stored conversations

The `proxiima-conversations` plugin stores what the user typed and what
agents answered as raw turns: Facts of schema `core/utterance-v1` in the
user's own space (`current`). Later sessions do not read turns first. They
read notes. This skill turns new turns into notes. The server's
`proxiima://how-to` resource documents the tools named here.

Turns may be kept for a number of days only (the `conversations` skill's
`keep`). A note stays when its turns are erased, without its sources, so run
this skill before turns grow that old.

1. **Find the marker** of earlier runs: `core_search_memories` with
   `tags: ["learn-marker"]`, `order: "recency"`, `limit: 1`,
   `spaces: ["current"]`, `include_body: true`. Its body holds up to three
   lines, each with a turn's `created_at`:
   - `done up to`: every turn written up to then has been read;
   - `pass top` and `walked down to`: a pass that is not finished. The turns
     between the two have been read; the turns between `done up to` and
     `walked down to` have not.

   No marker means nothing was read yet.

2. **Read turns in pages, newest first.** `core_search_memories` with
   `schema_id: "core/utterance-v1"`, `order: "recency"`, `limit: 20`,
   `spaces: ["current"]`, `time_basis: "created"`, and `since` = `done up to`
   when the marker has one.
   - A pass that is not finished goes on below where it stopped: add `until` =
     `walked down to`.
   - Otherwise a new pass starts at the newest turn. The `created_at` of the
     first turn you get is its `pass top`.

   For the next page, pass the page's `next_cursor` as `cursor`. The pass is
   finished when a page's `has_more` is false. A page shows each turn's
   `title` and `snippet`, and in the object `turn`, without a full read:
   `speaker` (`user` or `agent`) tells the user's words from an agent's,
   `conversation_id` groups the turns of one conversation, and `tool` and
   `said_at` tell where and when it was said, `null` where that is not known.
   A turn another store holds (its hit names a `store`) carries `turn` too; one
   that could not be read is left out, and `unanswered` names its store. Most
   turns carry nothing worth keeping. Read a turn's full text (search again with
   `include_body: true`, or read `proxiima://memory/{id}`) only where a
   snippet shows something to keep. Read at most 8 pages in one run: a larger
   page does not fit into one tool answer, and the rest of the pass waits for
   the next run.

3. **Decide what to keep.** Keep what a later session will need and cannot
   get from the code or a document:
   - a decision and its reason, and what it replaced if it replaced something;
   - a cause that was found, a dead end and why it failed;
   - how the user wants things done, where they said so or corrected the
     agent;
   - where a piece of work stood at the end and what it was waiting for;
   - a promise to someone, with whom and by when;
   - names, numbers and identifiers that will be asked for again.

   Leave out the steps of the work, anything said in passing, and every
   secret or credential.

4. **Look before you write.** Search the notes for the matter
   (`exclude_schema_ids: ["core/utterance-v1"]`). A note that already covers
   it is revised with `supersedes`, never written twice.

5. **Record each decision** with `core_decide`, when it is advertised,
   without asking first. A new rule or a change of the user's own that holds
   from now on or from a date is a decision too, even if they never said
   "decide". `statement` says the decision in one sentence as it holds.
   `rests_on` names the sentences with the choice and its reason, which often
   stands in an earlier turn, each by the `memory` id of its turn as `turn` and a few
   words that stand in it once as `anchor`: the whole sentence around them is
   kept. Put an agent's question before the user's "yes" and give the "yes"
   `answers`, the question's position in the list, counted from 0. A decision
   that replaces a stored one names it in `supersedes`; one the user took back
   is replaced too, by what holds now. Read the turns whole first: a refusal
   names the sentence whose words do not fit. An idea, a wish, an open
   question, a supposition, an exception for one time, a task that was only
   being done, what somebody else decided, a preference about style and
   something already recorded are no decisions.

   **Write each other note** with `core_derive`: `kind: "Abstraction"`,
   `source_handles` = the `memory` ids of the turns it rests on,
   `tags: ["learned"]`. One matter per note. The title uses the words the
   user would search with. Put dates into the text: the note's own time is
   the time you wrote it.

6. **Write the marker** with `core_remember` and `tags: ["learn-marker"]`.
   When a marker exists, give its handle as `supersedes` together with an
   `idempotency_key` you have not used before, such as `learn-marker-` and
   the time now: the tool asks for a new key with `supersedes`. The body:
   - after a finished pass, one line: `done up to: <its pass top>`;
   - after a pass that is not finished: `done up to: <as before, if the
     marker had one>`, `pass top: <as noted>`, and
     `walked down to: <created_at of the oldest turn read>`.

7. **Tell the user** in a few lines what you kept, what you revised, and
   whether the pass is finished or turns are left for the next run.
