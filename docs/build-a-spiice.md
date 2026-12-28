# Build a spiice

A spiice is a vocabulary crate linked into a host. It contributes typed
payloads, references, sidecars, tools, and migrations. It depends on the Spiice
SDK, the `proxiima-spiice` crate; it neither runs as a remote plugin nor
accesses core tables directly.

## Walk through the executable example

The test spiice
[`spiices/example`](https://github.com/Aquilo-Solution-S/proxiima/tree/main/spiices/example)
(`proxiima-example`, a test and tutorial fixture, not a product) is a complete
small spiice. It uses the same public SDK as an external crate: among workspace
crates its library depends on `proxiima-spiice` only, and its `host` feature
links `proxiima` to serve it as an app. Follow its
`NoteV1` payload and sidecar (`src/payload.rs`),
[`EXAMPLE_CONTRACT`](https://github.com/Aquilo-Solution-S/proxiima/blob/main/spiices/example/src/contract.rs),
migration (`migrations/`), tool (`src/tool.rs`) and
`ExampleSpiice` bundle (`src/lib.rs`) in that order. The facade's
[`spiice_kit_pg.rs`](https://github.com/Aquilo-Solution-S/proxiima/blob/main/crates/proxiima/tests/spiice_kit_pg.rs)
composes it as a host and runs it against your owned development test server:

```sh
cargo test -p proxiima --features testkit --test spiice_kit_pg
```

The fixture verifies typed sidecar persistence, split-role boot, RLS
classification, migration ledgers, and registry behavior.
Build the API reference locally with `cargo doc -p proxiima-spiice --no-deps --open`;
`proxiima_spiice` is the SDK entry point, and hosts reach it as `proxiima::spiice`.

## 1. Define the vocabulary

Choose a spiice prefix and a typed payload kind from [`Proxiima.Memory`](ledger.md#memory).
Define validation, rendering, replay identity, and references
on the corresponding payload trait. Every payload trait has the
`PayloadProjection` supertrait, so implement its typed `KEY_FIELDS`, `display`,
and `durable` projection as well. A Fact's receipt key uses schema-owned
semantic bytes, not arbitrary JSON serialization.

Semantic projections follow the same rule. A payload with a stateful natural
key implements `PayloadProjection` and declares typed `KeyField`s; the frozen
contract derives its `NaturalKeyDeclaration` from that projection. Display and
durable fields are explicit typed accessors. Protocol Serde names do not select
database identity: wire naming and durable identity are separate contracts. A
natural-key value is never recovered by serializing the payload to JSON and
probing field names.
The [Payloads ledger](ledger.md#payloads) describes typed projections and receipt encoding.

For example, a new document observation's payload can be:

```rust
use proxiima_spiice::{
    DurablePayloadBuilder, FactPayload, KeyField, PayloadDisplay, PayloadKeyBuilder,
    PayloadProjection,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentFiledV1 {
    pub source_path: String,
    pub title: String,
}

impl FactPayload for DocumentFiledV1 {
    const SCHEMA_ID: &'static str = "my-spiice/document-filed-v1";
    const SCHEMA_VERSION: u32 = 1;

    fn receipt_key(&self) -> Vec<u8> {
        let mut key = PayloadKeyBuilder::new(Self::SCHEMA_ID, Self::SCHEMA_VERSION);
        key.field_str("source_path", &self.source_path);
        key.finish()
    }

    fn render(&self) -> String {
        format!("Document filed: {} ({})", self.title, self.source_path)
    }

    fn sidecar_table() -> Option<&'static str> {
        Some("my_spiice.document_filed_v1")
    }
}

impl PayloadProjection for DocumentFiledV1 {
    const KEY_FIELDS: &'static [KeyField<Self>] = &[
        KeyField::text("source_path", |value: &Self| &value.source_path),
    ];

    fn display(&self) -> PayloadDisplay {
        PayloadDisplay {
            title: Some(self.title.clone()),
            body: Some(self.source_path.clone()),
            ..PayloadDisplay::default()
        }
    }

    fn durable(&self) -> Result<proxiima_spiice::DurablePayload, String> {
        let mut fields = DurablePayloadBuilder::new();
        fields
            .field("source_path", &self.source_path)?
            .field("title", &self.title)?;
        Ok(fields.finish())
    }
}
```

The contract names the same typed projection; stateless schemas use
`NaturalKeyDeclaration::EMPTY`:

```rust
natural_key_columns: NaturalKeyDeclaration::of::<DocumentFiledV1>(),
```

Use `KeyField::padded_text` only when the migration column is PostgreSQL
`CHAR(n)`. It trims database padding before comparison; `KeyField::text`
remains an ordinary text column and does not apply that canonicalization.

Implement `references()` when the payload carries node references. Ingest
resolves the declared targets and derives pins atomically. A spiice defines
neither an edge-writing verb nor a pin kind. See [`Proxiima.Edges`](ledger.md#edges).

## 2. Persist the typed payload

Add a migration in the spiice's migration directory. Its sidecar has the
admission key and the payload's typed columns; table shape stays in that
migration. One call installs the sidecar against core, and the migration names
no core table:

```sql
CREATE TABLE my_spiice.document_filed_v1 (
    t uuid PRIMARY KEY,
    source_path text NOT NULL,
    title text NOT NULL
);
SELECT proxiima_core.install_sidecar('my_spiice', 'document_filed_v1', 'my-spiice');
SELECT proxiima_core.assert_owner_rls_census('my_spiice');
```

The installer adds the foreign key to the memory, the declaration triggers,
the surface registration and owner row security; serving boot refuses a
sidecar whose triggers differ from its registration. Declare the owner-RLS
class of every other table with `install_owner_rls_table`
([owner policy](host-integration.md#owner-policy)), and close the
migration with the schema census. A column that names another memory, an
owner or a lexical language gets its foreign key from `install_reference`
([core references](host-integration.md#core-references)). The example
spiice's `fixtures/` directory shows a baseline;
[the SQL contract](host-integration.md#sql-contract) lists what a migration
may name.

A surface's `owner_column` names a column of its table. The freeze refuses a
name that is no identifier. The start of a host refuses a surface with an
owner column when its table is missing or lacks that column. It compares the
names in lower case, as unquoted SQL reads them. The host's own callbacks
erase and export a host-state surface, so there the exact spelling counts
too, unless its transfer is `Follow`.

For a one-row payload, the typed helper connects fields to the sidecar:

```rust
proxiima_spiice::pg_sidecar! {
    payload: DocumentFiledV1,
    row: DocumentFiledRow,
    kinds: [Fact],
    table: "my_spiice.document_filed_v1",
    key: t,
    fields: {
        source_path => source_path: (text),
        title => title: (text),
    },
}
```

Each field takes a column kind, such as `(text)`. The rustdoc of
[`pg_sidecar!`](https://github.com/Aquilo-Solution-S/proxiima/blob/main/crates/storage-pg/src/sidecars/macros.rs)
lists every kind with its SQL type and its Rust type, and shows how to write
an optional, a date and an enum column. The link opens the source; search it
for `macro_rules! pg_sidecar {`. `cargo doc` renders the same text.

Omit the owner token when the sidecar has no `owner_id` and reaches its owner
through the memory. Use `owner_pinned: true` when the row stamps `owner_id` at
insert and stays with that owner on transfer (`RetainAtSource`). Use
`owner: follows` when the row stamps `owner_id` at insert (for RLS) but must
move with the memory on transfer (`TransferRule::Follow` with
`Surface.owner_column` set); freeze refuses Follows with RetainAtSource or Keep.
The host derives Follows tables from the frozen PG sidecar registry and installs
their owner RLS and leading `owner_id` indexes around the spiice migration lanes.
A spiice need not classify them in `install_owner_rls`: the host's marks preserve
the Follows policy when that installer runs. The policy checks both the sidecar's
owner and its memory; a forgotten memory hides the row from owner reads while
restore and erase still reach it. Serving boot validates the generated
marks and indexes without DDL. An existing table adopted as Follows must already
have its UUID `owner_id` and memory FK when this host first runs; new tables may
be created by their spiice lane.
On an existing database the first such run supersedes the class your
migration chose for a Follows table and may build its owner index under a
write lock; see [host integration](host-integration.md#boot-a-composed-host)
for the upgrade effects.
The host's migrate step (`StorageProxiima::migrate`) freezes them from the bundle;
test templates must supply the same frozen sidecars; see
[host integration](host-integration.md#boot-a-composed-host).

Use `PgMemorySidecar` directly for computed or multi-row sidecars. A
hand-written insert of one row calls `insert_memory_sidecar_row`, which
stamps `owner_id` as the macro does
([SQL contract](host-integration.md#sql-contract)). A set of memories written
together inserts its rows through `insert_memory_sidecars`: the macro sends one
statement for all of them, and a hand-written sidecar one per row unless it
overrides that method. Authorized
helpers and private permits bind reads/writes to admitted rows; do not query
`proxiima_core` from spiice SQL. A generic JSON column is not a typed sidecar.

Installing the frozen sidecars is fallible and asynchronous because storage
checks the registered natural-key declarations against the actual SQL schema:

```rust
let storage = storage.with_sidecars(sidecars).await?;
```

Await and propagate this `Result` during host boot; a sidecar registry is not
installed until its key columns, SQL types, and nullability pass validation.

### A Fact without a table

A Fact that only records or announces that something happened needs no table.
Leave out `sidecar_table()`, `pg_sidecar!` and the migration, declare
`sidecar_table: None` and `surfaces: &[]` in its `SchemaContract`, and list the
type apart from the Facts that have a table:

```rust
proxiima_spiice::spiice_bundle! {
    bundle = MySpiice,
    name = "my-spiice",
    fact_schemas = [DocumentFiledV1],
    facts_without_table = [RunStartedV1],
    contract = &contract::MY_SPIICE_CONTRACT,
    migrations = sqlx::migrate!("./migrations"),
}
```

Its typed fields are not stored. A read returns the memory's one-line sketch
and no payload; the event of a listenable schema carries the full payload.
Registry freeze refuses a Fact without a table whose declarations need one: a
natural key, a search projection, or a contract that names a table
([`factPayloadWrite`](ledger.md#payloads)).

A field that is read later needs a table from the first write on. To give the
Fact a table afterwards, or to drop the one it has, declare a new schema version
and [evolve the stored rows](#evolve-a-persisted-schema). Adding a table under
the same version makes every row already written fail on read. The fields of
rows written without a table are not recoverable.

## 3. Declare and register the contract

### Evolve a persisted schema

Each active version after v1 needs an executable path from its previous
contracts. Declare `SchemaEvolution` in `SpiiceContract.evolutions`, with the
source and target `SchemaContract`s, the spiice SQL migration that creates the
target tables, dependencies, and consumer-facing `change` and `consumer_action`.
The schema catalog publishes those two descriptions. Selection includes both
payload kind and schema ID; a shared Abstraction/Perspective schema can evolve
each kind independently.

Keep historical payload types and sidecar codecs in `PgMigrationSchemas`.
Bind the declaration, codecs, and transformation with `PgSchemaEvolution::new`,
then include that executable in `spiice_bundle!`'s `evolutions = [...]` list.
The ordinary schema lists contain the target types. Intermediate types stay in
the migration codecs. Registry freeze checks that the declarations, typed
sidecars, executable steps, and dependency graph agree. A Fact without a table
has no codec to bind: its memory reaches the transformation without a payload.
Declare a target without a table only when its payload type has none. A step
that leaves out the table of its payload type is refused before it changes a
row ([`factPayloadWrite`](ledger.md#payloads)).

The transformation receives `MigrationInput` and a `MigrationPlan`. It reads
typed source payloads and stages typed targets; core owns the transaction.
For a representation-only Fact conversion, `retain_fact` preserves admission
and series, derives the new receipt key through the ordinary Fact constructor,
and retains old receipt aliases. For a split or merge, choose placement and
explicitly map every source to a primary replay target and any additional
targets. A step moves a Goal's versions together: reserve one series with
`MigrationPlan::new_series` and place every version of the Goal in it, or the
plan is refused ([`goalSeriesWholeInOrder`](ledger.md#schema-evolution)).
A Goal version's evidence pin goes only with its memory: pass `MigrationGoal::pins`
and re-point or leave out a pin only where the transaction gives its memory a
new id, or the plan is refused
([`goalEvidenceGoesWithItsMemory`](ledger.md#schema-evolution)).
A dependent spiice uses the preceding mappings to rewrite its own
reference-bearing payloads. Core refuses missing mappings and invalid target
graphs; it never chooses a timezone, default business value, or split target.
Each callback receives one owner's records. When replacements span owners,
use a dependent step to rewrite references after the preceding step has
produced every owner's identity mapping. The callback can inspect another
owner's mapping only for a target already referenced by its input records.

The migration changes persisted representation without admitting another
business occurrence. Previously captured publication bytes remain unchanged.
Search projections and sketches are rebuilt; obsolete embeddings are discarded
and existing embedding spaces are queued again. When the target schema is not
searchable, the old projection row goes and none follows it. Run the composed host's
dedicated migration command before starting the new serving composition.
Serving reads the completed target representation and validates completion.

An evolution empties the source schema's memory table and leaves the table
itself. A host refuses to start while a memory table that no active or retired
schema registers still has its triggers. So the release that carries the
evolution also drops the table, whether the target has another table or none:

1. The migration `after_migration` names runs first. It creates the target's
   table, if there is one, and leaves the old table alone.
2. The evolution moves the stored rows.
3. A migration with a higher version drops what is left, in this order:

```sql
DROP TRIGGER memory_declares_my_spiice_document_filed_v1 ON proxiima_core.memory;
DROP TABLE my_spiice.document_filed_v1;
DELETE FROM proxiima_core.spiice_surface
 WHERE table_name = 'my_spiice.document_filed_v1';
```

`install_sidecar` put that trigger on the core table and named it
`memory_declares_<schema>_<table>`, so it does not go with the table. A table
with its own owner column that does not follow its memory has no such trigger;
use `DROP TRIGGER IF EXISTS` there. Keep a table another registered schema
still stores in. Keep a table that holds rows of a retired Fact too, and name
it in the retirement.

For a removed Fact, put a `RetiredFactContract` in the contract's
`retired_facts` slice and remove its type from the active schema lists.
It needs no payload type or PG trait. Name the Fact by its `SchemaRef` and say
what tables it had:

- A Fact that had a table takes `sidecar: Some(RetiredSidecar { .. })`, with the
  old `Surface` as `surface` and any additional `inverse_surfaces`.
- A Fact [without a table](#a-fact-without-a-table) takes `sidecar: None`.

`None` is only for a schema whose `surfaces` was empty, or whose tables are all
declared by active schemas. Of two retired schemas that shared their tables, one
names them and the other takes `None`. A side table that nobody declares keeps
its rows. A host does not start when the declaration leaves out a stamped table
that no active schema or other retirement declares
([`retiredFactStart`](ledger.md#schema-evolution)).

Each surface must declare a by-key memory inverse in the spiice's own SQL
namespace (the spiice id with hyphens replaced by underscores). Freeze refuses
active overlap, duplicate declarations, foreign ownership and unsupported
inverse shapes. Use `retired_facts: &[]` when none are declared.

`spiice_bundle!` carries the same contract through ordinary registration.
PG freeze derives `PgRetiredFactSidecar` metadata from it automatically;
do not add a typed sidecar registration for the retired schema. The frozen
core registry's `retired_facts()` and the PG registry's
`retired_fact_sidecars()`, which lists those with a table, expose inverse
metadata separately from active catalogs, readers and writers. `retired_fact_surface(table)` resolves only
declared inverse tables; stored table names alone grant no capability.
Restore refuses a retired schema.

The declaration performs no erase. A retired Fact schema's stored data must
be erased before the schema is dropped; the rollout is in
[Contributing](contributing.md#migrations). A Fact without a table needs no
migration; keep the declaration until each store has started with it.

Each schema in the example contract declares kind,
sidecar, search projection, embedding recipe, provenance, and transfer behavior.
Each stored surface declares erase/export/transfer behavior. A surface that is
not searchable or embeddable says so explicitly with its reason. A Goal schema
declares no embedding unit: core embeds each Goal's title and text itself. See
[data and erasure](data-and-erasure.md#declared-inverses).
See the [Payloads ledger](ledger.md#payloads) for schema registration and lifecycle rules.

Core search includes every declared projection with comparable score bands and
a supported projection renderer, both unscoped and when selected by schema.
Tags narrow those results; they are not needed to reach a spiice's projection.
A tag-filtered search requires the projection to declare its tag column.
Structured enumeration through `Engine::query` uses that same declaration
without requiring a search projection. A schema with no search surface can
declare `SearchProjectionDecl::None { why: "...", tag_column: Some("labels") }`;
the named sidecar column contains `text[]` tags. Use `tag_column: None` when
the schema has no filterable tags. The sidecar must be keyed by memory `t`.
A projected schema also states whether `core_recall`'s question search reads
it: `recall: RecallSearch::Searched`, or `RecallSearch::LeftOut { why: "..." }`
for rows written in bulk that would crowd out the notes and conclusions
recall returns, as core's conversation turns are. Core alone answers those
apart, in `conversations`. `core_search_memories` still finds a schema left
out, and recall by `subjects` still reads its memories
([`Proxiima.Query`](ledger.md#query)). Every registration of one schema id
makes the same choice; freeze refuses two that disagree.
Migration authors can obtain the canonical projection DDL and its inverses
through `proxiima_spiice::projection_artifacts(contract)`. Reuse
`BAND_EXACT`, `BAND_RESCUE`, and `BAND_SUBSTRING` from the SDK when declaring
core-comparable bands; `LEXICAL_LANGUAGE_DEPLOYMENT_DEFAULT` explicitly selects
the deployment's lexical configuration on a memory write.
Keep the projection table and its owner/text and owner/tag GIN indexes in
versioned migrations. The block names no core table: its `CREATE TABLE` is
followed by the `install_reference` calls for the memory (`cascade`, so a
projection row goes with its memory), the owner and the lexical language
(both `no_action`). See [`Proxiima.Migrations`](ledger.md#migrations) for candidate
installation and preflight. Serving startup validates these definitions and
refuses a mismatch. Only the migration command installs or replaces them. It installs the ordered
index for lexical recency windows on new and existing searchable projections. Run
it with the new binary and frozen sidecars before starting a searchable
composed host, including its first boot. The registry supplies schema sets,
score bands, and authorization SQL. Use `proxiima_spiice::search_candidate_artifacts(contract)`
to inspect generated functions. Do not copy generated candidate bodies into a
new migration; released function migrations stay unchanged. Test the effective
catalog after migration replay, where the functions and their dependencies are
available.

Automatic Fact writes bind natural keys by the registered sidecar's SQL column
types. UUID-shaped text remains text; UUID columns bind UUIDs. Selection runs
in the write transaction and follows the series' current owner, including
earlier uncommitted writes in that unit of work.

For a stateful Fact sidecar, use
`proxiima_spiice::sidecar_heads_by_key::<YourPayload>` to list current series
heads without core SQL. Prefix values match the first natural-key columns in
contract order; an empty prefix selects all keys. Choose `SidecarHeadsScope::Owner`
or `Readable` for the caller's authorized owners. The page returns admission
ids, admission times and typed key values, newest first, with a cursor for the
next page. Superseded and forgotten admissions are absent; a schema-defined
tombstone is still a head. The example spiice's `note_heads` calls this helper
for its `(notebook_id, key)` series.

`proxiima_spiice::ingest_receipt` reads one Fact receipt by owner, source id
and ingest key on a transaction the caller already holds, so a shared lock
in that transaction covers the read. It share-locks the admission until the
caller finishes the transaction. It returns the admission id, series handle
and schema, or absence, and it does not admit a row. Owner row security
applies, so a forgotten admission stays hidden. The other reads on a caller's
transaction (versions and heads, a share lock, citers of an object, recorded
objects, embedding spaces, lexical languages) are listed in
[the SQL contract](host-integration.md#sql-contract). `Engine::embedding_job_diagnostics`
returns one row per embedding job of the memories the caller names, at most
`MAX_EMBEDDING_DIAGNOSTIC_UNITS`. A processing job's state carries its claim
age from the database clock; pending and failed jobs do not. Coverage
counters stay on `Engine::embedding_coverage`.

Use `proxiima_spiice::spiice_bundle!` to register the payloads, contract, sidecars, and
`NamedMigrator` together. Its rustdoc shows all parameters. Use a manual
`SpiiceBundle` implementation only when composition needs it. Registry freeze
refuses inconsistent declarations; migrations and the PG catalog tests verify
the physical half. Neither check replaces the other.

Add tools under the spiice prefix. A handler implements the typed `Tool`
contract, receives `ToolCtx`, and resolves host-wired services. Declare the
actual effect once per action; owner scope, MCP hints, REST methods, and OpenAPI
consume that declaration. A tool has no raw database pool from the SDK.

A tool reads and writes its spiice's own tables on
`proxiima_spiice::owner_transaction(&ctx)`: an `OwnerTransaction` under the
caller's owner scope, so owner row security applies as well as the
statement's own filter. It runs `sqlx::query`, `query_as` and `query_scalar`
statements with their binds, refuses one that names the core schema, and
rolls back unless committed; its rustdoc lists the methods. The example's
`src/tool.rs` lists notebooks this way.

A tool acts on the calling owner unless it declares a top-level `space`
argument, as the core tools do. The scope gate then judges the caller's role
on the owner that key names, and the tool resolves the key with the same
resolver: `proxiima_spiice::resolve_space_for_read` for a read,
`resolve_space_for_write` for a write. A key that names no space, or an owner
the caller cannot read, is refused as an unknown space. The example's
[`tests/space_argument.rs`](https://github.com/Aquilo-Solution-S/proxiima/blob/main/spiices/example/tests/space_argument.rs)
calls such a tool through the host.

Clients read a tool's input schema as its `Args` type derives it. State a
bound with a standard JSON Schema keyword where one exists: a base64 field of
at most N decoded bytes carries `contentEncoding: "base64"` with
`maxLength: 4 * ceil(N / 3)`, an encoded bound that admits up to two bytes
more, so the tool still checks the decoded length. An annotation of your own goes under an `x-`
keyword and is served unchanged, except under `x-proxiima-` in any letter
case: clients read that prefix as a Proxiima contract, so registry freeze
refuses it ([`wireExtensionAdmitted`](ledger.md#tool-surface)). A field that
several dispatcher actions share is one field on the wire and carries the same
keywords in every action; registration refuses one annotated differently.

### Argv dispatchers

Declare command prefixes in `Tool::ARGV_ACTION_SPECS`. Clients send the full
`argv` array. Dispatch selects the longest matching prefix and passes the
remaining words in the handler's `argv` field. Use
`ToolCtx::resolved_argv_action` to dispatch on the resolved spec's `action`,
then validate the remaining words as flags and positional arguments.

## 4. Link into the host

Implement the host's `SpiiceApp` with `proxiima::spiice_app!`, behind a
feature of the spiice crate that links `proxiima` (the example's `host`
feature), or compose tuple bundles at build time. Register
host services through `SpiiceApp::services` and configure remote stores through
`OtherStores`; see [host integration](host-integration.md). Keep the same
Proxiima git selector across all crates in the consumer graph. Cargo package
versions are not published release identifiers.

## Acceptance checklist

| Check | Enforcer |
|---|---|
| Typed identity, references, and field validation | Payload trait tests |
| Schema/sidecar/tool/inverse declarations agree | Registry freeze and conformance tests |
| Columns, triggers, owner RLS, and constraints agree | Migration and real PG tests |
| Old released migrations unchanged and new versions above the released head | Migration gate |
| Admission, sidecar, and publication rollback together | Transaction tests |
| Erase/export/transfer cover new storage | Inverse and lifecycle tests |
| Tools appear under the intended host profile | Served MCP catalog and host e2e tests |
| Public signatures usable from the facade alone | Consumer compile check and rustdoc |

Run the workspace gates in [contributing](contributing.md#local-verification).
Inspect the live catalog after starting the host; static registration alone
does not prove the served profile exposes the capability.
