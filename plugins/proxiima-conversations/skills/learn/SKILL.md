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

Where `core_search_memories` offers `stores`, name this store alone in every
search below: hits of other stores can push yours off a page, and their marker
is not yours.

1. **Find the marker** of earlier runs: `core_search_memories` with
   `tags: ["learn-marker"]`, `order: "recency"`, `limit: 1`,
   `spaces: ["current"]`. Read the full marker body
   (step 6). `done up to` is the latest `created_at` covered by a finished
   pass. `pass top` means a pass is still in progress. No marker means
   nothing was read yet. If a marker exists but you cannot read it in full,
   report the gap and stop without changing it.

2. **Take one page of turns at a time, newest first, and write what it holds
   (steps 3 to 5) before you ask for the next.** Who reads many pages first
   forgets most of them. `core_search_memories` with
   `schema_id: "core/utterance-v1"`, `order: "recency"`, `limit: 20`,
   `spaces: ["current"]`, `time_basis: "created"`, and `since` = `done up to`
   when the marker has one.
   - Start a new pass without `cursor` or `until`. The first turn's
     `created_at` is the `pass top`. Keep it and `done up to` fixed throughout
     the pass.
   - Resume an unfinished pass with the saved `next_cursor` as `cursor`.
     Repeat the same listing with unchanged filters, including `since` and
     `until` only if used before. The cursor distinguishes turns written in
     the same millisecond. Adding or changing `until` invalidates it.
   - If an unfinished pass has no saved cursor (older markers) or the
     server rejects that cursor, restart without `cursor` using
     `walked down to` as the inclusive `until`. Keep that bound fixed on
     subsequent pages. Recheck repeated turns against existing notes
     (step 4). An earlier cutoff could skip unread turns at the same time.

   Check `omitted` on every page, even when `has_more` is false. A hit with
   `schema_id: "core/utterance-v1"` is a turn. If its `turn` object is missing,
   follow the hit's `uri` to read that exact version before grouping or
   attributing it, even if its text looks complete.
   For a batch read, use the row with the matching `memory` UUID.
   In `turn`, `speaker` distinguishes the user from the agent,
   `conversation_id` groups the turns, and `tool` and `said_at` tell where
   and when it was said. A `null` value is unknown.

   Also read the full text through the hit's `uri` where `body_truncated` is
   `true` and the body shows something to keep or ends before the outcome. If a required read
   has no `uri`, fails or leaves `turn` unavailable, stop before writing
   this page. Report the gap and ask for exact read access if needed.
   Leave the marker unchanged so the next run retries the page.

   Before you write, list in your answer every `conversation_id` of the page,
   one line each, with how that conversation ended: the day, price, name, place
   or person, or the rule. Each such line becomes a decision or a note now. A
   line may say "nothing" only where the conversation settled nothing. Where
   the page cuts a conversation, read one page of its beginning at
   `proxiima://conversation?id=<conversation_id>` (percent-encoded) if
   advertised and write it now too.

   Pass `next_cursor` as `cursor` for the next page. A pass finishes only
   after all pages through `has_more: false` have been processed. Read at most
   8 pages per run and leave the rest of the pass for the next run.

3. **Decide what to keep.** Keep what a later session will need and cannot
   get from the code or a document:
   - every decision, also a small one: a day, a price, a name, a place, who
     does what. A "yes" to what an agent proposed is one. With its reason, and
     what it replaced if it replaced something;
   - a cause that was found, a dead end and why it failed;
   - how the user wants things done, where they said so or corrected the
     agent;
   - where a piece of work stood at the end and what it was waiting for;
   - a promise to someone, with whom and by when;
   - names, numbers and identifiers that will be asked for again.

   Leave out the steps of the work, anything said in passing, and every
   secret or credential.

4. **Look before you write.** Search the notes for the matter
   (`exclude_schema_ids: ["core/utterance-v1"]`). A matter is never written
   twice: a note that already says it stays as it is, also when a turn at the
   edge of two pages or runs comes again. A note that changes is revised with
   `supersedes` and a new `idempotency_key`. You go back in time: what was said
   earlier (`said_at`) never replaces what was said later. Where it tells who or
   what the note is about, or why, and the note does not, revise the note.

5. **Record each decision** with `core_decide`, when it is advertised, without
   asking first. A new rule or a change of the user's own that holds from now
   on or from a date is a decision too, even if they never said "decide".
   `statement` says the decision in one sentence as it holds. `rests_on` names
   the sentences with the choice and its reason, which often stands in an
   earlier turn, each by the `memory` id of its turn as `turn` and a few words
   that stand in it once as `anchor`, without `speaker`: the whole sentence
   around them is kept, sometimes with the ones after it. From a turn that
   holds a secret give the sentence as `said` with `speaker` instead, and never
   one with the secret in it. Put an agent's question before the user's "yes"
   and give the "yes" `answers`, the question's position in the list, counted
   from 0. A decision that replaces a stored one names it in `supersedes`; one
   the user took back is replaced too, by what holds now. Read the turns whole
   first: a refusal names the sentence whose words do not fit. An idea, a wish,
   an open question, a supposition, an exception for one time, a task that was
   only being done, what somebody else decided, a preference about style and
   something already recorded are no decisions.

   **Write each other note** with `core_derive`: `kind: "Abstraction"`,
   `source_handles` = the `memory` ids of the turns it rests on,
   `tags: ["learned"]`. One matter per note. The title uses the words the
   user would search with. An appointment, what the user agreed with others and
   what somebody else decided for them is such a note.

   Put into a statement the day it was decided, and dates into a note: a note's
   own time is the time you write it. Where `said_at` is `null`, say no day.

   A statement and a note are read without their conversation, by somebody who
   asks in other words. Say what the matter is and what each name in it stands
   for: not "Lund is at ten on Friday", but "The interview with Maria Lund, who
   built the church organ, is on Friday the 22nd at ten".

6. **Write the marker** with `core_remember` and `tags: ["learn-marker"]`.
   Never advance past an unread turn, even on the last page.
   When a marker exists, give its `memory` UUID as `supersedes` together with an
   `idempotency_key` you have not used before, such as `learn-marker-` and
   the time now.

   After a finished pass write only `done up to: <its pass top>`. If you
   reach the eight-page cap with more to read, save these lines from the
   last fully processed listing page. Ignore any separate conversation reads.
   - `done up to: <previous value>` if there was one
   - `pass top: <as noted>`
   - `walked down to: <created_at of the last turn>` for recovery
   - `until: <unchanged upper bound>` only if the listing used one
   - `next_cursor: <the page's next_cursor copied verbatim>`

7. **Tell the user** in a few lines what you kept, what you revised, and
   whether the pass is finished or turns are left for the next run.
