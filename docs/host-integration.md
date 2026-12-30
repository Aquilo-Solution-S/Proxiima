# Host integration

An embedded host composes Proxiima with its own authentication, HTTP router,
extra stores, publication intake, and lifecycle policy. The `proxiima` facade
is the host boundary. A spiice receives typed services; it does not receive
raw core tables or resolve owners itself. See [concepts](concepts.md) for the
boundary and [configuration](configuration.md) for the settings inventory.

Read and write projector cursors through `Engine::load_source_cursor` and
`Engine::store_source_cursor`, using the request's `AuthzContext`. Goal display
fields are validated by `GoalPayloadWrite::from_payload`; its
`GoalWriteBuildError` carries the typed refusal. `GoalTopologyWrite::new`
takes a list of exact motivating Perspective versions, each declared with
`GoalMotivationRef::perspective(id)`, plus dependency and evidence lists.
An empty motivation list leaves the Goal independent of any Perspective. Evidence may be
empty, including when marking a goal achieved. HTTP routes are listed in
[protocol](protocol.md).

A new Perspective records actual guidance through
`DerivedMemory::guided_interpretation` or `DerivedMemory::guided_perspective`,
passing exact `GoalId` versions. The corresponding MCP inputs are `guided_by`
on `core_interpret` and on `core_derive` with `kind: Perspective`. Guidance is
separate from the payload's ordinary Goal references and its grounding.
`core_goal modify` preserves motivation when `motivated_by` is omitted;
an empty list clears it and a supplied list replaces it. New targets must be
readable and belong to the declaring version's owner.

## Goal collaboration

The [conceptual model](concepts.md#goal-collaboration) distinguishes context,
exact publication, and series work. See the
[Goal collaboration ledger](ledger.md#goal-collaboration).
`Engine` exposes audience grants, publication, work bindings, and
`fork_memory` through typed command ports.
Collaboration commands require an ordinary verified caller; restricted owner
forwarding and background delegation do not acquire unrelated Goal rights.

A grant's subject is a person or a Group, named by owner id (the MCP
`subject` argument is one UUID). A Group's members hold the grant as far as
their own Role allows, resolved when they ask: a member's Role caps the
grant's ceilings, and a member whose Role reads no Goals does not read the
Goal. Removing a member from the Group, or changing the edge above them, ends
that access at the next statement and leaves the grant row as it was. A grant
to a Group carries no `manage`, and storage refuses one that does. A person
who is invited directly and through a Group holds the join of both.

An existing Goal's title and progress use the existing `modify_goal`,
`transition_goal`, and `mark_goal_achieved` methods. A Goal guest needs a
grant that works Goals (`GoalAccess::Works`); every guest reads the Goal it
was granted on. A grant carries no owner administration, so one built from
`Role::admin()` is refused: `Role::editor().managing()` edits the Goal and
manages its audience. A member achieves a Goal by administering its owner,
not by a grant that only reads it. Goal creation, decomposition, and
motivation replacement still require owner authority. Omitted `space` on those MCP edit actions uses
the named Goal's owner; an explicit space remains a narrowing selector.

A/P authoring chooses `MemoryDestination::Owner` or
`MemoryDestination::WorkingGoal`. New work is bound in its transaction;
revisions require a current binding. Working through several Goals edits the
same series. `fork_memory` creates an independent series from an exact source
version; a schema's PG registration must explicitly permit typed copies.
Unsupported or owner-pinned payloads refuse generic copying.

Cited Abstractions retain their citation on a fork. A cross-owner fork creates
or deduplicates the destination's blob row and mounts the existing uploaded
object in the admission transaction; it never moves the source or copies the
file bytes. The destination citation has its own owner-scoped identity, and
the existing shared-object erase rules apply. Request replays create no new
citation or upload rows.
When source authority comes from a Goal publication, only its captured upload
is mounted; later private uploads of the same bytes are not copied into the
destination's metadata.

Pass the copied memory's version ID as `supersedes` to `core_derive` or
`core_interpret` to revise that line. A revision may retain the fork's exact
grounding without reading ancestor payloads; new source IDs still require the
caller's read authority. This applies to owner and working-Goal destinations.

`core_episode_commit` remains owner-authorized: its write-act Fact, optional
Facts, A/P items, and new Goals share one owner transaction. Goal guests use
`core_derive` or `core_interpret` for scoped A/P contributions.

Storage implementations accept `GoalEditPermit` for existing Goal edits;
creation and decomposition keep `OwnerWritePermit`. Goal permits never convert
to owner permits. `StorageError::Forbidden` represents authorization refusal
for both Goal and membership commands. Public owner-role collections and
`authorized_read_owners` retain their owner-only meaning; internal candidate
owner selectors still require exact-row RLS admission.

For an explicitly published Fact citing an uploaded object,
`CitedBlobReadService::collect_verified_for_goal` selects the upload captured
at publication. It verifies the bytes and refuses an absent or revoked route;
a later upload cannot replace its filename or object version. This read does
not grant access to other uploads or uncited objects.

## Blob download delivery

A consuming host binds its download boundary once, while constructing its
HTTP route, to one registered read tool or exact read action through `BuiltProxiima::blob_delivery(operation)` (or the running handle's equivalent). Binding
refuses absent, resource, and write-operation keys; a dispatcher needs an exact
read action. The retained boot witness must match the read service; a spiice cannot bind
its shared service using another engine's witness or registry. The resulting
host-only `CitedBlobDeliveryService` fixes that
operation for its lifetime. The host chooses a key whose declared meaning
includes byte delivery; that policy choice belongs to the consuming host's
catalog, for example its own document-download action.

Call `authorize_delivery` on that handle for each new download request.
`CitedBlobDeliveryRequest` selects either `Owner` access or an exact
`GoalPublication` (owner, Goal, Fact admission and cited object). Admission
checks the caller's `CapabilitySet` against the bound operation using the
existing dispatch policy, then validates authority expiry, runtime binding,
and the owner row or exact publication route. This preserves existing
mandatory-read behavior for the deployment's served surface; it does not
create another capability policy. A caller or delegated phase scoped only to
an unrelated command is refused before locator lookup.

The backend returns the captured upload's canonical object and metadata. It
makes no object-storage request and collects no bytes. The delivery handle
and locator-bearing types are host-only; they are neither in the spiice SDK
nor published in the shared services bag. Spiices retain `CitedBlobReadService`
for bounded, locator-free verified byte reads.

The returned `AdmittedCitedBlobDelivery` has no public constructor, `Clone`,
or serialization. Consume it with `into_parts()` to hand the bound request
and `CitedBlobDeliveryTarget` to the host's trusted delivery adapter. The target
names the private object store, bucket, key, upload and immutable content
metadata. A host that carries the bytes keeps these coordinates to itself:
they must not enter its client responses or logs. It supplies storage
credentials and transfers the admitted object; Proxiima supplies no gateway
implementation.
The stock host's one other transport is the
[signed link](#the-stock-hosts-signed-link). The backend delivery port requires a private `CitedBlobDeliveryPermit` binding
the checked caller and request. Only the service can mint it after admission;
the concrete store and boot witness stay on `BuiltProxiima` and
`RunningProxiima`, outside `AppContext` and shared spiice services.

A host that carries the bytes admits every GET, HEAD, range, retry and
cache-hit request anew using the authenticated caller's existing authority
model. Refuse delivery if
admission fails; do not cache successful authorization decisions. A transfer
already admitted may finish. Preserve the exact admitted object and upload;
never replace a Goal publication's captured upload with a later same-content
upload. Serve untrusted files as attachments with a non-renderable content
type and `X-Content-Type-Options: nosniff`. Client-side cached or downloaded
bytes cannot be recalled. The [decision](decisions.md#blob-downloads-separate-authorization-from-delivery)
records this authority and delivery boundary.

### The stock host's signed link

`Proxiima::run` serves the host tool `core_read_url` when its object store has
`PROXIIMA_S3_PUBLIC_ENDPOINT_URL`; without it the tool is neither listed nor
answered. `Proxiima::build` serves no such tool: an embedding host answers
that name itself and declares it with `READ_URL_EFFECT` and `READ_URL_ANSWER`,
which mark its answer a credential. The tool takes exactly `cited_object_id` and `space`, both
hyphenated UUIDs, `space` naming the owner the file belongs to. Each call is
one `Owner` admission through delivery bound to
[`Proxiima.Citations.readUrlOperation`](ledger.md#citations); an object that
does not exist and one the caller may not read get the same refusal.

An admitted call answers `read_url`, `expires_at` (RFC 3339), `filename`,
`mime` and `byte_len`. The link is a SigV4 query-signed GET on the public
endpoint, path-style under the bucket, signed with the store's key pair for
[`Proxiima.Citations.signedLinkSeconds`](ledger.md#citations) and answered as
an attachment of type `application/octet-stream`. It is a bearer for its one
object until it expires: the object store checks the signature, not the
reader. A reader revoked after issuance is refused the next link and keeps
the one it holds until it expires; removing the store's key pair ends every
link at once.

A signed link shows its reader what it signs: the public endpoint, the
bucket, the object key (`objects/<upload_id>`) and the access key ID in its
credential scope. The key ID names the key pair and grants nothing; the
secret key never leaves the host. Neither link nor answer names the private
object-I/O endpoint or the store's identity.

`collect_verified` and `collect_verified_for_goal` remain bounded in-process
reads for workers that need integrity-checked bytes. They share authorization
with delivery admission and verify the complete body before returning it. A
host that writes a large file onward without holding it whole opens the read
through `CitedBlobReadPort::open_verified` and calls `read.bytes.into_stream()`.
The host keeps what it wrote unpublished until `next_chunk()` returns
`Ok(None)`, the stream's successful verdict.

## Boot a composed host

Implement `SpiiceApp` for the application bundle. Defaults are applied first;
environment and explicit builder calls then overlay them. A spiice crate
serves its `spiice_bundle!` bundle as an app with `proxiima::spiice_app!`
(host tier; its rustdoc lists the keys), behind a feature that links
`proxiima`.

```rust
use proxiima::{AppInfo, SpiiceApp, RuntimeBuilder};
use proxiima::spiice::{SpiiceBundle, SpiiceRegistry, SpiiceRegistryError, NamedMigrator};
use std::net::SocketAddr;

struct MyApp;

impl SpiiceBundle for MyApp {
    fn register(_: &mut SpiiceRegistry) -> Result<(), SpiiceRegistryError> { Ok(()) }
    fn migrators() -> Vec<NamedMigrator> { Vec::new() }
}

impl SpiiceApp for MyApp {
    fn app_info() -> AppInfo {
        AppInfo { id: "my-app", title: "My App", version: env!("CARGO_PKG_VERSION") }
    }

    fn configure(builder: RuntimeBuilder) -> RuntimeBuilder {
        builder.store_number(3).mcp_bind(SocketAddr::from(([127, 0, 0, 1], 31415)))
    }
}

#[tokio::main]
async fn main() -> Result<(), proxiima::ProxiimaError> {
    if std::env::args().nth(1).as_deref() == Some("migrate") {
        return proxiima::StorageProxiima::<MyApp>::app().from_env().migrate().await;
    }
    proxiima::run::<MyApp>().await?;
    Ok(())
}
```

A host that sets options in code, beyond `SpiiceApp::configure`, passes them to
`Proxiima::configure(|b| b.owner(owner))`; they win over the environment layer
and over `SpiiceApp::configure`.

A host that reads settings of its own declares them once with
`proxiima::settings!` and returns them from `SpiiceApp::settings`.
`from_env()` logs a warning naming each `PROXIIMA_*` variable that neither the
facade (`proxiima::settings::all`) nor the host declares; a host that reads the
process environment through a lookup calls `proxiima::settings::warn_unknown_env`
itself. `proxiima::settings::markdown_table` renders the host's operator table
from the facade's rows and its own.

`StorageProxiima::migrate` is the host's migrate step and the only path that changes
the schema: it applies every pending core and spiice migration, initializes
the store number, and applies the runtime grants when they are configured.
`build()`, `run()` and `StorageProxiima::connect_storage`, the storage of a one-shot
maintenance command, only validate and refuse a database the step has not
brought current with `ProxiimaError::MigrationRequired`. Expose the step as
`<host> migrate` and run it before starting or replacing servers
([operate](operate.md#postgresql-and-migrations)).

`migrate` and `connect_storage` resolve the storage settings only
([`StorageConfig`](https://github.com/Aquilo-Solution-S/proxiima/blob/main/crates/proxiima/src/runtime_config.rs)),
so the app that serves also runs them: no listener, authenticator or served
surface it configures refuses them. A command that shares the server's
environment uses `StorageProxiima::app().from_env()`, as
`proxiima-mcp migrate` does with its process settings, or
`StorageProxiima::app().from_lookup(lookup)` for an injected source. Use
`app.storage()` to reuse a configured facade. The command ignores malformed
serving values and resolves its storage settings after applying explicit overrides.
The lookup rules are in [`Proxiima.Configuration`](ledger.md#configuration).

The host normally implements `SpiiceBundle` and links one or more spiices;
the tuple `SpiiceApp` implementation folds configuration, services, and HTTP
mounts left to right. `build()` gives a booted runtime for embedding; `run()`
also binds configured listeners. Both start configured background workers.
`boot_engine()` boots the engine alone, with no runtime feature and no host
services, for host work that must finish before any of them runs. Authenticated MCP
requests carry a server-resolved `AuthzContext`; callers never supply a
resolved owner or role.

`build()` and `run()` drain every frozen `RetiredFactContract` after the host-state
participant, system authority, and host services are composed, before engine
startup, listeners, background workers, or returned services can operate. The
pass inventories owners in bounded pages and commits each owner's bounded
series pages through `Engine::retired_fact_erase`, including forgotten versions,
embeddings, and the registered exact-Fact host inverse. Serving uses the
validated runtime and platform pools, not a migration-role callback.
`boot_engine()` drains them the same way before it returns the engine, with
no host services composed.

Any inventory, scope, inverse, lock, or storage failure aborts startup through
`ProxiimaError::Engine`, preserving the concrete error source. Committed pages
stay erased; the next boot derives remaining work from the store. Database
commit leaves external-object purge debt to the existing maintenance/readiness
contract. Stop old emitters before deploying this erase-capable release, retain
the inverse-only declaration and sidecars through its successful boot in each
store, then deploy the later schema-only guarded DROP release. A migrate-only
job cannot run host inverses. See [data and erasure](data-and-erasure.md#spiice-scoped-erase-and-retention)
and [the transactional DROP guard](contributing.md#migrations).

The embedding provider receives the text of each memory whose schema embeds and
the title and text of each Goal version, whatever its payload schema declares,
as passages: whole sentences up to the passage chars of the [embedding
rules](ledger.md#embeddings), a longer sentence in pieces. Each passage has a
vector, so one matter of a long text is found like a text of its own, and a
recall shows the passage that matches (a store with a host's vector index: the
start). A vector made before texts were cut so keeps answering. Reconciliation
queues the current version of a text longer than a passage, and of every text of
a host's own schemas, once more: the start of a server at most the reconcile
default limit of the embedding rules, within its startup budget, and
`maintain-embeddings` without `--limit` each whose job has not failed
permanently. An earlier version keeps its vector. The engine does not queue
embedding calls; the provider queues or refuses what exceeds its capacity. `EmbeddingRuntimePolicy::with_drain_concurrency` sets how
many batches a drain pass sends at once; a batch sends the claims of each of its Owners at once. Every search query goes through the
client's `EmbeddingClient::embed_query` operation; its default uses the
ordinary embedding algorithm, and an HTTP adapter can carry the query purpose
to a host's admission boundary ([operate](operate.md#probes-and-shutdown)).

With an object store configured, the runtime sweeps expired uploads and drains
object-purge debt itself (`RuntimeBuilder::object_purge_interval`, default 60
seconds, zero turns it off); a host built on the runtime writes no code for it.
A library host that composes `proxiima_storage_pg::PgStorage` and `CitedBlobStore` without the
runtime calls `proxiima::object_maintenance_pass` on a cadence no longer than
the upload TTL. The pass takes the same storage maintenance lease as the
runtime and `maintain-storage`, and skips when another pass holds it. Both
the runtime's boot and the pass refuse while the purge queue holds debt for
another object store; see [operate](operate.md).

Migration ledgers are checked before any schema change. A recorded version
must be shipped by a composed source using that same ledger; sources sharing
a ledger are checked as one set. Separate ledgers are never populated from
another ledger.
A core ledger that records the baseline continues from it. A core ledger that
is exactly the head the baseline replaced is adopted: the migrate step brings
that store onto the baseline in place. Any other core ledger that is not blank
is refused with `SchemaResetRequired`, whose details name the release to
migrate the store with first.

A host that deliberately shares a database between releases can explicitly set
`RuntimeBuilder::missing_migration_policy(MissingMigrationPolicy::Allow)`.
The deployable host's migrate step, its serving validation and its
maintenance commands read the same choice from
`PROXIIMA_MISSING_MIGRATION_POLICY`, as does `tools/dev-migrate`. Standalone
planning and preflight callers use the corresponding `_with_policy`
functions; the ordinary functions reject missing versions. Allowing missing versions still rejects
dirty ledgers, changed checksums, and migration lanes that would replay or
reorder previously applied work.

The locks by which an erase excludes writers belong to a release, not to the
database: a binary of another release may take different ones. While releases
share a database, do not erase an owner; drain to one release first.

Read-only boot and planning share the runner's migration lock so they cannot
validate between source commits. They fail after a five-second lock wait.
Complete the migrate step before starting servers; allowing missing versions
does not bypass this serialization.

`StorageProxiima::migrate` and boot freeze the core/spiice PG sidecars of the bundle
themselves. A standalone preflight caller freezes the same: register core
sidecars and the bundle's sidecars in a `PgSidecarRegistry`, then call
`freeze_against(&registry)` with the frozen spiice registry, and pass
`&sidecars` as the third argument to `preflight_without_migrations` (its
`_with_policy` form takes it before the policy). `HostTemplate::new` takes the
owned frozen sidecars as its fourth argument and includes the composition in
its template identity. The runner itself, `run_core_and_spiice_migrations`,
is test support, exported only with the `testkit` feature; test templates use
`proxiima::testkit`. To test a host's `runtime_grants(true)` step, make its
database with `proxiima::testkit::SplitRoleDb::create_ungranted`.

The runner derives Follows owner RLS from this registry before and after the
spiice migration lanes, including runs with no pending SQL. Serving
preflight checks the generated marks, owner indexes and
[owner policy records](#owner-policy) without changing them.
Normal boot supplies this registry automatically. See
[sidecar owner modes](build-a-spiice.md#2-persist-the-typed-payload).

For searchable spiices, the same frozen registry also carries the generated
candidate definitions. The migrate step installs them after the spiice lanes,
in the final migration transaction under the whole-run lock.
The definitions and their privilege envelope roll back together on failure.
No new migration is required for a generated function-body update, and
already released migrations remain unchanged.

Serving boot validates the installed bodies, signatures and security settings;
it does not replace candidate definitions. Run the composed host's migrate
step before first serving or upgrading its search definitions. Serving validation
checks the same live catalog without DDL. `MissingMigrationPolicy::Allow`
does not waive this match: a binary whose generated definitions differ from
the installed ones cannot start serving. This startup check does not terminate
already-running replicas; drain incompatible replicas before switching definitions. A release version does
not order nightly definitions. Run one intended migration binary for the
deployment, then start servers built with its composition; rolling back requires
an explicit migration run with the intended definitions too.

When a host first runs this runner on an existing database, three
things change. A Follows table gets the host rule (its `owner_id` AND its
memory) whatever class the spiice's SQL gave it, so owner reads stop
returning rows of forgotten memories. A Follows table without an index
leading with `owner_id` gets `<table>_owner_follows_idx`, built inside the
migration transaction with a plain (non-concurrent) `CREATE INDEX`, which
blocks writes to that table while it builds. Until one migrate step with the
composition's frozen sidecars has written the marks and indexes, serving boot
refuses with `ProxiimaError::MigrationRequired`, and
`preflight_without_migrations` with `MigrationError::SidecarOwnerRls`.

### Metrics

The runtime records through the OpenTelemetry metrics API and installs no
provider. The host installs its meter provider with
`opentelemetry::global::set_meter_provider` before it calls `build()` or
`run()`: the runtime takes its meter when it starts its features, and a
provider set later does not reach it. The global provider belongs to one
version of the `opentelemetry` crate, so the host depends on the version that
the workspace `Cargo.toml` names on its `opentelemetry` line, which is the one
Proxiima links. Without a provider nothing is recorded and no database query
is made on behalf of metrics. [Operate](operate.md#metrics) lists the
instruments.

## Authentication and owner scope

An ordinary bearer-authenticated write follows this path from credential to
commit. Each stage can refuse before entering the next. The
[conceptual model](concepts.md#identity-and-ownership) explains the identities
and roles carried through it.

```mermaid
sequenceDiagram
    participant C as Client
    participant A as Authentication
    participant E as Transport and gate
    participant G as Engine
    participant P as PostgreSQL
    C->>A: Bearer credential
    A->>A: Verify token and map issuer/subject
    A->>A: Resolve personal/group roles
    A-->>E: Sealed AuthzContext / OwnerScope
    E->>E: Select default owner or per-call space
    E->>E: Check capability and owner role
    E->>G: Command + authorized scope
    G->>P: Transaction + scoped permit
    P->>P: Enforce RLS and constraints
    P-->>G: Commit result
    G-->>C: Reply
```

An MCP session binds a transport session id to the authenticated principal and
default owner; the credential's effective roles are kept unless the host
confined them. It is routing state with an idle lifetime, not a new role
grant. The transport session closes after `PROXIIMA_MCP_SESSION_IDLE_SECS`
(`0` turns this off) without session traffic, which includes a running call's
progress notifications; this idle timeout does not close it while a request on
it is unanswered with its response stream connected, or while a GET stream is
connected. Those streams still end at the limits below, and the owner binding,
which only requests refresh, expires after an hour idle; the next
`initialize` or request on the session then closes it.
`WriterAttribution.via` is separate write provenance: `null` means a
direct principal call; a UUID names the caller/session attested by the
credential. Subsequent MCP requests reauthenticate and recheck the binding.
Long-lived streams begin their final drain at token expiry or the maximum
stream lifetime, whichever comes first. Revalidation uses those deadlines
and has no live revocation probe. See [MCP response handling](protocol.md#owner-scope)
for the frame limit and end conditions.

### Credential verification and identity mapping

Provide an `Authenticator` through `RuntimeBuilder::authenticator`, or use the
OIDC adapter from `auth-oidc`. The authenticator validates the bearer, says
which person the login is, and produces owner access for the request. The
`X-Proxiima-Owner` value is a raw owner UUID selected from that authorized
scope. It is not an authorization proof.

With the OIDC adapter a person is a login: `UserId::of_login(iss, sub)`, the
UUIDv5 of the token's `sub` in the namespace that the UUIDv5 of its `iss` in the
URL namespace is. Nothing stores or assigns that ID, and any UUID library gives
it:

```sh
python3 -c 'import sys, uuid
issuer, login = sys.argv[1:]
print(uuid.uuid5(uuid.uuid5(uuid.NAMESPACE_URL, issuer), login))' \
  https://issuer.example alice
```

Both strings count to the letter. Two logins of one human are two people, and
an issuer that changes its address or its subjects makes new people of
everyone: they start with empty spaces. `proxiima-mcp import --login` gives a
new login the space an [archive](data-and-erasure.md#receipts-and-export) of the
old one holds. A host that keeps a directory of people, where one human has
several logins or a name, reads it in its own `Authenticator`: it validates the
token with `OidcTokenValidator` and names the `UserId` itself. So does a host
whose people keep IDs it gave them before.

A host that runs agents of its own says there which one a login is:
`AuthzContext::with_trusted_model_id` binds the model identity its writes carry,
and `without_default_owner` makes such a runner name the space it works in.

`OidcAuthConfig::allowed_subjects` says who may come in: `AllowedSubjects::Only`
those logins, or `Everyone` the issuer signs in. A forwarder the host's
`OwnerAccessPort` names comes in beside them.

The stock `OidcAuthenticator` and `OidcBindingSet` retain the verified token
payload on that request's `AuthzContext`. For an unconfined ordinary person's
sign-in (not a forwarder, and no `owner` claim on the token) whose resolved roles carry their personal space, they also set that
personal space as the trusted default owner so clients omitting
`X-Proxiima-Owner` start there on `/mcp`, `/v1`, and host `mount_http` routes
([`Proxiima.Transport.oidcDefaultOwner`](ledger.md#transport)). A token carrying
an `owner` claim (whatever its value) receives no default. A Spiice handler reads the payload through
`ctx.authz().verified_claims()`, which borrows an immutable JSON claim map
without exposing the bearer. The map includes registered claims; the host or
Spiice interprets its application-specific fields. Owner selection and
narrowing preserve the map, while each authentication supplies its own values.
Custom authenticators may attach their already verified payload with
`AuthzContext::with_verified_claims`; contexts without one return `None`.

### OAuth discovery

`ResourceServerMetadata` publishes the RFC 9728 documents that tell an MCP
client where to sign in, and the client requests exactly their
`scopes_supported`: `openid offline_access`, then the entries of
`additional_scopes`. A host whose bearer must carry more lists it there. A host
that exchanges the bearer at Zitadel (RFC 8693) lists the audience scope its
exchange requests, because Zitadel grants an exchange only scopes the subject
token already holds:

```rust
use proxiima::{
    AuthorizationServers, ResourceServerMetadata, RuntimeBuilder, ScopeToken, ScopeTokenError,
};

fn configure(builder: RuntimeBuilder) -> Result<RuntimeBuilder, ScopeTokenError> {
    Ok(builder.resource_metadata(ResourceServerMetadata {
        public_url: "https://erp.example.com".to_string(),
        authorization_servers: AuthorizationServers::Issuers(vec![
            "https://auth.example.com".to_string(),
        ]),
        additional_scopes: vec![ScopeToken::parse("urn:zitadel:iam:org:project:id:42:aud")?],
    }))
}
```

`ScopeToken::parse` refuses an RFC 6749 `scope-token` violation, such as two
scopes joined by a space. Parse each scope where it enters the host, for
example while reading its configuration.

For a host that fronts one upstream identity provider with a public PKCE client,
set `authorization_servers` to `AuthorizationServers::PublicClient`. The host
then publishes RFC 8414 authorization-server metadata at both
`/.well-known/oauth-authorization-server` and
`/.well-known/oauth-authorization-server/mcp`, and accepts stateless RFC 7591
registration at `/oauth/register`. The upstream provider remains the issuer of
authorization and token responses; the host only supplies discovery and echoes
the registering client's redirect URIs.

### Capability admission

The scope gate judges the caller's role on the owner the call's `space`
resolves to.

The session owner, `X-Proxiima-Owner`, and any trusted default select a default
destination from the credential's effective roles
([`Proxiima.Transport.settleHeaders`](ledger.md#transport), [`Proxiima.Transport.settleCredential`](ledger.md#transport)). Ordinary reads retain the effective readable
owner set. A host requiring a tenant boundary must return a confined
`AuthzContext` from its authenticator, using `narrowed_to_owner` when deriving
it from broader authority. Apply `narrowed_to_owner(tenant)` before
`with_default_owner(tenant)` for a tenant-confined URL-only connector:
narrowing clears any prior default, including the stock OIDC personal default.
`with_default_owner` chooses a default without confining that authority. A host
embedding `proxiima-auth-oidc` that wants headerless `/mcp`, `/v1`, or
`mount_http` requests refused without confining the caller either wraps
`OidcAuthenticator` (which takes no role shaper) and calls
`without_default_owner()` on its result, or uses `OidcBinding::with_role_shape`
with a shaper that calls `without_default_owner()`. A caller's self-Perspective does not populate
Goal motivations. Hosts supply exact `motivated_by` versions explicitly,
including in episodes; `guided_by` records actual guidance on a Perspective.

Tool admission combines two distinct policies. `ServedSurface` configures a
deployment through `RuntimeBuilder::served_surface`; every declared read-only
tool/action and core resource remains served. `ToolScope` is the authenticated
caller's exact key set, including reads and resources. `CapabilitySet` applies
both policies before the independent owner-role gate. Neither policy supplies
owner authority.

A dispatcher requires its declared action key, such as `core_upload:prepare`.
A resource requires its template or static key, such as `resource:memory`;
`resource:how-to` controls the guide too. A bare dispatcher does not grant its
actions. Listings and calls use the same actual declaration, including dynamic
host tools. A tool's `openWorldHint` describes the operation's reach, independent
of authorization reads by the scope gate. Custom role shaping may narrow each
policy without converting one into the other. Replace deployment
`.tool_scope(...)` calls with `.served_surface(ServedSurface::...)` and
`tool_palette_excluding` with `served_surface_excluding`. Retain `ToolScope` for
caller scopes.

A host that records what a call did reads the key the gate decided on from
`ToolCtx::judged`, set by the gate before it decides, so a refused call
carries its key too. A host wrapping `DynamicHandler` receives it with the
reply from the observed adapter entrypoint:

```rust
let (judged, reply) = handler.call_tool_observed(request, &context).await;
// `judged: Option<ScopeKey>`, also when `reply` is `Err`.
```

A tool's failure and a refusal the caller can correct, such as a refused
argument or an idempotency conflict, are `Ok` with `is_error` set, so a host
that counts outcomes reads that field too. [Protocol](protocol.md#errors) lists
these refusals.

Such a host mounts its handler with `McpEdge::mcp_service_wrapping`, which
builds the same service as `McpEdge::mcp_service` and passes each session's
native handler to the host's closure. The service owns its sessions either
way, so the auth layer is derived from that same value with
`auth_layer_with_metadata`.

An in-process host keeps the whole `ToolReply` and the same observation with
`ToolHost::call_tool_reply_observed_in_request`:

```rust
let (judged, reply) = host
    .call_tool_reply_observed_in_request(name, args, caller, Some(auth), request_services)
    .await;
```

A host tool's input schema goes to `tools/list` as written, its own `x-`
keywords included. A keyword under `x-proxiima-`, in any letter case, is
Proxiima's, so the listing leaves out a host tool whose schema carries one and
logs a warning naming the tool and keyword
([`wireExtensionAdmitted`](ledger.md#tool-surface)); calls are unaffected.

Tools that return a small structured object with an image or with follow-up MCP
`resource_link` blocks answer `ToolReply::StructuredWithContent`;
`ToolReply::structured_with_links` builds it from `ResourceLink`s. What each
surface sends of it is in the [protocol](protocol.md#errors). Put an image's
bytes in its block alone: MCP sends the object twice, as `structuredContent`
and as text.

A host may also expose its own non-`proxiima://` MCP resources and URI templates
beside the substrate catalog by implementing `HostResources` and wiring it with
`RuntimeBuilder::host_resources` or `ToolHost::with_host_resources`. Proxiima
keeps the `proxiima://` scheme unconditionally across inbound requests, listings,
templates, and returned content URIs. Edge authentication runs ahead of every
callback and `HostResources::read` receives a `ToolCtx` with the same boot and
per-request services as `HostTools`, but host resources bypass the registry's
`RequestBehavior` onion and static `ScopeKey::Resource` gate; the host must
authorize every entry in `list` / `list_templates` and independently authorize
every direct `read` (a client can call `resources/read` without listing first).

`call_tool_reply_in_request` and `ServerHandler::call_tool` run this same
path and drop the key. It is `None` when the call failed before the gate
derived one. A behavior wrapping the gate reads `ctx.judged()` from its own
clone of the context once the call returns.
It names the key from the descriptor:
`ToolDescriptor::title_of(&key)` returns the tool's `Tool::TITLE` for a bare
key and the action's `ActionArgSpec::title` (`ArgvActionSpec::title` for
an argv dispatcher) for `tool:action`, so the host keeps no word list of its
own.

### Tool-list notifications

Use `CoreMcpTools::with_tool_list_notifier` or `ToolHost::with_tool_list_notifier`
to advertise tool-list changes. Call `ToolListNotifier::notify` for the affected
owner on every replica after each mutation that changes their tool surface.

### Forwarded owner access

An embedded host may install an `OwnerAccessPort` and an optional forwarder
policy. Reads are set-based and owner-scoped; writes pass through the engine's
authorization and command ports. Do not recreate owner predicates in a spiice
or add a caller-controlled ACL/share set.

`PROXIIMA_FORWARDER_SUBJECTS` names the forwarding logins by their `sub` at
`PROXIIMA_OIDC_ISSUER`; in Rust, `ForwarderPolicy` takes their
`UserId::of_login`. A named forwarder signs in without standing in
`PROXIIMA_OIDC_ALLOWED_SUBJECTS`, and a host that names no other login lets in
nobody else. For such a login the signed token must carry an
`owner` UUID claim, a `read` claim, a `goals` claim, a `by` principal UUID and
an explicitly present `via` claim containing a session UUID or `null` for a
direct principal call. `read` names the highest memory kind the request reads
at that owner: `none`, `fact`, `abstraction` or `perspective`; `goals` names
its Goal access there: `none`, `reads` or `works`. The forwarder states there
the reach of the party it acts for (`ForwardedReach`). Missing or malformed
owner, read, goals or writer claims refuse authentication. The forwarder
remains the authenticated subject; its `PROXIIMA_FORWARDER_ROLE`, met with
that reach ([`forwardedReadLimit`](ledger.md#authentication) and
[`forwardedGoalLimit`](ledger.md#authentication)), applies only to that
one owner. A Goal the party does not read is named
nowhere: an edge to it is redacted. Search, reads, neighbor edges, lineage and
their cursors, and citations then hold to that role exactly as to a member's:
an edge to a memory above it is redacted, and no page ends on one, so no
cursor names it. An absent owner header uses the claim. A present
`X-Proxiima-Owner` header and any live session must agree with it before the
target is resolved.
For an ordinary subject the claim selects nothing and grants nothing, but the token gets no default owner.

The store must hold the owner before a call works for them. An optional
`owner_kind` claim says what the owner is, `person` or `group`; any other value
refuses authentication. Sign it for every owner: the first call for a new one
then registers them as that, in a transaction of its own before the call's work
([`forwardedRegistration`](ledger.md#owner-authority)), so a host needs no
registration of its own and a spiice's row can [reference the
owner](#core-references) from the first call on. The kind the store holds an
owner as always counts over the claim. Without the claim an owner the store does
not hold is refused, and so is a person the owner erase removed before the store
ever held them. A removed person the store held reads nothing, and a write for
them is refused. The owner erase and content routes register nobody.

Forwarding never unions ordinary memberships into the request, grants group
management, or permits delegation. `ForwarderRole` is the closed choice
`Viewer`, `Ingest`, or `Editor`; none writes Goals or manages groups.
`OwnerRegistry` probes both owner kinds and takes new owners through
`register_owner`; one that leaves it at its default takes none. Under a
`ForwarderPolicy` the runtime's own PostgreSQL registry does both, whatever port
resolves the memberships. An `OwnerAccessPort` that answers for its forwarders
itself takes new owners through `register_forwarded_owner`. Custom authenticators use
`AuthzContext::from_verified_forwarded_owner` only after verifying the
credential, with the `UserId` or `GroupId` the credential says the owner is, or
an `OwnerId` where it does not say it. That pending context grants no roles until the edge resolves its
claim through the configured policy and registry. Host role shaping must
preserve the owner, reach and writer bindings. Replace implementations of the retired `GroupRegistry`
with `OwnerRegistry::registered_owner`, which also says whether the owner is a
person or a group, when upgrading.

`AuthzContext::own_space` answers with the caller's own space: the personal
space of the person a request acts for
([`Proxiima.OwnerAuthority.ownSpace`](ledger.md#owner-authority)). A forwarded
request for a person has theirs, never the forwarder's. A forwarded request for
a group and a sign-in confined to a group have none, and a tool that writes to
the caller's own space (`OmittedSpace::Own`) is then neither listed nor run.

### Delegated work

Delegated work is a durable, exact command grant for a worker. The issuing
host stores a `DelegationId` with one owner, one registered tool/action, a
recorded non-managing role ceiling, the issuer's writer attribution, a finite
expiry no later than the source bearer.
Issue checks current membership, role ceiling, command registration, caller
scope, and deployment scope before inserting the grant
([`DelegatedAuthorityService::issue`](https://github.com/Aquilo-Solution-S/proxiima/blob/main/crates/core/src/storage_ports/delegated_authority.rs)).

At redemption, the worker supplies the `DelegationId`, expected owner, and
exact command. The service rechecks revocation, expiry, current membership and
role ceiling, command registration, and current deployment profile. It
returns a non-cloneable, opaque `DelegatedPhase` whose effective role is the meet of the current role and the recorded ceiling. The
Engine checks phase expiry again at the start of every delegated-capable
operation; an expired phase cannot run
([`redeem_phase`](https://github.com/Aquilo-Solution-S/proxiima/blob/main/crates/core/src/storage_ports/delegated_authority.rs),
[`DelegatedPhase`](https://github.com/Aquilo-Solution-S/proxiima/blob/main/crates/core/src/authz.rs)).
A phase's write on a Group owner commits only while the issuer's stored
membership still gives the role, read again in the transaction that commits it
([`Proxiima.OwnerAuthority`](ledger.md#owner-authority)).

Management is never delegable. System contexts and verified forwarder
credentials are separate authority paths and cannot issue delegated grants.
Forwarding carries a verified owner claim, reach and policy role, with the writer
pair attested separately in the credential. Revocation prevents the next
redemption; it does not cancel a phase already redeemed, although that phase
still stops at its finite expiry.

### Writer attribution

Each memory or Goal revision records the writer captured in its sealed
`OwnerScope`, separately from its owner, credential subject, payload author
or grounding sources. A custom authenticator binds `WriterAttribution` with
`AuthzContext::with_attested_writer` before `proxiima::authenticate` seals the
context. For a forwarder it supplies the verified pair to
`AuthzContext::from_verified_forwarded_owner(subject, owner, reach, writer)`.
Ordinary OIDC calls record their own person with `via: null`.
There are no author headers or caller-supplied author arguments. A host role
shaper must preserve the attested pair, and a sealed context cannot replace it.

### Membership and authority transactions

Attaching a subgroup or changing its relation requires manage authority on
both groups. Detaching it requires manage authority on either endpoint;
removing a person requires manage authority on the parent group. PostgreSQL
write policies enforce these boundaries. Lock requests retain both endpoints
for tree serialization; their read and write policies require manage authority
on either endpoint.

For authority facts on a host-owned transaction, call
`PgPlatformScope::authority_on(&mut tx, targets)` with an already open
`READ COMMITTED` transaction. Declare the complete group, person and
registered-owner footprint in `AuthorityTargets`, including membership-edit
endpoints, before taking host revision or claim mutation locks. Construction
acquires the existing tree and subject fences and rechecks the root map before
returning a `PgAuthoritySession`. A changed footprint returns `Retryable`; a
newly discovered target requires restarting the whole transaction with the
complete selection. This trusted platform path works before authentication and
requires no `AuthzContext`; its facts grant no authorization.

`session.group(id)` and `session.person(id).await` return views that query fresh
facts, including earlier writes on that transaction. Direct membership rows
carry `Relation`; `effective_roles().await` includes inheritance.
`session.registered_owner(id).await` reads the registered owner kind;
`session.containment(ancestor, descendant).await` reads directional group
containment with a distinct `SameGroup` result. Group principals remain groups;
they are refused by the person view. Unknown registered owners refuse lookup.
The caller retains its SQL, conditional writes, commit and
whole-transaction retry; dropping the session only releases the Rust borrow,
while PostgreSQL keeps its fences until commit or rollback.
`add_group_member` returns `MembershipAddOutcome::Changed` or `AlreadyPresent`
under its write fence, so a host can update a revision only for a change.

A host that only needs a person's direct relations, without the session's
fences, calls `direct_group_relations(&mut *tx, person).await` on its own
transaction. It returns one `DirectGroupMembership` per membership row, in
group and relation order: nothing inherited, and several relations in one
group stay separate entries instead of folding into a role (`group_role` gives
that). It takes no lock, so it never waits for another connection's membership
edit, and it sees the caller's own uncommitted rows.

`group_parent(&mut *tx, group).await` reads the direct parent edge as
`Option<DirectGroupMembership>` under the same scope and snapshot, without a
tree fence. `None` means no parent edge is visible, including an unattached or
absent group. Use these facts for display snapshots; committing operations
retain the authority session and its fences.

A display that reads many people or groups at once calls
`direct_group_relations_of(&mut *tx, &people).await` and
`group_parents(&mut *tx, &groups).await`: one statement each, however many ids
they take, under the same scope, snapshot and absence of fences. The first
answers an entry per person, empty for one with no row; the second only the
groups that have a parent edge.

Inside an authenticated Proxiima write callback, use
`PgHostStateSession::authority_memberships` for the current subject's effective
memberships instead. That session derives its subject from the sealed write
permit; it does not accept the platform gateway's caller-selected footprint.

## Holder caps

A host may cap, per person, how many live memories that person holds and how
many bytes the files those memories cite hold. A live memory is one series
whose current version is not forgotten; a new version adds nothing.
[`Proxiima.HolderCaps`](ledger.md#holder-caps) holds the rules.

A live memory counts against its holder (`proxiima_core.holder_of(space, writer)`):

- in a person's own space, that person, whoever wrote it;
- in a group, the writer of the series' current version while the writer is a
  registered person with a role in the group (a member of a group below counts
  as a member above);
- otherwise the group's account: a departed member, a writer that is a group,
  one that is no registered owner and an id with a role that is no registered
  person alike. A group that names no account counts such a memory against
  nobody.

A revision by another member moves the series to the reviser; a transfer,
forget or restore keeps its writer. A departure moves the departed writer's
memories to the account and a rejoin moves them back, with no memory row
changed.

The host names a group's account on its own transaction:

```rust
use proxiima::set_group_account;

// On the host's platform-scoped READ COMMITTED transaction.
set_group_account(&mut *tx, group, Some(person)).await?;
```

The account must hold a direct `admin` row in the group, and while it is named
the engine refuses ending or lowering that row; both refusals are
`StorageRule::GroupAccountAdmin`. A second admin changes no holder. To hand a
group over, add the new account's `admin` row, name it, then remove the old
row, in one transaction; `None` clears the account. A person's whole-owner
erase deletes their admin rows, so it is refused the same way while they are named. Naming an
account holds the group's tree as a membership write does.

A host that takes every member out of a group in one transaction, as deleting
it does, calls `proxiima::empty_group(&mut *tx, group)`: it ends every member
row and subgroup edge and clears the account, holding every lock those
removals take before the first row leaves
([`batchLockOrder`](ledger.md#holder-caps)). Ending the memberships one after
another takes each one's holders a batch at a time, and a membership write
elsewhere that names two of them can wait on the host's transaction while it
waits on that write.

A host that moves a group from its parent into another calls
`proxiima::move_group(&mut *tx, moved, entered, relation)` instead of removing
the old edge and adding the new one: it holds every lock both edges take
before the first changes, the accounts of the groups `moved` enters among
them ([`batchLockOrder`](ledger.md#holder-caps)).

Cited bytes are counted per space and writer: the distinct blobs a pair's live
memories cite, so a file cited by two writers in one space counts for each.
A blob is sized when a citation of it is counted: the largest
`expected_byte_len` of any upload of that blob, whatever the upload's status.
An upload counts when it names the blob by `blob_id`, or when it belongs to the
blob's owner, carries the blob's content hash, and the blob's schema is
`core/uploaded-blob-v1`. A staged upload counts before it completes, and its
completion changes nothing. A blob is charged when its first counted citation
arrives and refunded when its last leaves; the removal of its upload record in
between is not re-charged, and `holder_holdings` recounts from the rows, so
the two may differ. A schema evolution that moves an upload record onto
another blob sizes the counted citations of both blobs again. A blob with no
upload counts no bytes.

```rust
use proxiima::{HolderCap, holder_holdings, set_holder_cap};

// `scope` is the host's `PgPlatformScope`; `None` is no cap.
set_holder_cap(&scope, person, HolderCap { memories: Some(10_000), cited_bytes: None }).await?;
let held = holder_holdings(&scope, &[person]).await?;
```

`set_holder_cap` and `holder_holdings` take the host's `PgPlatformScope` and
nothing else: each begins a platform-scope transaction of its own, a cap set
through the Rust API commits on its own, and a refused call leaves no cap
change. Like any committing write, a call that is dropped or times out may or
may not have committed; each call replaces the cap, and the last one to commit
stands. `set_holder_cap` needs a registered person (`StorageError::Conflict`
otherwise); an all-`None` cap lifts it. `holder_holdings` recounts from the
rows for each holder in one statement, with no counter, so it answers on a
store with no cap; zeros for a holder that holds nothing.

A host can also cap what one space holds, whoever wrote it, with
`set_space_cap(&scope, space, Some(memories))`; `None` lifts it and leaves the
space uncapped. A cap needs a registered owner (`StorageError::Conflict`
(`proxiima_core.set_space_cap(space, memories)`), and its refusal is
`ErrorCode::SpaceCapMemories`, whose message names neither the space's
count nor its cap: a writer may not read the whole space.

```rust
use proxiima::set_space_cap;

set_space_cap(&scope, team_space, Some(50_000)).await?;
```

A store with no cap writes no counter. The store's first cap, of a holder or
a space, counts the whole store, and lifting its last cap drops every counter. Every cap change holds
the cap regime exclusively, so it waits for every write that is committing, a
census never runs beside a write that saw an uncapped store, and no cap
changes between a write's counting and its check. Between them, a write costs
two counter updates, one for its space and writer and one for its space's
total, however much its holder holds. A cap refuses nothing the holder already
holds. A cap change made in a transaction that also writes can lose a lock
cycle with another writer: it answers `StorageError::Retryable` and the host
runs it again. Set the store's first cap, or lift its last, before the
transaction writes memories, or in a transaction of its own: a census counts
the rows the transaction already wrote as held, so its check sees no raise
for them and does not refuse them.

A host that must set a cap among its own writes calls the SQL function
`proxiima_core.set_holder_cap(person, memories, cited_bytes)` in its own
transaction, as any raw-SQL host does. The SQL functions (`set_holder_cap`,
`set_group_account`, `holder_of`, `holder_holdings`) guard that use the way
the holder tables' policy does: the role must be the one that owns the tables
and the scope setting must be `platform`; under any other role or scope, unset
included, they answer `StorageRule::PlatformScopeRequired` and write nothing.
`set_holder_cap`, `set_space_cap` and `set_group_account` also refuse a
transaction that is not READ COMMITTED.

The engine counts a write where it commits, in the deferred constraint
triggers it installs, and checks the caps once, in the commit it runs for
every write (`commit_with_holder_caps`, which a host that writes memories on
its own transaction commits through as well, and which checks what was written
up to the handle that commits: a nested handle only releases its savepoint); a
write committed another way is counted but not refused. Every write that can
change a count (a new series, a new version that may cite another blob or have
another writer, a memory repointed at another blob, a forget, a restore, an
erase, a series moved to or from a space, a series given a new handle, a head
repointed at another version) takes, at commit, the cap regime shared, the
series' head row, the group tree of each space the series leaves or enters
shared, and its space and writer's counters, in that order. The check then
holds every capped holder the transaction raised, exclusively and in id
order, before it reads any of them. Membership writes and `set_group_account`
hold the tree exclusively, so who holds the transaction's own series cannot
change between its check and its commit, and they hold the holders they move
counts between, so what the check reads of a holder cannot change either: a
departure or an account change and a write commit one after the other in
either order, wherever the write lands, and no order admits a write that both
serial orders would refuse. Two writers of one holder commit one after the
other, the second counting after the first. Counters are taken series by
series, so two units that write the same two spaces in crossed order can lose
a lock cycle, as any two transactions that update rows in crossed order can,
and answer `ErrorCode::CapacityExhausted`.

What a holder holds is read in three index ranges: the total of their own
space, their counters as a writer in groups where they have a role, and for
each group they are the account of, its total minus the counters of its
current members. None grows with memories or with departed writers.

After the last change of the transaction has been counted, the holder of each
space and writer it changed is resolved, after its last change of a role or an
account, and each capped holder it raised is checked. A holder is refused when the transaction added something
that counts against them (a new version, a restore, a transfer in or a
repointed blob), the transaction's own changes raised their count, and they end
above the cap. A transaction that only forgets or erases is never refused,
even when a forget promotes an older version citing a larger blob, and nor is a
schema evolution; a holder over a lowered cap, or put over it by a departure,
can still shrink. A capped space is refused by the same rule, read from its
total: the transaction added to it, its own changes raised the total, and the
total ends above the cap. Every write that changes a space's total holds that
total's row until it commits, so concurrent writers of one space count one
after the other and a batch is counted whole: no order and no batch leaves a
space above its cap, and the check takes no lock of its own. The refusal
reaches a tool caller, and a `RequestBehavior` that inspects the `ToolError`
from `next.run(call)`, as `ErrorCode::HolderCapMemories`,
`ErrorCode::HolderCapCitedBytes` or `ErrorCode::SpaceCapMemories` (REST `409`,
MCP `-32600` with `data.code` `holder_cap_memories`, `holder_cap_cited_bytes`
or `space_cap_memories`; see [protocol](protocol.md)); it is never `Internal`,
including from a unit of work's commit, a transfer and a group move.

A head repointed by itself, on a connection a host controls, is counted but
never refused: a forget that falls back to an older version must not be, so a
host that repoints a head itself can hold more than its cap until its next
adding write.

A commit may return `ErrorCode::CapacityExhausted` when it conflicts with
another writer; run the unit again. A storage retry re-runs the same conflict
where the engine owns the transaction.

A memory write needs a READ COMMITTED transaction, with or without a cap:
under another isolation level the commit fails with
`StorageRule::ReadCommittedRequired`. The engine's own write paths already use
READ COMMITTED.

An erase takes, before it starts, what its commit-time counting will: the cap
regime shared and, while some holder has a cap, the space's group tree shared
(taken by the database, under whatever scope the erase runs in), so a cap
being set or a change of roles makes the erase wait or fail before it pays
anything outside the database. An erase only removes, so its check holds no
holder, and a forget or a write of another source does not wait for it there.
An erase of a whole owner takes the owner's fence before them, as a writer
does.

## Other stores and HTTP

For exhaustive tag enumeration, call `Engine::query` with `QueryRequest::tags`
and the existing `TagMatch` enum. Select one Fact, Abstraction, or Perspective
stream; tags are exact payload values with the same matching semantics as
`MemorySearchRequest`. Storage applies tag predicates before the page limit,
and `page.after` continues that filtered stream. Keep the filters unchanged
between pages. Empty tags leave the query unfiltered. A schema must declare
its tag column, including when it declares no search projection; lexical
search and embeddings are not prerequisites. See the executable
[`QueryRequest` example](https://github.com/Aquilo-Solution-S/Proxiima/blob/main/crates/core/src/verbs/query.rs).

Use `SpiiceApp::services` to expose a typed service, and
`SpiiceApp::mount_http` to add host-owned routes behind bearer authentication.
A route that cannot carry a token, such as an OAuth redirect back from another
provider or a signed webhook, goes in `SpiiceApp::mount_public_http`: it skips
bearer authentication, keeps the body cap, Host guard and CORS, and
authenticates its own requests. A public route on a method and path already
served refuses boot. For a store over owner-scoped tables that the host migrates,
construct the typed store with the host transaction service:

```rust
fn services(ctx: &AppContext) -> Result<SpiiceServices, SpiiceServiceError> {
    let store = MyStore::new(ctx.host().owner_transactions_for_host());
    Ok(SpiiceServices::with(store))
}
```

The adapter calls `HostOwnerTransactions::begin` with the authenticated
caller's `AuthzContext` and the served `OwnerId`. Proxiima narrows the scope
to that owner. The adapter runs its statements and commits on the returned
`OwnerTransaction`, with the tables' owner policies in effect.

A spiice's tools run statements on
`proxiima::spiice::owner_transaction`, under the caller's owner scope, through
the service the runtime publishes to every tool call.

Every memory handle is a bare UUID. The host assigns each store a unique
16-bit number among the stores it routes between; configure it with
`RuntimeBuilder::store_number` or `PROXIIMA_STORE_NUMBER`. The first migration
persists the number, and startup refuses a mismatch under
[`Proxiima.Identity.storeNumberLifecycle`](ledger.md#identity). UUIDv8 handles carry that number
and sort by timestamp and counter. Start fresh stores for this release.

For a store accessed by spiice workers, register an `OtherStores` port with
`RuntimeBuilder::other_stores`; the facade wraps it as a typed service with the
configured timeout. `OtherStores::read` takes a `ReadAt`: `Version` answers
the exact memory asked for, `SeriesHead` the newest version of its series the
caller may read, and `RemoteMemory::series` names that series.
`OtherStores::recall` passes a recall's question on: call `core_recall` of that
store as the caller with the `query`, `other_words`, `kind` and `limit` of
`RemoteRecall` and `stores` holding that store's number alone, and parse the answer as
`RecallOutput`. Pass that number always, also where the tool list of the store
shows no `stores` just then: without it two stores that read each other would ask
in a circle. A server of an earlier version refuses `stores` and asks no other
store, and one refuses `other_words`: ask that one again without what it names. A
port that does not serve recalls is named in each recall's `unanswered`. Goal evidence
names a remote memory through the same owner-authorized read. The adapter also
supplies the stored owner, payload and occurrence time; display text and writer
attribution do not establish ownership. A Fact carries its occurrence time,
including a backdated observation. Single and batch reads preserve these fields.
A search hit of a citing Fact names its cited object (`RemoteHit::citation`),
as a local `core_search_memories` hit does. Every search with a query that names
no schema also excludes the conversation turns' schema (`exclude_schema_ids`),
and a second question asks for the turns alone. An adapter passes the exclusion
on and returns what the store answers of a turn: `RemoteHit::turn`, `copies`,
`title` and `occurred_at`. A turn whose metadata does not fit the store's answer
comes without `turn`: read it at the address `omitted` names and fill it in, or
leave the hit out, since a turn without it makes the whole store count as unanswered. The
extra-store transaction is separate from a Proxiima `UnitOfWork`; use host-state
participation when the change must be atomic with a Fact write.

For a sidecar read/check/append precondition, pass the advisory key to
`UnitOfWork::read_own_sidecar(key, owner, &read)` and append through that same
unit. Competing callers must use the same key. The read acquires the
exclusive transaction lock and holds it through the unit's completion.

## SQL contract

A spiice never queries `proxiima_core` directly, and neither does a host's
own SQL: core's tables change between releases. A sidecar read through
`PgSidecarReadCtx` that names the core schema is refused when it runs; any
other statement is held by review, because linked code is
[trusted](decisions.md#trust-has-three-separate-statements). Everything else
in `proxiima_core` is internal. What code outside core may name:

| Need | Contract |
|---|---|
| Install a memory sidecar from a migration | `proxiima_core.install_sidecar(schema, table, spiice id)`: the foreign key to the memory, the declaration triggers, the surface registration and its [owner policy](#owner-policy), in one call. `class` overrides the row-security class, `memory_key` names a key column other than `t`. Platform scope only; names are plain lower-case identifiers |
| Owner row security for any other table | `proxiima_core.install_owner_rls_table`, or `install_owner_rls` for a whole schema; see [owner policy](#owner-policy) |
| A column that names a memory, an owner or a lexical language | `proxiima_core.install_reference(schema, table, column, referenced, on_delete)`: the foreign key of one column to the memory, the owner or the registered lexical language; see [core references](#core-references) |
| Memory rows in a view or trigger function | The view `proxiima_core.memory_version`: `t`, `handle`, `kind`, `owner_id`, `schema_id`, `origins`, `refs`, `forgotten_at`, `head` |
| Lexical text in a spiice's own query | The pure functions `lexical_scrub`, `lexical_tsv`, `lexical_config`, `lexical_join`, `lexical_text_array` and `memory_entity_kind` |
| The owner of a sidecar row's memory, in a hand-written insert | `proxiima::spiice::insert_memory_sidecar_row::<P>(tx, memory_id, permit, table, columns, bind)`: the insert `pg_sidecar!` runs. It takes the key column and the owner stamp from `P`'s `MEMORY_KEY_COLUMN` and `OWNER`, writes the memory's owner into `owner_id` when `OWNER` stamps one, and refuses a row whose memory is absent; table, column and cast names are checked identifiers, and `bind` adds the values from `$2` |
| A person's caps and holdings, a space's cap, a group's account | `proxiima::set_holder_cap(&scope, person, HolderCap)` writes `proxiima_core.holder_cap`; `proxiima::set_space_cap(&scope, space, Some(memories))` writes `proxiima_core.space_cap`; `proxiima::holder_holdings(&scope, &[person])` reads what each holder holds; `proxiima::set_group_account(tx, group, Some(person))` names whom a group's memories count against when their writer has no role in it. `proxiima::empty_group(tx, group)` takes every member out of a group. `proxiima::move_group(tx, moved, entered, relation)` moves a group into another. Platform scope; see [holder caps](#holder-caps) |
| Whether any memory changed owner since a read | `proxiima_core.memory_owner_moves()`; see [owner moves](#owner-moves) |
| A read on a transaction the caller holds | The functions below, in `proxiima::spiice` |

### Owner moves

A host that caches what a read drew on, such as a summary of the memories of
several owners, needs to know when a memory changed owner after it filled the
cache. `proxiima_core.memory_owner_moves()` answers a `bigint`: the number of
memory series whose owner a committed transaction moved, since the store began.
A transfer, a group move and any other write that changes a series' owner each
add one for every owner change of a series, at commit. The count never falls, and a transaction that
rolls back, or a transfer that answers `false`, adds nothing. Remember the count
when the cache is filled; the cache is current while the count is the same.

Read it in platform scope. An owner scope sees no row, so the function answers
`NULL` there.

Read it in the same snapshot as the reads it guards: in the same statement
(`SELECT ... , proxiima_core.memory_owner_moves()`), or in one `REPEATABLE READ`
transaction. Each statement of a `READ COMMITTED` transaction takes a new
snapshot, so a count read in one statement and a read in the next can straddle
a commit that moved a series between them, and the cache would hold a read the
count does not describe.

### Owner policy

Core is the only installer of the owner policy. `install_sidecar`,
`install_owner_rls_table` and `install_owner_rls` generate the three policies of
a table and record its class and owner column in the same call. A Follows table
is governed by its mark instead of a class record. Removing the mark leaves
the table unrecorded.

Every migration run checks recorded and Follows tables, even with no pending
SQL. The next run restores an altered or dropped generated policy on these
tables and refuses a table with an extra one. Core reapplies policies only
where the generated policies have changed, the catalog or policy fingerprint
differs from the last installation, or either `ENABLE` or `FORCE` is missing
from row security. Serving boot only validates.

On a database whose policies carry no fingerprints, such as one last
migrated by v0.6.0 or earlier, the first run applies every table's policies
once more.
See [when to stop the old version before migrating](operate.md#postgresql-and-migrations).
Policy changes take an `ACCESS EXCLUSIVE` lock only on the affected tables.
If a conflicting transaction holds up a lock for five seconds, the run fails
and the next run retries.

Serving boot and the end of a migration run refuse a table of a composed schema
that carries owner policies but has no record and no mark, naming each table.
The repair is one installer call for it in a new migration; a migration never
carries owner policy text. `assert_owner_rls_census` closes the migration.

Core records the policies it generated, as Postgres prints them, when it
creates them. Serving boot and the end of every migration run refuse, by name,
a table of a composed schema whose owner policies differ from that record or
have none; the repair is a migration run, which reinstalls and records them
again. After a Postgres major upgrade, or a change that alters how a predicate
prints (a renamed column the predicate reads), serving refuses until one
migration run has completed. Policy DDL run after a binary has booted is not
seen until its next boot. The record guards against drift, not against the
deployment's own migrations: a migration runs in platform scope as the owner of
these tables and is trusted like the schema it creates.

### Core references

`install_reference` adds the foreign key `<table>_<column>_fkey` of one column
to a core row, in a migration (platform scope), after the table exists: a
`uuid` column for a memory or an owner, a `regconfig` column for a lexical
language.
Both vocabularies are closed, and `on_delete` has no default, because the two
actions state different things about an erase:

| `referenced` | `on_delete` | Meaning |
|---|---|---|
| `memory` | `no_action` | The row holds its memory. An erase removes the row with or before the memory, or is refused whole: a [spiice-scoped erase](data-and-erasure.md#spiice-scoped-erase-and-retention) takes the series of a referencing sidecar row along when it may erase that row's schema, and refuses when it may not, or while a row of a table without a memory key names the memory. A conversation turn is therefore never erased while a row of another schema references it |
| `memory` | `cascade` | The row goes with its memory. Declare the surface `EraseRule::Cascade` with this constraint as its `via`. Refused on a memory sidecar, whichever call comes first: `install_reference` refuses it on a table `install_sidecar` has registered, and `install_sidecar` refuses a table that already cascades from a memory on a column other than its memory key, naming the constraint. A sidecar row goes with its own memory only; reference the other memory with `no_action` |
| `owner` | `no_action` | The row names a registered owner. A person is registered by their first core write or by the host's `ensure_owner_row`, a group when it is created or by the host's `register_group`, and either by the first [forwarded call](#forwarded-owner-access) whose credential says what they are. No erase deletes the registration, so the reference never blocks one |
| `owner` | `cascade` | Refused: the table's declared erase rule removes an owner's rows, not a cascade that never runs |
| `lexical_language` | `no_action` | The row is stamped in a registered text-search configuration. `lexical_language_forget` refuses a language while a row holds it |
| `lexical_language` | `cascade` | Refused: forgetting a language never deletes a row that holds it, so the cascade would never run |

Forget keeps the memory row, so neither action fires on it. The constraint is
the only record: erase reads the foreign keys to a memory from the catalog,
`DROP TABLE` takes the constraint along, and `ALTER TABLE … DROP CONSTRAINT`
retires the reference alone. A second call changes nothing. Foreign keys the
column already has to the same row are kept under their own names when each
has the delete action the call names; any other is refused by name.

The [owner policy](#owner-policy) of a table reads its foreign keys into
core, so the call regenerates the policies of a recorded table. On a class
`owner_id` table the referenced memory becomes the row's memory: whoever a
Goal publication admits to that memory of the same owner reads the row too.
A second memory reference that leaves the table's memory or parent undecided
(neither on the leading primary-key column) is refused by the call that adds it.

`memory_version` is read-only: it joins a memory to its series head, so
PostgreSQL refuses a write through it whatever a role was granted. The serving
role is granted `SELECT` only on a core view, and boot refuses a core view it
could write. It runs
with the caller's row security (`security_invoker`). A forgotten memory is
hidden outside the lifecycle scope, and `head` is true for the version its
series points at. A lookup by `t` uses the memory's index. A caller's array
predicate on `origins` or `refs` does not use their GIN indexes under owner
row security, on the view or on the table; search goes through
`core_search_memories`.

The transaction reads take the `Transaction` the caller holds and never
open their own. A fixture can open one with
`proxiima::testkit::begin_owner_transaction`. Row security on that
transaction decides visibility whichever owner the argument names: a
forgotten memory and another owner's memory are absent.

| Read | Answer |
|---|---|
| `memory_versions` | The versions among the given memory ids: series handle, kind, schema, origins, and whether each is its series' head |
| `series_versions` | Every version of one series |
| `lock_memory_shared` | One version, share-locked until the transaction ends; an erase or transfer of it waits. The caller needs write authority over the memory's kind |
| `memories_citing` | Every memory of any kind that cites one object |
| `cited_objects_present` | The object ids the store records, among those given |
| `memory_embeddings` | Each embedding space in which a memory has a current vector |
| `lexical_languages` | The text-search configurations registered in the store |
| `ingest_receipt` | One Fact admission by source id and ingest key, share-locked |

## Root certificates

The embedding client, the embedding router, the vector index client and the
HTTP outbox verify an `https://` server against the system's root certificates.
A host without any refuses to build a client for an `https://` endpoint: install
root certificates, or, for the outbox, set `PROXIIMA_OUTBOX_HTTP_CA_FILE`. A
client for an `http://` endpoint still starts there and logs a warning. Its
connections that do use TLS, such as one to an HTTPS proxy, fail. The rule
does not cover the metrics exporter, the fetch of an identity provider's keys,
the Qdrant index or the S3 store, which have HTTP clients of their own: install
root certificates on a host that uses one of them.

## Vector index

By default a store keeps its chunk vectors in its own database, written in the
transaction that changes their rows. A host can keep them in an index outside
it instead, one index serving several stores: implement the `VectorIndex` port
(`put_batch`, `delete`, `set_owner`, `set_head`, `nearest`, `entries`) and register it with
`RuntimeBuilder::vector_index`. `InMemoryVectorIndex` is the reference
implementation. The store's database needs no `vector` extension: the schema
installs without the pgvector column, indexes and candidate functions when the
host sets the index (`dev-migrate --host-vector-index` does the same for a
migration job).

```rust
let token = VectorIndexToken::new(token)?;
let index = VectorIndexClient::new("https://index.internal", store_number, &plaintext_hosts, token)?;
let builder = RuntimeBuilder::default().vector_index(std::sync::Arc::new(index));
```

`proxiima::vector_index_http` is the network form: `VectorIndexClient` is a
`VectorIndex` over HTTP, and `vector_index_router` serves any `VectorIndex` to
the stores it names. Both take the same `VectorIndexToken`: the client sends it
as a bearer token, and the router refuses any call without it. Its rustdoc
lists the wire. The client speaks plaintext only to loopback or a named
plaintext host.

The facade's `vector-qdrant` feature adds `proxiima::vector_qdrant`, a
`VectorIndex` over Qdrant's gRPC API. A host reads its configuration with
`QdrantVectorIndexConfig::from_env` (the `PROXIIMA_QDRANT_*` settings in its
rustdoc; the facade's settings table does not list them) and hands it to
`RuntimeBuilder::qdrant_vector_index`, which builds the index for the store
number the runtime resolves, the one its database opens as:

```rust
use proxiima::vector_qdrant::QdrantVectorIndexConfig;

let config = QdrantVectorIndexConfig::from_env()?;
let builder = RuntimeBuilder::default().qdrant_vector_index(config);
```

`PROXIIMA_QDRANT_URL` is a root URL, `scheme://host[:port]`: gRPC sends every
call to the root, so a URL with a path is refused.

It needs Qdrant 1.20.2 or later, and refuses an older server before its first
write. It keeps one collection per embedding space, which a standalone
deployment makes on the first write to it (below),
holding each chunk's vector twice in full `f32` on disk, scaled to unit length
and found through int8 quantization, and as it was put, without a graph or
quantization, beside one vectorless state point per key
with its committed generation and put attempt, the claim of the attempt under
way, the delete fence and metadata, and checks the collection's shape once per
operation on a space, before its first request (a put batch, a delete, an
owner or head update, a search, and `entries` for each collection it
lists), refusing one made or replaced another way. Of its payload indexes
only the owner's, which every search filters on, has graph links of its own
and stays in memory, with the bool indexes; the other keyword and integer
indexes are kept on disk in each segment Qdrant has optimized (a segment
that still takes writes holds its indexes in memory), and a collection whose
payload indexes are made another way is refused. A put whose claim a
writer in another process took before it committed fails with
`StorageError::Retryable`. Every point request goes through a channel of
the index's own. Each point update is sent once: the Qdrant client's own
calls send a failed request again, and a copy Qdrant applies late would run
out of turn, so a failed update is `StorageError::Unavailable` and the
store's retry is a new attempt. Every point reply is decoded up to 8 MiB,
twice what the index sizes a page to, and refused past it as
`StorageError::Unavailable`, so a collection holding larger points than the
index writes cannot fill the host's memory. Each
`entries` call drops a bounded number of chunks that put attempts left once
another put displaced them or a delete fenced them; the chunks of an attempt
that still holds its key's claim stay, so a writer that crashed while
holding it leaves them until another put of that key or a fenced delete,
which the store's `vector_index_debt` drain sends for the failed put.
`entries` lists a key only while every chunk of its committed publication
is there, each looked up by id without its payload or vectors. One short of
a chunk, which no search ranks, is withdrawn from its key's state where that
state still holds it, and the key is fenced at that generation, its claim
kept: no put of that generation or an older one lands, the store's sweep
finds the head without an entry and has it embedded again at a newer
generation, and the put of it drops the chunks the withdrawn publication
left. A
model id is at most 1024 bytes; a put of a
longer one is refused before the store stages its debt. A search finds
candidates through the quantized graph, reading its shortlist on past every
short answer and past memories Qdrant ties at a full answer's weakest score,
then scores each memory it admits exactly, against every
chunk of its committed publication as it was put, all of them read, summing
each cosine in `f64` as the reference index does:
which memories it reads is as approximate as the graph's shortlist, and
their scores, order and the window's cutoff among them are exact. A search
that would read more than 32,768 memories to settle its cutoff fails with
`StorageError::Unavailable` instead. Where
fewer than the window score above zero among them, it scores every memory
the filter admits exactly, so that page is exact over all of them. A
search that lists memories scoring zero to fill its window reads at most
32,768 of their states, all of it within the configured timeout
(`PROXIIMA_QDRANT_TIMEOUT_SECONDS`, 1 to 3600 seconds), and fails with
`StorageError::Unavailable` past either. A delete that stopped partway
leaves its key absent to every reader until a retry or a newer put
finishes it. Generations,
fences and revisions are at most 2^53. The crate's rustdoc describes the
layout.

Each collection keeps a single replica, with strict mode off. The index makes
its collections with automatic sharding, `replication_factor` and
`write_consistency_factor` 1 and strict mode disabled, writes with strong
ordering, and before it writes anything into a collection, a payload index
or `entries`' sweep of abandoned chunks included, and before it searches
one, reads where its shards are: it refuses one with more replicas
configured, custom sharding, strict mode on, a shard on another peer, a
shard held twice or not active, a shard transfer or a resharding under way.
Its writes stay safe against each other only where one replica applies
every update in one order, and strict mode refuses requests it sends. Every
shard of these collections must be local to the Qdrant peer the index
talks to, and `QdrantVectorIndexConfig::with_deployment_mode` says how they
come to be. `DeploymentMode::Standalone`, the default, is for a standalone
Qdrant: the index makes each collection itself. On a cluster of several
peers Qdrant spreads the shards of a collection it makes across them, and
the index refuses such a collection, so a cluster takes
`DeploymentMode::PreProvisioned`: the operator makes each space's collection
under its name, shaped as the index makes it, with every shard on the peer
the index talks to as its only replica; the index makes none, and a write to
a space without its collection fails with `StorageError::Unavailable`. Do not raise
a collection's replication factor, add a replica, place a shard on another
peer, move or reshard its shards while the store's writers run, or enable
strict mode on it. The placement check is a preflight, run once per
operation on a space before its first request, not before each request a
put sends: it is a defence, not a lock, so stop the store's writers before
changing where a collection's shards are.

The collections named `{prefix}_s{store}_…` belong to that store's index
alone. Each must be a collection of its own: Qdrant resolves an alias in
every request but its listing of collections, so the index refuses to read
or write through a name that is an alias. Do not create aliases under these
names. The shape check is the same preflight, a defence, not a lock: to drop
a collection and make it again under the same name, stop every writer of the
store first.

Apply the schema and kind restrictions in `VectorCandidateFilter` **before**
taking the nearest memories, on both owner and exact memory routes. The
store supplies the schemas of the participating search projections. For
example, a recall that leaves out conversation turns can still find a note
even if the nearest thousand vectors all belong to turns. Two layers can
share a schema, so check the kind independently. See
[`Proxiima.Search.vectorSchemaEligible`](ledger.md#search).

One index holds the vectors of memories and of Goals, and a request ranks one
of the two: `VectorCandidateFilter::kind` is `AnyMemory`, one memory layer, or
`Goal`. Goals never take a place in the window of a search for memories, nor
memories in one for Goals. A Goal's schema and current version narrow it as a
memory's do. A Goal shared with a reader from a space whose Goals they do not
read is asked for by its exact version, in `VectorCandidateFilter::memories`.

When implementing a host index, persist `VectorPut::schema_id` and what
`entity` is, a memory of its layer or a Goal, with the same generation as the
vectors: `VectorCandidateKind::from` answers it. Use
`VectorCandidateMatcher::admits` for the selection rule, with `AnyMemory` for a
memory stored before its layer was kept.
PostgreSQL still checks the live row, its projection and its visibility
before returning a hit.

Upgrade an HTTP index server before its clients. An older server refuses a
search for Goals and never answers memories in their place, so a recall that
asks for Goals by meaning fails until then. It can also refuse a Goal published
with its schema, and the vectors of that batch wait for the upgrade. Older
entries without schema labels remain candidates, so they can still consume the
window. New publications carry the labels. For full coverage of existing
vectors, use the fresh provider namespace and rebuild procedure below. A
replaced Goal version that the index holds from before Goals were searched
counts there as current until a sweep corrects it: run
`ConnectedStorage::sweep_orphan_embedding_rows` after the upgrade. A sweep skips
an entry that another write holds at that moment, and the next one takes it.
Before a Qdrant upgrade or rebuild, check that each memory or Goal schema ID
fits the provider's 1,024-byte limit. Longer IDs cause publication to fail.

Local pgvector reads schema IDs from memory rows. Apply the updated
definitions before starting the new binary. The definitions replace
the five- or seven-argument candidate functions with thirteen-argument
functions whose last eight arguments, what narrows a call, have defaults.
If you grant execution manually, reapply those grants to the new signatures
before restarting the runtime. Local vectors need no rebuild.

The defaults preserve SQL calls from older clients. An older binary can
still refuse the new signatures at boot. To roll back, stop the services
using the database and restore the previous definitions and grants,
including removal of the thirteen-argument functions, before restarting the
older binary. Applying the old definitions alone can leave both overloads
in place and make the older calls ambiguous.

`nearest` returns a `VectorCandidatePage` with an explicit `CandidateBound` and
respects `VectorCandidateFilter::supersession` (`HeadsOnly` filters to entries
whose `is_head` is true, so superseded series versions do not consume the
candidate window). A host `VectorIndex` returns finite scores in 0..=1; any
other score fails the search. Keep the source's claim through local admission;
fewer authorized results do not prove that the source was exhausted. The
existing HTTP wire carries only candidates, so `VectorIndexClient` reports
`Unknown` even for a short answer. The local index reports a short nonempty
memory page as `Unknown` too, although it returns one only after it scored
every eligible memory exactly.

Rust callers receive this metadata as `MemorySearchPage::candidate_bound` and
`SearchReadResponse::candidate_bound`. A known candidate budget takes
precedence when combined with an unknown source; it makes no exhaustion claim
about the other source. See the [Search ledger](ledger.md#search). `has_more`
describes continuation inside the ranking horizon, including bounded recency
scans (such as with `min_score`) that hit their scan cap with zero qualifying
results and return an empty page alongside `next_cursor` /
`recency_resume_before`; callers continue paging until `has_more` is `false`.
`candidate_bound` is omitted from page serialization and from MCP/REST
responses; deserializing a page yields `Unknown`.

The store keeps each entity's head, its current version and monotonic
publication generation per space, and calls the index in this order:

- each remote publication synchronously validates provider limits via
  `validate_put_batch`, commits durable `'delete'` write-ahead intent stamped
  with a fresh monotonic generation from `vector_index_generation_seq` and a
  dispatch-time lease (`clock_timestamp()`), releases its PostgreSQL
  connection, pushes the batch in one `put_batch` call (periodically renewing
  the 60-second lease so long healthy batches never expire, and preserving
  prior debt for any trailing `VectorPutBatchError::unsent_indices` on partial
  failure), and then commits `embedding_heads` and job claims only if that
  intent still owns each key — holding at most one database connection at a
  time and zero across the remote RPC;
- every later head or series-head change (supersession, forget, restore, erase,
  transfer, a space purge, the orphan sweep) leaves durable debt in its own
  transaction, paid at the start of the next drain pass. The drain skips active
  leased publish intents (`generation > 0`) and active concurrent drain claims
  (`generation < 0`), durably stamps claimed rows under a renewable 60-second
  lease (`generation = -claim_token`, invalidating any expired publish intent
  before calling the provider), drops its database connection during the RPCs,
  clears only rows still carrying that token, and returns the exact count of
  rows finalized;
- an erase pays its owner's (or strictly erased entity set's) debt before it
  commits, including what an earlier forget or failed write left for the drain.
  If any erased key still carries an active write-ahead publish intent, the
  erase durably clears that intent in a separate committed transaction before
  retrying and sending `delete(keys, fence)` with a strictly higher monotonic
  `fence`, so a delayed in-flight `put_batch` with `generation <= fence` is
  ignored by the provider and an invalidated publisher can never commit a head
  even if the erase fails or rolls back;
- the orphan sweep compares the index's `entries` with the heads (including
  monotonic `generation`), deletes entries no head names with a fresh `fence`,
  repairs entries whose owner or series-head status drifted via conditional
  `set_owner`/`set_head`, and deletes heads the index lost — atomically
  requeueing every deleted live memory (including superseded and Goal-published
  versions) into `embedding_jobs` so the embedding drain rebuilds them alongside
  reconciliation. Hosts with large stores can sweep incrementally across
  ticks with `ConnectedStorage::sweep_vector_index_slice` using the returned
  cursor.

Every method is idempotent and may be repeated after a failure. Providers must
enforce monotonic fencing across both vector writes and metadata updates:

- `put_batch`: ignore any item whose `generation` is less than or equal to the
  key's stored `generation` or delete `fence`;
- `delete(keys, fence)`: delete entries with `generation <= fence` and advance
  each key's delete fence to at least `fence`;
- `set_owner(targets, owner, revision)` and
  `set_head(targets, is_head, revision)`: apply each update only when the
  stored entry's `generation` equals `target.generation` and `revision`
  strictly exceeds the entry's last applied owner or head revision (tracked
  independently), so a delayed timeout retry can never overwrite a newer repair
  or put.

Index hits are candidates either way: in one SQL statement and one MVCC
snapshot, the store authorizes memory rows under owner/Goal RLS, enforces
`HeadsOnly` supersession, and verifies each candidate's `generation` against
the committed `embedding_heads.vector_generation` (for both semantic and final
hybrid admission), so an uncommitted or superseded entry can never supply a
search score or expose a row while preserving any independently admitted
lexical match.

Upgrading a pre-`0074` host vector index or restoring PostgreSQL behind a
retained external vector provider requires coordinating generations with
`proxiima_core.vector_index_generation_seq` (the HTTP client refuses entries
without a positive `generation`, and remote search ignores
`embedding_heads.vector_generation = 0`). Before either cutover, quiesce all
pre-cutover/pre-restore Proxiima processes (writers, erases, debt drain, and
sweeps) and wait for any in-flight provider requests from those older processes
to finish or expire so delayed requests cannot land after the cutover:

- **Fresh provider namespace (recommended for upgrades and restores):** apply
  `0074_vector_index_scale.sql` and the definitions pass (`migrate`), point the
  store at an empty provider namespace (or reset the store's provider entries,
  delete fences, and metadata revisions), and drain both
  `proxiima_core.vector_index_debt` and
  `proxiima_core.vector_index_unsent_intents` via
  `ConnectedStorage::drain_vector_index_debt` until **both tables are empty**
  (`count(*) = 0`). Because reconciling a deferred unsent marker can restore a
  crashed predecessor publish intent with a fresh 60-second lease, a drain call
  can return `0` while restored rows remain inside that window; if either table
  is still non-empty after `drain_vector_index_debt` returns `0`, wait out the
  60-second lease and drain again until both counts reach `0` (so no pending
  debt row ever causes the sweep to skip a lost head, including on superseded
  or Goal-published versions). Then run a full sweep
  (`ConnectedStorage::sweep_orphan_embedding_rows` or
  `ConnectedStorage::sweep_vector_index_slice` to `next: None`) to clear legacy
  `vector_generation = 0` or lost heads and atomically requeue every
  previously-indexed live memory (including superseded and Goal-published
  versions) into `embedding_jobs`, then run
  `ConnectedStorage::reconcile_embeddings` (to catch any live head that had no
  prior `embedding_heads` row) and drain the embedding queue so every indexed
  version is republished with `is_head` and positive monotonic generations.
- **Coordinated in-place migration or restore behind a retained provider:**
  quiesce pre-cutover processes and drain/expire in-flight provider requests
  (including the 60-second live publish-intent lease).
  For a legacy upgrade, assign a positive generation `G` (for example `1`) to
  both `proxiima_core.embedding_heads.vector_generation` and every existing
  provider entry (populating `is_head` from `memory_head`/`goal_head` and
  initializing `owner_revision` and `head_revision` to `0`), then advance the
  sequence with `SELECT setval('proxiima_core.vector_index_generation_seq', G, true)`.
  For a PostgreSQL backup/PITR restore against a retained provider whose stored
  generations, delete fences, `owner_revision`, or `head_revision` values can
  exceed the restored sequence, advance the sequence strictly past the
  provider's combined high-water mark across **all four** monotonic counters —
  entry `generation`, delete `fence`, `owner_revision`, and `head_revision`
  (`setval(..., max_provider_counter, true)`) — before resuming traffic (if the
  provider cannot report its highest fence and metadata revisions, switch to a
  fresh provider namespace instead). Then settle both
  `proxiima_core.vector_index_debt` and
  `proxiima_core.vector_index_unsent_intents` via
  `ConnectedStorage::drain_vector_index_debt` — waiting out any fresh 60-second
  lease created when reconciliation restores a crashed predecessor and repeating
  until **both tables are empty** (`count(*) = 0`) — before running a full sweep
  and embedding reconciliation so post-restore stray entries are deleted,
  drifted owner/head metadata is repaired with revisions above the retained
  high-water mark, and no pending debt row causes the sweep to skip any lost
  live head (including superseded and Goal-published versions).

Derivation reads all foreign origins within one call-wide deadline and refuses
before writing if they cannot all be read. Lineage deduplicates foreign origins
across the page, bounds distinct reads, and renders unread origins as unavailable
with a reason. The limits and concurrency contract live in
[`other_stores` rustdoc](https://github.com/Aquilo-Solution-S/proxiima/blob/main/crates/core/src/storage_ports/other_stores.rs).

## Second ranking

`RuntimeBuilder::reranker` takes a `RerankClient`: it scores the texts a recall
found by how well each answers the question. It is experimental ([when to run
one](operate.md#second-ranking-of-a-recall)). Its answer is a `RerankScores`:
one finite score for each of the texts it was asked about. Why it failed is one
of the reasons of `RerankError`, which has no room for a text. A recall waits
`Proxiima.Search.rerankTimeoutMs` for it, so it must not block its thread.
`RerankHttpClient` asks an HTTP server; the canonical host builds one from
`PROXIIMA_RERANK_BASE_URL`.

```rust
let config = OpenAiCompatConfig::new("https://rerank.example.com/v1", Some(token));
let reranker = RerankHttpClient::new("bge-reranker-v2-m3", config)?;
let builder = RuntimeBuilder::default().reranker(std::sync::Arc::new(reranker));
```

## Embedding router

A host names each Owner's embedding model through an `EmbeddingRouter`
(`RuntimeBuilder::embedding_router`). `EmbeddingRouterClient` asks an HTTP
gateway: `GET {base}/embeddings/route?owner={uuid}` answers the Owner's
`current` and `next` targets with a `revision`, and embedding calls go to
`POST {base}/embeddings` with `x-proxiima-embedding-owner` naming the Owner
and `x-proxiima-embedding-route-revision` naming the revision of the route
that chose the model (`EMBEDDING_ROUTE_REVISION_HEADER`).
A `revision` is a signed 64-bit integer (`0` to `9223372036854775807`,
`MAX_ROUTE_REVISION`): the client refuses a larger one before caching it.
Its rustdoc lists the wire. The canonical host builds one from
`PROXIIMA_EMBED_ROUTER_URL`, with `PROXIIMA_EMBED_API_KEY` as the bearer of
both calls.

```rust
let router = EmbeddingRouterClient::new(
    EmbeddingRouterConfig::new("https://embeddings.example.com/v1", Some(token))
        .with_plaintext_hosts(plaintext_hosts),
)?;
let builder = RuntimeBuilder::default().embedding_router(std::sync::Arc::new(router.clone()));
```

An embedding call's error keeps its HTTP status, `Retry-After` and
classification but never the gateway's response body, which may echo the
memory text or search query; the error is logged and stored with the job.
A gateway answering `409 Conflict` or `412 Precondition Failed` is a
retryable refusal: the job is retried, routed again, never failed for good.
The refusal marks the refused revision's cached route stale, so the next
lookup asks the gateway instead of waiting for the cache to expire; a newer
revision cached meanwhile stays, and the client still refuses any answer
below the refused revision.

The client reuses an Owner's answer for its cache time to live and refuses
any answer but a `200` with a valid body; the engine then treats that Owner as
the [embedding rules](ledger.md#embeddings) say for a route it cannot resolve.
Do not call `router.invalidate_owner(&owner)` after publishing a route:
invalidation drops the client's monotonic revision floor and is only for
clearing a paused client fault. Route revisions never go down: once the store
has recorded a revision for an Owner, every write, read and purge through a
lower revision answers `StorageError::RouteRevisionStale`, whatever the client
cache holds, and a client that already saw a revision refuses a replica
serving it with different targets.

To roll an Owner back from its new space `B` to its old space `A`, publish
above `N` instead of lowering the number, where `N` is the higher of the
latest revision the gateway published for that Owner and the revision
stored in PostgreSQL: `N = max(latest published, stored)`. Every revision
published stays at or below `MAX_ROUTE_REVISION` (`i64::MAX`), so an
immediate rollback needs the headroom for `N + 1`, and a staged one for
`N + 2`.

- **Immediate rollback**, only while `A` has not been purged (no purge ran
  at or after the cutover revision) and
  `engine.embedding_coverage_at_revision(&owner, N)` still reports `A`
  with `every_head_embedded()`: publish `current` = `A` and no `next` at
  `N + 1`, and fence at `N + 1` on every serving writer replica.
- **Staged rollback**, once `A` was purged or its coverage is incomplete:
  publishing `A` as `current` at once would search `A`, where the Owner's
  existing memories have no vector, and take them out of semantic search.
  Publish `current` = `B` and `next` = `A` at `N + 1` and run the model
  move below with `A` as the new space: fence at `N + 1`, reconcile and
  drain until the coverage at `N + 1` reports `A` with
  `every_head_embedded()`, then promote `A` (`current` = `A`, no `next`)
  at a revision above `N + 1`, such as `N + 2`, and fence and purge at it.
  The fence at `N + 1` routes the purged `A` again: until a fence or a
  purge records a route that names a purged space, a schema evolution
  queues no successor in it.

The revision-guarded entry points below bypass the positive cache and refuse a
gateway replica serving a revision below the one they are given with
`StorageError::RouteRevisionStale`; so does an `EmbeddingRouterClient` that
already saw a higher revision for the Owner and meets a replica serving a
lower one (`EmbeddingRouteError::stale`). Retry once the replica serves the
revision. Each acts at exactly the revision it is given
([`exactRevision`](ledger.md#embeddings)): each transaction it commits checks
the Owner's stored minimum under the route revision lock, and a gateway
serving a later revision, or a minimum already above the revision, answers
`AtRevision::RouteMoved` and that transaction writes nothing. So a purge
deletes only outside the route it was given, and a fence never records a
minimum above its revision. Read the route again and continue at its
revision. A purge batch and a reconcile each run in one transaction that
holds the Owner's route revision lock exclusively and reads the minimum under
it, and a reconcile covers every space of its route in that transaction. A
host publishes each new revision with
`publish_embedding_route_revisions(&mut conn, &[(owner, revision)])`, which
raises the Owner's minimum to the revision under the same lock; a host whose
route state lives in the store's database calls it in the transaction that
writes the new revision. A purge or reconcile then commits wholly before the
publication or finds the minimum above its revision and writes nothing
([`exactRevision`](ledger.md#embeddings)), so no call deletes or queues
for a route published after its lookup. A host that publishes no revision
serializes enabling a space against a purge, as below. The unguarded
`reconcile_embeddings_for_owner`, `embedding_coverage`, and
`purge_embedding_spaces` refuse revisioned routes fail-closed.

Before the first revisioned fence or purge on a store, finish upgrading, or
quiesce, every writer, embedding drain and maintenance worker of an earlier
release. Such a process neither takes an Owner's route revision lock nor
reads `proxiima_core.embedding_route_revisions`: a fence does not wait for
its writes, and a purge does not stop it from queueing or embedding in a
space the purge retired.

A model move runs these steps for the Owner, in order, while its writes keep
flowing. Every Fact and derived memory committed before or during the move is
queued for the new space, so the backfill loses none. After step 5 no write
admitted under the moving route is still open; once step 6's purge commits
the old space as retired, no schema evolution queues a successor there and
no cursor resumes on it. A memory committed after step 3's
last coverage check and before step 4's promotion can still be
absent from the new space's semantic search when the old space stops serving
it: it shows up once its new-space job, already queued, drains, the same
indexing delay any new write has. A host that needs every memory searchable
in the new space from the moment of promotion holds the Owner's writes around
it (zero-gap promotion, after step 7).

1. Publish revision `N` (`current` = old model, `next` = new model) to every
   gateway replica.
2. On every serving writer replica, call
   `engine.fence_embedding_writes_at_revision(&owner, N)`. It verifies the
   gateway serves `N` and records `N` as the Owner's minimum route revision
   in PostgreSQL; a minimum already stored above `N` answers
   `AtRevision::RouteMoved`. The minimum only rises, is
   never evicted, and holds across restarts and for every replica sharing the
   store. Like the Owner's `proxiima_core.owners` row, its
   `proxiima_core.embedding_route_revisions` row is `EraseRule::Never` and
   `ExportRule::Excluded`: routing bookkeeping, not owner content, it
   outlives a whole-owner erase, so the minimum never drops. Every write routed for the Owner, one whose route names no space
   but carries a revision included, every vector write, every vector-scored search read and every
   reconcile over many Owners that reaches the Owner takes the Owner's route revision lock
   shared in its own `READ COMMITTED` transaction and checks the minimum under
   it; raising the minimum for a fence, purge or publication, and one Owner's
   reconcile at a revision, take the lock exclusively. A
   write admitted at a revision above the minimum raises the minimum to it in
   its own transaction, so a purge routed at an older revision that reaches
   the lock after the write committed refuses instead of deleting what the
   write queued or embedded under the newer revision. So the fence returns only after every write transaction
   that took the lock before it has committed or rolled back in PostgreSQL, on
   any replica and even when the process that opened it dropped its commit;
   and the replica's fence also waits for the writes it admitted that had not
   reached PostgreSQL yet. A later write whose route lags the minimum is
   looked up past the cache and refused if the gateway still lags, in the
   engine and again inside its transaction. A unit of work that already holds
   one Owner's locks and would wait on a route lock a fence or purge holds, or
   on another transaction's raise of a minimum, rolls back instead: a
   `WriteSession` answers `StorageError::Retryable`, and an `Engine`
   `UnitOfWork` surfaces the rolled-back unit as `ProtocolError::Internal`.
   Retry with a fresh unit of work. An ingest or a Goal write whose route names
   no space and carries no revision, as a gateway answers while its provider is off, is
   not refused for lagging the minimum: it takes the Owner's route revision
   lock shared like any write, so a fence or purge in flight delays it, and
   stores the memory or Goal, searchable by words, with no embedding work. Any other
   write through such a route below the minimum still refuses. The catch-up
   (`engine.reconcile_embeddings`) queues its current version once a route names
   a space ([`storedWithoutRoute`](ledger.md#embeddings)). With an embedding router,
   every write whose route names no space records a catch-up for its Owner in
   its own transaction, and
   every embedding drain reconciles the Owners that owe one and clears the
   catch-ups it read once their route names no space at or above the
   Owner's minimum or nothing is left to queue; one recorded after that read
   stays, and so does an Owner whose open writes hold its route revision
   lock
   ([`catchUpOwed`](ledger.md#embeddings)). Each drain pass reads one page
   of a traversal bounded by the newest catch-up stored when it began, so an
   Owner still owed is reached again within the next traversal however many
   catch-ups arrive meanwhile. An engine without an embedding router records
   none: a host that adds a router later re-embeds through its own switch. So a memory whose write commits
   after the host's catch-up finished is still embedded, with no further
   catch-up.
3. Run `engine.reconcile_embeddings_for_owner_at_revision(&owner,
   EmbeddingReconcileScope::MissingOnly, limit, N)` until it enqueues
   nothing, drain the jobs, and wait until
   `engine.embedding_coverage_at_revision(&owner, N)` reports the `Next`
   space's counts with `every_head_embedded()`: `embedded == embeddable`
   and `vector_index_debt == 0`, so no memory loses semantic search at
   promotion. On a host vector index a memory moved into the Owner (a
   transfer) whose index entry still names its old Owner is owed as
   `vector_index_debt`, and the Owner's search finds it only once the
   embedding drain pays it: readiness waits for zero unsettled debt in the
   space (always zero on pgvector). `embedded` and
   `failed_permanent_heads` are disjoint parts of the live embeddable heads;
   `failed_permanent_heads` counts a live head with no vector in the space
   whose job there failed permanently (an input the provider refuses), and
   such a head keeps `every_head_embedded()` false. Investigate and remedy
   those inputs, or accept that the refused memories lose semantic search
   (they may have had a vector in the old space) and wait for
   `covers_every_head()` instead: `embedded + failed_permanent_heads ==
   embeddable` and `vector_index_debt == 0`. `failed_permanent` counts every permanently failed job in
   the space, superseded versions and embedded heads included, so it cannot
   stand in for a missing vector. `IncludeStale` also refreshes heads the
   space already covers, so it enqueues on every pass and never ends a loop
   that waits for nothing enqueued; a bounded `IncludeStale` pass fills
   heads missing from any routed space before it refreshes covered ones.
4. Promote: publish `cutover_rev` with `current` = new model and no `next`.
5. On every serving writer replica, call
   `engine.fence_embedding_writes_at_revision(&owner, cutover_rev)`, so
   every write admitted under the moving route, open unit of work included,
   has committed or rolled back before step 6 purges. The fence drains those
   writes only: a schema evolution can still queue a successor in the old
   space until a batch of step 6 records the space as retired.
6. Call `engine.purge_embedding_spaces_at_revision(&owner, cutover_rev)`
   while its `EmbeddingPurgeBatch` says `more`: each call deletes one batch,
   so cleanup never holds the host's other work. Each batch is one
   transaction: it takes the Owner's route revision lock exclusively and then
   its owner fence shared, answers `AtRevision::RouteMoved` and deletes
   nothing when the stored minimum is above `cutover_rev`, and otherwise
   raises the minimum to it before deleting, so a batch that fails deletes
   nothing and earlier batches stay committed. A write, a reconcile, a drain
   publication, a forget, an erase and the orphan embedding sweep that reach
   the Owner wait for a running batch at the same lock (an erase within its
   lock timeout, answering `Retryable` past it), so none deletes or queues
   the Owner's embedding rows beside it. A schema evolution does not wait
   there: holding its table locks, it could close a cycle with a transfer
   the batch waits on. It tries each source Owner's lock without waiting,
   and while a batch holds one it rolls its whole transaction back and runs
   it again after a growing delay, up to its configured attempts (route lock
   retry attempts in the [schema evolution rules](ledger.md#schema-evolution)).
   Still refused, the migration fails with `StorageError::Retryable` (as
   `MigrationError::SchemaEvolution`), and the host runs it again once the
   purge finishes. The embedding drain reads the Owner's minimum before each Owner and space of a batch, before every provider call
   it sends after that (each request of a batch and each isolation call of a
   refused one), and before it fails a job permanently; once the minimum passed
   the batch's route revision it sends nothing more, fails no job and requeues the batch's claims. Storage also
   refuses a vector write and a permanent job failure below the minimum under
   the route revision lock, so a batch whose vectors or refusal arrive after
   the purge is refused and requeued.
   A provider call already sent when the minimum rose cannot be recalled:
   that one request reaches the old model, and only its follow-up calls and
   the publication of its vectors are stopped. A gateway that must never
   forward text to a retired model closes that window itself: it compares
   `x-proxiima-embedding-route-revision` with the Owner's current revision
   and answers a lagging request `409 Conflict` before it forwards the input,
   and the caller routes again. A search on a replica whose
   gateway lags the minimum, or routed before the purge and read after it,
   page one or resumed cursor, is retryable `unavailable` for `semantic` and
   lexical for page-one `hybrid` and for `core_recall`'s question leg, and
   once the gateway serves it a resumed cursor no longer matches. A purge
   batch that deletes vectors or heads also counts up the Owner's purge
   epoch, which a vector search cursor carries from page one: a cursor
   minted before the purge is refused as expired, even after the Owner moves
   back to the purged space and embeds it anew; the client repeats the search
   without the cursor.
7. Confirm the cleanup. The purge leaves a `processing` job in place: the
   drain that claimed it settles it, deferring an old-space job back to
   `pending`. Each batch records as retired for the Owner every old space
   that still holds one of its jobs or heads, so a schema evolution queues
   no successor there; the batch that deletes the last of them leaves none
   retired, and a write admitted under a route that names the space again
   routes it again, fence or not. A claim whose drain died stays
   `processing` until the claim lease (the stale-claim timeout) expires; the
   embedding drain (`engine.drain_embedding_jobs`, or the in-process worker)
   then reclaims it in any space, routed or not, and defers it back to
   `pending`. A routed `maintain-embeddings` pass reconciles only the routed
   spaces and leaves it in place.
   On a host vector index the purge deletes the old space's heads
   but owes the index the deletes of their vectors, as `vector_index_debt`;
   each embedding drain pays that debt first, and a paused worker or an
   unavailable index leaves it owed. So after the claim lease expires, run
   the embedding drain, run
   `engine.purge_embedding_spaces_at_revision(&owner, cutover_rev)` again, and
   repeat until `engine.embedding_coverage_at_revision(&owner, cutover_rev)`
   reports no `Unrouted` space: a space is listed while the Owner has a job,
   head, vector or index debt in it (`is_cleared()` on its counts). Only then
   is the old space gone, from the index too.

For a zero-gap promotion, the host holds the Owner's writes around steps 3
and 4 (Proxiima has no write pause of its own):

1. Run step 3 with writes flowing, to fill the new space.
2. Hold the Owner's new writes at the host boundary: queue or refuse them.
3. On every serving writer replica, call
   `engine.fence_embedding_writes_at_revision(&owner, N)` again, so every
   write admitted before the hold has committed or rolled back.
4. Run step 3 again under the hold: reconcile with `MissingOnly`, drain (the embedding drain
   pays the host index's debt first), and check `every_head_embedded()` on
   the `Next` space, which also needs `vector_index_debt == 0`. While
   `failed_permanent_heads > 0` it stays false: remedy the refused inputs,
   or accept their loss of semantic search explicitly and check
   `covers_every_head()`, which a refused head satisfies.
5. Promote (step 4), then release the held writes.

Then continue with steps 5 to 7. The heads both checks count are the latest
version of each memory under an embeddable schema and the current version of
each Goal. Promoted on `every_head_embedded()`, every such head committed
before the hold has its vector in the new space when it starts serving, so each
memory is searchable there; a write after the release has the ordinary indexing
delay.
Promoted on `covers_every_head()`, the heads it counts in
`failed_permanent_heads` are not: they have no vector in the new space and
lose semantic search, whatever vector they had in the old one. Neither check
counts superseded versions: `MissingOnly` does not backfill them, so a
superseded version whose vector is only in the old space is no longer found
by a semantic search with `supersession=all` once the new space serves.

## Fact publication outbox

Implement `DurableIntake` in the host and register it with
`RuntimeBuilder::outbox_intake`, or register named consumers with
`outbox_consumer`. A captured listenable Fact is committed to the outbox in
the write transaction. A consumer receives it at least once; deduplicate on
the event id. Return `Ok(Accepted)` or `Ok(Rejected)` only after committing the
decision. Either acknowledgement can settle that consumer’s lane. An intake
error or a panic in `accept` releases the claim for retry. The
drain logs it and carries on. Each record is its own `accept` call; the
marks for a claimed batch flush at batch end or at half the oldest accepted
record’s renewed lease, whichever comes first. A fenced mark settles a lane;
explicit retirement removes the consumer’s lanes and settles any record with
no remaining debt. Without an intake, registered lanes accumulate until the
pending bound is reached.

Erase and lease takeover are checked twice: just before `accept`, and again
when the record is marked published, under the lane lock and in the marking
transaction. A record erased or reclaimed by another process before `accept`
is not handed over. If that happens while `accept` is running, your intake
already has the event: Proxiima cannot take it back, and it does not record the
record as published. Treat that as at-least-once delivery.

```rust
let builder = RuntimeBuilder::default()
    .outbox_intake(std::sync::Arc::new(MyIntake::new()))
    .published_retention(std::time::Duration::from_secs(86_400));
```

Bind publication source, model provenance, and host-bound extensions once on
the authenticated context. The host owns consumer ledgers, retention, and
actor attribution. The typed `PublicationRecord`, `DurableIntake`, and delivery outcomes own the
CloudEvents envelope and retry contract in rustdoc. Scheduling, execution, and
call logging belong to the host; the outbox is its change channel.

Capture and delivery rules are in [`Proxiima.Publication`](ledger.md#publication).

Quiesce lets an in-flight intake finish. Shutdown abandons it. Both flush
completed decisions and release the claims they did not finish.

The built-in HTTP sink reads `PROXIIMA_OUTBOX_HTTP_URL` and delivers each event
to that receiver without following redirects. The receiver returns 2xx, 400 or
422 only after committing its decision, because each of those statuses settles
the lane. Plaintext HTTP requires loopback
or an exact host entry in `PROXIIMA_PLAINTEXT_HOSTS`, whether or not a token is
configured. See [configuration](configuration.md) for the token-file and CA
settings.

## Host-state participant

Register one `PgHostStateParticipant` with
`RuntimeBuilder::host_state_participant`. Boot binds it to the actual
participant descriptor and declared tables. A `UnitOfWork::apply_host_state`
command carries one owner and a duplicate-free subset of those tables; the
private maintenance permit checks participant, table, and owner before the
handler runs. A dispatcher can route several typed command payloads without
creating another authority path.

This capability only maintains the host's registered state. It does not grant
Fact, Abstraction, Perspective, or Goal writes and does not bypass ordinary
owner authorization. The callback receives a `PgHostStateSession`; use
`session.transaction()` for host SQL and honor the stamped owner and declared
table scope.

An owner-authorized host command can call
`session.authority_memberships().await?` to read the authenticated subject's
complete current group memberships, including inherited roles, even when
the memory unit selects only the subject's personal owner. The returned
`SubjectMemberships` is an answer, not an owner authorization witness. The
port takes no subject or authority-scope argument and grants no membership
mutation or additional memory reach. Maintenance, delegated, and forwarded
commands cannot use this reader.

The reader holds the subject's existing projection fence shared until the
unit commits or rolls back. Membership changes and nested-group changes
that affect that subject hold it exclusively, including the first membership
added to an empty projection. Reads require `READ COMMITTED`; a read after
waiting observes the preceding writer's committed projection. Keep the unit
short and do not hold it across network calls. The participant and
transaction-scoped capability types own the API in rustdoc; facade PG tests
exercise scope, atomicity, and both concurrency orders.

A host that admits a task for a Goal calls
`session.goal_readiness(goal).await?` on the same unit. It returns the
series' current head, its lifecycle state and its prerequisite readiness, read
as the `start` guard reads them
([`Proxiima.Goals.startAdmitted`](ledger.md#goals)), or `None` when the series
is not one of the permit owner's Goals the unit shows. The head is held until
the unit commits or rolls back, so no edit, start or other change of that
series commits in between, and an Achieved prerequisite stays Achieved. Admit
work only when the head is Active or InProgress and `readiness` admits a
start; a `Retryable` error means the head moved before it was held. A host
that admits the task on an owner transaction it already holds calls
`proxiima::host::goal_readiness(&mut tx, &owner, goal)` there instead: the
same read and hold, under that transaction's row policy. Both reads need a
`READ COMMITTED` transaction and refuse any other isolation with
`read_committed_required`, since a snapshot taken before the hold could show
a head an edit has already replaced. Proxiima schedules and starts nothing
itself.

A host that keeps its own log of Goal changes returns a `PgGoalHeadPort` from
`PgHostStateParticipant::goal_head_port`. Each step that moves a series'
current head asks it once, after every guard and before the commit
([`Proxiima.Goals.headPortCalled`](ledger.md#goals)): Goal writes, owner
imports, erases and schema evolutions. The port receives a `GoalHeadStep`,
which only storage builds, and reads its `GoalHeadMove`s: the owner, the
series, the prior and current version with its state, and its cause, a pause
with its pending-work choice; no title, prompt, evidence or note. It holds no
connection and no transaction. It answers with a value: a
`GoalHeadRecording` of rows, each a JSON object of column values for one of
the participant's `declared_tables`, or a refusal made with `step.refuse`.
Storage inserts the rows in order on the step's own transaction, with the
step's role and row scope, so they commit with the move or not at all
([`Proxiima.Goals.headPortEnd`](ledger.md#goals),
[`Proxiima.Goals.headRecordingRuns`](ledger.md#goals)). A column a row leaves
out takes its default, and the table's triggers and policies run as for any
insert; a table may keep no row at all, as a request table whose trigger
performs the write does. A row for a table the participant does not declare
fails the step. A refusal rolls the step back and reaches its caller by name
with the host's sentence, as `StorageRule::GoalHeadRefused` at the storage
level and in each caller's own words
([`Proxiima.Goals.headRefusalAnswer`](ledger.md#goals)). An insert the
database refuses or fails, by a constraint, a trigger's exception or a
deadlock alike, fails the step as `StorageError::Unavailable` naming its
SQLSTATE alone: the step is not retried, and its caller does not read it as
its own input or as a refusal. A deferred constraint on a recorded table is
checked at the step's commit like any other. A row key is the column's
lowercase name; any other spelling fails the step. The port cannot read its tables inside
the step, and a step retried after a deadlock asks it again, so it decides
from the moves alone and has no effect of its own; a decision that needs the
host's state belongs in a constraint or trigger on the recorded table. A
replay or a refused step asks nothing. Moves of one series chain, each naming
as prior the head the one before it left, so the host orders them against
its own log without a clock, an outbox or a poll. An erase removes whole
series, so its moves name no current head. A guest's edit on its Goal grant
holds no write on the owner's rows, so a table under ordinary owner row
policies refuses a row for the owner there, and that refusal fails the edit.
A schema evolution keeps the heads it moves in a temporary table only when a
port is registered. A host that migrates without `Proxiima::migrate`
attaches its participant with
`PgMigrationStorage::with_host_state_participant`, or passes a store's
`goal_heads()` to `PgSidecarRegistryFrozen::with_goal_heads`.

## Erase and export callbacks

Register lifecycle callbacks on the same boot-frozen participant when its
declared tables need owner, source, or exact-Fact maintenance. Core performs
authorization and fences the erased owner, so that owner's writes wait and no
other owner's do; the callback receives a typed selection and returns receipts
for the declared tables. Each declared host-state surface names the column
that carries its rows' owner (`Surface.owner_column`; freeze refuses one
without), and a host-state command writes only rows of the owner it is stamped
with. Whole-owner, source,
spiice-scoped, and exact-physical-Fact scopes remain distinct. Export is a
read path under the caller's authorization; it does not grant erase authority.

An erase commits core inverse work and the participant callback atomically. A
connection loss after commit may leave the caller's observed result unknown;
this is an `unknown_after_commit` observation, not evidence of rollback. The
host records the request context before calling core, then records either the
returned outcome, a known rollback, or recovered evidence after inspecting the
owner state and outstanding purge debt. Core does not retain a receipt lookup
journal, so a lost response cannot be reconstructed by `operation_id`; that id
identifies the attempted operation in the response. Retry only at the host's
existing idempotency boundary, and describe a retry as a new attempt rather
than replaying the lost receipt. For hard deletion rules see [data and
erasure](data-and-erasure.md).

A host that forgets memories as part of a write of its own, so that both
commit or neither does, calls
`host.memory_forget_for_host().forget_memories_on_connection(&mut *tx, owner, &ts)`
on its platform transaction. It takes the forget verb's steps without its
authorization, skips what it cannot forget, and leaves commit and retry to the
host; its rustdoc states the contract.

## Verify an embedded host

```sh
cargo check -p my-host
cargo test -p my-host
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features --locked
```

Start the host against a local database, inspect `tools/list` and the resource
catalog, and exercise one authorized read, one Fact write, one outbox intake,
and one lifecycle callback. Run the full workspace gates before publishing;
see [contributing](contributing.md).
