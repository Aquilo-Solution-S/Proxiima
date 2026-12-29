# Decisions

This page records durable architectural choices. Release history belongs in
release notes. Implementation details belong in rustdoc, migrations, or the
live catalog.

## Principles and behavior have separate owners

[`Proxiima.Repository`](ledger.md#repository), [the repository's source authority](https://github.com/Aquilo-Solution-S/proxiima/blob/main/AGENTS.md#scope-and-authority), and [Lean principles](https://github.com/Aquilo-Solution-S/proxiima/blob/main/lean/Causa/Principles.lean).

## One owner per fact

See the [repository's source authority](https://github.com/Aquilo-Solution-S/proxiima/blob/main/AGENTS.md#scope-and-authority).

## Build-time spiice composition

The host composes its registry under [`Proxiima.Composition`](ledger.md#composition).
Build-time linking makes the composition visible to the compiler. A host
reads remote stores through `OtherStores`, which keeps storage ownership at
the host boundary.

## Trust has three separate statements

Linked code, SQL privileges, and tenant authorization are decided separately.
None of them stands in for another.

Linked code is trusted against malice. A spiice is compiled into the host and
runs in its process, on its database connections. The SDK tier, the typed
services, and the rule that a spiice never queries `proxiima_core` directly
keep honest code on the supported path and keep core free to change its
tables; they do not contain a hostile crate. A host reviews a spiice it links
as it reviews its own code.

Database roles and tenant isolation follow [`Proxiima.DatabaseAuthority`](ledger.md#database-authority).
Use scoped database functions for serving operations whose table policy denies direct owner writes.

See [the SQL contract](host-integration.md#sql-contract) for what a spiice or
host may name in its own SQL.

## Identity and ownership have separate jobs

[`Proxiima.OwnerAuthority`](ledger.md#owner-authority) defines ownership and membership. A private
note stays private when its writer also administers a project group.

### Nesting composes access toward the parent

[`Proxiima.OwnerAuthority`](ledger.md#owner-authority) defines group nesting. A team can read
department-wide knowledge while keeping its own work within the team.

### Durable ownership and Goal collaboration have separate scopes

See [`Proxiima.OwnerAuthority`](ledger.md#owner-authority) for durable ownership and the
[Goal collaboration design](#goal-collaboration-keeps-one-durable-owner) for exact
publications and work. Use a separate group for data that existing owner readers must not see.

### Capabilities and delegation only narrow authority

The served surface, caller capability and owner role are independent gates.
Grant admission and redemption follow [`Proxiima.Authentication`](ledger.md#authentication).

### Access ends at token expiry

Credential and stream deadlines follow [`Proxiima.Authentication`](ledger.md#authentication),
and permit expiry follows [`Proxiima.OwnerAuthority`](ledger.md#owner-authority).
Hosts can shorten the authorization window by issuing short-lived tokens.

### Blob downloads separate authorization from delivery

Authority mode: `existing-kernel-no-change`. The existing kernel owns read
authority through
[`request_may_read`](https://github.com/Aquilo-Solution-S/proxiima/blob/main/lean/Causa/Authorization.lean) and exact Goal-publication
routes through [`goal_publication_read_admitted`](https://github.com/Aquilo-Solution-S/proxiima/blob/main/lean/Causa/EdgeAuthorization.lean).
HTTP admission, caching, and transfer lifetime remain runtime contracts.

Admission is Proxiima's; the transport has two forms. A host that carries the
bytes itself admits every request, and its transport tests exercise fresh
admission on cache hits, retries and ranges because that transport runs in the
host. The stock host (`Proxiima::run`) answers `core_read_url` with one signed
GET of one object on its public endpoint: one admission, after which the link
is a bearer for that object for
[`Proxiima.Citations.signedLinkSeconds`](ledger.md#citations). A reader revoked
after issuance gets no new link, and a link already issued works until it
expires. The object store checks the signature, never the reader. See the
[host integration contract](host-integration.md#blob-download-delivery).

Prior art: NGINX [`auth_request`](https://nginx.org/en/docs/http/ngx_http_auth_request_module.html)
gates delivery on an authorization subrequest. CloudFront's
[external authorization pattern](https://aws.amazon.com/blogs/networking-and-content-delivery/external-server-authorization-with-lambdaedge/)
uses a viewer-request function before cached or origin delivery. These are
delivery options, not required Proxiima dependencies. The signed link is the
S3 [presigned URL](https://docs.aws.amazon.com/AmazonS3/latest/userguide/ShareObjectPreSignedURL.html),
bounded short because it is a bearer.

### Attribution survives authority changes

[`Proxiima.Identity`](ledger.md#identity) keeps authorship history independent
of current access. See [requests, sessions, and workers](concepts.md#requests-sessions-and-workers).

### A shared decision shows its versions and withholds sentences

A person who shares a decision withholds words, not the fact that they decided.
The group sees who wrote each version, with which app and when, as it does for
every memory, and how many sentences each version rests on. A decision with
several versions so shows which of them a withheld sentence came with. It was
said or noted by then, and a sentence noted in that version was noted at its
time. A decision recorded on a later day than it was taken shows that day: the
day on which the last of the sentences this version added was said
([`Proxiima.Decisions.decidedAt`](ledger.md#decisions)). Of the sentence itself
the group learns no words, speaker, tool or conversation, not the time of day it
was said, and nothing of its day or its place among the others beyond what the
day of the version tells.
[`Proxiima.Decisions`](ledger.md#decisions) holds the rules.

Hiding which version it came with would need a second list of sentences for
each version, and would protect nothing: a decision with a single version shows
as much.

## The catalog is the contract

Each capability is one tool action or resource. MCP and REST are two views of
one catalog. Clients discover the current catalog at runtime; documentation
does not become a second schema registry.

The live catalog is described by [Protocol](protocol.md).

## Goals express intent

[`Proxiima.Goals`](ledger.md#goals).

## Pins are node-owned

A pin's kind follows the operation, and the node that declares a relation owns
it. A statement that needs its own meaning is a node, not a new kind of pin.
The kinds are the variants of
[`EdgeKind`](https://github.com/Aquilo-Solution-S/proxiima/blob/main/crates/core/src/edge.rs);
see [Concepts](concepts.md#pins).

## Schema migrations are spiice-defined representation changes

Spiices supply conversion semantics under [`Proxiima.SchemaEvolution`](ledger.md#schema-evolution), and
[`Causa.schema_migration_pins_resolve`](https://github.com/Aquilo-Solution-S/proxiima/blob/main/lean/Causa/SchemaEvolution.lean) proves pin resolution in the retained migration graph.
Replay keys, catalog registration, execution, and recovery remain runtime contracts.

Prior art: Confluent's [data contracts](https://docs.confluent.io/platform/current/schema-registry/fundamentals/data-contracts.html)
attach transformation rules and change metadata to schema versions.
The execution fence uses PostgreSQL's [transaction and advisory locks](https://www.postgresql.org/docs/current/explicit-locking.html)
to serialize source writes and retirement at the database boundary, with completion committed alongside the transformed records.

## Goal collaboration keeps one durable owner

A guest grant that works Goals covers the title and progress of that one
Goal. Creating Goals and changing their decomposition still require owner
authority; a guest grant never becomes owner-wide Goal work.

The target collaboration model keeps each Goal and memory series under one
personal or Group owner. Context, exact-admission publication, and series work bindings
have distinct authority. Goal topology and semantic pins do not grant access.
N:M publication and explicitly delegated N:M editing support overlapping work
without changing ownership. Independent adaptations fork an exact source
version into a new series; later refinements revise that series.

A publication identifies a Fact itself or an exact Abstraction/Perspective
version. Private revisions cannot replace a
previously published admission in the audience's view. Goal access is additive
and cannot restrict existing owner membership. Completion is separate from
revocation and erasure. Source-owner/controller changes must invalidate prior
authorizations without A-to-B-to-A resurrection.

The [Goal collaboration ledger](ledger.md#goal-collaboration) states the
permission contract enforced by the runtime's typed command permits and
owner-scoped storage paths.

Publication consent covers the Goal’s managed audience, including future
invitees. Existing Roles on the Goal's owning Group apply automatically,
alongside explicit Goal grants; their permissions combine. Source-owner and Goal-controller transfers invalidate existing
consent. A cross-owner fork requires explicit source-owner fork permission
and destination write permission.

## PostgreSQL is the store

Production engine construction over PostgreSQL follows [`Proxiima.DatabaseAuthority`](ledger.md#database-authority).
A second backend would be a new design decision.
