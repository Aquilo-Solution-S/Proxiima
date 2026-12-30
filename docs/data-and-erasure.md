# Data and erasure

Proxiima supplies inverse operations for its declared storage and holds each
owner's retention per schema. The host supplies authorization policy, the
retention clock, obligations, downstream cleanup, and any record of an
operation. The substrate makes no legal-compliance promise.

## Ownership and lifecycle

Every admission belongs to one stable owner. Transfer moves the live admission's
ownership; it does not alter the independent original-owner attribution of a
captured publication. A schema that declares `NotTransferable`, the kernel's or
a spiice's, is refused by the engine and again by the storage transfer, and a
memory's refusal carries the reason its schema declared. Source attribution
selects a source object within one owner, never a global content hash.

| Operation | Effect |
|---|---|
| Supersede | Append a new version on a series and retain prior versions ([`Proxiima.Memory.versionAction`](ledger.md#memory)) |
| Forget | Mark an admission, or [a whole closed Goal](#a-forgotten-goal), forgotten; keep its rows, identity and declared pins |
| Group move | Transfer every memory of a group into its caller's personal space in one transaction, and count what stays ([`Proxiima.OwnerAuthority.groupMoveOrder`](ledger.md#owner-authority)) |
| Owner erase | Destroy the selected owner's declared storage |
| Source-scope erase | Destroy rows attributable to the selected source within one owner |
| Spiice-scoped erase | Destroy whole series of the spiice's own schemas in one owner |
| Owner export | Return the declared exportable surfaces under host authority |
| Owner import | Read an owner export back into a store, history intact, or refuse it by name with nothing written |

The sentences of a decision (`core_decide`) are kept twice. One row follows
the decision to its next owner, and the original stays with the person who
recorded it, together with the turn and the conversation it came from. A
decision that leaves a personal space by a transfer leaves its sentences
behind: the rows that follow it are blanked in the same transaction, and its
new readers learn only how many there are. A decision that leaves a group
keeps the sentences the group had. A share (`core_share`) fills the rows of the
sentences the person ticked in the same transaction, and taking one back blanks
it again in every version, forgotten ones included, and in the search text. The
original has the place in the order said. The rows of a group only count the
sentences it has, so neither they nor an export show where a withheld one
stands. A person's erase deletes their originals, also those of a decision a
group holds, and the decision itself stays with the group. The words the group
had stay in the order it read them in, by the numbers of their rows. The erase
of a group deletes the decisions it holds together with their originals.
A turn stored after the decision proves the noted sentences it holds, also
when the decision was shared in between. The
rows of a group learn of it only where the group has the words.
Forgetting a conversation turn changes no decision: the words it quotes from
the turn stay in its sentences. Erasing one takes them out only when the person
[deleted it](#a-deleted-conversation-and-its-sentences). See
[`Proxiima.Decisions`](ledger.md#decisions).

Forget is not hard deletion. The memory row, its sidecar rows and its sketch
stay in Postgres marked `forgotten_at`; reads hide them, and their search
projection and embeddings are deleted (a [host vector index](host-integration.md#vector-index)
deletes its entry on the next drain pass). A forgotten memory still grounds what was
derived from it, so forgetting the last source of an Abstraction or Perspective is
allowed and the derived memory stays readable. A forgotten memory keeps its
series: a later write under the same key, a changed `core_remember` or
`core_derive`, adds a newer version to that series. Replaying the exact write
of a forgotten version answers with that version and `forgotten: true` and
writes nothing.

`proxiima://memories/forgotten` lists what was forgotten, last forgotten first:
the UUID a restore takes, space, kind, title and when, so that a forget can be
undone in a later session. The title is the one a live memory shows: that of a
short decision is its statement, and an interpretation has none. The list names an
entry only to a caller who reads its space and whose restore would be admitted there
now: by their tools, by their role as it is stored and by the host
([`Proxiima.ForgetRestore.namedAfterForget`](ledger.md#forget-and-restore)).
A host whose `RequestBehavior` shows `core_restore` and refuses its calls in
`handle` has to refuse this resource there too: such a refusal is known only when
the tool is called.
A restored or erased entry leaves the list. Apart from it, a live memory made from
a forgotten one names it by UUID as a forgotten ground, to whoever may read both
([declared inverses](#declared-inverses)).

Restore (`core_restore`) clears the mark: the search
projection is rebuilt in the language the memory was written in, embedding jobs
are queued for the spaces the owner's route names now, and the memory is the
head of its series again unless a newer live version is. Restoring a live
memory with a restorable schema changes nothing. Neither forget nor restore
touches an object store. See [`Proxiima.ForgetRestore`](ledger.md#forget-and-restore).

### A forgotten Goal

`core_forget` with the UUID of a Goal, its `handle` or any version's, hides the
whole Goal: every version, its search text, its vectors and its sketch, and to
its guests the memories they read through it. The `core/goal-change-v1` Facts
that tell of it go with it, because the one of a pause holds its reason; none of
them comes back alone. The Fact that closed it holds no word of it and stays.
What refers to the Goal shows it as a Goal the reader cannot read, and its
children stay listed. `core_restore` brings back all of it, with the grants as
they then stand.

Only an Achieved or Abandoned Goal is forgotten, and none that an open Goal
[waits on](ledger.md#goals): each refusal names the next step
([`Proxiima.ForgetRestore.goalForgetAdmission`](ledger.md#forget-and-restore)).
Whoever works the Goals of its space and writes its Facts may do both
([`Proxiima.OwnerAuthority.goalForgetAdmitted`](ledger.md#owner-authority)). A
viewer, who works Goals and writes nothing, and a guest may do neither and are
answered as for an absent id. While a Goal is forgotten nobody changes its
grants or publications.

The kernel states `wipeable` and owner-scope principles in
[`Compliance.lean`](https://github.com/Aquilo-Solution-S/proxiima/blob/main/lean/Causa/Compliance.lean).
Rust operations and integration tests define the executable lifecycle behavior.

## Host authority

`OwnerEraseAuthorityPort` answers whether the caller may erase or export a
target owner. With no provider, owner erase and export refuse. The in-process
system path is separately authorized; delegated workers do not acquire owner
erase authority by holding a user's token.

Group-owner operations take the membership lock and recheck that the group has
no members inside the transaction. Personal-owner operations require the host's
`OwnerDropProofPort` to confirm the named drop event, or a `VouchedRemoval`
built from a request's verified claims (below), and refuse an id the store
holds as a group (`NotAPerson`). Source-scope operations
keep those preconditions and narrow the selection to attributable rows. Rows
without source attribution are outside a source selection.

Personal-owner erase removes the person's Goal audience grants as well as
their Group memberships. It preserves another owner's sharing consent and
issuer provenance, just as it preserves that owner's memory authorship. A
person the host named as a group's account keeps that admin row until the host
names another account or clears it, so their whole-owner erase is refused with
`StorageRule::GroupAccountAdmin` until then
([holder caps](host-integration.md#holder-caps)).

A whole personal-owner erase marks the person removed, in its own transaction
and under the owner fence it holds exclusively. Every other acquisition of
that fence, shared or exclusive, refuses a removed person with
`StorageRule::OwnerRemoved`. Every write holds the fence shared, a spiice's
`OwnerTransaction` and a host-state command included, and a move holds it
exclusively at both ends: a write that commits first is erased, and one that
waits for the erase or begins after it is refused. A pin, forget, restore,
source cursor, embedding enqueue, or erase of one source or memory that names
the person is refused the same way. Registering a removed id as an owner of
any kind is refused too. A person the store never held is marked as well, so a
first write that races their erase is refused. The whole-owner erase alone
takes the fence without that refusal, so erasing a removed person again
finishes. An embedding route step for a removed person answers the same
`owner_removed` refusal, and an origin check answers `Ineligible`. A
whole-owner erase reads its target's registration again once it holds the
fence and answers on that read, so a move that registered the target while the
erase waited keeps what it moved. The mark holds the id alone and outlives the
erase, as the owner registry does.

Register host-state lifecycle participants at boot when host tables must follow
these operations. The registered participant/table descriptor bounds callbacks;
a callback cannot expand the core selection. See
[host integration](host-integration.md#erase-and-export-callbacks).

## Declared inverses

See the [erasure and export ledger](ledger.md#erasure-and-export) for the inverse and receipt rules.

Each storage surface declares its erase, export, and transfer behavior.
Generated inverse legs follow those declarations. Constraint-backed cascades
are verified against PostgreSQL's catalog; exceptional legs have an explicit
implementation and completeness test. Table definitions belong to migrations;
the typed declarations live beside their storage code.

Erase commits database destruction and external-object purge debt atomically.
Object deletion happens after commit, so a rolled-back erase cannot lose bytes.
Shared objects survive while another admission still claims them; object-key
fences serialize competing claim/delete decisions. An upload owes both of its
keys, the transfer key `pending/<id>` and the canonical `objects/<id>`, whatever
its row records: erase and abort enqueue both, so bytes left by an interrupted
upload or a failed transfer-key delete are reached too. A key that never
existed clears as absent. An upload whose TTL passes before it is staged
expires, when it is next touched or when the expired-upload sweep
(`CitedBlobStore::sweep_expired_uploads`) reaches it, and owes both keys the
same way. A server with an object store runs the sweep and the purge drain in
its own process; a debt that keeps failing stays queued, never dropped, and is
counted in the readiness answer (see [operate](operate.md)).

An owner who uploads a file again into the same object store keeps one copy of
its bytes. The new upload is its own receipt, with its own name, and it is
charged as before. When the earlier copy reads back with the same digests and
length, the transaction that completes the new upload mounts that copy and
owes the new upload's own object, which the drain then removes. A copy that is
missing, damaged or unreadable is not reused: the new upload keeps its own
object. Reuse never crosses an owner, a cited file or an object store
([`Proxiima.Citations.reuseAction`](ledger.md#citations)). Receipts that share
a copy leave together with their file, so erasing one admission that cites
the file keeps the copy for the others, and the last removal owes it once
([`Proxiima.ObjectMaintenance.owesAtEnd`](ledger.md#objectmaintenance)).
Copies made before this release stay separate until their references go.

Each erased target leaves a payload-free, owner-free identity/kind witness.
Retained source pins stay byte-for-byte. A pin or lineage edge to an erased
memory renders as `erased target` for a reader who can read a memory that
pins it: the edge already shows that the target existed. The witness's owner
read policy admits no other reader. A pin or lineage edge to a memory the reader could read but which is forgotten
renders as `forgotten target` (lineage node status `forgotten`), and lineage
stops there; a reader without the owner or kind permit still sees a redacted
target. Other stores' forgotten memories stay `unavailable`.
Live head Abstractions and Perspectives whose direct local grounds include
readable forgotten or witnessed erased memories can be enumerated through
`proxiima://memories/retracted-grounds` (naming readable forgotten ground UUIDs
and counting erased grounds without identities), and single/batch reads
(`proxiima://memory/{id}`, `proxiima://memories`) carry a non-empty
`retracted_grounds` count badge for derived memories when such grounds exist.
Other-store forgotten grounds are not reported locally because remote stores do
not distinguish forgotten from unreadable targets.
New writes must resolve live targets and cannot use these witnesses to recreate
erased identities.

## Publication copies

Outbox records are captured typed delivery copies. Forgetting their Fact cancels
its undelivered delivery: pending and claimed lanes are deleted, and a record
with no delivered lane is removed; a record some consumer already delivered is
kept, settled. An intake that already received the event may retain it, and a later
mark for the cancelled lane is stale. Restoring the Fact does not re-enqueue. The publication origin stays. See the
[publication ledger](ledger.md#publication) for the lane lifecycle.
Whole-owner and source erasure remove retained publication
copies by immutable original attribution, including after the live Fact has
transferred. Exact physical Fact erasure removes its publication copy and origin
by admission identity.

Published-body retention is housekeeping. It reaches delivered bodies only; it
does not authorize dropping pending delivery. Original publication attribution
survives body pruning for the inverse path. Neither the delivery copy nor that
internal attribution index is an additional exported memory.

A host intake or broker may already hold bytes. Core cannot retract those bytes;
the host must route deletion and export obligations to those systems itself.

## Spiice-scoped erase and retention

An inverse-only `RetiredFactContract` retains the table/key/owner metadata of
the tables the Fact had, if any, without the removed payload's active
capabilities. See [build a spiice](build-a-spiice.md#3-declare-and-register-the-contract)
for declaration and frozen metadata access. A retired Fact schema's stored
data must be erased before the schema is dropped; declaring retirement
executes no erase. The rollout is in [Contributing](contributing.md#migrations).

`UnitOfWork::erase_own_series` accepts only the caller spiice's schemas, one
owner, and a typed `SeriesSelection`. Admin or host system authority is required.
From a tool, the dispatched action must declare a destructive effect and belong
to the spiice contract.

Core's schemas are closed to it
([`Proxiima.ErasureExport.admitSeriesSchema`](ledger.md#erasure-and-export)).
Under the host's system authority alone,
`UnitOfWork::erase_conversation_turns` erases the conversation turns
(`core/utterance-v1`) the host names, for the `EraseCause` it states
([`Proxiima.ErasureExport.admitTurnErase`](ledger.md#erasure-and-export)):
turns by id, one conversation in one owner's space with `SidecarEquals` on
`conversation_id`, or, with `ConversationTurnsBefore`, what was said before a
cutoff except in the `kept_conversations` it lists. The list must hold every
conversation the host records for its own use and still needs. A turn with any
version in a kept conversation stays whole. The selections that age any schema
(`OccurredBefore`, `AdmittedBefore`, `DeclaredBefore`) are refused for core, to
the host too, so a retention sweep that treats every schema alike erases no
turn. No erase call of a tool or of a role in the space reaches turns, and
every other core schema is refused to the host too.

The text of an erased turn is gone with every version, forgotten ones too, its
search entry, its embeddings and its sketch. Each part of an answer that a
client stored in several writes is a turn of its own with the same
`conversation_id` and time, so a selection by age or by conversation takes them
all. A memory derived from an erased turn stays, as for every erased ground. A
decision stays too, with the sentences it quotes from the turn, the ID of the
conversation and the ID of the erased turn, unless the person
[deleted the conversation](#a-deleted-conversation-and-its-sentences).
An erase with `EraseCause::Aged` removes the turn's request key and keeps
nothing of the erase, so a client that sends an aged turn again stores it
again. An erase with `EraseCause::PersonDeleted` remembers what the person
erased (below, [`Proxiima.Erased`](ledger.md#erased-conversations)).

### What the store remembers after a person deletes a conversation

When a person deletes a conversation, the host first calls
`Engine::begin_conversation_erase` under its system authority. Under the
owner's exclusive fence, the store mints a `MemoryId` (`until`) strictly above
every id it holds, reads the database's `clock_timestamp()` (`said_until`) in
the same transaction, and stores one row
`(owner_id, conversation_id, until_t, said_until)`, returning
`ConversationErasure { until, said_until }`. Calling `begin_conversation_erase`
again counts as a new, later yes, so the host saves the returned value at once
and passes that value when it repeats. The host passes that value whole
in `SeriesSelection::ConversationTurnsUntil { conversation_id, erasure }` to
`Engine::given_words_of`, `Engine::take_back_given_words`, and
`UnitOfWork::erase_conversation_turns` with `EraseCause::PersonDeleted`. Use
`ConversationTurnsUntil` rather than `SidecarEquals` for `PersonDeleted`:
`SidecarEquals` keeps erased request keys without recording the conversation's
row, so older turns sent later would not be refused by it.

After a `PersonDeleted` erase, the store keeps only the conversation row and
the request-key digests (`r:...`) of the erased turns — no words and no title.
A turn stored without an `idempotency_key` has no request row, so no key is
remembered for it: if sent again without a time it can be stored again, while
if sent again with its original time before `said_until` the conversation row
still answers `{"erased": true}`. Moving a message to another space drops its
request key, so the store does not remember the key of a moved message; its
conversation row still keeps out what was said before `said_until`. Any later
write of a turn under an erased request key (including under another
conversation id or with changed text) or of a new key in that conversation
said before `said_until` is not stored and answers `{"erased": true}` without a
`handle`, both in `core_record_utterance` and at its position in
`core_record_utterance_batch`. A host that writes through
`UnitOfWork::ingest_fact` gets an invalid-argument error for an erased turn,
not the typed `erased` answer, and nothing is stored. The time in `until`
never says which message came before the yes, so a fast writer cannot push
`said_until` ahead of the database clock. A sender's time is compared as given, so a message
stamped in whole seconds can fall before `said_until` even if it was said just
after the yes. A new message in that conversation said at or after
`said_until`, or without a time, is stored with an id strictly above `until`,
even when the writing process's clock runs behind.

After a backup restore, the host must repeat every recorded erase with the same
`ConversationErasure` before admitting new writes: a message written between
the restore and the repeated erase gets an id above `until` (or arrives while
the conversation row is absent) and stays, whereas repeating first puts the
remembered rows back and spares newer messages written afterwards. A sentence
noted with the conversation's id is judged by the earlier of its proving turn
and the decision it was first noted in, unchanged by corrections or a later
proof. Owner export carries both tables and owner import restores them, so an
imported space still refuses erased turns. Erasing the whole owner removes both
tables' rows for that owner
([`Proxiima.Erased`](ledger.md#erased-conversations)).

A turn that a client stored with a pointer in place of an earlier answer is a
turn of its own conversation: it stays when the answer is erased, with the
pointer and the rest of its own text. A copy that was stored whole in another
conversation stays too, and a backup keeps what it holds until it expires.

A memory of another schema whose row references a turn through a `no_action`
foreign key holds the turn: the erase is refused and does not take the memory
along. An id list is refused whole. A selection by age or by conversation first
commits the turns before the referenced one and then refuses at every call, so
the turns after it stay as well. Erase the referring memory under its own
spiice first, or keep its conversation out of the selection by age.

### A deleted conversation and its sentences

A decision keeps the sentences it rests on after their turns are gone. What
becomes of them when the host erases the turns is the host's word, never a
guess from the selection
([`Proxiima.Decisions.erasePage`](ledger.md#decisions)):

| `EraseCause` | The person's own decisions | Words a group was given |
|---|---|---|
| `Aged` | keep every sentence | stay |
| `PersonDeleted { given: GivenWords::Leave }` | lose them, in every version | stay |
| `PersonDeleted { given: GivenWords::TakeBack }` | lose them, in every version | must be taken back before, or the page refuses with `GivenWordsRemain` |

The decision stays with its statement, and its why read tells the person how
many sentences they deleted. A sentence that stands in a stored turn goes in
the commit that erases the turn. A sentence that stands in none goes with the
conversation it was noted with, so only a selection of one whole conversation takes it: turns
named by id, or an age, leave it. An answer goes with its question, also when
the two turns are erased on different pages. Call until `more_remaining` is
false, also for a conversation without a stored turn. Repeating the call with
the same cause changes nothing further, so a host repeats the deletion by
conversation id after it restored a backup.

Of a deleted sentence whose words stay with a group, the person's own row keeps
its place in the order said, so that the group goes on reading in that order.
The place holds the time the sentence was said and, where a stored turn proved
it, the id of that turn. An answer that would stand before its question is put
behind it, and its place then holds the time and the turn id of the question
too. So after a deletion that leaves the words with a group, the person's own
row and their own export still carry these times and ids, until the words are
taken back or the decision is erased. The group sees neither the place nor an
id. Its copy has the time the sentence was said if it was given that with the
words, and keeps it as it keeps them. The statement that ends the giving clears
the place ([`Proxiima.Decisions.keepsPlace`](ledger.md#decisions)).

A person's own decisions hold no sentence of a conversation they deleted. When
a group's decision moves into the space of the person who said and deleted a
sentence of it, that sentence is blanked in the same transaction, with its
search text and its place. What others said in it, and what the person still
holds, comes along
([`Proxiima.Decisions.afterArrival`](ledger.md#decisions)).

Another decision of a space can list the same sentence, as a correction does. A
take back, a move and an erase make the search text of each of them anew
([`Proxiima.Decisions.textFollows`](ledger.md#decisions)).
A correction written afterwards, also by somebody who never could read the
sentence, lists it all the same. Its readers get the count they get of the
decision it corrects, and none of the words.

To delete a conversation, a host makes these calls with one selection:

1. `Engine::given_words_of` names the decisions other spaces hold with words
   of it, page by page: the handle and statement of the newest version the
   person wrote such a sentence into, the space that holds it and the number of
   sentences. The store keeps no names of spaces, so the host adds the group's.
2. When the person wants them back, `Engine::take_back_given_words`, until
   `more_remaining` is false. It needs no role in the group and is refused by
   nobody.
3. `erase_conversation_turns` with `PersonDeleted` and the person's choice.
   When a sentence was shared after step 2, the page refuses and deletes
   nothing: repeat from step 2.

The `owner` of all three calls is the person, also when the turns were recorded
in a group. Deleting a conversation for the group alone leaves its words in the
person's own decisions. The host then repeats the calls with the person as
`owner`, even when that erases no turn.

Each step commits as it goes. A host that stopped in between repeats steps 2
and 3 with the same selection, and no stop leaves the words with the group
alone
([`Proxiima.Decisions.heldAfterCall`](ledger.md#decisions)). Take back before
the erase: once the person's own copy is deleted, no conversation leads to the
words any more.

Two kinds of sentence escape the deletion of a conversation:

- One noted without a conversation id belongs to no conversation. It stays in
  the decision until the decision itself, or everything the person has, is
  erased.
- One an agent notes after the deletion. A decision that read a turn before the
  deletion and commits after it is refused with `turn_not_usable`
  ([`Proxiima.Decisions.readSentenceEnd`](ledger.md#decisions)). Words the
  call found in no stored turn, also when the agent sends them again after a
  refusal, cannot be told from words said since. So a host stops the agents of
  the conversation before step 3, or repeats step 3 once they have ended.

Forgetting the turns instead leaves every sentence where it is. So does an
erase by source alone, as ageing out does: a later deletion of the conversation
takes them.

Selections can name explicit admissions, admission-time cutoffs, a memory's
own clock (`OccurredBefore`: a Fact's `occurred_at`, else the admission time),
typed sidecar predicates, or a declared timestamp column. A cutoff selects a
whole series only when its newest version qualifies. Forgotten versions are
included when the series is selected, and they keep their sidecar rows, so a
sidecar predicate or a declared timestamp matches them as it matches live
versions. Cross-owner, foreign-schema, or unerasable references refuse before
deletion. Reference closure and transaction bounds are part of the typed API.

The erase of a version deletes the rows that a forget keeps and an owner erase
deletes by key, the sketch among them
([`Proxiima.ErasureExport.versionEraseDeletesKept`](ledger.md#erasure-and-export)).
Rows that an owner erase deletes by their owner (`EraseRule::ByOwner`) can
outlive it, such as those of an owner-pinned sidecar and the publication
position of the series, which a later owner erase does not reach. Host state
follows the exact-Fact disposition it declares, and its callback gets only the
erased Facts. The erase witness stays.

The erase is the unit's sole operation. Dry-run uses the same selection and
rollback path, and reports the same page.

Every selection but an explicit id list is erased in pages. A page is the next
1,024 versions of the selection's reference closure, oldest selected series
first and, within one series' closure, what references the set before what it
references: the rows that cite an attachment, then the attachment, then the
record that holds it. Each page is one commit and reports `more_remaining`; the
next call selects the same oldest series again, with a closure smaller by what
was erased, so one large record never stalls the series behind it. A referrer
is always erased before or with what it references, so every commit leaves a
consistent store, and a shared object goes with its last citing admission. An
id list over the cap is refused whole, and so is one indivisible unit over
either cap, before any of that unit is erased: a single series or a ring of series
that reference one another. Earlier pages can commit before the oversized unit
is refused. Retrying an already erased series is a no-op. Rustdoc
owns selection fields, caps, and receipt types.

### Retention

The [retention rules](ledger.md#erasure-and-export) define the policy bounds and remote admission.

Retention is one `retention` row per owner and schema: `keep_days`, `1..=36500`
(`KeepDays`). No row keeps for good, and nothing inherits: a group's row is its
own. `core_set_retention` sets or, without days, removes a row, and
`core_retention` lists the rows of every owner the caller may read, subject to
the host's read vetoes. Only `core_set_retention` takes the owner-admin gate
`erase_own_series` takes: a person for their own rows, a group's admin for the
group's; an editor, viewer or ingest member cannot set the group's rows.
Owner export carries the rows, owner erase takes them, and transfer leaves
them with their owner.

The host runs the clock. `RunningProxiima::retention` reads every owner's rows
under its system authority; for each, the host erases that owner's series of that
schema with `OccurredBefore` at `now - keep_days`, so a backfilled event ages
by when it happened. A row is the consent: honor any hold in the host before
calling the inverse. In its own store the host calls
`Engine::system_unit_of_work` and `erase_own_series` in process, naming the
spiice that declares the schema. Of core's schemas only `core/utterance-v1`
takes days: no erase reaches another by age, so its memory keeps for good and
`core_set_retention` refuses the row
([`Proxiima.ErasureExport.admitSeriesSchema`](ledger.md#erasure-and-export)).
A row an earlier version stored for one erases nothing, and neither
`core_retention` nor `RunningProxiima::retention` lists it. For a
`core/utterance-v1` row the host calls `erase_conversation_turns` with
`ConversationTurnsBefore`, the same cutoff, the conversations it keeps and
`EraseCause::Aged`; until it does, the row has no effect.

Another store it reaches through that store's stock host:
`POST /retention/erase` (`RETENTION_ERASE_PATH`) with
`{"schema_id": …, "cutoff": RFC 3339}`. The stock host serves it for every
spiice it composes, so a spiice writes no code for it. The call must carry a
forwarded credential for the owner (the forwarder policy's verified `owner`
claim) that also carries the signed claim `"vouch": "retention"`. The stock
host then erases under its own system authority, page by page until no series
remains, and answers the summed receipt. An ordinary caller, a forwarded call
without the vouch (the forwarder's role is below admin and never erases), and
a vouch it does not know are refused before anything is read, and so is a
cutoff later than the stock host's clock. A core schema is refused with 403,
conversation turns too: the route has no place for the conversations to keep.

### A removed person

The host that removes a person erases them in another store through that
store's stock host: `POST /owner/erase` (`OWNER_ERASE_PATH`) with the body
`{}`. The call must carry a forwarded credential for the person that also
carries the signed claims `"vouch": "owner-removal"` and `"drop"`, the host's
drop event of 1 to 128 characters; the request must be bound to that person.
The stock host builds a `VouchedRemoval` from those verified claims alone, in
place of asking `OwnerDropProofPort`, erases under its own system authority,
and answers `{owner, drop_event_id, counts, objects_pending}`, where
`objects_pending` counts the purge queue's rows that still name the person. A
second call answers zero counts, and so does a call for a person the store
never held: the owner erase and content routes admit a forwarded credential for
an owner the store's registry does not hold, at no role
([forwarding checks](ledger.md#authentication)). An ordinary caller, a
forwarded call without the vouch, the retention or content vouch, a vouch it
does not know, a missing or oversized `drop` and a request bound to another
owner are refused before anything is read; `vouch = owner-removal` and
`vouch = owner-content` on `/retention/erase` are refused the same way. A group
answers `409`, as every storage refusal does; a retryable storage failure
answers `503`. No answer carries a row's text. The person's memories in a
group's space stay with the group.

### A person's content

A host that applies its own retention or inactivity policy to a person, and
keeps the person, calls `Engine::erase_person_content` with a
`VouchedContentErase`: built from a forwarded credential for the person that
carries the signed claim `"vouch": "owner-content"`, never from a request
body, and admitted by `OwnerEraseAuthorityPort` or this engine's system
authority like every owner erase. The caller passes what its decision rests
on: the cutoff, read from its own clock (the engine reads none), and the
store's count of owner moves, read with `Engine::owner_moves` when it decided.
One transaction erases every memory and
Goal whose owner is the person, of every kind and schema, core schemas
included, with the files they cite, their embeddings and search entries, and
the host state of the erased Facts; the cited objects are destroyed after the
commit or left as purge debt, as a whole erase leaves them. The person's owner
row, memberships, grants, retention rows, source cursors and the memories they
wrote into a group's space stay, and the person is not marked removed, so
their next write succeeds. Under the exclusive owner fence it holds to its
commit, the erase first asks whether the own space holds a memory or Goal
admitted after the cutoff (one admitted in the cutoff's own millisecond
counts as after it); if so it erases nothing and answers `WrittenAfterCutoff`.
A retry after a lost reply reuses the original cutoff and move count both: it
answers zero counts when the first call completed and nothing came into the
space since, and is refused when the person wrote since. A
series moved into the person's space keeps its earlier version ids, so its
admission cannot date it; the move count does. When any series changed owner
anywhere in the store since the decision, the erase erases nothing and answers
`SeriesMovedSinceDecision`, and the caller decides again. A move elsewhere in
the store refuses too: the count is store-wide. An owner import keeps the
version ids of its bundle and moves no series, so neither the cutoff nor the
count sees it: a host that imports into a person's space retires its
outstanding decisions and decides anew after the import. The erase takes only the
files its memories cite; an upload staged and not yet cited stays. An id
the store holds as a group is refused (`NotAPerson`).

To check or clear a person's own-space content in another store, the stock host
serves two routes under the same verified forwarded credential carrying
`"vouch": "owner-content"`, bound to the person
(`Proxiima.ErasureExport.admitVouchedRoute`):

- `GET /owner/content` (`OWNER_CONTENT_PATH`) answers `200` with
  `{owner, memories, cited_files, sentences, decision}`: the logical counts of the
  person's own-space content in this store — every memory and Goal version owned
  by the person, of every kind and schema, forgotten versions included, the
  distinct files those memories cite, and their original sentences of decisions,
  also of a decision a group holds — paired with an opaque `decision` string
  bound to this store number and owner that encodes the store's count of owner
  moves read in the same database snapshot.
  Uncited uploads, memories the person wrote into another owner's space, and
  pending external purge debt are not counted, so every count reaches `0` right
  after an `"erased"` outcome even while `objects_pending` is `true`. An owner
  the store has never held answers `200` with zero counts and a bound `decision`
  carrying the store's current move count.
- `POST /owner/content-erase` (`OWNER_CONTENT_ERASE_PATH`) with body
  `{"cutoff": RFC 3339, "decision": <opaque string from GET /owner/content>}`
  parses `decision` into a bound `ContentEraseDecision` and refuses a missing,
  malformed, wrong-store, or wrong-owner `decision` or a cutoff ahead of the
  host's clock (`400`) at the spring before touching storage. It builds
  `VouchedContentErase` from the verified claims, `cutoff`, store number, and
  bound decision, and calls
  `Engine::erase_person_content` once under its own system authority with no
  automatic retry (`Proxiima.ErasureExport.contentRouteOutcome`). It answers
  `200` with `{owner, cutoff, outcome, objects_pending}`, where `outcome` is
  `"erased"`, `"written_after_cutoff"`, or `"moved_since_decision"`, and
  `objects_pending` is a boolean reporting whether external purge debt still
  names the person across every completed outcome. A lost-reply retry resends
  the identical body across restarts, multiple replicas, and overlapping
  duplicate requests without in-process state; when a series changed owner
  anywhere in the store after the decision was issued, the route answers
  `"moved_since_decision"` without erasing so the caller reads `GET /owner/content`
  again and decides anew. An owner the store has never held answers `"erased"`
  without being marked removed.

An ordinary caller, an unvouched forwarded call, `vouch = owner-removal`,
`vouch = retention`, a vouch the host does not know, and a request bound to
another owner are refused (`403`) on both routes before any role, registry, or
content read. A registered group answers `409`, a malformed body, a malformed
or mismatched-store/owner `decision`, or a future cutoff answers `400`, and a
retryable storage failure answers `503`. No answer carries a row's text
([`Proxiima.ErasureExport`](ledger.md#erasure-and-export)).

## Receipts and export

Receipts identify the operation and scope, counts derived from declared
surfaces, and outstanding external purge debt. Core does not persist an erase
journal. A host that needs evidence stores the request record and returned
receipt under its own policy. A response lost after commit is an
`unknown_after_commit` observation: it does not imply rollback, and the host
must not claim to reconstruct deleted-row counts from `operation_id`. Recover
evidence by inspecting owner visibility and the durable purge queue, then keep
response observation (`received`, `unknown_after_commit`, or `known_rollback`)
separate from external purge completion (`pending` or `discharged`). Retry only
at the host's existing idempotency boundary; a retry is a new operation, not a
lookup or replay of the lost receipt.

Owner export returns a deterministic bundle of declared exportable rows. A
count is derived from the exported rows, not a separately maintained total.
Typed content, provenance, and forgotten marks follow the export contracts;
delivery envelopes and rebuildable infrastructure are not independent user
facts. Export authority does not grant destruction authority.
An export reads one `REPEATABLE READ` snapshot. Exports and erases exclude
each other on one fence: an export queued behind an erase reads its result,
and an erase waits for running exports. Writes to the exported owner are not
blocked; the snapshot already leaves out any that commit after it.

Run `proxiima-mcp import <archive>` against a migrated destination with the
archive's store number. The command uses operator database credentials and
prints the owner receipt as JSON. An archive whose stream names files needs
the `PROXIIMA_S3_*` block, the object store they are placed in; without it the
command refuses before it opens the database. It reads the archive through
`open_owner_export_archive`, which opens the ZIP entries `export.jsonl` and
`missing.json` and each `files/<blob_id>` by its exact name and extracts no
archive path. The reader ignores the separate `home.json` metadata and every
other entry. It refuses a malformed ZIP, duplicate entry names, an entry
whose first line is no readable engine header, such as home metadata from an
older archive layout, and a `missing.json` that does not read: a record
repeated exactly, one file given two reasons, or a file the archive also
carries. One file listed under several names with one reason is one
declaration. Export such an archive again.

A person who signs in with another issuer or login has another ID
([who a login is](host-integration.md#credential-verification-and-identity-mapping)).
`--login <SUB>` gives the space of a personal archive to that login at
`PROXIIMA_OIDC_ISSUER`: they become the owner of every row, and the writer of
each one the exported person wrote (`OwnerExportStream::for_person`). Texts,
version ids, sessions and other writers stay as they are, and so do the other
columns of a spiice's tables. A person's groups are in no archive: add the new
ID to each of them. A group's archive is refused.

The import holds the whole stream in memory. While the entry
is parsed, the decompressed bytes and the parsed records coexist. Staging
consumes the parsed records, so through the transaction the staged rows and
their validation data remain. Budget memory for the larger of the two.

Owner import is the export's inverse. `Engine::import_owner` reads the whole
stream and checks it before storage writes anything: the record sequence and
the trailer's counts, that every row belongs to the header's owner through its
owner column or its key and names only columns its export carries, that every
row keyed by a version hangs on one the stream holds, that every memory's
schema is registered here, and that every version id carries the store number
in the header, which must be this store's. It then computes the order the
versions are admitted in from what they depend on: each version after the
versions it pins and the earlier versions of its series, since ids alone do
not order a history minted by more than one process.

If the import reports `OwnerImportRefusal::FutureId`, check the source
writers' clocks and the destination database clock before retrying. The refusal
names the ID that exceeded the [import time bound](ledger.md#identity).

Storage reads every row through the store's row contract before it writes
one, the rows an import leaves out included. Each column the export carries
must be present. Each value must be one its column's type takes, no column
the store requires may be null, and no check rule of the table may fail.
Each reference must resolve inside the stream, even into a surface the
stream carries empty: every foreign key between imported tables, and a
goal's parent. The pins the rows project are compared with the stream's pin
records before any row is written. The reading pass refuses by table and
column or rule. The store's own keys, constraints and triggers decide the
rest as the rows are written: a row they refuse, such as one carried twice,
a pin to the wrong kind of version or a sidecar row its memory does not
stamp, is refused by name, with its table and
the key, check or rule that refused it. A fault of the store's own stays a
storage failure.

The owner's Goal rows are judged as a whole before the import commits
([`Proxiima.Goals.carriedHistory`](ledger.md#goals)). The heads the import
leaves keep the prerequisite rule exactly, as a live write keeps it. The
history the rows carry is held to necessary checks only: a refusal proves
that no order of commits leaves those rows, and a pass certifies neither an
order of past commits nor that a store wrote them.

Each surface declares what an import does with it beside its export rule
(`ImportRule`):
- taken, with the owner bound where the export omits it;
- taken with its version, and left out and counted where the stream holds no
  such version, as the originals of a decision a group holds are;
- left out and counted in the receipt, as authority rows are;
- refused by name, when the stream holds rows the import cannot write.

Upload receipts are taken with their files. A completed receipt names an
object whose bytes travel beside the stream, as the archive entry
`files/<blob_id>`; the stream carries no object coordinates, since they are
the source store's. `Engine::import_owner_archive` places them through the
object store the boot wired into the engine. It looks up every file and holds
its receipt's length against the object store's bound before it reads any. The
object store then checks each file against its receipt's length, SHA-256 and
BLAKE3 and places it at the canonical key of the upload that minted it, once
per object however many receipts name it. The import commits with every
receipt at its object's place, under each key's lock, and refuses an object
the purge queue owes or the store no longer holds. A file the archive lists in
`missing.json` (`name`, `file`, `reason`) is declared not carried: it is not
read or placed, so the length bound does not apply to it, though the object
store must still answer to this boot, and its receipts are written at the
place its object would have with the reason as their `not_carried`
disposition. A read of such a file answers `CitedBlobReadError::NotCarried`
with that reason, but only while no receipt whose bytes reached the store
holds the same file: a later upload of it is read, and captured by a new Goal
publication, instead. A held-file lookup does not count a declared receipt as
held, so the client uploads the file again, a transfer carries the disposition
to the receipts it mounts and gives a destination that holds the file only by
declaration the source's bytes, a replayed completion of a declared upload is
refused, and reconciliation counts it as no missing object. An archive that
lacks a file without declaring it, names a carried one over the bound, or
carries one that differs from its receipt publishes no metadata.

Each object the import places or adopts is held under the import's lease, a
purge debt marked with the import that no drain takes before the lease ends, a
day after the key's latest placement. Nothing ends a lease sooner, and the
object store abandons each request whose response has not begun by its call
deadline, from one second to an hour, so a write still in flight lands while
the lease runs, and an erase that owes the key meanwhile joins the lease
rather than ending it. The deadline does not bound a read's body, which
streams after its response begins. A later import of the
same file takes a running lease over; a key whose lease has ended, or that the
purge queue owes otherwise, is refused at placement until the drain has
settled it, so import again once the drain has run. The commit locks each of
its leases' rows, then refuses a key whose lease has ended or passed to
another import, and writes the receipts under that lock. Once a lease ends,
the drain locks its row, so it waits for an import still committing, and keeps
the object when a receipt names the key and removes it otherwise: it removes
what a refused or stopped import placed and never what a committed one names.
One drain at a time holds a deletion: it claims the debt under the row's lock
for three of the store's call deadlines, sends the deletion only while a whole
deadline of the claim is left, and abandons it after one. Only a deletion the
object store acknowledged settles the debt; a key that lists nothing is
deleted all the same, so its absence is an answer to a deletion. A failure, a
timeout or a lost answer keeps the claim to its end and the debt owed, so no
other drain, and no import's lease, takes the key while the call may still
land, and a later drain sends the deletion again. A placement the store
applied after its import's lease was drained is named by no receipt and no
debt: reconciliation reports it as an orphan and leaves it in place, and only
the sweep its caller asks for explicitly (`maintain-blobs
--sweep-unnamed-objects`) owes such an object once it is older than a lease,
so the drain removes it. The sweep cannot tell that object from one uploaded
after the point a PostgreSQL-only restore went back to: after such a restore
it deletes every object uploaded since that is older than a lease. Restore the
object store first, then PostgreSQL to the same point
([backup and restore](operate.md#backup-and-restore)). What the store cannot
bound is a provider that applies a request more than one call deadline after
its caller gave up.
Receipts of uploads that never completed carry no bytes: the import reads them
through the row contract, leaves them out and counts them, and nothing in the
receiving store can resume them. A kept row citing an uploaded file needs a
completed receipt of it in the stream. Without an object store, an import
refuses a stream that names a file.

Series heads and the search projection are rebuilt from the imported rows, no
publication is replayed, and vectors follow from the embedding reconcile pass
under this store's models.

An import carries memory, not authority. Authority rows (access grants,
publications, work bindings, delegated grants) are left out and counted in
the receipt, because the receiving store decides who may act or read, so a
re-export gives the stream's rows and pins again except those and the
receipts of uploads that never completed. A goal keeps
the request key it was created under, so sending that request to the
receiving store again answers a conflict, not a replay.

Version ids are kept, so pins keep their targets. A pin to a memory or goal
the stream does not hold stays an unavailable endpoint. It is admitted only
for that exact pin, inside the transaction that declared it, and only while
nothing in this store answers to that id
([`Proxiima.ErasureExport.importEndpoint`](ledger.md#erasure-and-export)).
A goal's dependencies, evidence and lifecycle Facts are pins as its
motivations are. The export carries no erase witness, so an endpoint whose
target was erased at the source reads as unavailable, not as erased.

An import is refused by name when:
- the owner was removed from this store or is registered as the other kind;
- this store already holds one of its series, or a memory one of its pins
  names;
- a row here already pins one of its versions as an endpoint.

So no import forges an edge, whichever stream arrives first. One import takes
one owner: two owners whose memories pin each other's, such as a person and a
team, are not imported into one store one after the other, since whichever
arrives second is refused. The import takes the core tables before the
owner's exclusive fence, in the order an erase takes them. One transaction
writes it, so a refused or failed import leaves nothing behind.

The executable inverse and lifecycle tests cover owner/source isolation,
transfer, rollback, object purge, shared blobs, host-state callbacks, and
publication origins. Operate the external purge lane and verify restored
stores as described in [operate](operate.md).
