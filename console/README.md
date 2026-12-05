# BasisDB Console

A local TypeScript client for BasisDB. Data browses KV namespaces and supports
conditional writes and deletes. Query browses the SQL catalog and runs statements.
Cluster shows range membership, quorum requirements, and local storage.

The layout takes the data-first navigation of Supabase Studio and the compact,
API-oriented approach of Oxide's console. The application uses React, Vite,
TanStack Query, and generated Protobuf/Connect bindings. The Vite development
server forwards requests using the existing client credentials.

## Development

Use Node 22.12 or later and `protoc`:

```bash
npm ci
npm run generate
npm run dev
```

The dev server listens on `127.0.0.1:4173` and forwards KV RPCs to
`http://127.0.0.1:19090`. Start `bdb` with the repository's example configuration
in another terminal. Set `BASISDB_API_URL` to change the proxy destination. Point
it at the leader; automatic leader routing is not implemented. For a node with
`[auth] mode = "token"`, set `BASISDB_TOKEN` to the client token and the dev
server sends it with every forwarded call.

The console uses the existing API's access model. It is a local development
tool; the database's public API does not yet provide production user
authentication. Do not expose the dev server as a hosted administration service.

## Run SQL

Set `sql_port = 5433` in the local leader's `[node]` section and start `bdb`.
Set the same port in the console environment when starting Vite.

```bash
BASISDB_SQL_PORT=5433 npm run dev
```

The console opens at `http://127.0.0.1:4173`. Query sends the editor text over
the local Postgres wire connection. For token-mode nodes the Vite server uses
`BASISDB_TOKEN` for SQL as well as KV. Each run uses a fresh session. The console
shows up to 200 rows per result and preserves the exact text of each value.
In a batch, earlier statements can take effect before a later statement fails.

The table catalog lists typed tables and document tables available to SQL.
On nodes that publish `GET /v1/tables`, choose a table to see its columns
and draft a bounded SELECT. On older nodes, enter a known table name to draft
the same query. Use the results
to inspect the fields in ingested JSON documents.

**Copy for agent** puts a dialect guide and the current editor text on the
clipboard so an agent can draft SQL for review. A selected table adds its
column names and types. Agents with their own database
access can use [psql](../docs/quickstart.md#json-in-sql-out) or the
[KV API](../docs/api.md) directly.

## Visual Preview

```bash
npm run dev:preview
```

Preview mode explicitly selects a browser-only Mock Service Worker fixture and
labels the connection as **Preview**. Writes affect that fixture until reload.
SQL execution is available in the live development server. Preview mode and
static builds can edit and copy SQL.

## Checks

```bash
npm run check
npm test
npm run build
```

`src/gen/` is generated from `basisdb-proto/proto/basisdb/kv/v1/kv.proto`.
Regenerate it after protocol changes; do not hand-edit generated types.

## Data Contract

The current source dialect is KV. A namespace is not a SQL schema or table.
The grid lists key metadata; opening a row loads its value through `Get`.
JSON display preserves the original text, including integers that JavaScript
cannot represent exactly. Binary values use Base64.

`ListNamespaces` and `List` use bounded lexical pagination. Each page passes a
Raft read barrier, but cursors do not hold a snapshot across requests. Concurrent
writes can therefore change later pages. Edits and deletes use the fetched ETag;
inserts require that the key does not already exist. Retrying a prepared mutation
reuses its session and sequence.

An edited draft retains the ETag of the value originally loaded. Background
refreshes cannot advance that ETag; adopting a newer value requires an explicit
reload. Definite validation and precondition rejections unlock the form, while
ambiguous failures keep the original operation available for retry.

## Cluster

Topology reads the connected node's membership for one range at a time.
Voters count toward quorum. Learners replicate without a vote. A joint
configuration requires a majority of each voter set. The map shows configured
membership and the status reported by the connected node.

In token mode, set `BASISDB_ADMIN_TOKEN` on the Vite server for the Membership
RPC. The server forwards this token only for that read. Ranges and Storage use
the client token and report the connected node's ranges, applied indexes,
compaction watermarks, and snapshots installed.

## References

- [Oxide console architecture](https://github.com/oxidecomputer/console)
- [React Flow](https://reactflow.dev/)
- [Supabase Studio](https://github.com/supabase/supabase/tree/master/apps/studio)
