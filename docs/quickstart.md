# Quickstart

This guide installs `bdb`, runs one node, runs three nodes on one machine, and shows how to report a
bug. [`api.md`](api.md) documents every call.

## Install

Releases ship `bdb` for Linux on x86_64 and arm64 and for macOS on Apple silicon. The installer
detects the platform, checks the archive's SHA-256, and puts `bdb` in `~/.cargo/bin`:

<!-- x-release-please-start-version -->
```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/dedalus-labs/basisdb/releases/download/v0.1.0-alpha.4/basisdb-installer.sh | sh
```
<!-- x-release-please-end -->

Releases are prereleases, and GitHub's `releases/latest` link skips prereleases, so the URL names
the version. The [releases page](https://github.com/dedalus-labs/basisdb/releases) lists every
version.

To install by hand, download the archive for the platform, check it, and unpack it:

<!-- x-release-please-start-version -->
```sh
target=x86_64-unknown-linux-gnu  # or aarch64-unknown-linux-gnu, aarch64-apple-darwin
base=https://github.com/dedalus-labs/basisdb/releases/download/v0.1.0-alpha.4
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
bdb 0.1.0-alpha.4
```
<!-- x-release-please-end -->

## Run one node

A node reads a TOML file. [`examples/single-node.toml`](https://github.com/dedalus-labs/basisdb/blob/main/examples/single-node.toml) runs one voter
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
  { id = 1, host = "127.0.0.1", client_port = 19090, raft_port = 19091 },
]

[auth]
mode = "token"
client_token_sha256 = "2a8abfa8cb9906290437854193ca6bca41d4d4e26d1d454bd66a35158095e737"
admin_token_sha256 = "8588cdfcd6d2b0d521bcf0bf5e7017c06a3f4a10a172d9af1436205e3af205ad"
```

Nodes sign Raft messages with `raft_key`. Replace the example key with a fresh one from
`openssl rand -hex 32` for anything but a local trial. `client_port` serves the API and
`raft_port` serves other nodes. `host` is the address other nodes and clients reach this node
at. The node binds it too, unless `listen` names another address to bind, such as `0.0.0.0` on a
machine that serves every interface but is reached at one.

Callers send a bearer token. The client token grants the KV, table and SQL calls, and the admin
token grants `AdminService`. The node stores only their SHA-256 digests. The example digests
belong to these tokens, for a local trial only:

```sh
export CLIENT_TOKEN=00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff
export ADMIN_TOKEN=ffeeddccbbaa99887766554433221100ffeeddccbbaa99887766554433221100
```

Make your own pair with `bdb token new`, once per token, and put each `sha256` line in the config:

```console
$ bdb token new
token: 62c163226ee6644a81aee99eb73321ec179b447bfd5cd21ca0e7cc709125ab59
sha256: 12f73c732fc1005034b58737baf0a416ecba76644876ddecd55b70874a566c85
```

`mode = "none"` trusts every caller, and a node accepts it only when its addresses are loopback,
as in [`basisdb.example.toml`](https://github.com/dedalus-labs/basisdb/blob/main/basisdb.example.toml). Check the file, then start the node:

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
    -H "Authorization: Bearer $CLIENT_TOKEN" -H 'Content-Type: application/json' -d '{}'
{"clientId":"1"}
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Put \
    -H "Authorization: Bearer $CLIENT_TOKEN" -H 'Content-Type: application/json' \
    -d '{"clientId":"1","sequence":"1","namespace":"flume","key":"stream/a","body":"aGVsbG8="}'
{"namespace":"flume","key":"stream/a","etag":"\"c9-1\"","generation":"1","size":"5"}
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Get \
    -H "Authorization: Bearer $CLIENT_TOKEN" -H 'Content-Type: application/json' \
    -d '{"namespace":"flume","key":"stream/a"}'
{"namespace":"flume","key":"stream/a","etag":"\"c9-1\"","generation":"1","size":"5","body":"aGVsbG8="}
```

Stop the node with Ctrl-C. It keeps its data in `data_dir` and restores it on the next start.
Delete `data_dir` to start over.

## Run three nodes

[`examples/three-node`](https://github.com/dedalus-labs/basisdb/blob/main/examples/three-node) holds one file per node. All three list the same
peers with their client and Raft ports, the same `raft_key` and the same token digests, and each has
its own ports and `data_dir`. A `nodeId` in the API is a member id, `(id << 32) | incarnation`.
Start each node in its own terminal:

```sh
bdb start --config examples/three-node/node-1.toml
bdb start --config examples/three-node/node-2.toml
bdb start --config examples/three-node/node-3.toml
```

The nodes elect a leader within a few seconds. Ask each node for its role:

```console
$ for port in 19090 19092 19094; do
    curl -sS http://127.0.0.1:$port/basisdb.kv.v1.KvService/Status \
      -H "Authorization: Bearer $CLIENT_TOKEN" -H 'Content-Type: application/json' -d '{}'; echo
  done
{"nodeId":"4294967297","mode":"leader","limitBytes":"4294967296","ranges":[{"rangeId":"1","mode":"leader","leaderSlot":"1"}]}
{"nodeId":"8589934593","mode":"follower","limitBytes":"4294967296","ranges":[{"rangeId":"1","mode":"follower","leaderSlot":"1"}]}
{"nodeId":"12884901889","mode":"follower","limitBytes":"4294967296","ranges":[{"rangeId":"1","mode":"follower","leaderSlot":"1"}]}
```

Send KV calls to the leader. A follower refuses them and names the leader's client API, in the
message and in a `NotLeader` error detail that clients follow:

```console
$ curl -sS http://127.0.0.1:19094/basisdb.kv.v1.KvService/RegisterSession \
    -H "Authorization: Bearer $CLIENT_TOKEN" -H 'Content-Type: application/json' -d '{}'
{"code":"failed_precondition","message":"not leader of range 1; the leader is node 1 at http://127.0.0.1:19090","details":[{"type":"basisdb.kv.v1.NotLeader","value":"CAESFmh0dHA6Ly8xMjcuMC4wLjE6MTkwOTAYAQ","debug":{"clientUrl":"http://127.0.0.1:19090","rangeId":"1","slot":"1"}}]}
$ curl -sS http://127.0.0.1:19094/basisdb.admin.v1.AdminService/Membership \
    -H "Authorization: Bearer $ADMIN_TOKEN" -H 'Content-Type: application/json' -d '{}'
{"voters":["4294967297","8589934593","12884901889"]}
```

A write commits once two of the three nodes have it, so the cluster keeps serving with one node
down. Stop the leader and the other two elect a new one within a few seconds.

### Configs for a new cluster

`bdb init` writes a config for each node of a new cluster, with a fresh Raft key and fresh client
and admin tokens. Name each node's address with `--host`, once per node:

```sh
bdb init --cluster logs --host 10.0.0.1 --host 10.0.0.2 --host 10.0.0.3 --out ./logs
```

```text
./logs/node-1.toml
./logs/node-2.toml
./logs/node-3.toml
./logs/tokens.toml
```

Copy `node-<id>.toml` to the machine at that node's address and start it there. `tokens.toml`
holds the client and admin tokens, and the configs keep only their digests. The directory is
readable by its owner alone, and `bdb init` refuses a directory that already exists, so it never
overwrites a cluster's tokens. One `--host` makes a single-node cluster. `--listen 0.0.0.0` binds
every node on all its addresses while peers reach it at its `--host`, and
`--incarnation-store s3://<bucket>/<prefix>` sets up nodes whose disks may roll back, such as
Dedalus Machines.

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

Send documents to the leader's client port, as the next `sequence` of a
session from `RegisterSession` (see [Sessions and retries](api.md#sessions-and-retries)).
A request carries at most 1 MiB,
cut at line boundaries, and every line must be a JSON object. A request with a
bad line fails whole, naming the line, and adds nothing. One request becomes
one log entry of at most 1,523,712 bytes once its lines are escaped as JSON
strings. Escaping grows a Bluesky body by 11%, and a body dense with quotes,
backslashes or tabs up to twofold, so such a body fails and must be split
smaller. A table name matches
`^[a-z][a-z0-9_]{0,62}$`.

```console
$ curl -sS -H "Authorization: Bearer $CLIENT_TOKEN" -H 'Content-Type: application/json' -d '{}' \
    http://127.0.0.1:19090/basisdb.kv.v1.KvService/RegisterSession
{"clientId":"1"}
$ curl -sS -H "Authorization: Bearer $CLIENT_TOKEN" --data-binary @events.ndjson \
    'http://127.0.0.1:19090/v1/tables/events/ingest?client_id=1&sequence=1'
{"index":42,"rows":1830}
$ curl -sS -H "Authorization: Bearer $CLIENT_TOKEN" http://127.0.0.1:19090/v1/tables/events/count
{"rows":1830}
```

`psql` logs in with the client token as its password, which it reads from `PGPASSWORD`:

```sh
export PGPASSWORD=$CLIENT_TOKEN
```

```sh
psql -h 127.0.0.1 -p 5433 -c "select count(*) from events"
```

Each table has one column, `data`, the document. Read fields with the Postgres
JSON operators, such as `data -> 'commit' ->> 'collection'`. A query sees every
row acknowledged before it began, because the node confirms its leadership
with a quorum first. An unknown table fails with `42P01`.

A query without aggregation returns rows. `SELECT *` and `SELECT data` return
each document as JSON text, and `data -> 'commit'` the JSON text of the value
at that path. The text is rebuilt from the columns, so its object keys are
sorted, and JSON nulls and empty objects are left out. `WHERE`, `ORDER BY` and
`LIMIT` apply. Without `ORDER BY`, rows come in the order they were ingested.
A query that would return more than 100,000 rows fails with SQLSTATE `54000`
and asks for a `LIMIT`.

```bash
psql -h 127.0.0.1 -p 5433 -c "select data ->> 'did' as did from events order by did limit 10"
psql -h 127.0.0.1 -p 5433 -c "select * from events limit 3"
```

Send SQL to the leader. In this alpha a follower serves no SQL: it refuses
every query with SQLSTATE `57P03` and a message that names the leader, as the
KV API does with `failed_precondition`.

`examples/demo.sh` runs the whole path on one host. It starts three nodes and
streams one million Bluesky events into a table named `bluesky`. It runs the
five JSONBench queries and two that return rows, and shows that a `SELECT`
over every row is refused. It then streams a second million events into
`bluesky2`, numbering each line with a `_demo_seq` field, and kills the leader
after 150 of the 478 requests. The client follows the leader a refusing node
names, or tries the next node. Each resend carries the request's sequence, so
a request that committed before its reply was lost returns its first result
instead of appending again. On the new leader the script checks that `bluesky2` holds
every numbered line exactly once and that `bluesky` still holds its million
rows. Then it runs the seven queries again, and their answers must match.

```text
$ examples/demo.sh
Three nodes are up. Node 1 leads.
Ingested 1000000 rows in 11.029 s.

Queries on node 1, the leader:
Query times in ms: 31.365 39.819 33.565 41.574 44.114 41.669 30.190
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
did|time_us|collection
did:plc:iv7zoldxsiqk2vp5lj3w27eq|1732207162789926|app.bsky.graph.follow
did:plc:z2sp374edfmpfr6g3xy47s6o|1732207162789515|app.bsky.feed.like
did:plc:tzwdsm4glfm55qfashzsl4ul|1732207162789142|app.bsky.feed.like
did:plc:ps6ytbha3ljh7eeyyaest42j|1732207162788702|app.bsky.feed.post
did:plc:2ylhfjmgcnu4jswyggb22dsm|1732207162788452|app.bsky.graph.follow
(5 rows)
data
{"commit":{"cid":"bafyreidblutgvj75o4q4akzyyejedjj6l3it6hgqwee6jpwv2wqph5fsgm","collection":"app.bsky.feed.post","operation":"create","record":{"$type":"app.bsky.feed.post","createdAt":"2024-11-21T16:09:27.095Z","langs":["en"],"reply":{"parent":{"cid":"bafyreibfglofvqou2yiqvwzk4rcgkhhxrbunyemshdjledgwymimqkg24e","uri":"at://did:plc:6tr6tuzlx2db3rduzr2d6r24/app.bsky.feed.post/3lbhqo2rtys2z"},"root":{"cid":"bafyreibfglofvqou2yiqvwzk4rcgkhhxrbunyemshdjledgwymimqkg24e","uri":"at://did:plc:6tr6tuzlx2db3rduzr2d6r24/app.bsky.feed.post/3lbhqo2rtys2z"}},"text":"aaaaah.  LIght shines in a corner of WTF...."},"rev":"3lbhtytnn2k2f","rkey":"3lbhtyteurk2y"},"did":"did:plc:yj3sjq3blzpynh27cumnp5ks","kind":"commit","time_us":1732206349000167}
{"commit":{"cid":"bafyreia5l5vrkh5oj4cjyhcqby2dprhyvcyofo2q5562tijlae2pzih23m","collection":"app.bsky.feed.like","operation":"create","record":{"$type":"app.bsky.feed.like","createdAt":"2024-11-21T16:25:46.221Z","subject":{"cid":"bafyreidjvrcmckkm765mct5fph36x7kupkfo35rjklbf2k76xkzwyiauge","uri":"at://did:plc:azrv4rcbws6kmcga4fsbphg2/app.bsky.feed.post/3lbgjdpbiec2l"}},"rev":"3lbhuvzds6d2a","rkey":"3lbhuvzdked2a"},"did":"did:plc:3i4xf2v4wcnyktgv6satke64","kind":"commit","time_us":1732206349000644}
{"commit":{"cid":"bafyreiew2p6cgirfaj45qoenm4fgumib7xoloclrap3jgkz5es7g7kby3i","collection":"app.bsky.graph.follow","operation":"create","record":{"$type":"app.bsky.graph.follow","createdAt":"2024-11-21T16:27:40.923Z","subject":"did:plc:r7cdh4sgzqbfdc6wcdxxti7c"},"rev":"3lbhuvze3gi2u","rkey":"3lbhuvzdtmi2u"},"did":"did:plc:gccfnqqizz4urhchsaie6jft","kind":"commit","time_us":1732206349001108}
(3 rows)

A SELECT without LIMIT over all one million rows:
ERROR:  The query would return 1000000 rows, more than the 100000 a query without aggregation may return. Add LIMIT 100000 or less.

Ingesting 1000000 more rows into bluesky2 in 478 requests.
Killed node 1 after 150 requests. Node 2 leads after 0.186 s.
The load stalled at most 0.273 s. The leader acknowledged 1000000 rows.
Requests sent on to the leader a node named: 0.
Requests resent with their sequence after a failure: 1.
On node 2, bluesky2 holds 1000000 rows, 1000000 distinct sequence numbers from 1 to 1000000, checked in 5.180 s.
Both tables hold 2000000 rows: 1000000 + 1000000 acknowledged, each once.

The same queries on node 2:
Query times in ms: 52.190 42.658 37.148 47.221 40.286 44.069 30.996

Node 2 gave the same answers as node 1.
```

### Limits

Every replica holds each table's ingested lines in memory, because the lines
are part of the replicated state that snapshots carry. A table is therefore
bounded by a node's memory, and the node's state-size cap applies to it. Each
node also keeps sealed column segments under `data_dir/tables/<name>/`, one
per 65,536 rows. They are a cache derived from the lines, rebuilt when
missing. The first query after a large ingest seals the new segments, so it
takes longer than the next one.

## Recover from a lost quorum

A cluster that loses a majority of its voters stops serving, because no quorum can commit or
confirm a read. If those voters cannot come back, restart the cluster from one survivor. Stop it,
then run:

```console
$ bdb recover --force-new-cluster --config examples/three-node/node-1.toml
WARNING: forced a new one-voter cluster of member 4294967298 (slot 1, incarnation 2) from ./data/node-1 (last index 812, term 3).
WARNING: Acknowledged writes after index 812 may be lost.
Start this node, then start the others so they rejoin as new members.
```

The command reads the node's Raft state in `data_dir/raft` and in every `data_dir/stale-*` that a
rollback-mode boot set aside, and keeps the most advanced one by last log term and index. It keeps
the whole log and appends one configuration entry that names only this node, at a new incarnation.
In rollback mode the incarnation comes from the counter object, which then vouches for the new
state, so the next `bdb start` resumes as that member. The other state directories are moved aside
and never deleted.

Start the node and it elects itself and serves every entry its log held. Writes that other voters
acknowledged after its last entry are lost. In rollback mode, start the other nodes and they rejoin
through `Rejoin` as new incarnations. On stable disks, clear each other node's `data_dir`, start it
with `[cluster] join = true` and add it with `ChangeMembership`.

## Report a bug

Open an issue with the
[bug report form](https://github.com/dedalus-labs/basisdb/issues/new?template=bug_report.yaml). It asks for:

- The output of `bdb --version`
- Each node's configuration file, with `raft_key` replaced
- Every command and request you ran, in order
- What you expected and what happened, with the error codes and each node's log

Report security issues privately through
[GitHub security advisories](https://github.com/dedalus-labs/basisdb/security/advisories/new).

## Mutual TLS

Configure the same peer and client CA trust bundles on every node and give each
node its own certificate and private key:

```toml
[tls]
certificate = "certs/node.crt"
private_key = "certs/node.key"
peer_ca = "certs/peer-ca.crt"
client_ca = "certs/client-ca.crt"
```

Paths resolve relative to the configuration file. Node certificates require
`serverAuth` and `clientAuth` usages and IP subject alternative names matching
the advertised addresses. Peers verify the resolved IP address. API clients
need a certificate issued by the client CA and must trust the peer CA that
issues node certificates. Keep private key files readable only by their owner.

Both HTTP ports require verified certificates when TLS is configured. The peer
port trusts the peer CA. The client port trusts the client CA and the peer CA,
so nodes can perform administrative rejoin calls. Existing peer HMAC signatures
and client/admin bearer-token permissions still apply. Leader hints use HTTPS.
Invalid or incomplete TLS configuration fails startup without using plaintext.
Without `[tls]`, the HTTP listeners retain their plaintext behavior.

Certificates and trust bundles load at startup; restart nodes to replace them.
This setting covers the HTTP client and peer ports. The optional Postgres wire
listener has separate transport requirements and is not covered by this setting.

The Go client accepts a configured `http.Client` through `NewWithHTTPClient`.
Set its transport's `tls.Config.RootCAs` and `tls.Config.Certificates` to verify
node certificates and present the client identity. The constructor preserves
HTTP client settings and adds bearer authentication to RPCs and watches.

## Encryption at rest

Before starting a new cluster, generate one raw 32-byte key and make it
available to every node through a mounted secret or a restricted key file:

```sh
openssl rand -out cluster.key 32
chmod 600 cluster.key
```

```toml
[encryption]
key_file = "cluster.key"
```

The key path resolves relative to the configuration file. Keep the key outside
both `storage.data_dir` and `storage.run_store_dir`, on storage separate from
the database volumes. Keep the key available when restoring encrypted backups.

This setting encrypts WAL segments, snapshots, sorted runs, manifests,
columnar segments, catalogs, snapshot collection roots, and rollback-mode
incarnation objects. Each file receives a fresh data key wrapped by the cluster
key. Immutable files use independently authenticated 4 KiB AES-256-GCM frames
and an authenticated length trailer. WAL records authenticate their payload,
header, segment number, and byte offset. Reads verify tags before returning
plaintext. Filenames, file sizes, and WAL record headers remain visible.

Enable encryption before writing any data. Existing plaintext directories
require migration to new encrypted directories. Encrypted directories reject
missing or incorrect keys before boot. Keys load at startup; live key rotation,
plaintext migration, and external KMS providers are not implemented. The earlier
CTR file representation cannot be opened by this format and requires rebuilding
or explicitly migrating the data.

Authentication rejects altered frames and records. It does not establish file
freshness or bind a complete valid file to its expected place in a manifest.
Whole-file substitution, rollback, and malicious truncation remain outside the
protection offered by this change. WAL recovery retains its sector-based torn
write rules, so an attacker who can write zeros can imitate an unwritten tail.
Do not rely on this recovery policy to distinguish every malicious modification
from a crash. Attackers must not control startup configuration, read process
memory, or obtain encryption keys. The key source, swap, core dumps, and
diagnostic logs need separate protection.
