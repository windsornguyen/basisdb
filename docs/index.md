# BasisDB

An open-source Spanner and MLIR for databases.

BasisDB keeps one sorted keyspace, cut into ranges that are each their own Raft
group, so a database grows across machines and regions without a shard key or
a migration. Transactions are multi-version, over a replicated log, and ordered
by bounded-time timestamps: when one transaction finishes before another starts,
every reader everywhere sees the first one earlier. The same database speaks
SQL, key-value, documents, objects and analytical queries, each lowered through
typed intermediate representations to the engine that suits it.

It is one binary. On a laptop it feels like SQLite. Across continents it keeps
the same data model and the same transactions.

## What it is built on

- **Ranges.** The keyspace is cut into ranges, and each range replicates with
  its own Raft group and elects its own leader. Calls go to the range that holds
  their keys.
- **One log per range.** Each range applies its log in order on every replica,
  so a transaction's outcome is decided by its compares, deterministically, and
  never by a lock or a race between writers.
- **Bounded time.** A TrueTime-shaped clock, `now() -> [earliest, latest]`,
  orders transactions across ranges. A node that cannot prove its clock bound
  refuses to serve that guarantee rather than weaken it.
- **Dialects that keep their meaning.** SQL, key-value, document, object and
  analytical APIs lower through typed IRs, as MLIR lowers programs, so each
  keeps its own semantics instead of becoming a skin over one row store.
- **Machines that sleep.** A node whose disk may roll back, such as a Dedalus
  Machine restored from a snapshot, proves its state before it votes, and
  rejoins as a new member when it cannot.

## Try it

### Install

<!-- x-release-please-start-version -->
```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/dedalus-labs/basisdb/releases/download/v0.1.0-alpha.2/basisdb-installer.sh | sh
```
<!-- x-release-please-end -->

### Write a key and read it back

Start one node from the example config in the repository:

```sh
bdb start --config examples/single-node.toml
```

Set the example client token, whose digest that config holds:

```sh
export CLIENT_TOKEN=00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff
```

Keys and values travel as base64, so `aGVsbG8=` is `hello` and `d29ybGQ=` is
`world`:

```console
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Txn \
    -H "Authorization: Bearer $CLIENT_TOKEN" -H 'Content-Type: application/json' \
    -d '{"success":[{"requestPut":{"key":"aGVsbG8=","value":"d29ybGQ="}}]}'
{"revision":"2","succeeded":true,"responses":[{"responsePut":{}}]}
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Range \
    -H "Authorization: Bearer $CLIENT_TOKEN" -H 'Content-Type: application/json' \
    -d '{"key":"aGVsbG8="}'
{"revision":"2","kvs":[{"key":"aGVsbG8=","value":"d29ybGQ=","createRevision":"2","modRevision":"2","version":"1"}],"count":"1"}
```

Every write gets a revision, and a read at any revision still held sees the
keyspace exactly as it was then.

## Next

- [Quick start](quickstart.md): three nodes on one machine, failover, and SQL over JSON with no schema.
- [Run in a container](guides/container.md): the image, a config and a persistent volume.
- [Call BasisDB from Go](guides/go-client.md): a client that finds each range's leader for you.
- [Build an event log](guides/event-log.md): appends as transactions, reads at a revision, follows as watches.
- [API reference](api.md): every call and its errors.
