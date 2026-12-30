# Protocol

The contract is a registered action or resource. MCP and REST project the same
build-time manifest, authorization, typed inputs, and engine operations.

| Discover | Authority |
|---|---|
| Tools and per-action input schemas | MCP `tools/list`, `proxiima://tools` |
| Resources and parameterized reads | MCP `resources/list`, `resources/templates/list` |
| Payload schemas | Live schema resources listed by that server |
| Resource answer schemas | `proxiima://schemas` (`resources`, keyed by URI template), `/v1/openapi.json` |
| HTTP operations and schemas | `/v1/openapi.json` on a REST-enabled host |
| Agent usage instructions | MCP `proxiima://how-to` |

Catalogs are caller-scoped. Discover them on the running deployment; linked
spiices, deployment profiles, and effective tool scope determine the result.
Types, defaults, and limits belong to rustdoc and the generated schemas.

Catalog action rows include caller-visible commands from tagged and argv
dispatchers. An argv command uses its tool's shared argument schema and
description; its per-action field lists are empty because the tool owns its
CLI grammar.

## Owner scope

The host authenticates the bearer and resolves a user through `OwnerAccessPort`
into `OwnerRoles`. `X-Proxiima-Owner` selects one raw owner UUID; it grants no
authority. Reads use the resolved readable owner set. A write selects one owner
and checks its required role at the command boundary. Kind restrictions remain
part of the effective scope.

MCP sessions bind the default owner and authenticated principal at initialization.
A subsequent request with the session ID can omit `X-Proxiima-Owner` and use
the bound owner. A live binding selects the owner, and a supplied header must
name the same owner. Without a live binding or `X-Proxiima-Owner`, an
unconfined ordinary person's own stock OIDC sign-in (without an `owner` claim)
starts in their personal space when the context carries that personal role
([`Proxiima.Transport.oidcDefaultOwner`](ledger.md#transport)); this default
applies equally to headerless `/mcp`, `/v1`, and host `mount_http` calls.
Tokens carrying an `owner` claim (whatever its value), forwarders, and narrowed
contexts receive no personal default. A malformed, conflicting, or unauthorized session or
`X-Proxiima-Owner` header is refused and never falls back to the trusted
default ([`Proxiima.Transport.settleHeaders`](ledger.md#transport), [`Proxiima.Transport.settleCredential`](ledger.md#transport)).
Each request reauthenticates the principal, rechecks access,
and retains the credential's effective owner roles. Selecting a default does
not confine reads or per-call space selection; credentials that
are explicitly confined remain confined. Server-issued memory-space keys are
selectors resolved through the same context. Missing and unreadable entity
references have the same public result. A readable source keeps its pins even
when their target is redacted.

`core_forget` and `core_restore` accept the same optional `space` key as
`core_remember`. Pass a key from `core_memory_spaces` and the memory's UUID
to hide or restore it in that space; omit the key to act in the memory's own
space when the caller writes it. A memory outside the caller's write reach
answers as an absent one does. The key grants no write authority. Both also take
the UUID of a [closed Goal](data-and-erasure.md#a-forgotten-goal).

`memory` is one UUID or a list of up to
[`Proxiima.Query.maxBatchMemoryIds`](ledger.md#query). A list that is too long,
empty or holds something else is refused before anything changes. Then each entry
is forgotten or restored in the order named, in a transaction of its own.
`refused` names those left as they were, each with `why`, and the others are
done. A call that names one UUID fails where that one is refused. After an
internal error some of a list may be done: the same call goes on with the rest and
names the others in `refused`, or for a restore in `already_live`.

`core_decide` takes no `space`: every row it writes belongs to the caller's
own space ([`Proxiima.OwnerAuthority.ownSpace`](ledger.md#owner-authority)). A
sign-in without one it may write to, as one for a group, is not offered the
tool. When `supersedes` names a version a group holds, the answer is a
private decision that `corrects` it, and the group reads nothing new. A call
that cannot be written as given answers `"recorded": false` with one refusal
per item and writes nothing. A decision's `occurred_at` is the time of
the call, unless the turns stored when it looks them up tell when each of its
new sentences was said and the last was said before today: then it is that day,
as its first instant in UTC
([`Proxiima.Decisions.decidedAt`](ledger.md#decisions)). A decision taken in
March and found in May in the stored conversations is one of March. A turn that
arrives later still proves its sentence, and changes no day.

A decision replaces a decision, and a note replaces a note. A `supersedes` of
`core_decide` that names a note, or one of `core_remember` that names a decision of
the space it writes to, fails the call with an `InvalidInput` error. It says what
the named memory is and what to do instead, to a caller who is offered the other
tool and may write there. A decision written without `supersedes` is answered with
`before_you_answer` where the caller is offered `core_remember`: it asks to replace
a note that says otherwise, if there is one. A replay is answered without.

`core_share` hands a decision to a group and takes no `space` either.
`core_preview_share` is the read beside it, a tool with a key of its own. Both
are offered where `core_decide` is: `take_back` acts for the person the request
acts for and needs write in their own space. The preview, `share` and `give`
take the person's own sign-in, one that is neither forwarded nor confined to
one space ([`Proxiima.OwnerAuthority.handsOver`](ledger.md#owner-authority)).
Any other is refused with `needs_own_sign_in` and is told of no group. The
preview writes nothing and answers what a share sheet shows: the group or
the groups to choose from, the statements that go along, the sentences with
`ticked` and what blocks one, and every refusal the share would give. It takes
the same `to`, `give` and `over` as the share, and can leave `to` out to list
the groups. A `share` always names the group the person was shown, also for a
correction, so an admin's move in between shares nothing elsewhere. The group also sees who wrote
each version, with which app and when, and how many sentences each version has;
see [Decisions](decisions.md#a-shared-decision-shows-its-versions-and-withholds-sentences).
`share` needs a role that writes Perspectives in the group and no administration. Its
`give` names exactly the caller's sentences the group has afterwards, so it is
required, also when empty, and safe to repeat. `give` adds one sentence later.
`take_back` removes one from every version of the decision; it asks for no
role there and refuses no sentence. A private correction becomes the group's next
version and the private series is erased with it; `head_moved` names the
version the caller has not seen, and `over` accepts it. The default tool
profile serves the preview, as every declared read, and `take_back`; there a
preview says `not_offered`.
A refusal answers
`"shared": false` or `"given": false` with its codes and writes nothing. A
host decides share and give in its authorization hook
(`AuthzOperation::DecisionShare`).

Goal creation uses the optional `space` selector, defaulting to the session
owner. A decomposition and the edits of an existing Goal resolve the named Goal's
owner when `space` is omitted; an explicit space narrows that selection.
Evidence and the caller's self-Perspective may belong to other spaces the
writer can read; reading the goal grants no access to those memories.
Motivation is explicit: `motivated_by` names exact Perspective versions;
omission leaves a new Goal unmotivated, including in `core_episode_commit`.
`guided_by` records exact Goals that guided a Perspective version. Episodes
remain owner-authorized; Goal guests contribute through derive/interpret.

Session retention is scoped to the authenticated principal, independently of
the selected owner. Opening more sessions can evict only that principal's own
oldest binding; a full global binding store refuses a new principal instead
of evicting another principal's sessions. A valid bearer presenting another
principal's session id receives the same opaque 404 as an unknown or expired
session, and does not refresh or reach that session's protocol state.

The earlier of the bearer expiry and the server's stream lifetime limit starts
the final drain of an authenticated MCP response. The server delivers up to
16 frames that are immediately ready, including any frame returned by a poll
that reaches the deadline. It ends the response at the limit, when a poll
would need to wait for a frame, or when the source ends.

A configured forwarder carries its selected owner in the verified token's
`owner` UUID claim, its `read` ceiling (`none`, `fact`, `abstraction` or
`perspective`), its `goals` access (`none`, `reads` or `works`) and writer
claims `by` (principal UUID) and `via` (session UUID or explicit `null`).
Missing or invalid claims refuse authentication. The owner header may agree
or be absent; it cannot replace the claim. Every session request must also
agree with the current token's claim. The policy role, read no higher than the
claimed ceiling and with no more Goal access than claimed, reaches that one owner:
one the store holds, or a new one an optional `owner_kind` claim calls a
`person` or a `group`, whom the first call registers
([forwarded owner access](host-integration.md#forwarded-owner-access)). The
authenticated subject and session principal remain the forwarder. Ordinary
subjects gain no selection or authority from this claim. The stock host's
vouched owner routes (`POST /retention/erase`, `POST /owner/erase`,
`POST /owner/content-erase`, and `GET /owner/content`) are documented in
[data and erasure](data-and-erasure.md#retention).

Enforcers: [`AuthzContext`](https://github.com/Aquilo-Solution-S/proxiima/blob/main/crates/core/src/authz.rs),
the engine command ports, and PostgreSQL owner RLS. See the
[identity and ownership map](concepts.md#identity-and-ownership) for roles,
nested groups, and use cases, and the
[request flow](host-integration.md#authentication-and-owner-scope) for integration.

## Importing conversation history

Discover `core_record_utterance_batch` in `tools/list`. A host can grant this
tool separately from `core_record_utterance`. Choose one `space` per call.
Each turn becomes its own `core/utterance-v1` Fact, even when the request
mixes conversations.

```json
{
  "turns": [
    {"conversation_id": "garden", "speaker": "user", "text": "When did the peas sprout?",
     "idempotency_key": "garden/41", "observed_at": "2021-04-04T08:20:00Z"},
    {"conversation_id": "garden", "speaker": "agent", "text": "On Saturday.",
     "idempotency_key": "garden/42", "observed_at": "2021-04-04T08:20:02Z"}
  ]
}
```

Pack turns up to the advertised item and byte limits. Count the UTF-8 bytes
of all decoded string values, including metadata and the space key, before
trimming. The HTTP body limit applies separately to the encoded request.
Send the original `observed_at`: a search for a period goes by it, whenever the
turn was stored.

Read `results` in request order. Each entry has the single-turn result shape.
If a turn fails, the error identifies its zero-based index and the transaction
rolls back. After a lost reply, retry with the same keys in the same space,
even if the batches change. Both tools share per-owner utterance keys.
Reusing a key with changed text, speaker or conversation ID conflicts.
Changing only the observation time or language leaves the original intact.
A replay marked `forgotten` leaves the Fact forgotten; one of a `core_goal` write
leaves the Goal forgotten.

Embedding work queues with each new Fact, and with each new version of a Goal
for its title and text, on its configured routes. For the
current owner, read `pending_embedding_jobs` and `failed_embedding_jobs`
on `proxiima://graph` to track the asynchronous backlog.

## Reads and consistency

Reads return committed rows admitted by owner or Goal authority. In a stored
row, `t` identifies one version and `handle` its series. A read of
`proxiima://memory/{id}` names the version `memory` and the series `series`. A
full Goal read (`proxiima://goals?include_text=true`, `proxiima://goal/{id}`,
its versions) names the version `goal` and the series `handle`. A `core_recall`
sketch of a Goal and a Goal write name the version `handle`. The write names
the series `goal_handle`.
`goal`, `prerequisites`, `follows`, `working_goal` and `proxiima://goal/{id}`
take the series of a Goal or a version the caller reads. To change or split a
Goal by a version it must be the latest; by the series, the change is made from
the current one. A repeated request with the same `idempotency_key` answers as
the first did, also when the Goal has changed since
([`Proxiima.Goals.editedVersion`](ledger.md#goals)). A `core_goal` that shares,
publishes or binds answers with the series. Its `memory` is the exact version to
publish, and for a working binding the series or any version of it. A Goal
handle read returns its current head. Read `proxiima://goal/{id}/versions`
for earlier versions. An explicit `space` on a
`proxiima://memory/{id}` read must be readable, including when the memory comes from
another store. When `space` is omitted, only the local route requires read
access to the session's own space.

An answer names an item by its ID alone. `proxiima://memory/{id}` opens a memory,
also one of another store, at exactly that version, and `proxiima://goal/{id}` a
Goal at its current head. A recalled Goal of another store is read there: for a
token that offers Goal reads `read_at_store` says so. For a tool argument that
takes an ID, copy the full hyphenated UUID.

To see why a decision was made, read `proxiima://memory/{id}/why` with the
handle `core_decide` returned. It answers the sentences the decision rests
on, what it replaced and what came of it, each as far as the caller may read
it. A sentence the caller may not read counts in `not_readable` and shows
nothing else. A sentence the caller said and deleted counts in `deleted`, for
them alone. `proven` says that the words stand in a stored turn, not who
said them. The read serves every other memory too, with
`"state": "not_a_decision"` in `sentences`.

A recall, a search and a memory read show a decision of this store with `why`:
this address, filled in. No other memory has the field, and no memory has it for
a token whose scope lacks the resource. Beside it a recall shows in `said` the
sentences the caller may read, in the order said: who spoke and the words, all
together at most [`Proxiima.Query.recallTextChars`](ledger.md#query) characters
and `…` where one is cut.

Before revising or forgetting a memory, read
`proxiima://memory/{id}/impact` with its exact version UUID. For each link,
`source` is the version that relies on `target`. An Abstraction can cite a
Fact as an `origin`, a Perspective can interpret that Abstraction as a
`subject`, and a Goal can name that Perspective in `motivated_by` or cite a
memory as `evidence`. A Goal's `evidence` link comes from the version that
keeps the memory in force; its `declared_by` is the version of the series
that declared it. Follow links back to the starting version to see why
each item merits review. A Goal still names the Perspective version that
motivated it even when the link for that Perspective has `is_current: false`.

The preview follows readable local declarations across live memory versions
and stops at current Goals. It excludes incidental references, session reads
and declarations in other stores. `head_after_forget` gives the newest
readable version that would remain, or null if none would remain. Reading the
preview changes nothing. Forgetting the root leaves downstream items intact.

Use `depth` to bound the number of links along a path. Within that depth,
follow `next_cursor` as `cursor` with the same id and depth until `has_more`
is false. The page `limit` counts links. Each page rechecks visibility, so
restart the preview if the graph changes while paging. On the last page,
`depth_limited` tells you whether a readable link lies beyond that depth.
To continue deeper, start at a memory on the final level.

Single and batch memory reads report the stored `owner` UUID
independently of the writer. Local `space` labels that home owner: `current` for the session's
owner, otherwise its UUID. A Goal-authorized read can report an owner outside
`core_memory_spaces`; the label grants no owner role or write authority. Goal
collaborators select authorized work with `working_goal`. A remote read,
another store's search hit and another store's lineage node or `core_think`
visit report the owner's UUID that store reported as `space`; a remote read
retains the stored payload and a Fact's occurrence time, just as local reads
do. Its `neighbor_edges` and an ancestors walk from it come from that
store, which admits them to the caller as it admits the read.

A recall sketch or turn, a search hit, a memory read and a conversation turn carry
`written_by` with the value `another member, not your user` where somebody else
wrote that memory ([`Proxiima.Query.writtenByAnother`](ledger.md#query)). Its "I"
and "my" are then not the user's, so an agent that reads past it answers with a
colleague's rule or date. It names who stored the memory, not whom it is about, and
`turn.speaker` is the role recorded with a turn: the `user` of such a turn need not
be the caller. The field is absent on what the caller
wrote and on all that stands in their own space, whoever stored it there. It speaks
of that memory alone: a `next_turn` or `person_reply` beside it can be somebody
else's where two people wrote one conversation. A Goal names in `by` who last
changed it, not whose words it holds, so it has no `written_by`, and a
`core_think` visit has none either: read the memory.

A search hit says each thing once. What another field of it says is absent, and so
is a field with nothing to say:

| Field | Present where |
|---|---|
| `by` | the writer is not the owner of `space` |
| `via` | the memory was written through a session that has an ID |
| `series`, `is_current` | the search asked for older versions too (`supersession: all`) |
| `occurred_at` | a Fact happened at another time than `created_at` and `turn.said_at` |
| `title` | the memory has one, and is no turn: a turn begins with it |
| `snippet` | `title`, `body` and `tags` do not say it already; it is the start of the text, without the `title` |
| `body_truncated` | `body` is cut; then it is `true` |
| `tags` | the memory has one |

The owner is `space`: a UUID, or `current` for the owner of the session. A read
of `proxiima://memory/{id}` says `owner`, `by`, `via`, `series`, `created_at`,
the `occurred_at` of a Fact and the whole text. Two times are the same here
within one millisecond.

A lineage node, a `core_think` visit and a `core_recall` sketch carry the same
`space` label, always present, and every memory answer type parses back from
its JSON. It is `null` only when the owner is unknown: a node or visit with a
`status`, or a memory no longer readable. `core_recall` also returns a
top-level `space` naming the selected space of its Perspective and Goal legs
(`current` or the owner UUID, while each sketch's `space` names its own home).
A `query` is asked in the space the request names, and without one in every
space the caller may read. The same search finds and ranks the Goals, by the
words and the meaning of their title and text: a match is a `question` sketch
too, one shared with the caller included, in any state and after the memories.
The question reaches no embedding provider of a space the caller does not read:
a space that only shares a Goal with them is asked with the vector the question
has for a space they do read, where both spaces embed with one model and word a
question for it alike, and by words alone otherwise. At most
[`Proxiima.Query.recallNamedGoalsMax`](ledger.md#query) Goals are shown for the
question, and where `limit` is full they stand beyond it, so an answer can
hold that many sketches more. With `kind: "Goal"` they follow the `subjects`, as
many as `limit` leaves places for. A Goal's sketch says its `state`, except that
of an older version among the `subjects`. The sketch of a memory or a Goal that
the caller can read no more at the last read of the recall is left out. The
packet preserves each leg's order (request order for `subject`, relevance for
`question` with the related memories named below after the matches, newest-first
for `cue_touch` and the other Goals). Its question leg leaves out the memories of the schemas whose contracts
declare them out of recall, among them raw conversation turns, which it answers
[apart](#conversation-turns-stand-apart).
A `core_recall` sketch also carries a search hit's `created_at` and, on a Fact,
always its `occurred_at`; a Goal's `created_at` is what Goal reads call `changed_at`.

A note that changed a matter is often near the note it changes and not near the
question. So a recall asks once more with the words of each of the first
[`Proxiima.Search.laterMemoriesOf`](ledger.md#search) memories it found that keep
their place, in that memory's space, and gives at most
[`Proxiima.Search.laterMemoriesMax`](ledger.md#search) of its places, the last
ones and never more than half, to memories newer than one of them and near to it.
They stand after the matches, the nearest first, and are `question` sketches too;
one that matched the question as well stands only here. A Fact's time is when it
was observed. A recall with `limit` 1 has no place for them and one with `kind`
`Goal` shows no memories: neither asks for them. If a space of the recall could not
be asked by vectors, or this second question fails, the matches keep these places
and `degraded_to_lexical` is `true`.

What the best memory names, another one often says more about, and the question
does not name it: "the van is booked through Oskar", "Oskar only reads text
messages". So a recall also searches its spaces for the names in the best
memory that the question does not hold, words with a capital letter or a digit
from 0 to 9 (`or` aside, which a search takes for its own word),
where a rarer one counts more and one with a sign inside, as `atlas-42`, is
found by a part of it too; a piece of a longer word is no name. It gives at most
[`Proxiima.Search.sameNamesMax`](ledger.md#search) places to what it finds, after
the newer ones and with them never more than half. This needs no vectors. In a
script without capital letters it looks only for what holds a digit.

Related memories take their places also where fewer memories match than `limit`:
such an answer can hold more than the matches, never more memories than `limit`.

Where the host connects other stores, a recall with a `query` asks each of them
too, all at once and beside its own search. Each answers with its own
`core_recall`: it embeds the question by the routes of its own spaces, and finds
what the caller may read there, Goals and related memories included. Its
`question` sketches stand among those found here by rank and carry the store's
number in `store`: at most half of `limit` (rounded up) and, where `kind` is not
`Goal`, up to four Goals beyond it. What it would show for another reason, such
as an open Goal the question does not name, is left out. The `space` of such a
sketch is the key that store gives the space. Its turns join
`conversations` by their time. They come on top: a memory found here gives no
place to one of another store. A store that does not answer in time is named in
`unanswered` as in a search, and `inventory_unanswered` means the same. `stores`
picks the stores to ask, and as in a search it refuses one that cannot be
listed. Without this store among them nothing of it is shown but the `subjects`
and what belongs to them, which are always looked up here. A recall that names a
`space`, or has `subjects` alone, asks this store only and refuses another one in
`stores`. `proxiima://memories?ids=…` reads a memory of another store whole; the
rest of its conversation or of a Goal is read in that store.

When question matches fill the packet, the first eligible Goal motivated
by an explicitly supplied current Perspective can take the last question
slot, unless a Goal the question names stands there. The remaining matches
keep their relevance order. For example, with one such Perspective and a limit of two, recall returns the Perspective
and its Goal. A subject or a `cue_touch` Perspective keeps its place.

Pagination uses an opaque cursor bound to the read's filters. Memory recency
uses the [selected clock](#search-across-stores) (`observed` by default),
with `t` breaking ties. For ingestion checkpoints, set `time_basis: "created"`
so `since` uses `created_at` even for backdated Facts.
Goal pages use `(handle, t)`, so changing an Active Goal to Paused
keeps its series on the same side of the page boundary. Concurrent writes
can change later results.
Lexical searches and hybrid searches that degrade completely to lexical emit
stateless cursors bound to the lexical execution plan that continue on any
replica without re-calling the embedding provider (even after restarts or
provider recovery). Vector-scored searches
(`semantic`, or `hybrid` with at least one vector lane) bind their cursor to a
continuation plan the store keeps for every replica, so later pages continue
on any replica and reuse page one's exact query vectors without re-embedding.
The store keeps a plan for a while after page one or the last page that
continued it, and a bounded number and size of plans, dropping the least
recently continued first ([`Proxiima.Search`](ledger.md#search)); a cursor
whose plan is gone answers that it expired (repeat the search without the
cursor). An Owner whose lane degraded to lexical on page one
stays lexical on later pages, so its route gateway failing or recovering
neither fails nor rejects the cursor; a vector lane's route moving rejects it,
and that lane's gateway failing, or lagging the revision another replica's
model move recorded for its Owner, is retryable with the same cursor. A purge
of a lane Owner's vectors since page one expires the cursor, even when the
Owner's route names the same space again: repeat the search without it.

Goal state selection is a union. Fact reads can select references to any
readable version of specified Goal series, intersected with other filters.
Unreadable and absent series both match nothing. Pin traversal follows stored
declarations; similarity influences retrieval scores only.

The publication outbox is the host change channel. It captures listenable
Facts in their write transaction and delivers them at least once to host
intakes. Delivery is separate from the client response; consumers deduplicate
by event identity. Host routing and execution stay in the host. See
[host integration](host-integration.md#fact-publication-outbox).

## Reading one conversation

`proxiima://conversation` returns the turns of one conversation in the order
they were said, oldest first: by occurrence, then by admission, which keeps
the parts of a long turn in order. A turn sent without a time takes its place
by the time it was stored. There are two ways in:

- `?from=<memory>` names a turn, takes the conversation and space from it and
  starts there, that turn included.
- `?id=<conversation_id>`, with an optional `space`, starts at the beginning.

The query is percent-decoded once, so write `&` as `%26` and `%` as `%25`;
`+` stays `+`. A page holds 20 turns, or `limit` up to 50; follow
`next_cursor` as `cursor` while `has_more` is true. A page can hold fewer
turns, or none, and still say so: a turn forgotten during the read is left out.
A turn stored late with an earlier place is missed by a reader who is already
past it. Either way in needs read access to the space: a turn that a Goal
publishes to a guest does not open the rest of its conversation. A conversation
with no readable turn answers an empty `turns`. The read covers this store.

In a search hit, `schema_id: "core/utterance-v1"` identifies a conversation
turn even when the page size limit leaves out `turn`. Check the page's
`omitted` for details: for a token that permits a single or a batch memory read
it names the address of the exact version with its full `turn` metadata.

Conversation reads include this `turn` object, as do reads by handle and
batch reads of turns from this or another store.

```json
{"speaker": "user", "conversation_id": "codex/0198c2f4-6d1e-7a3b-9c55-2f4e8a1b7d90",
 "tool": "codex", "said_at": "2026-12-16T09:04:00Z"}
```

All four members are present. `tool` is the listed tool that the ID names
before its first `/` ([`Proxiima.Memory`](ledger.md#memory)), and `said_at`
the time sent with the turn. `null` means not known. Other reads, such as a
lineage, show a turn's words without it. `created_at` is when a turn was stored.
`occurred_at` of a turn sent without a time shows that same instant. A recall
leaves the `conversation_id` out of `turn`: it would be about a fifth of the
answer, and `?from=<handle>` opens the conversation without it.

## Conversation turns stand apart

A `core_search_memories` with a `query` that names no `schema_id` answers the
turns it matches in `conversations`, not in `memories`. The memories are the
ones the same search finds when no turn is stored: the turns are left out
before a candidate place is spent
([`Proxiima.Search.ranked_turn_spends_no_candidate`](ledger.md#search)).

```json
{"memories": [], "conversations": {"turns": [], "has_more": false}}
```

| Request | Turns stand in |
|---|---|
| a `query`, no `schema_id`, first page | `conversations`, at most 8 and at most `limit` |
| the same, a later page | nowhere: the first page answered them |
| `schema_id: "core/utterance-v1"` | `memories`, paged |
| no `query` (a listing) | `memories`, so a listing stays the exhaustive read of a time window |
| another `schema_id`, `kind` or `tags` that no turn has, or the turns' schema in `exclude_schema_ids` | nowhere |

`conversations` is absent wherever the table does not name it. `turns` holds
hits in the shape of `memories`, in the request's `order`, and `has_more` says
that more turns matched than are shown.

`core_recall` with a `query`, and with `kind` omitted or `Fact`, answers
`conversations` too: the best matches as sketches with `handle`, `space`,
`sketch` and `turn`, newest first, those without a known time last. It shows at
most `limit` of them, and never more than
[`Proxiima.Search.recallTurnsMax`](ledger.md#search). It
reads a few matches for each place. One that says again what the same speaker of
the same owner says in a better one is chosen only after those that say
something else, so a question asked on many days leaves room for its answer. A
sketch is the start of what was said or, of a longer turn, the passage nearest to
the question, so search before relying on one.

`other_words` is the same question once more, in the words people may have used
when they said or noted it. Each of the
[two wordings](ledger.md#search) is asked in every way a `query` is, for
memories, Goals and turns, and what they find stands in turn: the best match of
the `query`, the best one of the other words, then the second ones, each once.
Where the host serves a
[second ranking](operate.md#second-ranking-of-a-recall), it orders each of these
lists anew, by how well a text answers the `query` and by its place in this order.
They share the places one wording has, so the answer grows no longer. The related
memories and later turns below belong to the first ones of that order. Without a
`query` the other words are the query.

An answer of `core_recall` to a question ends with `before_you_answer` where the
caller may store a note and `kind` is omitted or `Fact`: a sentence that asks the
agent to store what the user has just said and no hit holds. Where it shows an
open Goal of this home and the caller is offered `mark_achieved`, `abandon`,
`pause` or `modify` of `core_goal` for its owner, another one asks to bring that
Goal up to date if the user's message ends or changes it. A program can ignore
both. The answers of other homes bring none of their own.

A talk that changed a matter often shares no words with the question, only with
the talk that settled it first. So a recall asks once more with the words of the
best turn it found, in that turn's space, and adds at most
[`Proxiima.Search.laterTurnsMax`](ledger.md#search) turns that were said later
and are near to them, one of each talk it does not show already. They stand
beside the `limit`, among the others by their time. A best turn whose time is not
known brings none. If a space of the recall could not be asked by vectors, or the
second question fails, they are missing and `degraded_to_lexical` is `true`.
Beside them stand at most
[`Proxiima.Search.namedTurnsMax`](ledger.md#search) of the turns that a shown one
names in `said_later_near_this`, nearest first and again one of each talk it does
not show already. Conversations that share a message, as a fork shares what it
copied, are one talk. Another store that is asked counts its own turns.

A recall's other `sketches` show a memory by a short `sketch` and by its own
words in `text`: the start of them,
[`Proxiima.Query.recallTextChars`](ledger.md#query) characters, or of a longer
text the passage nearest to the question in meaning, at most
[`Proxiima.Embeddings.passageChars`](ledger.md#embeddings). `…` stands where
words are left out, so a text that begins with it is shown from within. The start
is shown where no passage is known: of a text not embedded in passages yet, of a
Goal read through a share of it alone, and of every text of a store that keeps
its vectors in a host's index. A Goal's `text` is of what it asks for. `text` is absent where `sketch` says all of it. A memory
that was forgotten before a recall reads the memories it shows is left out.

For a revised memory, `earlier.text` shows the start of the previous version.
Only live versions the caller can read count. Without one, `earlier` is absent.
The optional `earlier.read` links to earlier versions, newest first, up to
[`Proxiima.Query.earlierVersionsMax`](ledger.md#query). It requires batch read
access here. For a connected store, recall rebuilds the link only if that
store supplies `proxiima://memories?ids=…` with a nonempty list of its own
hyphenated UUIDs within that bound. The only other parameter allowed is
`version=exact`. Without a usable link, the sketch keeps the earlier text.

In recall and `proxiima://goal/{id}`, a Goal's `earlier` shows the previous
`title` or `text` where either changed. A state change alone does not count.
For a local Goal, `earlier.read` links to all its versions when the token
grants that read. Recall omits `earlier.read` for a remote Goal. Read its
versions in the store that holds it.

A turn's `since`, `until` and recency are the time it was said, unless
`time_basis` is `created`. One sent without a time was said on no known day: a
search with a `query` finds it only
without a window, and with `order: "recency"` puts it after every dated turn
([`Proxiima.Search.standsAfterDatedTurns`](ledger.md#search)). A listing puts it
on the day it was stored.

A turn a `query` finds, in `memories`, `conversations` or a recall, carries
`next_turn`: `speaker` and `line`, the first line of the turn after it in its
conversation, so that a found question shows its answer. It is the next turn a
read from the hit would list: a forgotten one is passed over. It is absent
when no readable turn follows, and where the caller does not read the turn's
space. Where that turn is the agent's, `person_reply` is the first line of the
next one the person said: a decision often is their answer to a suggestion. A
found turn of the agent also carries `replies_to`, the first line of what the
person said last before it: an agent's "done, it is Sundays now" is often what
matches, and the person's words before it are what was decided. A search shows
neither of these two on a hit from another store.

A recalled turn also carries `said_later_near_this`: `said_at` and `line`, the
first line, of the turn that was said later in another conversation and lies
nearest to it in meaning. Two talks on one matter seldom name each other, and
the one that changed it often shares no words with the question. So the older one
says where the newer one stands. It can be any turn the recall read: where the
recall does not show it, `handle` names it too. Near is measured against the
recall's own turns: closer than
[`Proxiima.Search.saidLaterPercent`](ledger.md#search) percent of the median
distance of those it shows, over the pairs that could name each other. A turn
stands for the mean of its own vector and those of the lines above. The field is
absent where no later turn is that near, where the database holds no vectors of
the turns or the question could not be asked by vectors, and between turns of two
embedding models or two stores. It says that the later turn may have changed the
matter, not that it has.

A tool that forks a conversation copies its turns into the new one. A search
with a query and a recall show such a message once on each page, by the turn
stored first of those on it, and name the others in `copies`, a search as
`{memory, conversation_id}`, a recall by their handles. Two turns are
one message only when owner, tool, speaker, text and time said agree, tool and
time are known, and the conversations differ
([`Proxiima.Query.sameMessage`](ledger.md#query)). Two equal remarks in one
conversation stay two. A page of a search that names the turns' schema can
therefore hold fewer hits than its `limit`; `has_more` says whether another
page follows, not the count.

## Search across stores

`core_search_memories` defaults to relevance with a `query`. Omit `query` to
list memories newest first without embedding or text matching. A listing
accepts only recency order. Follow `next_cursor` for the next local page and
check `omitted` for how to retrieve details left out of the answer.
If `omitted` reports the relevance depth limit, restart without `cursor`
and narrow the query or set `order=recency`.
`exclude_schema_ids` removes schemas before the page limit for listings and
query searches, including searches of other stores. See the
[live catalog](#protocol) for arguments and defaults.

Search bounds (`since` and `until`, inclusive) and recency go by the day a
memory is about: a Fact's `occurred_at`, and for an Abstraction or Perspective,
which has none, the time its version was stored
([`Proxiima.Query.clockTime`](ledger.md#query)). An observation made on Tuesday
and imported on Thursday belongs to Tuesday, and so does what was concluded on
Tuesday. With `time_basis: "created"` everything goes by the time it was
stored, so a reader can take up what was stored since it last read. A hit
says both where they differ. Head selection and relevance scoring keep their
existing meanings.

Bounds accept up to nine fractional digits. A window
between two stored microseconds contains no observations. Use the same
time basis when continuing a page. Equal timestamps
are ordered by version UUID, newest first. A window describes
when the events occurred. It cannot reconstruct what a caller knew then.

For an exhaustive time window, omit the query and list by recency. Semantic
and hybrid searches sort the candidates available within their ranking
windows. For either time basis, a semantic search ordered by recency keeps
the same candidate limit across pages, even if the page size changes.

An other-store search carries the caller's filters and requested mode through
`RemoteSearch`. Each store resolves its own embedding availability and returns
`RemoteSearchResult`, including whether it fell back to lexical even when it
found no hits. The merged answer reports a fallback if any answer did.
A search that answers `conversations` asks each store twice, once without the
turns' schema and once for it alone. Each store must supply `turn` for every
conversation turn in `RemoteSearchResult`, along with any `copies` it joined.
Copies are joined only within a store. If a store omits `turn`, the search
drops that hit and lists the store in `unanswered`.
It also lists a store whose turns took places of its memories because the
request's own `exclude_schema_ids` left no room to leave the turns out.
To fit the merged page, the search may omit `turn` while keeping an
authorized `next_turn`.
Requested bodies and one-hop edges are returned for other stores' hits as for
local hits; a store that cannot serve them is listed in `unanswered`. Another
store's edges stay only while they touch one of its own hits on the merged page,
or a copy that hit names.

A store that cannot honor the request returns `UnsupportedSearch`. The search
reports it in `unanswered` as `{store, why}` without a retry that drops filters.
A timeout appears there as a deadline error. The search shortens the error
text in `why` only when needed to fit the page. Recency orders the
combined candidates newest first before the result limit. Other stores answer
only on the first page. Follow `next_cursor` for local hits displaced by
other stores, even when the first page contains only remote hits. A listing
that skips its newest memories asks this store only.

When other stores are wired but their list does not answer (it failed or timed
out), a search that names no store returns this store's hits with
`inventory_unanswered: true` and `unanswered: []`: other stores' hits are
missing, so retry for a complete page. A search that names another store fails
retryable with `store_unavailable`; one that names only this store runs as
asked.

## Writes

Typed payload registration fixes each schema's kind, references, validation,
sidecars, and listen declaration. A Fact receipt proves admission, not external
truth. Source ingestion deduplicates using its owner, source, and ingestion
key; keyless admissions mint a new version. An `idempotency_key` names one
request: the same key with the same content replays and returns the same
handle; with changed content it fails with `idempotency_conflict` naming
that handle. Resend it unchanged to replay, or use a new key for a new write
and, where the refused tool or item takes `supersedes`, name the handle there to
revise it. See the [admission rules](ledger.md#admission) in `Proxiima.Admission`.
`core_fork`, and `core_derive` with `working_goal`, are the exceptions: they
read what the call names before the key is judged, so their repeat is refused
once a memory it names was forgotten.

`supersedes` names any live version of a series and the new version becomes the
head. With `if_head: true` beside it, the write is admitted only while the named
version is the head. Otherwise nothing is written and the answer is a conflict
that names the head as `existing`: over MCP a result with `isError: true` and
the code `head_moved`, over REST `409` with type `head-moved`. A repeat with its
`idempotency_key` replays even when the head has moved on; `core_interpret`
takes no key, so its repeat is refused and `existing` can be the version the
first call wrote ([`Proxiima.Memory.revisionAction`](ledger.md#memory)). In
`core_episode_commit`, a flagged item on a series that an earlier item of the
same call revised is refused as invalid input without `existing`, because that
head rolls back with the call.

An episode or explicit `UnitOfWork` commits its declared operations atomically.
Authoring derived content carries declared-input provenance. An interpretation
Perspective declares references without claiming a derivation. No operation
writes an independent edge.

Goal resources expose `motivated_by`; Perspective reads expose `guided_by`.
Both name exact versions, with unreadable targets omitted from these role
fields. A goal-change Fact is no pin target
([`Proxiima.Goals.changeFactRead`](ledger.md#goals)): a write that names
one as an origin, a reference, a fork anchor or Goal evidence, of this store or
another, is refused, and a certified read of one is not kept. Pins of another
store are read again where a fork copies them; a Goal revision reads only the
evidence it supplies and copies none. A schema migration, which cannot read
them, keeps them only on the original row. A page cursor names no erased
or unreadable target other than one the request named
([`Proxiima.Edges.TargetProjection.named`](ledger.md#edges)). Generic memory-source edge traversal includes Perspective guidance;
Goal-owned motivation is read through the Goal resource. Owner export keeps
the stored declarations, including historical assignments.

`proxiima://goals{?state,space,limit,cursor,include_text}` lists readable Goal heads across
accessible spaces (including guest-shared goals), optionally filtered by a
comma-separated `state` union and/or a `space` key where the caller holds an
owner role (`current` or an owner UUID from `core_memory_spaces`). The default
list is compact. Add `include_text=true` for full rows with prompt text,
evidence, readiness and the version UUID needed for edits.
`proxiima://goal/{id}` and `proxiima://goal/{id}/surroundings` also name the
Goal's children, bound work, dependents (the Goals whose current head waits
on it as a prerequisite) and follow-ups (the Goals that follow it up), each as its series `handle` and the readable `head`
version to read it by; their fields are in the answer schemas
(`proxiima://schemas`).

`proxiima://goal/{id}/surroundings` reads one hop in both directions around
the current head. Explicit `version=head` has the same effect. Set `depth=2`
through `8` to go further along dependencies, evidence, motivation, guidance
and memory pins. The memories that name any version of the Goal are listed, and an edge's
`target` is the version the memory named; an earlier version is a node at
distance 0, and its own declarations are not listed. The read reports distances
from the Goal and pages the declarations without a client-side walk. Other-store
memories are leaves read there as the caller. Unreadable leaves contribute only
an anonymous count; an unanswered store is reported separately. Its continuation
identifies the read and position, never an unreadable endpoint. Like other
pages, later calls see current data rather than a retained snapshot.

Goal lifecycle actions append a later version: `start` claims an Active goal
as InProgress, `release` returns an InProgress goal to Active, `pause` takes an
Active or InProgress goal, `resume` a Paused one, and `abandon` an Active,
InProgress, or Paused goal in one write, so a paused goal never becomes Active
on its way out; `mark_achieved` takes an Active or InProgress goal. Over REST
they are `POST /v1/tools/core_goal/start`, `/release`, `/pause`, `/resume` and
`/abandon`. Both closing actions refuse a Goal while a
decompose child is open, with `InvalidArgument` on `goal` and the message
prefix `goal has open children: ` followed by the open children's current
version IDs in child series handle order. A Goal can close once none of its
children are open, including when they are all Abandoned. `abandon` and
`mark_achieved` take an optional `reason`, 1-1000 trimmed characters, stored
with the version they write as the `note` of its change; it is never evidence.

`modify` writes a later version with what it names. An omitted `schema_id`,
`title` or `text` is that of the exact version it edits, and a request that names
no field is refused. A schema with a `body` of its own needs the whole `body`
each time, since a Goal read does not show it, and a version from before versions
stored their text needs a `text`. A `schema_version` left out is the one registered
for the schema.

Use `proxiima://goals?include_text=true` to list full Goal rows. Each full
row's `may_mark_achieved` says whether the caller may mark that version achieved
now: it is the series' head, Active or InProgress, no child is open (hidden
and paused children included), and the caller administers the space or holds
a current Goal grant that works the Goal
([`Proxiima.Goals.completionOffered`](ledger.md#goals)). `false` gives no
reason and no count. It grants nothing: `mark_achieved` checks again where it
commits.

A Goal's `prerequisites` name other Goals of its space, each by its series or
any version the caller reads, that must be Achieved before it can `start`. `set`, each decompose
child and `modify` declare them; a `modify` that omits the field keeps the
list, `[]` clears it, and every lifecycle action carries it. A declaration
names only an open or Achieved series other than the Goal's own
([`Proxiima.Goals.prerequisiteDeclarable`](ledger.md#goals)), closes no
cycle through prerequisites and decomposition, so a child cannot wait on its
ancestor, and names no descendant of the Goal
([`Proxiima.Goals.prerequisiteRelationAdmitted`](ledger.md#goals)). A Goal
audience's `modify` keeps the list and cannot supply one. Reads show the readable `prerequisites` and the Goal's `readiness`
from their current heads: `Ready` when all are Achieved, `Waiting` while one
is open, `Blocked` when one is Abandoned or unreadable
([`Proxiima.Goals.prerequisiteReadiness`](ledger.md#goals)). `start` is
refused unless the Goal is `Ready`, with the message prefix `goal
prerequisites are not achieved: `; a Goal audience's `start` reads the
prerequisites as its reads do, so one it cannot read keeps it `Blocked`. An Abandoned prerequisite stays until a
`modify` removes it. `mark_achieved` does not wait on prerequisites.

A `set` may name in `follows` an Achieved Goal of its space that the new Goal
follows up
([`Proxiima.Goals.followDeclarable`](ledger.md#goals)); anything else is
refused with the message `follows must name an Achieved goal of this space`,
which does not say whether such a series exists. Every later version keeps it
and none can change it ([`Proxiima.Goals.followRevision`](ledger.md#goals)).
An owner import and a schema evolution hold the heads they leave to the same
rule and are refused whole otherwise; an evolution carries a follow-up to the
series its Goal moves to, in its rows and its replay alike.
It waits on nothing and starts, grants, reopens or grounds nothing. Reads show
`follows` and the reverse `follow_ups` only where the caller reads both Goals
([`Proxiima.Goals.relationShown`](ledger.md#goals)).
Pause takes a required non-blank `reason` (the caller's words for why, stored
with the version it writes) alongside `pending: keep|discard`, an instruction
for the host's queue. The host decides how to execute that instruction; Proxiima
persists intent, reason, and state. Hard deletion uses the explicit host or
spiice-scoped inverse paths in [data and erasure](data-and-erasure.md).

Caller scope names exact command/action and resource keys. A deployment's
served surface always includes declared reads and core resources; that does
not add keys to the caller. Resource templates use their template key rather
than a concrete URI, and the guide requires `resource:how-to`. MCP and REST
listings and invocation apply the same combined policy and owner-role checks.

## REST projection

Both the host's `rest` Cargo feature and its runtime REST switch must be on.
The shared authentication layer protects MCP and `/v1`. The stock Docker build
serves MCP; build a REST-capable host explicitly when needed.

| Route shape | Behavior |
|---|---|
| `GET /v1/tools` | Caller-visible tool catalog |
| `GET /v1/tools/{tool}` | Tool metadata and schemas |
| `POST /v1/tools/{tool}` | Flat call, including dispatcher `action` |
| `POST /v1/tools/{tool}/{action}` | Narrowed action call |
| `QUERY` on a read-only tool/action | Read with JSON body; `POST` also works |
| `GET /v1/resources/…` | Generated resource read |
| `GET /v1/openapi.json` | Generated OpenAPI contract |
| `GET /v1/how-to` | Caller-scoped guide |

Resource URIs map from `proxiima://x` to `/v1/resources/x`; template arguments
become path or query parameters. The instructional `proxiima://how-to` resource
also answers at `/v1/how-to` when its caller key is admitted. Tool and action
`ToolEffect` declarations choose allowed methods. A whole-dispatcher `QUERY`
that selects a write returns `405` with the selected action's `Allow` header.
The `proxiima://tools` catalog exposes each registered tool's reach as
`open_world`. OpenAPI tool operations expose it as `x-proxiima-open-world`.

A narrowed action route injects `action`; including it in that route's body
is invalid even if the values agree. Unknown actions return `404`. The
generated action schema supplies the request shape; REST does not maintain a
second schema registry. Responses carry `Cache-Control: private, no-store`.

REST call context is header-borne: bearer, selected owner, optional
`X-Proxiima-Model-Id` and `X-Proxiima-Self-Perspective`, and `User-Agent`. A trusted
model identity bound by the host outranks a caller label; a conflicting label
is refused. Forwarded authority is available only through the host's explicit
forwarder policy.

## Errors

Resource parameter errors name the parameter. A read of an unknown resource or
of a missing or invisible entity returns a resource-not-found error. The
negotiated MCP revision controls wire error-code compatibility. Internal errors
redact source chains and credentials. No PostgreSQL or driver sentence reaches
a caller: a constraint refusal names the constraint and its SQLSTATE, a core
SQL refusal or backstop keeps core's own sentence, any other database fault
only its SQLSTATE, and the server logs the full error. An internal error asks the
caller to make the same call once more, since most are over by then, such as a
lost database connection. A write that failed so is hardly ever stored. Where it
is, its `idempotency_key` keeps the repeat from storing it twice, as
[Writes](#writes) describes; for one without a key the answer says to look first.

PostgreSQL stores U+0000 in neither `text` nor `jsonb`. A tool argument
holding it in any string or key is refused as invalid input naming the string's
JSON Pointer, before the tool runs; strip or skip it. A host writing through
the engine directly gets the same class, without the pointer, from the
database's refusal, and nothing is written.

A tool that ran and failed answers MCP's tool-execution error, not a JSON-RPC
error: a result with `isError: true` whose content is the tool's own text. A
typed tool returns `ToolError::Failure(text)`; a host tool answers
`ToolReply::Failure` or `ToolReply::StructuredFailure`. Proxiima neither
redacts nor rewords that text. REST answers a tool failure as `422` with type
`tool-failure` and the text as `detail`.

Arguments a tool refuses are answered the same way, so the model can read the
reason and correct the call: arguments that do not parse, that are refused
before the tool runs, or that the tool refuses with `ToolError::InvalidInput`,
and a reference to a memory or another entity that is missing or invisible. A
blob over the store's cap adds `{"code": "blob_too_large", "max_bytes": N}` to
the result's `_meta` under `dev.proxiima/error`.

So are four refusals of a well-formed call that other arguments mend. The text
says what to change, and `_meta` holds under `dev.proxiima/error`:

| Refusal | `dev.proxiima/error` |
|---|---|
| A source of a kind the new memory may not be made from | `{"code": "layering_violation"}` |
| A request key that already names other content | `{"code": "idempotency_conflict", "existing": "<handle>"}` |
| A revision with `if_head` of a version that is not the head | `{"code": "head_moved", "existing": "<handle>"}` |
| A semantic search of spaces it cannot search by meaning | `{"code": "spaces_unsearched", "unsearched_spaces": [...]}` |

`existing` is left out where the version is not known. An unknown tool
(`-32602`), a malformed request, a refused authorization and every other
`ToolError` stay JSON-RPC errors
([`callFailureAnswer`](ledger.md#tool-surface)). REST keeps its own status for
each, listed below.

A successful tool that sends content blocks beside its object, such as an
image or follow-up `resource_link` blocks, answers
`ToolReply::StructuredWithContent`. It may declare an output schema, which
describes the object ([`replyWithOutputSchema`](ledger.md#tool-surface)). MCP
sends the object as `structuredContent` and as a text block, then the blocks.
JSON-only surfaces answer the object without the blocks.

REST returns `application/problem+json`: machine-readable `type`, `title`,
`status`, safe `detail`, and request `instance`. Its exhaustive variant map is
[`rest/error.rs`](https://github.com/Aquilo-Solution-S/proxiima/blob/main/crates/proxiima-server/src/rest/error.rs).
The listener's own refusals in front of every route (Host, Origin, CORS
preflight, body size, bearer, owner selection, MCP session) are the same
problem documents, identical on `/mcp`, `/v1` and host-mounted routes; their
`type`s are in
[`problem.rs`](https://github.com/Aquilo-Solution-S/proxiima/blob/main/crates/proxiima-server/src/problem.rs).
The listener refuses an over-limit declared `Content-Length` before
authentication and bounds streamed bodies as the route reads them.
A `401` also carries its `WWW-Authenticate` challenge. An `auth-unavailable`
response carries `Retry-After` so clients can retry with the same bearer.
Under `/v1/`, a path
no route matches is a `404` problem and a method a route does not serve a
`405` problem with `Allow`; paths outside `/v1/` and `/mcp` keep the host's
own fallback.

| Failure class | HTTP status |
|---|---|
| Missing or invalid bearer | 401 |
| Bearer verification or owner binding could not finish (`auth-unavailable`, retryable) | 503 |
| Insufficient authority; refused Host, Origin, or owner selection | 403 |
| Missing or invisible entity / route; unknown or expired MCP session | 404 |
| Invalid input or unknown schema; malformed Host or CORS preflight | 400 |
| Tool input requires unchanged admission (`input-not-admitted`) | 400 |
| Idempotency, moved-head, storage, or suppression conflict; a host's holder or space cap refused the write (`holder-cap-memories`, `holder-cap-cited-bytes`, `space-cap-memories`) | 409 |
| Request body over the listener's limit | 413 |
| Layering violation | 422 |
| Tool failure (`tool-failure`, the tool's text) | 422 |
| Missing capability or publication capacity exhausted | 503 |
| Another store did not answer (`store-unavailable`, retryable) | 503 |
| Semantic search could not search its spaces (`spaces-unsearched`) | 503 |
| MCP session limit reached (`session-limit-reached`, retryable) | 503 |
| Internal/deployment failure | 500 |

A write a host's holder or space cap refuses fails over MCP with JSON-RPC
`-32600` and `error.data` `{"code": "holder_cap_memories"}`,
`{"code": "holder_cap_cited_bytes"}` or `{"code": "space_cap_memories"}`
(REST `409`, type `holder-cap-memories`, `holder-cap-cited-bytes` or
`space-cap-memories`).

A semantic `core_search_memories` that can search none of its spaces by
meaning, or that names a space it cannot, is refused with every such space's key
in `unsearched_spaces` (REST `503`, type `spaces-unsearched`). Over
`all_spaces` with another space searched, the result names them in
`unsearched_spaces` instead. When the provider of the spaces it kept then
fails on the query, the refusal still names the spaces it left out and adds
the provider's failure as `provider_failure`; that failure may clear on a
retry.

A memory on another store that the store did not answer for (it failed, timed
out, or answered for a different memory) is never reported as missing: nothing
is known about whether it exists. A single read (`proxiima://memory/{id}`,
derive sources, interpret subjects) fails with JSON-RPC `-32000` and `error.data`
`{"code": "store_unavailable", "store": N}` (REST `503`, type
`store-unavailable`); retry it. The batch read `proxiima://memories` lists such
ids in `unanswered`, beside `missing` (an answered not-found, erased, or
unknown store). A walk names another store's memory only to a caller that
store admitted to it. Lineage keeps an origin it could not read as a node
with no `store`: an erased one has the `memory` and edge target `erased
target` and status `erased`; an unanswered one has `redacted target`,
status `unavailable` and an `unavailable_reason`: `store unavailable`,
`deadline exceeded`, or `origin limit exceeded`; the edge to it repeats
that `unavailable_reason`, so a client can tell which edge leads to a store
that did not answer. An origin its store
refuses the caller, or that no store knows, has only an edge, with the
target `redacted target` and no `unavailable_reason`. The edge to another
store's memory carries its recorded kind: `origin` for a derivation's source,
`reference` for an interpretation's subject, `read` for a memory the host says
the session read (descendant walks from that memory cannot see it). Lineage ancestors and
`core_think` ancestors follow one rule: declared origins (`origin`), declared
payload subjects such as an interpretation's (`reference`), and other stores'
memories as leaves. A lineage page holds at most `limit` edges, other-store
ones included. A page that leaves edges for the next ends on an edge whose
target it names, so its cursor names no other target: it hands trailing
unnamed edges on, and runs past `limit` only when none of its first
`limit` edges has a target it names, through the next one that does. A
page that names an item before the first memory the call's cap on
other-store reads left unread ends before that memory, so that the next
page reads it. In
`core_think` such a memory is a leaf visit with `store` and its `edge`
kind. One it could not read has the `handle` `erased target` or `redacted
target`, no `store`, and the `status`/`unavailable_reason` a lineage node
gets, none when its store refused the caller; a `core_think` page that
continues never ends on it, as a lineage page does not.

Goal evidence (`core_goal` set, modify, decompose children, `mark_achieved`)
may name a memory on another store. The write reads it there as the caller
first, so an unreadable memory is `not_found` and an unanswering store is
`store_unavailable`, both before any write; nothing of the memory is copied.
In `proxiima://goal/{id}` and `proxiima://goals?include_text=true`, the
`evidence` field shows the evidence in force at the returned Goal version
by replaying the series' declarations through that version.
A modify that supplies a list, `[]` included, replaces it; a modify
that omits evidence and every lifecycle change keep it and read no store;
`mark_achieved` adds its list after it. Only a list the write supplies is
read. A listed id is a pointer: opening it is an ordinary read, which may
answer `not_found`. `proxiima://memory/{id}` reads the version
named (`version=exact`, the default); `?version=head` returns the newest
version of its series the caller may read, from this store or from the store
that issued the UUID, and the output's `memory` and `series` say which version
and series that is. The same choice applies to a batch of comma-separated
full UUIDs. Use `proxiima://memories?ids=…` for exact versions or
`proxiima://memories?ids=…&version=head` for readable heads.

Each Goal version reads in `change` what its write did: `kind` (`set`,
`modify`, `decompose_child`, `start`, `release`, `pause`, `resume`,
`abandon`, `achieve`), with a pause's `pending` and `reason` and an achieve's
or abandon's `note`, stored in the version's own row
([`Proxiima.Goals.changeRecord`](ledger.md#goals)), so history needs no
change event and travels with owner export. A version written before versions
stored their change reads `unrecorded`.

`proxiima://goal/{id}/versions{?limit,cursor}` lists a Goal series' versions,
newest first, by its series `handle` or any version UUID. Each is the Goal as
at that version, so its `evidence` is the replay up to it, and
`evidence_declared` pairs each handle, in the same order, with the version
that put it in force (`declared_by`). A version that cites a handle already in
force, as an achieve may, leaves its earlier `declared_by`, so a `declared_by`
equal to the item's `goal` names what entered force at that version, not
everything it cited. It admits the caller as
`proxiima://goal/{id}` does: a version the caller cannot read is not listed,
and a series with none is `not_found`. Its cursor is bound to the series.

Operation-specific schema and error variants remain in code. Retry only when
the operation and its idempotency contract allow it; a transport disconnect
does not prove that a write rolled back.
