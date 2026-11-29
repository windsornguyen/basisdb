# Quickstart

This guide installs `bdb`, runs one node, runs three nodes on one machine, and shows how to report a
bug. [`api.md`](api.md) documents every call.

## Install

Releases ship `bdb` for Linux on x86_64 and arm64 and for macOS on Apple silicon. The installer
detects the platform, checks the archive's SHA-256, and puts `bdb` in `~/.cargo/bin`:

<!-- x-release-please-start-version -->
```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/dedalus-labs/basisdb/releases/download/v0.1.0/basisdb-installer.sh | sh
```
<!-- x-release-please-end -->

Releases are prereleases, and GitHub's `releases/latest` link skips prereleases, so the URL names
the version. The [releases page](https://github.com/dedalus-labs/basisdb/releases) lists every
version.

To install by hand, download the archive for the platform, check it, and unpack it:

<!-- x-release-please-start-version -->
```sh
target=x86_64-unknown-linux-gnu  # or aarch64-unknown-linux-gnu, aarch64-apple-darwin
base=https://github.com/dedalus-labs/basisdb/releases/download/v0.1.0
curl -LO "$base/basisdb-$target.tar.xz" -LO "$base/basisdb-$target.tar.xz.sha256"
sha256sum -c "basisdb-$target.tar.xz.sha256"  # shasum -a 256 -c on macOS
tar -xJf "basisdb-$target.tar.xz" && cd "basisdb-$target"
```
<!-- x-release-please-end -->

The archive holds `bdb`, its man pages in `man/`, and completion scripts for bash, fish and zsh in
`completions/`. The installer installs only `bdb`. Read a page with `man ./man/bdb.1` on macOS or
`man -l man/bdb.1` on Linux.

<!-- x-release-please-start-version -->
```console
$ bdb --version
bdb 0.1.0
```
<!-- x-release-please-end -->

## Run one node

A node reads a TOML file. [`examples/single-node.toml`](../examples/single-node.toml) runs one voter
that elects itself:

```toml
[node]
id = 1
host = "127.0.0.1"
client_port = 19090
raft_port = 19091

[storage]
data_dir = "./data/single-node"

[durability]
disk = "stable"

[cluster]
raft_key = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"
peers = [
  { id = 1, host = "127.0.0.1", raft_port = 19091 },
]
```

Nodes sign Raft messages with `raft_key`. Replace the example key with a fresh one from
`openssl rand -hex 32` for anything but a local trial. `client_port` serves the API and
`raft_port` serves other nodes. Check the file, then start the node:

```console
$ bdb check-config --config examples/single-node.toml
 INFO configuration OK path=examples/single-node.toml
$ bdb start --config examples/single-node.toml
 INFO booting node path=examples/single-node.toml
 INFO launch: serving BasisDB KV API node_id=1 client_addr=127.0.0.1:19090 raft_addr=127.0.0.1:19091 peer_count=1 data_dir="./data/single-node"
```

In another terminal, open a session, write a key and read it back. Values are base64, and
`aGVsbG8=` is `hello`:

```console
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/RegisterSession \
    -H 'Content-Type: application/json' -d '{}'
{"clientId":"1"}
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Put \
    -H 'Content-Type: application/json' \
    -d '{"clientId":"1","sequence":"1","namespace":"flume","key":"stream/a","body":"aGVsbG8="}'
{"namespace":"flume","key":"stream/a","etag":"\"c9-1\"","generation":"1","size":"5"}
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Get \
    -H 'Content-Type: application/json' -d '{"namespace":"flume","key":"stream/a"}'
{"namespace":"flume","key":"stream/a","etag":"\"c9-1\"","generation":"1","size":"5","body":"aGVsbG8="}
```

Stop the node with Ctrl-C. It keeps its data in `data_dir` and restores it on the next start.
Delete `data_dir` to start over.

## Run three nodes

[`examples/three-node`](../examples/three-node) holds one file per node. All three list the same
peers and the same `raft_key`, and each has its own ports and `data_dir`. Start each node in its own
terminal:

```sh
bdb start --config examples/three-node/node-1.toml
bdb start --config examples/three-node/node-2.toml
bdb start --config examples/three-node/node-3.toml
```

The nodes elect a leader within a few seconds. Ask each node for its role:

```console
$ for port in 19090 19092 19094; do
    curl -sS http://127.0.0.1:$port/basisdb.kv.v1.KvService/Status \
      -H 'Content-Type: application/json' -d '{}'; echo
  done
{"nodeId":"1","mode":"follower"}
{"nodeId":"2","mode":"follower"}
{"nodeId":"3","mode":"leader"}
```

Send KV calls to the leader. A follower refuses them and names the leader:

```console
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/RegisterSession \
    -H 'Content-Type: application/json' -d '{}'
{"code":"failed_precondition","message":"not leader; leader is 3"}
$ curl -sS http://127.0.0.1:19094/basisdb.admin.v1.AdminService/Membership \
    -H 'Content-Type: application/json' -d '{}'
{"voters":["1","2","3"]}
```

A write commits once two of the three nodes have it, so the cluster keeps serving with one node
down. Stop the leader and the other two elect a new one within a few seconds.

## JSON in, SQL out

A BasisDB table needs no `CREATE TABLE`. Send newline-delimited JSON to any
table name, and the node infers columns from the documents themselves. Ask it
SQL over the Postgres wire protocol with `psql` or any Postgres client.

Set `sql_port` in a node's `[node]` section to serve SQL. Without it the node
serves no SQL.

```toml
[node]
id = 1
host = "127.0.0.1"
client_port = 19090
raft_port = 19091
sql_port = 5433
```

Send documents to the leader's client port. A request carries at most 1 MiB,
cut at line boundaries, and every line must be a JSON object. A request with a
bad line fails whole, naming the line, and adds nothing. One request becomes
one log entry of at most 1,523,712 bytes once its lines are escaped as JSON
strings. Escaping grows a Bluesky body by 11%, and a body dense with quotes,
backslashes or tabs up to twofold, so such a body fails and must be split
smaller. A table name matches
`^[a-z][a-z0-9_]{0,62}$`.

```bash
curl --data-binary @events.ndjson http://127.0.0.1:19090/v1/tables/events/ingest
# {"index":42,"rows":1830}
curl http://127.0.0.1:19090/v1/tables/events/count
# {"rows":1830}
psql -h 127.0.0.1 -p 5433 -c "select count(*) from events"
```

Each table has one column, `data`, the document. Read fields with the Postgres
JSON operators, such as `data -> 'commit' ->> 'collection'`. A query sees every
row acknowledged before it began, because the node confirms its leadership
with a quorum first. An unknown table fails with `42P01`.

Send SQL to the leader. In this alpha a follower serves no SQL: it refuses
every query with SQLSTATE `57P03` and a message that names the leader, as the
KV API does with `failed_precondition`.

`examples/demo.sh` runs the whole path on one host. It starts three nodes,
streams one million Bluesky events into a table named `bluesky`, runs the five
JSONBench queries, kills the leader, and runs them again on the new leader.
The answers must match.

```text
$ examples/demo.sh
Three nodes are up. Node 1 leads.
Ingested 1000000 rows in 10.061 s.

Queries on node 1, the leader:
Query times in ms: 32.737 36.504 31.022 43.967 39.209
event|count
app.bsky.feed.like|448944
app.bsky.graph.follow|360374
app.bsky.feed.post|90816
app.bsky.feed.repost|58540
app.bsky.graph.block|14040
app.bsky.actor.profile|11762
app.bsky.graph.listitem|8103
|5328
app.bsky.graph.listblock|895
app.bsky.graph.starterpack|405
app.bsky.graph.list|356
app.bsky.feed.threadgate|255
app.bsky.feed.postgate|104
app.bsky.feed.generator|74
app.bsky.labeler.service|4
(15 rows)
event|count|users
app.bsky.feed.like|444523|117617
app.bsky.graph.follow|337978|63957
app.bsky.feed.post|86812|50464
app.bsky.feed.repost|56993|26581
app.bsky.graph.block|13838|5785
app.bsky.graph.listitem|7568|1078
app.bsky.actor.profile|5337|5337
app.bsky.graph.listblock|860|449
app.bsky.graph.list|259|218
app.bsky.feed.threadgate|228|196
app.bsky.graph.starterpack|104|101
app.bsky.feed.postgate|101|82
app.bsky.feed.generator|10|9
(13 rows)
event|hour_of_day|count
app.bsky.feed.like|16|444523
app.bsky.feed.post|16|86812
app.bsky.feed.repost|16|56993
(3 rows)
user_id|first_post_ts
did:plc:yj3sjq3blzpynh27cumnp5ks|1732206349000167
did:plc:l5o3qjrmfztir54cpwlv2eme|1732206349001905
did:plc:s4bwqchfzm6gjqfeb6mexgbu|1732206349003907
(3 rows)
user_id|activity_span
did:plc:tsyymlun4eqjuw7hqrhmwagd|813006
did:plc:3ug235sfy2pz7cawmpsftb65|811602
did:plc:doxhhgtxqiv47tmcovpbcqai|811404
(3 rows)

Killed node 1. Node 3 leads after 0.119 s.

The same queries on node 3:
Query times in ms: 2488.595 38.189 30.881 45.285 40.977

Node 3 gave the same answers as node 1.
```

### Limits

Every replica holds each table's ingested lines in memory, because the lines
are part of the replicated state that snapshots carry. A table is therefore
bounded by a node's memory, and the node's state-size cap applies to it. Each
node also keeps sealed column segments under `data_dir/tables/<name>/`, one
per 65,536 rows. They are a cache derived from the lines, rebuilt when
missing. The first query after a large ingest seals the new segments, so it
takes longer than the next one.

## Report a bug

Open an issue with the
[bug report form](https://github.com/dedalus-labs/basisdb/issues/new?template=bug_report.yaml). It asks for:

- The output of `bdb --version`
- Each node's configuration file, with `raft_key` replaced
- Every command and request you ran, in order
- What you expected and what happened, with the error codes and each node's log

Report security issues privately through
[GitHub security advisories](https://github.com/dedalus-labs/basisdb/security/advisories/new).
