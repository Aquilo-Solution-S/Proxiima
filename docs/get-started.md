# Get started

This is the shortest complete local path: pgvector Postgres, the loopback
issuer, the MCP host, and one lexical memory round trip. It needs no embedding
service. For the complete configuration inventory see
[configuration](configuration.md); for a client-specific connection see
[host integration](host-integration.md).

## Prerequisites

Install the Rust toolchain named by `rust-toolchain.toml`, a C compiler and
native linker, CMake, pkg-config, Docker Compose, and an MCP-capable client. `curl` and `jq` are useful for HTTP probes. Work from
the repository root.

## Open a personal export

Run the opener from a clean Linux or macOS checkout with Python 3.11 or later.

```sh
./scripts/open-export /path/to/proxiima-export.zip
```

The command starts a dedicated loopback Postgres for this checkout, migrates it,
imports the ZIP, then serves MCP. It supports personal exports containing stock
Proxiima memory schemas. The importer refuses archives with uploads or
populated extension Fact schemas.

When the command prints `MCP ready`, configure your MCP client with the URL
and headers in `.local/open-export/connection.json`. This owner-readable file
contains a bearer credential and is removed when the command stops. Read
`proxiima://memory/{id}` with an exact version UUID. To follow an Abstraction
to its original Fact version, read
`proxiima://memory/{id}/lineage?direction=ancestors&depth=1` and use the target
UUID of the `origin` edge.

Ctrl-C stops the issuer and MCP server. The Compose volume retains the imported
data. Keep `.local/open-export/postgres.json` with that volume. Run the same
command with the same ZIP to restart the services. It reports
`Archive already imported.` and reuses the data. Use the current connection
file each time. Use a separate checkout to open a different ZIP, or to open one
that a release up to 0.8.0 opened here: that store keeps its data, what you
wrote there included, for the release that made it.

If the default ports are occupied, set `PROXIIMA_EXPORT_POSTGRES_PORT`
(default `5435`) and `PROXIIMA_EXPORT_MCP_PORT` (default `31415`) when running
the command. To stop the database too, use the Compose project named
`proxiima-export-…` for this checkout as listed by `docker compose ls`.
Stopping the project preserves its volume.

If the first Postgres bootstrap was interrupted, choose the checkout's
`proxiima-export-…` project from `docker compose ls --all`, replace `<project>`
in the commands below to remove its incomplete Postgres volume, and rerun the opener.

```sh
docker compose -f docker-compose.dev.yml -p '<project>' rm --stop --force postgres
docker volume rm '<project>_proxiima_dev_pgdata'
```

## 1. Boot Postgres

Stop the running development hosts before replaying the bootstrap on an existing database. Use the same published PostgreSQL port in each shell. The default is `5434`. [Repository ledger](ledger.md#repository)

```sh
export PROXIIMA_DEV_POSTGRES_PORT=5434
docker compose -f docker-compose.dev.yml up -d --wait postgres
docker compose -f docker-compose.dev.yml exec -T postgres \
  psql -U proxiima -d proxiima -v ON_ERROR_STOP=1 < scripts/pg-init.sql
export DATABASE_URL="postgres://proxiima_runtime:proxiima-runtime-dev@localhost:${PROXIIMA_DEV_POSTGRES_PORT}/proxiima"
export PROXIIMA_PLATFORM_DATABASE_URL="postgres://proxiima_platform:proxiima-platform-dev@localhost:${PROXIIMA_DEV_POSTGRES_PORT}/proxiima"
export PROXIIMA_STORE_NUMBER=0
```

`DATABASE_URL` is the runtime connection. `PROXIIMA_PLATFORM_DATABASE_URL` is
the migration and maintenance connection. Keep both set: owner-RLS boot and
the migration runner require the split. The sample credentials are loopback
development credentials from [`docker-compose.dev.yml`](https://github.com/Aquilo-Solution-S/proxiima/blob/main/docker-compose.dev.yml).

## 2. Start the local issuer

In a second shell, run:

```sh
cargo run -p proxiima-dev-idp
```

The command prints an issuer, an audience, a login, and a bearer. Copy the
printed values into the server shell:

```sh
export PROXIIMA_OIDC_ISSUER="<issuer printed by dev-idp>"
export PROXIIMA_OIDC_AUDIENCE="<audience printed by dev-idp>"
export PROXIIMA_OIDC_JWKS_URI="<key address printed by dev-idp>"
export PROXIIMA_OIDC_ALLOWED_SUBJECTS="<subject printed by dev-idp>"
export PROXIIMA_PUBLIC_URL="http://127.0.0.1:31415"
export PROXIIMA_TOOL_PROFILE=full
export ACCESS_TOKEN="<token printed by dev-idp>"
```

The issuer's address and the login are who you are to Proxiima
([who a login is](host-integration.md#credential-verification-and-identity-mapping)).
Start `dev-idp` on the same address each time, or name one with `--issuer`:
another address is another person, whose space is empty.

`dev-idp` binds to loopback and is for development only. It stores its signing
key under `~/.proxiima/dev-idp.pkcs8` with mode `0600`; never expose or deploy
it. Use `--ephemeral` for a disposable issuer with an in-memory signing key.

## 3. Start Proxiima

In the shell containing the database and issuer exports, migrate the fresh
database, then start the server:

```sh
cargo run -p proxiima-mcp -- migrate
cargo run -p proxiima-mcp
```

The server only validates the schema: it refuses a database `migrate` has not
brought to its release. Run `migrate` again after updating to a release that
ships migrations.

The host serves `http://127.0.0.1:31415/mcp`. A successful MCP
`initialize` response carries `Mcp-Session-Id`. Send the bearer on every
request. An ordinary person's own sign-in starts in their personal space when
`X-Proxiima-Owner` is omitted; send `X-Proxiima-Owner` with the owner's bare
UUID to select another space or where no default applies
([owner scope](protocol.md#owner-scope)). Later requests with the session ID can omit the owner
header and use the bound owner:

```sh
curl -sS -D- -o/dev/null -X POST "$PROXIIMA_PUBLIC_URL/mcp" \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -H "Authorization: Bearer $ACCESS_TOKEN" \
  -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"probe","version":"1"}}}'
```

## 4. Connect an agent

For Claude Code, use the values printed by `dev-idp`:

```sh
claude mcp add --transport http proxiima http://127.0.0.1:31415/mcp \
  --header "Authorization: Bearer $ACCESS_TOKEN"
```

Other clients use the same URL and header. Read `tools/list` after
`initialize`; the running catalog is the authority for available tools.

## 5. Remember and search without embeddings

Call `core_remember` with a title, body, and idempotency key. Then call
`core_search_memories` with the same distinctive words and `mode: "lexical"`.
The first call returns a Fact handle; the second returns the matching memory.
These JSON-RPC bodies can be pasted into an MCP client:

```json
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"core_remember","arguments":{"title":"Local quickstart check","body":"Proxiima lexical memory works without an embedding service.","idempotency_key":"local-quickstart-lexical-1"}}}
```

```json
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"core_search_memories","arguments":{"query":"lexical memory embedding service","mode":"lexical","limit":5}}}
```

No `PROXIIMA_EMBED_*` variables are needed for this path. Semantic search
requires an embedding client; lexical search remains available without one.

To preview the effect of forgetting the Fact, replace `FACT_UUID` with its
returned handle and read the following resource. A new standalone Fact has
an empty list of links and no earlier version to take its place.

```json
{"jsonrpc":"2.0","id":4,"method":"resources/read","params":{"uri":"proxiima://memory/FACT_UUID/impact"}}
```

The same search tool lists memories by the day they are about: a backdated
import appears alongside readings made at the same time. Set `time_basis` to
`created` to see the latest writes.

```json
{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"core_search_memories","arguments":{"order":"recency","limit":5}}}
```

## Troubleshooting

- `DATABASE_URL` or `PROXIIMA_PLATFORM_DATABASE_URL` is missing: export both
  values from step 1 and restart the host.
- `401 Unauthorized`: verify the bearer, issuer, audience, and allowed subject
  came from the same `dev-idp` process.
- Postgres is unhealthy: run `docker compose -f docker-compose.dev.yml ps`,
  then replay `scripts/pg-init.sql` after the service is healthy.
- Port `5434` is occupied: choose another `PROXIIMA_DEV_POSTGRES_PORT` before
  Compose starts and rebuild both URLs with that value.

Continue with [host integration](host-integration.md), or read the full
[configuration reference](configuration.md).
