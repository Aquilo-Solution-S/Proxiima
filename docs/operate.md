# Operate

One deployment links core, storage, transports, and its spiice crates into one
host binary. [Get started](get-started.md) supplies the local bootstrap;
[configuration](configuration.md) owns the settings inventory.

## PostgreSQL and migrations

Use PostgreSQL with `vector`, `pg_trgm`, and `btree_gin`. A store whose
vectors live in a [host index](host-integration.md#vector-index) needs only
`pg_trgm` and `btree_gin`. Boot checks the supported pgvector version and
search capabilities, except for such a store. The serving and platform
connections use separate roles with `NOBYPASSRLS`. Serving requests enter an
owner-scoped transaction; platform maintenance enters the separately authorized
platform scope. Owner RLS is always enforced.

The boot RLS guard covers composed schemas and schemas recorded in
`proxiima_core.spiice_surface`, including stored spiices absent from the binary.
The platform connection reads that catalog; the runtime connection is checked
against the combined inventory.

The serving role holds `SELECT`, and nothing more, on every view of
`proxiima_core`: core reads memories through `live_memory` and
`memory_including_forgotten`, and the runtime guard refuses a core view the
role may write. An operator who grants on all
tables of `proxiima_core` after a migration runs
`SELECT proxiima_core.restrict_view_grants()` as the platform role, or runs
the migrate step with `PROXIIMA_RUNTIME_GRANTS`, which does it.

`DATABASE_URL`, `PROXIIMA_PLATFORM_DATABASE_URL`, and the host-assigned
`PROXIIMA_STORE_NUMBER` are required for the canonical host. Provision the
platform role as the schema/migration owner and
the runtime role for serving grants. Development provisioning is executable in
[`scripts/pg-init.sql`](https://github.com/Aquilo-Solution-S/proxiima/blob/main/scripts/pg-init.sql).
Stop older hosts before changing their role/schema contract.

Only the migrate step changes the schema: `StorageProxiima::migrate`, which the
canonical host runs as `proxiima-mcp migrate` and a composed host exposes as
its own `<host> migrate`. On the migration connection it applies every pending
core and spiice migration, initializes `PROXIIMA_STORE_NUMBER`, and, with
`PROXIIMA_RUNTIME_GRANTS=true`, grants the runtime role. Serving and every
`maintain-*` command only validate: a database that was never migrated, is
older than the binary, has no store number, or lacks generated state the step
regenerates (owner-follows marks and indexes, search functions, a declared
schema evolution) is refused with `ProxiimaError::MigrationRequired`, whose
message names the migrate step. `StorageProxiima` resolves the storage settings
for migrate and maintenance commands: the database URLs, store number,
`PROXIIMA_PG_*`, missing-migration policy, runtime grants, and the embedding
runtime policy block that includes `PROXIIMA_EMBED_STALE_CLAIM_TIMEOUT_SECONDS`.
These commands can share the server's environment. `maintain-blobs` and
`maintain-storage` object actions also read `PROXIIMA_S3_*`.
The lookup rules are in [`Proxiima.Configuration`](ledger.md#configuration).

Before a rollout, call `proxiima::pending_migrations` with the incoming host's
migrators, frozen sidecars and vector storage choice. Use
`pending_migrations_with_policy` if the host allows missing versions. The plan
lists pending SQL by ledger and version, core ledger adoption, changed core
definitions and schema evolutions. It is a snapshot. The runner checks again
under the migration lock.

**Stop the old version before migrating** if the plan includes core SQL,
`AdoptPreviousHead`, `CoreDefinitions` or `SchemaEvolution`. Core migrations
can take `ACCESS EXCLUSIVE` locks on core tables. Replacing core definitions
takes that lock on `proxiima_core.memory` and other tables while replacing
triggers. A schema evolution blocks writes while moving rows and can leave
the old version unable to read them.

Otherwise the old version can keep serving only if the remaining changes
are compatible with it and their locks allow serving traffic. Check spiice
and host SQL, including calls to `install_sidecar`, which takes
`ACCESS EXCLUSIVE` on `proxiima_core.memory`. The plan omits generated
work such as [owner policy repairs](host-integration.md#owner-policy),
Follows index creation and search definition updates. Stop the old version
first if that work would block it or change a contract it relies on.

Run the migrate step before the first start and before upgrades that change
the schema or generated state. For example, run a job that completes before
the new instances start.

```yaml
apiVersion: batch/v1
kind: Job
metadata:
  name: proxiima-migrate
spec:
  template:
    spec:
      restartPolicy: Never
      containers:
        - name: migrate
          image: proxiima-mcp:<version>
          args: ["migrate"]
          envFrom:
            - secretRef:
                name: proxiima-env
```

A migration that rebuilds the vector indexes, as `0103` does, locks
`proxiima_core.embeddings` until they are built, and searches and embedding
writes wait. The builds use the migrating role's `maintenance_work_mem` and
`max_parallel_maintenance_workers`. On one machine 162,000 vectors of 1,024
components took 34 seconds with 8 GB and seven workers, 80 with 1 GB and two,
and 282 with PostgreSQL's default of 64 MB and two. Raise both for the migrating
role before the step (`ALTER ROLE .. SET maintenance_work_mem = '4GB'`) and reset
them after it. A parallel build takes that much shared memory, so a container
needs a `/dev/shm` at least as large (`--shm-size`; Docker gives 64 MB). The old
table and graphs stay on disk until the migration commits: keep the size of
`proxiima_core.embeddings` with its indexes free, and as much again for WAL.
Then run `VACUUM (ANALYZE) proxiima_core.embeddings`, because a rewritten table
starts without its visibility map.

`0103` fails, and changes nothing, if a stored vector has a component beyond
±65,504, the range of half precision. No text embedding model gives one; to be
sure, run this as the table's owner: 0 rules it out. Without the first line row
security hides every row from it:

```sql
SET app.proxiima_scope = 'platform';
SELECT count(*) FROM proxiima_core.embeddings
 WHERE public.vector_norm(vec) > 65504;
```

Before migrating, an administrator provisions the fixed read-only function
owners and grants the platform role permission to switch to them. Replace
`platform_role` below with the deployment's migration role:

```sql
CREATE ROLE proxiima_search NOLOGIN NOSUPERUSER NOBYPASSRLS
    NOCREATEDB NOCREATEROLE NOINHERIT;
GRANT proxiima_search TO platform_role WITH ADMIN FALSE, INHERIT FALSE, SET TRUE;
GRANT USAGE ON SCHEMA public TO proxiima_search;
CREATE ROLE proxiima_goal_reader NOLOGIN NOSUPERUSER NOBYPASSRLS
    NOCREATEDB NOCREATEROLE NOINHERIT;
GRANT proxiima_goal_reader TO platform_role WITH ADMIN FALSE, INHERIT FALSE, SET TRUE;
GRANT USAGE ON SCHEMA public TO proxiima_goal_reader;
```

Keep the runtime role outside both memberships. On PostgreSQL 16 and later, an
administrator that is not a superuser keeps an ADMIN-only membership in each
role it creates (with `createrole_self_grant` empty, the default); boot accepts
it while neither the pool's login nor its active role, nor any role they can
switch to, is or inherits that administrator. On managed PostgreSQL services
whose administrator login inherits a non-superuser management role that
implicitly passes `has_schema_privilege` on user schemas, boot checks other
logins' `search_path` `CREATE` reach through catalog schema ownership, explicit
`CREATE` ACLs, temporary schemas and `rolsuper`, while the runtime guard still
checks `has_schema_privilege` directly so a runtime login granted that
management role is refused. Boot also refuses a pool whose connections authenticate or run their
session as another role than the login its connection URL (or `PGUSER`) names,
as behind a pooler that logs in to PostgreSQL as another user, and a runtime
pool whose active role is not that login. Boot reads its own connection's row
in `pg_stat_activity` for this, so keep that view's default `SELECT` for
`PUBLIC`. Migrations temporarily give
these roles schema creation rights while replacing their functions, then revoke those rights. Preserve this function ownership when
reassigning restored objects. Candidate functions have no public execution
grant; the runtime grant phase grants execution on their catalog signatures
after migrations. Deployments that manage grants themselves must grant
`EXECUTE` on the `proxiima_search`-owned functions in each composed
schema and on the `SECURITY DEFINER` functions `proxiima_goal_reader` owns in
the core schema to their runtime role, again after each migrate step, since a release can add one.
Boot does not check these grants: a read whose function is not granted fails.
Candidate functions use indexes; ordinary memory RLS gates every returned id
and score. Goal visibility functions resolve exact publications and bound
series without widening the principal's owner roles.

Released migrations are immutable. The core migrations start at
`0069_baseline.sql`; the pgvector column and indexes are
`0070_pgvector_local_vectors.sql` and `0103_pgvector_embedding_signature.sql`,
which a store with a host vector index never applies
(`RuntimeBuilder::vector_index`, or `--host-vector-index` for `dev-migrate`).
The migrate step installs the baseline into a blank database
and adopts, in place and with its data, a store whose core ledger is exactly
the head the baseline replaced; until it runs, the plan lists that adoption and
boot refuses the store as not migrated. A store that records the baseline
continues from it. A store with any other core ledger is
refused with `SchemaResetRequired`, whose details name the release to migrate
it with first; the release notes carry the same name. A database migrated by a
newer release refuses an older
binary unless the host [allows missing migration versions](configuration.md);
then the older binary leaves newer core definitions in place. The migrate step
appends pending migrations to an existing supported database; a migration checksum mismatch
requires restoring the expected migration and database history, not editing
the ledger. Do not repair a failed boot with ad hoc SQL. See the
[migration procedure](contributing.md#migrations).

For encrypted PostgreSQL, use the URL's TLS options and the deployment's CA
trust. A successful TCP connection is not proof of the correct runtime grants;
exercise an authenticated owner read and write after deployment.

## Behind a connection pooler

The serving connection (`DATABASE_URL`) can go through PgBouncer in
transaction mode. Serving code keeps no state on a connection between
transactions: settings are `SET LOCAL` or `set_config(.., true)`, locks are
transaction locks, export and erase exclude each other through a table lock,
maintenance passes hold a lease row, and nothing uses `LISTEN`. A CI job runs
the storage suites that depend on this through PgBouncer.

- Use PgBouncer 1.26.1 or later (the CI job installs 1.26.1 or later from
  the PostgreSQL apt repository; Ubuntu 24.04 ships 1.22). Before 1.26.0 a
  parameter listed in `track_extra_parameters` that the server does not
  report back, `statement_timeout` among them, misbehaves when a client sets
  it at startup; 1.26.1 fixes security issues, one of them in SCRAM
  authentication.
- Set `max_prepared_statements` above zero: queries are protocol-level
  prepared statements.
- Proxiima sends `PROXIIMA_PG_STATEMENT_TIMEOUT_MS` as a startup option.
  PgBouncer refuses a startup option it does not track, so add
  `statement_timeout` to `track_extra_parameters`. Alternatively set
  `PROXIIMA_PG_STATEMENT_TIMEOUT_MS=0` and give the role its timeout
  (`ALTER ROLE runtime_role SET statement_timeout = '30s'`), which applies to
  every server connection the pooler opens as that role. Do not add
  `options` to `ignore_startup_parameters`: the timeout would be dropped
  without an error. `extra_float_digits` needs no entry; Proxiima does not
  send it.
- Migrations need a direct or session-mode connection. The migrate step, and
  the schema validation of boot and of every `maintain-*` command, hold a
  session lock and session settings, on `PROXIIMA_MIGRATION_DATABASE_URL` if
  set and on `PROXIIMA_PLATFORM_DATABASE_URL` otherwise. To put the serving
  platform pool behind the transaction pooler too, point
  `PROXIIMA_PLATFORM_DATABASE_URL` at the pooler and
  `PROXIIMA_MIGRATION_DATABASE_URL` at Postgres directly (or at a session-mode
  pool: with PgBouncer, a second database entry with `pool_mode = session`),
  as the same role and database; boot refuses another role or database.
  Without `PROXIIMA_MIGRATION_DATABASE_URL`, keep the platform URL direct or
  session-mode.
- Budget connections by where they are held. Each host holds a runtime and
  a platform pool of up to `PROXIIMA_PG_MAX_CONNECTIONS` client connections
  each (default 5), and a migration pool of the same size during boot and
  the migrate step.
  Behind a transaction pooler the runtime pools of every host share the
  pooler's server pool (`default_pool_size` per database and role), so the
  server's `max_connections` must cover the pooler's server pools, every
  direct or session-mode platform pool, migrations and operator sessions.
- An idle host keeps few server connections busy: the outbox and embedding
  drains wake on writes the host commits and otherwise back off to one claim
  every 30 s (outbox) and 60 s (embeddings, or
  `PROXIIMA_EMBED_WORKER_INTERVAL_SECONDS` if longer). Work another process
  enqueues is picked up within those intervals.
- AWS RDS Proxy pins a client to its server connection when a session sets a
  setting, creates a temporary table or uses prepared statements, which
  Proxiima's transactions do. It works, but pinned clients get little
  multiplexing; PgBouncer is the tested pooler.

## Container and network boundary

Build the default substrate-only MCP image:

```sh
docker build -t proxiima-mcp .
```

The image serves the core only: proxiima-mcp links no spiice. A deployment that
needs a spiice builds its own host that links it.

Supply the database connections, store number, and OIDC configuration through the
deployment's secret/config mechanism. Use a loopback bind for local use. A
non-loopback listener requires explicit network exposure, public URL, Host and
Origin allowlists. Terminate TLS at the trusted ingress and preserve streaming
HTTP. Configure proxy buffering, idle timeouts, request size, and shutdown grace
for the deployed workload.

REST needs a host built with `--features rest` and the runtime switch. Discover
its routes from `/v1/openapi.json`; see [protocol](protocol.md#rest-projection).

OIDC validates issuer, audience, signature and expiry, and lets in the logins
`PROXIIMA_OIDC_ALLOWED_SUBJECTS` lists, or everyone the issuer signs in with
`*`. A login's ID follows from the issuer's address and its `sub`
([who a login is](host-integration.md#credential-verification-and-identity-mapping)),
so nobody assigns one, and an issuer that moves to another address makes a new
person of everyone. The local issuer is a development tool; production uses an operated issuer and trusted JWKS. A
forwarder policy is a separate host decision and never inferred from arbitrary
request headers.

## Object storage

A host that carries downloads itself uses the
[download authorization interface](host-integration.md#blob-download-delivery)
before serving any new request, including a CDN cache hit or range retry.
Keep its object origin private and give storage coordinates only to its
trusted delivery adapter. Proxiima authorizes the exact object without fetching its
bytes. Delivery infrastructure and data transfer still incur their own costs.

The stock host signs download links instead when
`PROXIIMA_S3_PUBLIC_ENDPOINT_URL` names an endpoint readers reach
([the stock host's signed link](host-integration.md#the-stock-hosts-signed-link)).
That endpoint is reachable by readers by design: it must serve the bucket
path-style and check SigV4 signatures, and each link shows its reader the
bucket, the object key and the access key ID. A link is a bearer for its
object until it expires; to end every outstanding link at once, rotate the
store's key pair.

When replacing a deployment that issued presigned GET URLs, stop old issuers
and account for outstanding links before claiming per-request authorization.
Removing the issuing API does not revoke a URL already held by a client; let
those URLs expire or revoke their signing authority. Their validity follows
[S3's signing-credential and expiry rules](https://docs.aws.amazon.com/AmazonS3/latest/userguide/using-presigned-url.html).

Presigned upload links, staging, verified reads, reconciliation and object
purge use `PROXIIMA_S3_ENDPOINT_URL` with the configured credentials, region,
bucket and path style. Only the stock host's read links name
`PROXIIMA_S3_PUBLIC_ENDPOINT_URL`.

The upload `PUT` signs the declared `byte_len` as its `Content-Length`, so the
store refuses a body of any other length before it lands; a proxy in front of
it must pass the header through. Staging reads an object into memory up to
the declared length, at most eight uploads at a time per store instance
shared by its clones. Additional uploads wait for a slot.
See [`Proxiima.ObjectMaintenance`](ledger.md#objectmaintenance).

SigV4 signs the Host, including its port, the complete path, including any
endpoint prefix, and the query. A proxy in front of an upload link must forward
these unchanged to the store, or verify that original signed request itself
before translating it. Configure each address before signing; a signed link
cannot be rewritten to another address or path. The endpoint uses the HTTPS or allowed-plaintext host policy.

Every upload and every purge debt names the object store that holds its
bytes. By default the name is derived from `PROXIIMA_S3_ENDPOINT_URL` and
`PROXIIMA_S3_BUCKET` (scheme and host lowercased, default port and trailing
slash dropped; `aws/<bucket>` with no endpoint). Set `PROXIIMA_S3_STORE_ID`
to a stable name (`[A-Za-z0-9._-]`, up to 64 characters) when processes
that share one store reach it through different endpoint URLs, or when
several stores share one endpoint and bucket. A purge drain only deletes
debt owed to the store it is wired to; debt for any other store is left in
place, never cleared. A store does not move, so a server, or a library host's
`proxiima::object_maintenance_pass`, refuses to start while the queue holds
debt for another store. The error names the configured store, the store found
and the count: fix the `PROXIIMA_S3_*` settings, or drain that debt with
`maintain-storage` configured for the store it names.

An instance finishes an upload, or proposes what it may reuse, only for an
upload of its own store and bucket. One configured for another endpoint or
bucket is refused before it reads anything, so bytes verified at one
endpoint never stand in for an object given up at another.

### Upgrading to upload reuse

From migration 0098 a completion can attach a repeated upload of a file to
the payload its owner already holds in the same store, and mark the new
receipt as reused ([`Proxiima.Citations.reuseAction`](ledger.md#citations)).
A release before reuse does not read that mark. Its erase drops a reused
receipt without owing the receipt's own canonical object and transfer key
([`Proxiima.ObjectMaintenance.owesAtEnd`](ledger.md#objectmaintenance)), so
bytes that a late stage or a presigned transfer puts there outlive the
erase. Upgrade in two phases:

1. Run readers, erasers and maintenance that know the mark everywhere
   before any instance completes an upload with reuse. With the stock host,
   that means stopping every earlier instance before a new one serves:
   do not roll this release in beside an earlier one. A library host that
   composes its own object store can first deploy with a store that
   proposes `proxiima::ReuseProposal::KeepOwn`, which never reuses, and enable reuse
   in a second rollout.
2. Once one receipt is marked, never run an earlier release's erase or
   maintenance against the database again, including binaries restored with
   an older backup.

## Probes and shutdown

With health endpoints enabled, anonymous `/healthz` is liveness and `/readyz`
checks database reachability, shutdown state and observed embedding-client
configuration faults. A paused client keeps readiness at HTTP 200 with a named
degraded body, such as `degraded: embedding configuration fault: HTTP 401`,
containing only sanitized status codes or vector widths. A client that returns
vectors of another width than the configured embedding space pauses until the
route is replaced. With an object store, the body adds the
purge queue as the last drain pass left it, counts only:
`object-purge: owed=… due=… deferred=… stuck=…`. Purge debt never changes
readiness: readiness answers whether this replica can serve traffic now, and
background debt does not change that. Alert on `stuck` above zero, and run
`maintain-storage --retry-cold-object-purges` to see each stuck debt's key,
owner and last error. A background worker (a runtime feature's or a
spiice's) that ends before shutdown, by panicking or returning, is logged at
ERROR when it ends and adds the line `ended-workers: <label>, …` until the
process restarts; nothing restarts it, and serving and the other workers
continue. The probe shows only labels fixed in code: `outbox-publisher`,
`embedding-drain`, `object-purge`, `outbox-prune`, `metrics-sampler`, or a
spiice worker's declared name, each once, with a count where several workers of that label
ended (`outbox-publisher x2`). The log line carries the label as `worker`
and, for an outbox drain, the consumer name as `instance`; the counter
`proxiima.worker.ended` carries the same two as attributes and is the source
to alert on. Readiness returns 503 only when the
database is unavailable or shutdown has started; liveness continues to answer.
`/healthz` and `/readyz` answer without a token, for the orchestrator that
probes the pod address. An ingress routes only the MCP paths and does not
forward them.
An authenticated graph-resource read checks the served owner path.

### Metrics

The runtime reports four instruments through the OpenTelemetry API, once the
host has installed a meter provider
([host integration](host-integration.md#metrics)).

| Instrument | Kind | Unit | Attributes | Meaning |
|---|---|---|---|---|
| `proxiima.worker.ended` | counter | `{worker}` | `worker`, `instance` (an outbox drain's consumer) | Background workers that ended before shutdown |
| `proxiima.object_purge.debt` | gauge | `{object}` | `state`: `due`, `deferred`, `stuck` | The purge queue as the last pass left it; absent until a pass has run |
| `proxiima.outbox.pending` | gauge | `{record}` | `consumer` | Deliveries not yet published to each registered consumer; `0` when it is owed nothing |
| `proxiima.embedding.jobs` | gauge | `{job}` | `status`: `pending`, `processing`, `failed` | Embedding jobs by status; `failed` includes permanently failed jobs |

The two database gauges report what one background worker
(`metrics-sampler`) last read, and each collection asks it to read again
unless a read is outstanding. They report no data point before the first read
has finished, and none after a failed read rather than the previous number.

`proxiima-mcp` exports them over OTLP (HTTP/protobuf) when
`OTEL_EXPORTER_OTLP_ENDPOINT` is set
([configuration](configuration.md)) and installs no provider otherwise. The
standard OpenTelemetry variables (`OTEL_EXPORTER_OTLP_*`,
`OTEL_METRIC_EXPORT_INTERVAL`, `OTEL_RESOURCE_ATTRIBUTES`) configure the rest.
The export is a push: there is no scrape endpoint.

Accepted memory and Goal writes enqueue embedding work atomically without
calling the provider. A drain takes the jobs of the newest memory first, so one just
written waits for the batches already claimed, not for all that an import or a new
model queued before it. While texts keep arriving faster than the provider embeds
them, the older ones wait. A text is embedded passage by passage, so a long one
takes several inputs of a request. Only typed input refusals (413, 422, a local
input cap, or a 400 the HTTP adapter shows to be the input's) can become
permanent job failures. After a refused request with several inputs its texts are
sent one after the other, a passage in each request; the first passage refused
alone fails the job of its text, and the rest of that text is not sent.
OpenAI-compatible providers answer an input over the model's context with 400,
so after an indexing 400 the adapter sends one one-character sentinel with the same model, width and credentials: an embedded
sentinel makes the 400 an input refusal, a sentinel refused with 400, 401, 403
or 404 a configuration fault, and any other answer a transient failure. A
search query's 400 is transient and sends no sentinel. Transient failures keep
jobs pending and wait for backoff and any longer `Retry-After`. The jobs a
failed call was for move behind all jobs that were not deferred, and each
is then sent alone, so a job that fails on every attempt cannot hold back the
rest. Configuration faults (401, 403, 404, or a 400 the sentinel draws too)
pause the original client shared by its owners. Replace its
binding with a new client when configuration changes; mutating the same client
does not reset the pause. Drains observe changed routes and clear faults once
their old bindings are no longer active. Healthy clients continue draining.
The engine does not queue provider calls: the provider queues or refuses what
exceeds its capacity, and a 429 or 503 backs the client off. A drain pass sends
up to `PROXIIMA_EMBED_DRAIN_CONCURRENCY` batches at once (default 1), and each batch sends its Owners' calls at once. A search
embeds its query through the explicit query operation as soon as it is asked,
at up to 8 providers at once ([`laneConcurrency`](ledger.md#search)) where its
spaces have more; the HTTP adapter marks it with
`x-proxiima-embedding-purpose: search`, and ordinary single and batch operations send no purpose header. A search passes a
backoff that indexing published, and its own transient failure goes back to
the search without backing the client off. A configuration pause stops both.
A call already in flight can finish, but its success cannot clear a newer
refusal. The request deadline covers the provider call. A search waits for
the vector of its words that long too, but at most 10 seconds
([`querySecondsMax`](ledger.md#embeddings)). After that it goes on as when the
provider refuses: a hybrid search and a recall answer by words and say so. A
router client gives a route lookup at most 10 seconds as well.

`proxiima::serve` and `RunningProxiima::until_shutdown_signal` drain on
SIGTERM/SIGINT: readiness fails, listeners stop accepting, requests and streams
finish, then workers join. The runtime requests abort if a contributed worker
exceeds the shutdown grace (5 s, see
[`Proxiima.Operations`](ledger.md#operations)) or the runtime is dropped.
Set the orchestrator's grace above the longest allowed request. The earlier of token expiry and the configured maximum
stream lifetime starts the final drain for authenticated streams. The wrapper
delivers at most 16 ready frames, including one returned by a poll that
reaches the deadline. It closes as soon as the source would need to wait,
the source ends, or the frame limit is reached. See the
[authentication ledger](ledger.md#authentication).

## Embeddings

An embedding client enables semantic retrieval; lexical retrieval works without
one. A host may route clients per owner; the canonical host does so through
the gateway `PROXIIMA_EMBED_ROUTER_URL` names
([embedding router](host-integration.md#embedding-router)). The configured embedding space keys
vectors by model identity and dimension. The drain sends the provider the text
of each memory and the title and text of each Goal. Include any distinct document
preprocessing in the configured model identity. See the
[embedding rules](ledger.md#embeddings). Use the embedding migration/coverage APIs when moving an
owner between models.

| Signal | Action |
|---|---|
| No client configured | Use lexical search or install the owner's embedding route |
| Pending jobs falling | Allow normal catch-up |
| Pending/failed jobs persist | Inspect provider reachability, route refusal, and job errors |
| Stale processing claims persist | Inspect worker/storage health; expired claims are reclaimed, looked for at most once every third of the stale-claim timeout |
| Orphan embedding rows | Run authorized embedding maintenance |
| Poor minimum sampled recall | Inspect the affected model/dimension and HNSW tuning/index health; an aggregate can conceal a degraded owner |

`proxiima-mcp maintain-embeddings` performs one maintenance pass under the
embedding maintenance lease. Without `--limit` it queues each current version of
an embeddable schema that has no vectors recorded as those of its passages
(`embedding_heads.passages_version`), unless its job failed permanently; an
earlier version keeps the vector it has. The start of a server
queues at most the reconcile default limit of the [embedding
rules](ledger.md#embeddings), and stops at its startup budget. When
`PROXIIMA_EMBED_ROUTER_URL` is configured, the pass reconciles each owner's
routed `current` and `next` spaces rather than a single model, and skips an
owner whose route still lags its minimum route revision; a single-model pass
skips every owner a model move fenced. The host's operator-only observability
APIs expose backlog, coverage,
orphan counts, and recall checks. Their authorization is distinct from ordinary
owner retrieval. Vacuum and index rebuild scheduling depend on measured tuples,
bytes, latency, and recall; they are database operations.

The local canary samples nonempty owner/model/dimension strata deterministically
and bounds the number of exact/index comparisons. `sample_count` against
`available_strata` shows whether that observation covers every stratum.
Per-space counts and minimum sampled recall expose degradation within an
aggregate. No embeddings produces no canary; it is not perfect recall.
Inspect the actual query plan before treating an index comparison as evidence
about HNSW: a small fixture can choose another index path. The canary compares
the HNSW index alone with the stored vectors; it does not measure the signature
ranking that serves owners below the walk.

Neighbor overlap measures the sampled vector index, not usefulness for an
agent's question. The offline fixture command
`cargo test -p proxiima-storage-pg --test retrieval_quality --all-features --locked -- --nocapture`
with the test database configured reports judged Recall@5, MRR, nDCG, coverage
and latency by owner, encoder, search mode and tag selectivity, and fails when
Recall@5, MRR or nDCG of a stratum falls below its floor in the test file. Its
authored text and fixed feature-hash encoders establish a reproducible fixture
baseline, so a floor catches a ranking regression on that fixture; they do not
establish production embedding quality or a deployment threshold.

A store with a [host vector index](host-integration.md#vector-index) keeps no
local vectors: the recall canary and HNSW tuning apply to the host's index, not
the store. An unreachable index fails each drain pass and every search with a
semantic leg; lexical search keeps working. Pending debt in `proxiima_core.vector_index_debt` is
paid on the next drain pass after the index is reachable again, and a
maintenance pass repairs whatever the index lost.

### Second ranking of a recall

This is experimental and off by default: Proxiima needs no second model and brings
none. The settings may change or go in a later release. It takes both of those
below; with one alone the server does not start.

A search compares the question with each stored text by words and by vectors. A
reranking model reads the question and a text together, which ranks them better
and costs too much for every stored text. With `PROXIIMA_RERANK_BASE_URL` and
`PROXIIMA_RERANK_MODEL` set, `core_recall` reads more turns, memories and Goals
than it shows (`Proxiima.Search.rerankedRead`), has that server score them in one
request, and shows the best by those scores and the search's own order together.
Without these settings the order of the search stands. `core_search_memories`
always keeps its own.

The server answers `POST {base}/rerank` in the form of Jina and Cohere, as vLLM
and llama.cpp do. A request holds the question and texts of about a thousand
characters or fewer, of turns, memories and Goals at most twice
`Proxiima.Search.rerankedRead` each. A turn has the lines around it. They come
from every space the caller reads and from Goals that are shared with them one
by one: choose a server that may see all of them, also where each owner has
their own embedding provider. The texts are read for the request after the
search: what is gone or no longer the caller's to read by then is not in it.
Serve the model on a GPU. `BAAI/bge-reranker-v2-m3` reads many languages and is
small.

Each recall waits for it, at most `Proxiima.Search.rerankTimeoutMs`. Where it is late
or fails, the recall answers in the order of the search, and the log says
`recall without its second ranking` with the reason.

### Qdrant search caps

The [Qdrant index](host-integration.md#vector-index) bounds the work one
semantic search does with three caps of 32,768 each, counted apart. A search
past any of them fails with `StorageError::Unavailable` rather than answer a
page it cannot rank exactly; lexical search keeps working.

| Cap | What it counts | Action |
|---|---|---|
| `MAX_TIE_GROUPS` | Groups the graph shortlists while the search widens to settle its window's cutoff, memories tied at the cutoff included | Narrow the search's owners or window; many memories with one vector tie |
| Unsynced states (the same bound) | Keys whose owner or head update reached their state and not yet their chunks, which the search scores apart | Keep the index reachable: the debt drain retries each owner or head update that failed between its steps, and the retry clears its mark |
| `MAX_ZERO_BAND_SCANNED` | State points the search reads to list memories at score zero when fewer than its window score above it; `PROXIIMA_QDRANT_TIMEOUT_SECONDS` bounds that band as a whole too | Narrow the search's owners or window |

### Scale run

`crates/storage-pg/tests/scale_run.rs` measures vector search under owner scope
and whole-owner erase. The gates run it small, with a recall floor at the
default tuning; the size comes from the environment:

```text
PROXIIMA_SCALE_EMBEDDINGS=200000 PROXIIMA_SCALE_QUERIES=50 \
PROXIIMA_SCALE_ERASE_MEMORIES=11000 \
  cargo test -p proxiima-storage-pg --test scale_run --all-features \
    -- --nocapture --test-threads=1
```

Each search is one `search_memories` call with a limit of 10 for one of three
owners holding 1 %, 10 % and 89 % of the corpus; recall is the overlap with the
exact ten nearest of that owner. One run on PostgreSQL 18.6 with pgvector
0.8.3, `max_connections` 300 and `fsync` off, on a machine that did other work,
after `VACUUM ANALYZE`, with 200,000 embeddings and 50 queries per cell:

| Owner rows | `ef_search` | Iterative scan | Recall@10 | Mean ms | p95 ms |
|---|---|---|---|---|---|
| 2,000 | 100 | relaxed order | 0.998 | 7.0 | 8.4 |
| 20,000 | 100 | relaxed order | 1.000 | 27.2 | 29.4 |
| 20,000 | 400 | relaxed order | 1.000 | 27.3 | 29.6 |
| 178,000 | 100 | relaxed order | 0.866 | 15.3 | 18.1 |
| 178,000 | 100 | strict order | 0.666 | 15.0 | 18.6 |
| 178,000 | 100 | off | 1.000 | 235.3 | 261.8 |
| 178,000 | 400 | relaxed order | 0.904 | 15.5 | 20.5 |
| 178,000 | 400 | off | 0.904 | 15.6 | 19.2 |

The first, second and fourth rows are the default tuning. The vectors are
synthetic (16 cluster centers plus seeded noise, 384 wide), not text embeddings,
and this is one run: the table shows how the filtered index scan behaves on that
geometry and says nothing about retrieval quality on real text. Every build
draws its HNSW graph at random: over 20 builds on such corpora the 178,000-row
owner's recall at the default tuning lay between 0.83 and 0.90. The candidate
function scans the owner's memories when their chunks fit its scan budget
(expected for the 2,000- and 20,000-row owners here) and walks the HNSW index
past that budget, falling back to the scan when the walk returns fewer memories
than the search asked for (here 200). Past the budget it first gathers the
memories that the search's schemas, kind, time and tags leave, up to the budget,
and walks only when more are left. Every search names schemas, so what decides
is how many memories match, whether or not they have a vector yet. Tags that
leave more narrow nothing in the function: the search drops what lacks them and
asks for more. A scan first gathers the memories the search asks for by schema,
kind, time and tag. Up to four signature windows of them (here 3,200) are scored
exactly outright. More are ranked by signature, one bit per vector component
against the query rounded to eight levels, and scored exactly in that order, in
windows that double until few of the answer lie in the far half. A scan that
ranks is approximate, like the walk: it can miss a near memory whose signature
is far. A search that pages asks for more as it goes on; a memory only the wider
request finds, nearer than the last one shown, appears on no page. With
iterative scan off, an HNSW scan at `ef_search` 100 returns at most 100 rows and
is therefore expected to fall back to the scan; at `ef_search` 400 it can still
underfill after owner filtering, though here the walk is expected to fill the
window. The harness records recall and latency only and does not record which
path ran.

A cosine similarity below zero is reported as a score of 0, and candidates that
tie on their score are ordered by descending id. When the retrieved candidates
hold fewer memories of positive similarity than the search's limit, the rest of
the page is therefore filled in id order, not by distance, and the recall
figure counts those as misses: at the gate's size the 30-row owner, whose rows
are all candidates, reaches 0.96 for that reason alone.

Whole-owner erase is one transaction that holds the owner's exclusive fence,
which excludes every writer that holds a lock on one of the owner's memories or
Goals, so it takes no lock per memory, per Goal version, or per owned vector
index head. Its advisory locks are the owner fence, one per upload object key
that another owner's upload also names (a mounted object), one per published
Fact the owner received by transfer (it excludes an origin check that cannot
see the owner's row), and, on a host vector index, one per pending cross-owner
index debt row belonging to a transferred-in or transferred-out entity —
independent of the number of memories, Goal versions, vector heads, and
unshared uploads; the scale test
asserts that the count at a tenth of the size equals the count at full size. A source-scoped erase holds the fence only shared and keeps its lock
per selected memory, Goal version and origin Fact, as does a series erase.
A single transaction that inserts memories takes one advisory lock per inserted
memory, so split a bulk load into transactions well below the lock table's
size. PostgreSQL sizes the lock table, shared by
all sessions, for `max_locks_per_transaction` x (`max_connections` +
`max_prepared_transactions`) entries. When a transaction fills it, PostgreSQL
answers `out of shared memory` (SQLSTATE 53200) and the transaction rolls back
whole; that surfaces as `StorageError::Unavailable`. Raise
`max_locks_per_transaction` (a restart) until that product is well above twice
the number of object keys, received published Facts, memories and Goal versions
of the largest owner whose source-scoped erase must succeed. A whole-owner
erase needs room only for the owner's mounted object keys and received
published Facts.

See the [erasure and export ledger](ledger.md#erasure-and-export) for the fence wait.
A whole-owner or source-scoped erase waits for a running schema evolution. Each
attempt waits at most the fence lock timeout (5 s), and the erase retries a
bounded number of times; if the evolution is still running after that, the
erase fails with `StorageError::Retryable` and can be run again once the
evolution has finished. A series erase and the erase of a single memory wait
for the evolution in the same way, before they take a fence; a series erase
waits up to 5 s and then fails as retryable. A migration run that replaces
the core definitions locks every core table, in another order: against an erase
or any other writer of two core tables PostgreSQL can abort one of the two as a
deadlock victim. An aborted erase is retryable; an aborted migration run is run
again.

## Backup and restore

Back up PostgreSQL and every configured object store. PostgreSQL contains the
graph, typed sidecars, delivery state, and embedding jobs. Object storage holds
cited blobs. Forgotten memories stay in PostgreSQL with their payloads, so a
backup holds them until they are erased. Use PostgreSQL WAL/PITR or standard dumps and
object-store versioning with compatible retention.

Restore the object store first, then PostgreSQL to the same point. A
restored database names only the objects uploaded up to its point; an object
uploaded since stays in the store with no row naming it.

Restore a logical dump with `pg_restore --single-transaction`, so deferred
memory/sidecar constraints see both halves at commit. If a controlled restore
disables triggers, run `PgSidecarRegistryFrozen::integrity_check` afterwards;
disabled triggers cannot validate the restored pairing. Physical backup/PITR
does not replay table inserts.

After restoring either store, run `proxiima-mcp maintain-blobs`. It reports
missing referenced objects and unclaimed objects; it does not repair or delete
them, with one exception. Every pending or completed upload row claims the
canonical object of the upload that minted its bytes, whatever key it records,
so a staged upload's object is never an orphan. A canonical object that only
an aborted or expired upload implies was put after that upload ended, and one
a completed upload gave up for an earlier copy of the same file
([`Proxiima.ObjectMaintenance.claims`](ledger.md#objectmaintenance)) was put
after its debt drained. The command owes it as purge
debt and counts it as `newly-owed`, and the drain removes it. A canonical
object that no row and no debt names is reported as an orphan and left in
place. `maintain-blobs --sweep-unnamed-objects` also owes each such object
once it is older than a day (an owner import's lease), and the drain removes
it: a placement the store applied after its import's lease was drained, or
bytes whose rows were erased from PostgreSQL alone. Do not run the sweep
after restoring PostgreSQL alone: it deletes every object uploaded since the
restored point that is older than a day. A snapshot taken after a repeated
upload completed holds the debt on its own object, and one taken before holds
the pending upload; restoring both stores to the same point keeps either
consistent. Objects with purge
debt are reported as `owed` (the drain removes them), and transfer keys under
`pending/` that no in-flight upload claims as `stale-transfers`. Restore
missing objects from the backup, rerun reconciliation, and keep the restored
database closed to customer traffic until no referenced object is missing.
Report-only reconciliation is not a readiness receipt. Embeddings can be
rebuilt from retained content; lost content cannot. When restoring PostgreSQL behind a retained
[host vector index](host-integration.md#vector-index), quiesce pre-restore
processes and let in-flight provider requests (and the 60-second publish/drain
lease) drain or expire, then either switch to a fresh provider
namespace or advance `proxiima_core.vector_index_generation_seq` strictly past
the provider's highest recorded entry `generation`, delete `fence`,
`owner_revision`, and `head_revision` (switch to a fresh namespace if the
provider cannot report all four counters). Next settle both
`proxiima_core.vector_index_debt` and `proxiima_core.vector_index_unsent_intents`
via `ConnectedStorage::drain_vector_index_debt` — waiting out any fresh
60-second lease stamped when reconciliation restores a crashed predecessor and
repeating until **both tables are empty** (`count(*) = 0`) — before running a
full sweep (which clears and requeues any lost live heads, including superseded
and Goal-published versions, without pending debt masking them) and embedding
reconciliation, so new publications and metadata repairs are never suppressed by
retained counters.

## External deletion and publication

A server with an object store drains what it owes by itself, as it drains
embedding jobs: every `PROXIIMA_OBJECT_PURGE_INTERVAL_SECS` (default 60, `0`
turns it off) it sweeps uploads whose TTL passed before they were staged and
retries due object-purge debt. The first pass runs at boot, so a restart pays
what the previous process left owed. Scans and reports stay commands
(`maintain-blobs`, `maintain-embeddings`). `proxiima-mcp maintain-storage` runs
the same sweep (`--sweep-expired-uploads`) and drain
(`--retry-cold-object-purges`) for a host that runs no server, to list stuck
debt by key, or to name and drain another store's debt. Every pass, in-process
or not, takes one storage maintenance lease (a row of
`proxiima_core.maintenance_lease`), so no other pass starts on that database
while its lease is live. A pass that finds the lease held skips. The holder
renews the lease while it runs and before each batch, and deletes it when done. A pass whose lease expired
(it could not renew for a minute) stops at its next batch. A holder that
crashed blocks other passes until its lease expires, at most a minute. The
embedding maintenance passes (`maintain-embeddings`) hold their own lease the
same way. A pending purge is outstanding work, not completed
deletion. A failed delete backs its debt off so other debts can proceed.
The delay doubles up to the configured ceiling, with the exponent capped
at 40. See [`Causa.purgeRetryDelay_saturates`](ledger.md#object-maintenance-retry-arithmetic).
The report gives `due` (selectable now), `deferred` (backing off) and `stuck` (failed repeatedly; each
is listed with its key, owner, attempt count and last error). Debt owed to another
object store is left in place and listed by store, and the command exits
non-zero until a process configured for that store drains it.

Watch the publication publisher and intake health. An unavailable intake retries
captured records; a full pending bound refuses a new listenable write atomically.
Published-record retention reclaims delivered copies only, after seven days unless
`PROXIIMA_OUTBOX_PUBLISHED_RETENTION_SECS` says otherwise (`0` keeps them forever). It is independent of
the host's erasure and retention promises. Hosts must manage copies already
accepted downstream. See [data and erasure](data-and-erasure.md).

For command flags, use `proxiima-mcp --help` and each maintenance subcommand's
`--help`. For a failed check, keep the exact command and error; credentials and
bearers stay out of diagnostic artifacts.

### Search stage timing

To diagnose a search deadline, enable `proxiima::stage_timing=debug` in the
host's existing tracing filter. It is disabled at the usual info level. Events
name `stage`, `outcome` (`started`, `finished`, or `cancelled`), and
`elapsed_us`; cancellation records the stage active when the future was dropped.
`finished` means the future returned, including an error or an inner timeout,
and does not imply success. In particular, an embedding request's own
`timeout_at` can return a timeout as `finished`; an outer deadline that drops
the pending embedding call records `cancelled` instead.
The stages separate query embedding, provider work,
and the storage search, payload, and neighbor port calls (SQL for the PostgreSQL
backend). Search planning and authorization are timed too. Query and
index spans identify the work, and local search/call identifiers distinguish
concurrent operations; a process-local client number links a call to other
work sharing its embedding client. Durations use a local monotonic clock; identifiers and
parent spans do not propagate through remote transports. Query text, embedding
inputs, credentials, and provider answers are never included.
