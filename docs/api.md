# API reference

A node serves two Connect services on its `client_port`: `basisdb.kv.v1.KvService` for keys and
`basisdb.admin.v1.AdminService` for the Raft group. The schemas are in
[`basisdb-proto/proto`](https://github.com/dedalus-labs/basisdb/blob/main/basisdb-proto/proto). Every example below ran against
[`examples/single-node.toml`](https://github.com/dedalus-labs/basisdb/blob/main/examples/single-node.toml), and each response is the node's real
output except where a section names another configuration.

## Conventions

Every call is an HTTP `POST` to `/<package>.<Service>/<Method>` with
`Content-Type: application/json`, an `Authorization: Bearer <token>` header and a JSON request
body. Requests and responses use the
[protobuf JSON mapping](https://protobuf.dev/programming-guides/json/):

- Field names are lowerCamelCase. `client_id` is `clientId`.
- `uint64` fields are JSON strings, such as `"clientId":"1"`.
- `bytes` fields are standard base64. `aGVsbG8=` is `hello`.
- Fields that hold their default value are left out of responses. A `Status` response with no keys
  has no `keyCount`, and a `Delete` of an absent key has no `deleted`.

A failed call returns a non-200 status and a Connect error body:

```json
{"code":"not_found","message":"key not found"}
```

| Code | HTTP status | Meaning |
|---|---|---|
| `invalid_argument` | 400 | The request is malformed. Retrying it unchanged fails again. |
| `unauthenticated` | 401 | The call has no bearer token. |
| `permission_denied` | 403 | The bearer token does not grant this method. |
| `failed_precondition` | 400 | The node is not the leader, or a condition in the request does not hold. |
| `not_found` | 404 | The key does not exist. |
| `aborted` | 409 | The request lost a race with another request or a leader change. |
| `resource_exhausted` | 429 | A limit was reached, such as the value size or the proposal queue. |
| `unavailable` | 503 | When a write error carries a `basisdb.kv.v1.ProposalPending` detail, the proposal reached a leader's log and may still commit; resolve it with `ProposalStatus`. Without `ProposalPending`, the server returned real unavailability (such as a range stopped after a disk error) and the write never reached a log. |
| `internal` | 500 | A bug. Report it with the node's log. |

### Tokens

The `[auth]` section of a node's config decides who may call it, and has no default:

```toml
[auth]
mode = "token"
client_token_sha256 = "2a8abfa8cb9906290437854193ca6bca41d4d4e26d1d454bd66a35158095e737"
admin_token_sha256 = "8588cdfcd6d2b0d521bcf0bf5e7017c06a3f4a10a172d9af1436205e3af205ad"
```

The node keeps only the SHA-256 of each token. `bdb token new` prints a random 32-byte token as
hex and its digest. The admin token grants every `AdminService` method, and the client token grants
everything else: `KvService`, the table routes and SQL. Neither grants the other's routes. The
examples below export the tokens whose digests are above:

```sh
export CLIENT_TOKEN=00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff
export ADMIN_TOKEN=ffeeddccbbaa99887766554433221100ffeeddccbbaa99887766554433221100
```

A call without a bearer token fails with `unauthenticated`, and a call with any other token fails
with `permission_denied`. The table routes answer the same cases with a plain 401 or 403. SQL
clients log in with the client token as a cleartext password under any user name, which `psql` reads from `PGPASSWORD`, and a wrong password fails with SQLSTATE `28P01`.
`GET /healthz` needs no token. Raft traffic on `raft_port` is signed with `raft_key` instead.

`mode = "none"` trusts every caller. A node accepts it only when `[node] host` is a loopback
address, so it serves the API and SQL to this machine alone.

### Leaders and followers

Only the leader serves KV calls, except three that any node answers from its own state: `Status`,
`Range` at a nonzero `revision`, and `Watch`. A follower refuses every other call, the table
routes included, with `failed_precondition` and one error detail of type `basisdb.kv.v1.NotLeader`:

```proto
message NotLeader {
  uint64 slot = 1;        // The leader's node id, or 0 when no leader is known.
  string client_url = 2;  // The leader's client API, or empty when unknown.
  uint64 range_id = 3;    // The range the call was for.
}
```

Send the request again to `client_url`. The detail's `value` is the message in protobuf, as every
Connect client decodes it, and `debug` is its JSON form for tools such as `jq`. The text in
`message` is for people. Each node learns every other node's client address from its
`[cluster] peers` entries, whose `client_port` is required, and from `ChangeMembership`. On the
cluster in [`examples/three-node`](https://github.com/dedalus-labs/basisdb/blob/main/examples/three-node), with node 1 leading:

```console
$ curl -sS http://127.0.0.1:19092/basisdb.kv.v1.KvService/Get \
    -H "Authorization: Bearer $CLIENT_TOKEN" \
    -H 'Content-Type: application/json' -d '{"namespace":"flume","key":"stream/a"}'
{"code":"failed_precondition","message":"not leader of range 1; the leader is node 1 at http://127.0.0.1:19090","details":[{"type":"basisdb.kv.v1.NotLeader","value":"CAESFmh0dHA6Ly8xMjcuMC4wLjE6MTkwOTAYAQ","debug":{"clientUrl":"http://127.0.0.1:19090","rangeId":"1","slot":"1"}}]}
```

With no leader known, the message is `not leader of range 1; no leader is known` and the detail
names only the range.
Find the leader with `Status`, which every node answers. Reads go through a Raft read index
(dissertation §6.4), so a read on the leader observes every write that committed before it.

### Ranges

A cluster's keyspace is cut into ranges at the `[cluster] split_keys` of its config. Each range is
its own Raft group with its own leader, log and history, and every node hosts every range. A
config with no `split_keys` has one range holding every key.

```toml
[cluster]
split_keys = ["o/m", "o/t"]
```

Here range 1 holds keys below `o/m`, range 2 keys from `o/m` up to `o/t`, and range 3 the rest.
Every node of a cluster lists the same split keys.

A call is served by the range holding its keys, so send it to that range's leader, which a
`NotLeader` refusal names. A call whose keys lie in more than one range, such as a `Txn` writing a
key in each or a `Range` across a split key, is refused whole with `invalid_argument` and one
detail of type `basisdb.kv.v1.CrossRange`:

```proto
message CrossRange {
  repeated uint64 range_ids = 1;
}
```

Each range numbers its own revisions, so a revision read from one range means nothing in another.
Choose split keys that keep together the keys one call touches, such as everything under one
`o/<org>/` prefix. Calls that name no key take a `range_id`, where 0 is range 1: `Compact` and
every `AdminService` call except `Rejoin`. Tables live in range 1. `Status` lists every range with
its span, leader and size.

#### Choosing ranges

Split keys are fixed for the life of a cluster: a cluster cannot change them once it holds data.
Choose them so that no key ever needs to move.

- **Keep each call in one range.** A `Txn`, a `Range` and a `Watch` each stay inside one range.
  Put the keys one call touches under one prefix, keep an index under a prefix of its own, and
  watch one prefix rather than a parent that spans ranges.
- **Keep revisions in their range.** A revision is a position in one range's log. Compare and
  pass it only between calls on the same range.
- **Spread time-ordered keys.** Keys that grow with time, such as UUIDv7 or timestamp IDs, all land
  in the last range. Put a hash bucket before the ID, as in `o/<org>/s/<2-hex-digit hash>/<id>/`,
  and split at bucket boundaries so writes spread across every range.
- **Register sessions in the range you write.** A session belongs to one range. Pass
  `RegisterSession` a `key` in that range. A session from another range is refused as unknown.
- **Size by range count.** Each range has its own WAL and fsync stream, its own applier and its
  own tick. About 16 ranges per 3-node group is comfortable, and 64 is the most to plan for.

One range on one node, with local NVMe and 100-row inserts per transaction, commits about 1,200
transactions per second from 16 clients and about 2,200 from 64. A 3-node range adds one network
round trip to each commit. Throughput grows with the number of ranges.

### Sessions and retries

`Put`, `Delete` and [table ingests](#ingest) carry a `clientId` from `RegisterSession` and a
`sequence` that the client increases with every request. The node keeps the result of each session's latest request. A retry of
that exact request returns the stored result without applying it again, so a write that ended in
`unavailable` is safe to retry with the same `clientId` and `sequence`. An older `sequence`
returns `aborted`, and so does the latest `sequence` with a different request.

### Pending proposals

When a leader appends a proposal to its Raft log and fails to finish applying it — for example,
because it loses leadership before the entry commits — the write returns `unavailable` with one
error detail of type `basisdb.kv.v1.ProposalPending`:

```proto
message ProposalPending {
  uint64 term = 1;      // The Raft term the proposal was appended in.
  uint64 index = 2;     // The Raft log index the proposal was appended at.
  uint64 range_id = 3;  // The range whose log holds the entry.
}
```

The entry may still commit under the next leader, or a new leader may overwrite that index with an
entry from a later term. To resolve its fate without guessing:

1. Decode `ProposalPending` (`rangeId`, `term`, `index`) from the `unavailable` error's `details`.
2. Call [`ProposalStatus`](#proposalstatus) on the range's leader with that `rangeId`, `term` and
   `index`, following any `NotLeader` refusal.
3. If `ProposalStatus` returns `STATE_PENDING`, the commit index is still below `index`; retry
   `ProposalStatus` until it returns `STATE_COMMITTED` or `STATE_SUPERSEDED`.
   - `STATE_COMMITTED` means the entry committed at `(term, index)` and applies on every replica.
     If the write used a session, retrying with the same `clientId` and `sequence` returns its
     stored apply result.
   - `STATE_SUPERSEDED` means the entry at `index` belongs to a different term (or a later term has
     already committed), so the proposal never applied and will never apply.
   - `out_of_range` with a `basisdb.kv.v1.Compacted` detail means a snapshot compacted past `index`
     before `ProposalStatus` ran and the snapshot boundary alone cannot decide the entry's fate.

A server returns `unavailable` **without** a `ProposalPending` detail only for real unavailability
where the write never reached a Raft log, such as a range stopped after a disk error or a timeout
before the Ready loop appended the command. (A dropped connection or client-side timeout produces
no server response, so the client cannot distinguish whether the leader appended the entry before
the connection failed.)

## Health

`GET /healthz` returns `ok` once the node serves requests.

```console
$ curl -sS http://127.0.0.1:19090/healthz
ok
```

`GET /readyz` returns `ready` once every range knows its leader and this node has applied every
entry it knows committed. Otherwise it returns 503 and names each range that is not ready, so a
supervisor can hold traffic until the node catches up. Neither probe needs a token.

```console
$ curl -sS http://127.0.0.1:19090/readyz
ready
```

On a node of a three-node cluster whose peers are not up yet:

```text
range 1: no leader is known
```

`GET /metrics` reports each range's progress in Prometheus text format, and needs the client
token. Every series carries a `range` label:

| Metric | Meaning |
|---|---|
| `basisdb_range_applied_index` | The last log index this node applied. |
| `basisdb_range_commit_index` | The last log index this node knows committed. |
| `basisdb_range_leader_slot` | The leader's node id, or 0 when none is known. |
| `basisdb_range_is_leader` | 1 while this node leads the range. |
| `basisdb_range_proposal_duration_seconds` | A histogram of the time from proposing a write to its result. |

## KvService

Keys live in namespaces. A namespace is 1 to 255 bytes, a key is 1 to 1024 bytes, and a value is at
most 65,536 bytes. A namespace must not contain a NUL byte. Each write gives the key a new
`generation`, the revision of the write (see [Versioned KV](#versioned-kv)), and an `etag` naming
it, which conditional writes compare against.

### RegisterSession

Allocates a `clientId` for mutating calls. It goes through Raft, so it needs the leader. Each range
keeps its own sessions, so `key` names a key of the range the session will write to. Leave it out
on a cluster with one range.

```console
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/RegisterSession \
    -H "Authorization: Bearer $CLIENT_TOKEN" \
    -H 'Content-Type: application/json' -d '{}'
{"clientId":"1"}
```

| Code | When |
|---|---|
| `failed_precondition` | The node is not the leader. |
| `resource_exhausted` | The client id space is exhausted. |
| `unavailable` | The proposal did not finish applying (with a `ProposalPending` detail if it reached the log), or the range is unavailable and never logged it. |

### Put

Creates or replaces a value. `ifMatch` applies the write only if the current ETag matches, and
`ifNoneMatch: true` applies it only if the key is absent. The two are mutually exclusive.

```console
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Put \
    -H "Authorization: Bearer $CLIENT_TOKEN" \
    -H 'Content-Type: application/json' \
    -d '{"clientId":"1","sequence":"1","namespace":"flume","key":"stream/a","body":"aGVsbG8="}'
{"namespace":"flume","key":"stream/a","etag":"\"c9-3\"","generation":"3","size":"5"}

$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Put \
    -H "Authorization: Bearer $CLIENT_TOKEN" \
    -H 'Content-Type: application/json' \
    -d '{"clientId":"1","sequence":"2","namespace":"flume","key":"stream/a","body":"d29ybGQ=","ifMatch":"\"c9-3\""}'
{"namespace":"flume","key":"stream/a","etag":"\"c9-4\"","generation":"4","size":"5"}

$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Put \
    -H "Authorization: Bearer $CLIENT_TOKEN" \
    -H 'Content-Type: application/json' \
    -d '{"clientId":"1","sequence":"3","namespace":"flume","key":"stream/a","body":"d29ybGQ=","ifMatch":"\"c9-3\""}'
{"code":"failed_precondition","message":"ETag precondition failed"}

$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Put \
    -H "Authorization: Bearer $CLIENT_TOKEN" \
    -H 'Content-Type: application/json' \
    -d '{"clientId":"1","sequence":"4","namespace":"flume","key":"stream/a","body":"d29ybGQ=","ifNoneMatch":true}'
{"code":"failed_precondition","message":"key already exists"}
```

| Code | When |
|---|---|
| `invalid_argument` | `clientId` is 0 (`client_id must be registered`) or unknown (`unknown client session`), `sequence` is 0, the namespace or key is empty or too long, the ETag is longer than 128 bytes, or both `ifMatch` and `ifNoneMatch` are set. |
| `failed_precondition` | The node is not the leader, the ETag does not match, or `ifNoneMatch` is set and the key exists. |
| `aborted` | `sequence` is older than the session's latest (`stale client sequence`), or reuses it for a different request. |
| `resource_exhausted` | The value is larger than 65,536 bytes, the store would pass `max_store_bytes` (`database is full: <used> of <limit> bytes`), or the node has too many pending proposals. |
| `unavailable` | The proposal did not finish applying (with a `ProposalPending` detail if it reached the log; resolve with `ProposalStatus` or retry with the same `clientId` and `sequence`), or the range is unavailable and never logged it. |

### Head

Returns a key's metadata without its value.

```console
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Head \
    -H "Authorization: Bearer $CLIENT_TOKEN" \
    -H 'Content-Type: application/json' -d '{"namespace":"flume","key":"stream/a"}'
{"namespace":"flume","key":"stream/a","etag":"\"c9-3\"","generation":"3","size":"5"}
```

| Code | When |
|---|---|
| `invalid_argument` | The namespace or key is empty or too long. |
| `failed_precondition` | The node is not the leader. |
| `not_found` | The key does not exist. |
| `unavailable` | The read index was not confirmed in time. |

### Get

Returns a key's metadata and value.

```console
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Get \
    -H "Authorization: Bearer $CLIENT_TOKEN" \
    -H 'Content-Type: application/json' -d '{"namespace":"flume","key":"stream/a"}'
{"namespace":"flume","key":"stream/a","etag":"\"c9-3\"","generation":"3","size":"5","body":"aGVsbG8="}

$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Get \
    -H "Authorization: Bearer $CLIENT_TOKEN" \
    -H 'Content-Type: application/json' -d '{"namespace":"flume","key":"stream/b"}'
{"code":"not_found","message":"key not found"}

$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Get \
    -H "Authorization: Bearer $CLIENT_TOKEN" \
    -H 'Content-Type: application/json' -d '{"namespace":"","key":"stream/b"}'
{"code":"invalid_argument","message":"namespace must not be empty"}
```

The errors are the same as `Head`.

### Delete

Deletes a key, with an optional `ifMatch`. Deleting an absent key succeeds and returns no
`deleted` field.

```console
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Delete \
    -H "Authorization: Bearer $CLIENT_TOKEN" \
    -H 'Content-Type: application/json' \
    -d '{"clientId":"1","sequence":"6","namespace":"flume","key":"stream/b"}'
{"namespace":"flume","key":"stream/b","etag":"\"c9-7\"","generation":"7","deleted":true}

$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Delete \
    -H "Authorization: Bearer $CLIENT_TOKEN" \
    -H 'Content-Type: application/json' \
    -d '{"clientId":"1","sequence":"7","namespace":"flume","key":"stream/b"}'
{"namespace":"flume","key":"stream/b"}
```

The errors are the same as `Put`, without the value size and `ifNoneMatch` cases.

### List

Returns key metadata in one namespace in lexical order, without values. `prefix` filters keys,
`startAfter` resumes after a key, and `limit` is 1 to 100, with 0 meaning 50. When more keys remain,
the response carries `nextStartAfter`. Each page reads at its own read index, so a cursor does not
pin a snapshot.

```console
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/List \
    -H "Authorization: Bearer $CLIENT_TOKEN" \
    -H 'Content-Type: application/json' -d '{"namespace":"flume","prefix":"stream/","limit":1}'
{"entries":[{"namespace":"flume","key":"stream/a","etag":"\"c9-4\"","generation":"4","size":"5"}],"nextStartAfter":"stream/a"}

$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/List \
    -H "Authorization: Bearer $CLIENT_TOKEN" \
    -H 'Content-Type: application/json' -d '{"namespace":"flume","prefix":"stream/","startAfter":"stream/a"}'
{"entries":[{"namespace":"flume","key":"stream/b","etag":"\"c9-7\"","generation":"7","size":"5"}]}

$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/List \
    -H "Authorization: Bearer $CLIENT_TOKEN" \
    -H 'Content-Type: application/json' -d '{"namespace":"flume","limit":101}'
{"code":"invalid_argument","message":"page limit must not exceed 100"}
```

| Code | When |
|---|---|
| `invalid_argument` | The namespace is empty or longer than 255 bytes, `prefix` or `startAfter` is longer than 1024 bytes, or `limit` is above 100. |
| `failed_precondition` | The node is not the leader. |
| `unavailable` | The read index was not confirmed in time. |

### ListNamespaces

Returns namespaces in lexical order with their key counts. `startAfter` and `limit` page as in
`List`. A key written through `Txn` with no NUL byte, or with bytes that are not UTF-8, has no v1
name and belongs to no namespace.

```console
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/ListNamespaces \
    -H "Authorization: Bearer $CLIENT_TOKEN" \
    -H 'Content-Type: application/json' -d '{}'
{"namespaces":[{"name":"flume","keyCount":"2"}]}
```

| Code | When |
|---|---|
| `invalid_argument` | `startAfter` is longer than 255 bytes, or `limit` is above 100. |
| `failed_precondition` | The node is not the leader. |
| `unavailable` | The read index was not confirmed in time. |

### Status

Returns this node's id, its Raft role (`leader`, `follower`, `candidate` or `precandidate`), its
live key count, the key and value bytes of every version its store holds (`storeBytes`), and its
`[storage] max_store_bytes` (`limitBytes`, 4 GiB by default). A leader refuses a write that would
take `storeBytes` past `limitBytes`, so every node of a cluster should share one limit. Deletes and
`Compact` are always admitted, so a full database can free space. It also reports the log index of
the last entry the node applied (`appliedIndex`), the revision below which reads are refused as
compacted (`compactionWatermark`), how many snapshots the node installed from a leader since it
started (`snapshotsInstalled`), and the milliseconds since it started (`uptimeMs`). `ranges` lists
each range this node hosts with its span (`startKey` up to `endKey`, which the last range leaves
empty), its role here, its leader's node id, and its own key count, bytes, applied index, compaction
watermark and snapshot installs. Each range numbers its own revisions. The top-level fields
other than `uptimeMs` describe range 1. Every node answers from local state, without a read index.

```console
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Status \
    -H "Authorization: Bearer $CLIENT_TOKEN" \
    -H 'Content-Type: application/json' -d '{}'
{"nodeId":"4294967297","mode":"leader","keyCount":"1","storeBytes":"19","limitBytes":"4294967296","ranges":[{"rangeId":"1","mode":"leader","leaderSlot":"1","keyCount":"1","storeBytes":"19","appliedIndex":"3"}],"appliedIndex":"3","uptimeMs":"1754"}
```

`Status` has no error cases of its own.

### ProposalStatus

Resolves the Raft fate of a proposal identified by `rangeId` (0 is range 1), `term` and `index`.
The leader confirms leadership under ReadIndex, reads its commit index linearizably, and compares
the term of the entry at `index`:

- `STATE_COMMITTED`: the commit index is at least `index` and the entry at `index` has term `term`
  (or `index` equals the snapshot's last included index and `term` matches its term).
- `STATE_SUPERSEDED`: the entry at `index` has a different term, or the leader has already
  committed a higher term past `term`, so `(term, index)` can never commit.
- `STATE_PENDING`: the commit index is still below `index` and a later term has not ruled the
  entry out yet.

If `index` was compacted away below the snapshot's last included index and term monotonicity alone
cannot decide its fate, `ProposalStatus` fails with `out_of_range` and one detail of type
`basisdb.kv.v1.Compacted`:

```proto
message Compacted {
  uint64 snapshot_index = 1;
  uint64 snapshot_term = 2;
  uint64 range_id = 3;
}
```

```console
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/ProposalStatus \
    -H "Authorization: Bearer $CLIENT_TOKEN" \
    -H 'Content-Type: application/json' -d '{"rangeId":"1","term":"1","index":"3"}'
{"state":"STATE_COMMITTED"}
```

| Code | When |
|---|---|
| `invalid_argument` | `term` or `index` is 0. |
| `not_found` | This node hosts no range with `rangeId`. |
| `failed_precondition` | The node is not the leader (`NotLeader` detail). |
| `out_of_range` | `index` was compacted before the snapshot boundary and cannot be decided (`Compacted` detail). |
| `unavailable` | The read index was not confirmed in time. |

## AdminService

Membership changes go through the leader and return once the new configuration commits. Every
response carries the `index` of the committed configuration entry.

### Membership

Returns the configuration this node follows. `joint` is true between two configurations (§4.3).

```console
$ curl -sS http://127.0.0.1:19090/basisdb.admin.v1.AdminService/Membership \
    -H "Authorization: Bearer $ADMIN_TOKEN" \
    -H 'Content-Type: application/json' -d '{}'
{"voters":["1"],"learners":["2"]}
```

`Membership` has no error cases of its own.

### ChangeMembership

Moves one server (§4.1). `change` is one of `MEMBERSHIP_CHANGE_ADD_LEARNER`,
`MEMBERSHIP_CHANGE_ADD_VOTER`, `MEMBERSHIP_CHANGE_REMOVE_VOTER` or
`MEMBERSHIP_CHANGE_REMOVE_LEARNER`. Add a new server as a learner first, with `raftAddr` and
`clientAddr` as IP addresses and ports, then promote it with `ADD_VOTER` once it has caught up.
Every node learns both addresses, so a follower can name the new server once it leads.

```console
$ curl -sS http://127.0.0.1:19090/basisdb.admin.v1.AdminService/ChangeMembership \
    -H "Authorization: Bearer $ADMIN_TOKEN" \
    -H 'Content-Type: application/json' \
    -d '{"change":"MEMBERSHIP_CHANGE_ADD_LEARNER","nodeId":"2","raftAddr":"127.0.0.1:19093","clientAddr":"127.0.0.1:19092"}'
{"index":"16"}

$ curl -sS http://127.0.0.1:19090/basisdb.admin.v1.AdminService/ChangeMembership \
    -H "Authorization: Bearer $ADMIN_TOKEN" \
    -H 'Content-Type: application/json' -d '{"change":"MEMBERSHIP_CHANGE_REMOVE_LEARNER","nodeId":"2"}'
{"index":"17"}

$ curl -sS http://127.0.0.1:19090/basisdb.admin.v1.AdminService/ChangeMembership \
    -H "Authorization: Bearer $ADMIN_TOKEN" \
    -H 'Content-Type: application/json' -d '{"change":"MEMBERSHIP_CHANGE_ADD_LEARNER","nodeId":"4"}'
{"code":"invalid_argument","message":"unknown node needs raft_addr and client_addr"}

$ curl -sS http://127.0.0.1:19090/basisdb.admin.v1.AdminService/ChangeMembership \
    -H "Authorization: Bearer $ADMIN_TOKEN" \
    -H 'Content-Type: application/json' \
    -d '{"change":"MEMBERSHIP_CHANGE_ADD_LEARNER","nodeId":"4","raftAddr":"127.0.0.1:19097"}'
{"code":"invalid_argument","message":"client_addr is not an IP address and port"}
```

| Code | When |
|---|---|
| `invalid_argument` | `change` is missing (`membership change is unspecified`), or `ADD_LEARNER` names a new node without a valid `raftAddr` and `clientAddr`. |
| `failed_precondition` | The node is not the leader, or the change does not apply to the current configuration. |
| `aborted` | Another configuration change or a leadership transfer is in progress. |
| `unavailable` | The leader has not committed an entry in its term yet, or the change did not commit in time. |

### SetMembers

Replaces the voters and learners in one request. A change of more than one voter goes through
joint consensus (§4.3). Every named node must already have a Raft address.

```console
$ curl -sS http://127.0.0.1:19090/basisdb.admin.v1.AdminService/SetMembers \
    -H "Authorization: Bearer $ADMIN_TOKEN" \
    -H 'Content-Type: application/json' -d '{"voters":["1"]}'
{"code":"failed_precondition","message":"configuration unchanged"}

$ curl -sS http://127.0.0.1:19090/basisdb.admin.v1.AdminService/SetMembers \
    -H "Authorization: Bearer $ADMIN_TOKEN" \
    -H 'Content-Type: application/json' -d '{"voters":["1","7"]}'
{"code":"invalid_argument","message":"node 7 has no Raft address; add it with ADD_LEARNER and raft_addr first"}
```

| Code | When |
|---|---|
| `invalid_argument` | A named node has no Raft address. |
| `failed_precondition` | The node is not the leader, or the configuration would not change. |
| `aborted` | Another configuration change or a leadership transfer is in progress. |
| `unavailable` | The leader has not committed an entry in its term yet, or the change did not commit in time. |

### TransferLeadership

Hands leadership to a caught-up voter (§3.10) and returns once this node has stepped down.
`leader` is the leader this node knows of afterwards, or absent if none yet.

```console
$ curl -sS http://127.0.0.1:19090/basisdb.admin.v1.AdminService/TransferLeadership \
    -H "Authorization: Bearer $ADMIN_TOKEN" \
    -H 'Content-Type: application/json' -d '{"nodeId":"1"}'
{"code":"invalid_argument","message":"cannot transfer to self"}

$ curl -sS http://127.0.0.1:19090/basisdb.admin.v1.AdminService/TransferLeadership \
    -H "Authorization: Bearer $ADMIN_TOKEN" \
    -H 'Content-Type: application/json' -d '{"nodeId":"2"}'
{"code":"failed_precondition","message":"target is not a voter"}
```

| Code | When |
|---|---|
| `invalid_argument` | The target is this node. |
| `failed_precondition` | The node is not the leader, or the target is not a voter. |
| `aborted` | Another transfer is in progress. |
| `unavailable` | The transfer did not finish in time. |

### Rejoin

Replaces a member whose disk rolled back with a new incarnation of the same slot (§4.3). A node
with `durability.disk = "rollback"` calls it on its peers when it boots without proof that its state
is current. The leader adds the new member as a learner, waits until it catches up, then swaps it in
for the slot's old member. `memberId` is `(slot << 32) | incarnation`.

A node decides one incarnation for every range it hosts. A clean shutdown vouches for all of
them at once, so a node resumes every range as itself or rejoins every range as a new member. A
rejoining node calls `Rejoin` once per range, naming it in `rangeId` (0 is range 1), and each
range's leader swaps it in.

The caller presents the admin token, so a rollback-mode node whose peers require tokens needs the
plaintext token in its own config. Only rollback-mode nodes take this key, and its digest must equal
`admin_token_sha256`:

```toml
[auth]
mode = "token"
client_token_sha256 = "2a8abfa8cb9906290437854193ca6bca41d4d4e26d1d454bd66a35158095e737"
admin_token_sha256 = "8588cdfcd6d2b0d521bcf0bf5e7017c06a3f4a10a172d9af1436205e3af205ad"
admin_token = "ffeeddccbbaa99887766554433221100ffeeddccbbaa99887766554433221100"
```

| Code | When |
|---|---|
| `invalid_argument` | `memberId` is not an incarnation of `slot`, or `raftAddr` or `clientAddr` is not an IP address and port. |
| `failed_precondition` | The node is not the leader, or the slot already has this incarnation or a newer one. |
| `aborted` | Another configuration change or a leadership transfer is in progress. |
| `unavailable` | The new member did not catch up in time. |

### Digest

Returns the SHA-256 of every live key a read at `revision` sees on this node, its value and its
create and mod revisions and version, in key order, with the log index the node has applied. Any
node answers from its own state, so two replicas that report the same `digest` at one revision hold
the same keys there. `revision` 0 reads at the latest revision the node applied.

With the one key above at revision 3:

```console
$ curl -sS http://127.0.0.1:19090/basisdb.admin.v1.AdminService/Digest \
    -H "Authorization: Bearer $ADMIN_TOKEN" \
    -H 'Content-Type: application/json' -d '{"revision":"3"}'
{"digest":"1e810ec086ccaa437c85cb4f79c65eae7c45b701af390e86f62a5b9fb6fb2ebd","applied":"3"}

$ curl -sS http://127.0.0.1:19090/basisdb.admin.v1.AdminService/Digest \
    -H "Authorization: Bearer $ADMIN_TOKEN" \
    -H 'Content-Type: application/json' -d '{"revision":"9"}'
{"code":"out_of_range","message":"revision 9 is ahead of applied 3"}
```

| Code | When |
|---|---|
| `out_of_range` | `revision` is ahead of what the node applied, or below the compaction watermark. |

## Versioned KV

`Range`, `Txn`, `Watch` and `Compact` follow etcd's v3 KV API, on the same keys as the v1 calls.
Every write has a revision: the Raft log index of the entry that applied it. A key keeps its
`createRevision` (the write that created it since its last delete), its `modRevision` (the write that
last changed it) and its `version` (writes since creation). A v1 key is the store key `namespace`,
a NUL byte, then `key`, and its v1 `generation` is its `modRevision`.

Keys and values are bytes, so they travel as base64. A range is etcd's: with `rangeEnd` empty it is
the key alone, with `rangeEnd` `AA==` (one NUL byte) it is every key from `key` on, and otherwise it
is `[key, rangeEnd)`. A key is 1 to 1,280 bytes and a value at most 65,536 bytes.

The examples below ran on [`examples/three-node`](https://github.com/dedalus-labs/basisdb/blob/main/examples/three-node), with node 1 leading on
port 19090 and node 2 following on 19092. They append to a stream the way Flume does: the head key
`s/head` (`cy9oZWFk`) names the newest record, and each record is `s/r/<sequence>`. `s/`
(`cy8=`) to `s0` (`czA=`) is the whole stream, and `s/r/` (`cy9yLw==`) to `s/r0` (`cy9yMA==`) its
records.

### Txn

Evaluates every compare against the latest state, then applies the `success` ops if all hold and
the `failure` ops otherwise, in one Raft entry. A compare names a `target` (`TARGET_VERSION`,
`TARGET_CREATE`, `TARGET_MOD` or `TARGET_VALUE`), a `result` (`RESULT_EQUAL` by default,
`RESULT_NOT_EQUAL`, `RESULT_GREATER` or `RESULT_LESS`) and the value to compare in `version`,
`createRevision`, `modRevision` or `value`. A key that does not exist compares as version, create
and mod revision 0, and fails every value compare. An op is a `requestPut`, a `requestDeleteRange`, a
`requestAtomic` or a `requestRange`, and a branch writes each key at most once. Failed compares are not an error: the
response has no `succeeded` and carries the failure ops' results.

An append compares the head's `modRevision` with the one the writer last read, which is 0 for a
stream with no head:

```console
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Txn \
    -H "Authorization: Bearer $CLIENT_TOKEN" -H 'Content-Type: application/json' \
    -d '{"compare":[{"target":"TARGET_MOD","key":"cy9oZWFk","modRevision":"0"}],"success":[{"requestPut":{"key":"cy9oZWFk","value":"MQ=="}},{"requestPut":{"key":"cy9yLzAwMDAwMDAx","value":"ZXZlbnQtMQ=="}}],"failure":[{"requestRange":{"key":"cy9oZWFk"}}]}'
{"revision":"2","succeeded":true,"responses":[{"responsePut":{}},{"responsePut":{}}]}

$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Txn \
    -H "Authorization: Bearer $CLIENT_TOKEN" -H 'Content-Type: application/json' \
    -d '{"compare":[{"target":"TARGET_MOD","key":"cy9oZWFk","modRevision":"2"}],"success":[{"requestPut":{"key":"cy9oZWFk","value":"Mg=="}},{"requestPut":{"key":"cy9yLzAwMDAwMDAy","value":"ZXZlbnQtMg=="}}],"failure":[{"requestRange":{"key":"cy9oZWFk"}}]}'
{"revision":"3","succeeded":true,"responses":[{"responsePut":{}},{"responsePut":{}}]}
```

The same append again finds the head moved to revision 3, so the failure branch reads it:

```console
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Txn \
    -H "Authorization: Bearer $CLIENT_TOKEN" -H 'Content-Type: application/json' \
    -d '{"compare":[{"target":"TARGET_MOD","key":"cy9oZWFk","modRevision":"2"}],"success":[{"requestPut":{"key":"cy9oZWFk","value":"Mg=="}},{"requestPut":{"key":"cy9yLzAwMDAwMDAy","value":"ZXZlbnQtMg=="}}],"failure":[{"requestRange":{"key":"cy9oZWFk"}}]}'
{"revision":"4","responses":[{"responseRange":{"revision":"4","kvs":[{"key":"cy9oZWFk","value":"Mg==","createRevision":"2","modRevision":"3","version":"2"}],"count":"1"}}]}
```

`prevKv: true` on a put or delete returns the key-values it replaced. A range in a transaction reads
at the transaction's revision, so its `revision` must be 0, and its `count` is the number of keys it
returned. With a `clientId` from `RegisterSession` and a `sequence`, a retried transaction returns
its first result instead of applying twice, as `Put` does.

#### Keys from earlier operations

Use `MUTATION_ADD_U64_CHECKED` to allocate sequence numbers and write their records in one
transaction. The operation takes an eight-byte little-endian unsigned increment in `param` and
returns the new total in `responseAtomic.counter`. The counter uses the same encoding. An absent
counter starts at zero. A value with the wrong type or width, or an addition that overflows, aborts
the transaction.

A `requestPut` can supply `keyRef` in place of `key`. The reference names a zero-based `op` index
of an earlier checked add in the same branch. BasisDB adds the signed `offset` to the counter
result and appends the result as eight big-endian bytes to `prefix`, so lexicographic key order
matches sequence order. The counter and the entire encoded key span for each prefix must belong
to one Raft range. Reference arithmetic outside the unsigned 64-bit range or a generated key
that conflicts with another write aborts the chosen branch before any writes.

For example, increment a stream head by 2 and write records at the new head minus 1 and the new
head. Starting from 100, this writes records 101 and 102 together with the new head of 102.
Concurrent appends reserve disjoint intervals when they use the same head and exclusively own
the record prefix. Include a session and sequence when retrying an append of unknown outcome.

#### Guarded JSON updates

`MUTATION_UPDATE_JSON` operates on an existing byte value containing a JSON object.
Its `jsonUpdate` names a counter field to advance by `delta`, an optional inclusive
`limit`, and an optional maximum field to raise to at least `floor`. The counter
can be an unsigned JSON number or a canonical decimal string. The update preserves
that representation. A missing maximum starts at zero.

Each check names a top-level field and supplies a JSON scalar to match. Set
`allowMissing` when an absent field also satisfies the check. An absent object
or failed check refuses the transaction with a `JsonGuardFailed` error detail.
The literal fields in `set` must be distinct from the computed fields. Other fields
keep their values.

The atomic result carries `counter` and, when requested, `maximum`. A later
`keyRef` can use the counter. A byte put with a referenced key can use `valuePatch`
to write an earlier JSON maximum as eight big-endian bytes at a fixed offset.
The key reference and value patch must both name earlier operations in the same
branch. Bad offsets, overflow and conflicting writes abort the transaction.

#### Atomic mutations

A `requestAtomic` combines a key's value with `param` when the transaction's entry applies, so
writers of one key never lose a compare and never retry. A counter that many clients raise at once
costs one entry per add.

| `mutation` | Value afterwards |
|---|---|
| `MUTATION_ADD` | The sum, wrapping at `param`'s width. An absent key counts as 0. |
| `MUTATION_ADD_U64_CHECKED` | The checked eight-byte sum, returned as `responseAtomic.counter`. |
| `MUTATION_MAX` | The larger, or `param` when the key is absent. |
| `MUTATION_MIN` | The smaller, or `param` when the key is absent. |
| `MUTATION_APPEND_IF_FITS` | The value followed by `param`, unless that passes 65,536 bytes, which leaves the value as it was. |

The wrapping add, max and min read the value and `param` as little-endian unsigned integers as long as
`param`, padding the value with zero bytes or truncating it to that length. Adding 1 as eight bytes,
then reading the counter in the same entry:

```console
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Txn \
    -H "Authorization: Bearer $CLIENT_TOKEN" -H 'Content-Type: application/json' \
    -d '{"success":[{"requestAtomic":{"key":"Yy9ob3Q=","mutation":"MUTATION_ADD","param":"AQAAAAAAAAA="}},{"requestRange":{"key":"Yy9ob3Q="}}]}'
{"revision":"2","succeeded":true,"responses":[{"responseAtomic":{}},{"responseRange":{"revision":"2","kvs":[{"key":"Yy9ob3Q=","value":"AQAAAAAAAAA=","createRevision":"2","modRevision":"2","version":"1"}],"count":"1"}}]}
```

An atomic mutation is not idempotent. A resent add whose first copy committed adds twice, where a
resent compare-and-put finds its compare failing and changes nothing. Send atomic mutations with a
`clientId` and `sequence` whenever the client may resend one whose outcome is unknown, so the node
applies it once.

A mutation on a key holding a document is refused with `failed_precondition`, before anything is
written.

#### Limits and errors

The leader checks a transaction before it proposes it: at most 1,024 ops across both branches, at
most 1,024 compares, and at most 262,144 bytes of keys, range ends and values across the compares
and both branches. A transaction that fits those limits but whose log entry would not fit one Raft
message, such as a thousand compares on long single keys, is refused too.

| Code | When |
|---|---|
| `invalid_argument` | A key is empty or too long, a compare or op is malformed, an atomic op names no mutation, a branch writes a key twice, a range in it has a nonzero `revision`, it passes a limit (`transaction has 1025 ops; the limit is 1024`), or its log entry is too large (`the request encodes to a 2171175-byte log entry, over the limit of 1523712 bytes`). |
| `failed_precondition` | The node is not the leader, or an atomic op's key holds a document. |
| `aborted` | `sequence` is stale or reused for a different request. |
| `resource_exhausted` | A value is larger than 65,536 bytes, or its puts would take the store past `max_store_bytes` (`database is full: <used> of <limit> bytes`). |
| `unavailable` | The proposal did not finish applying (with a `ProposalPending` detail if it reached the log; resolve with `ProposalStatus` or retry with the same `clientId` and `sequence`), or the range is unavailable and never logged it. |

### Range

Reads a range at one revision. `revision` 0 waits for the leader's read index and reads there, so
the read is linearizable and the response names the revision it read. Any other `revision` reads the
newest version of each key at or before it on whichever node serves it, provided that node has
applied it. `limit` caps the keys returned, with 0 meaning no limit, and `more` says keys were left
out. `count` is every key in the range at the revision. `keysOnly` leaves out values, and
`countOnly` returns only `count`.

```console
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Range \
    -H "Authorization: Bearer $CLIENT_TOKEN" -H 'Content-Type: application/json' \
    -d '{"key":"cy8=","rangeEnd":"czA="}'
{"revision":"4","kvs":[{"key":"cy9oZWFk","value":"Mg==","createRevision":"2","modRevision":"3","version":"2"},{"key":"cy9yLzAwMDAwMDAx","value":"ZXZlbnQtMQ==","createRevision":"2","modRevision":"2","version":"1"},{"key":"cy9yLzAwMDAwMDAy","value":"ZXZlbnQtMg==","createRevision":"3","modRevision":"3","version":"1"}],"count":"3"}

$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Range \
    -H "Authorization: Bearer $CLIENT_TOKEN" -H 'Content-Type: application/json' \
    -d '{"key":"cy8=","rangeEnd":"czA=","revision":"2"}'
{"revision":"2","kvs":[{"key":"cy9oZWFk","value":"MQ==","createRevision":"2","modRevision":"2","version":"1"},{"key":"cy9yLzAwMDAwMDAx","value":"ZXZlbnQtMQ==","createRevision":"2","modRevision":"2","version":"1"}],"count":"2"}

$ curl -sS http://127.0.0.1:19092/basisdb.kv.v1.KvService/Range \
    -H "Authorization: Bearer $CLIENT_TOKEN" -H 'Content-Type: application/json' \
    -d '{"key":"cy8=","rangeEnd":"czA="}'
{"code":"failed_precondition","message":"not leader; the leader is node 1 at http://127.0.0.1:19090","details":[{"type":"basisdb.kv.v1.NotLeader","value":"CAESFmh0dHA6Ly8xMjcuMC4wLjE6MTkwOTA","debug":{"clientUrl":"http://127.0.0.1:19090","slot":"1"}}]}

$ curl -sS http://127.0.0.1:19092/basisdb.kv.v1.KvService/Range \
    -H "Authorization: Bearer $CLIENT_TOKEN" -H 'Content-Type: application/json' \
    -d '{"key":"cy8=","rangeEnd":"czA=","revision":"2","keysOnly":true}'
{"revision":"2","kvs":[{"key":"cy9oZWFk","createRevision":"2","modRevision":"2","version":"1"},{"key":"cy9yLzAwMDAwMDAx","createRevision":"2","modRevision":"2","version":"1"}],"count":"2"}
```

| Code | When |
|---|---|
| `invalid_argument` | The key is empty or too long. |
| `failed_precondition` | `revision` is 0 and the node is not the leader. |
| `out_of_range` | `revision` is ahead of what the node applied (`revision 9 is ahead of applied 5`), or below the compaction watermark (`revision 2 is compacted; the compaction watermark is 3`). |
| `unavailable` | The read index was not confirmed in time. |

### Document field comparisons

A transaction's `Compare` may select a field with `path`, a sequence of
map-key steps (`{"key":"balance"}`) and zero-based list-index steps
(`{"index":"0"}`). Only `TARGET_VALUE` accepts a path. An empty path
compares the whole value.

Use `typedValue` on a compare or transaction put for a document value.
Its kind is one of `nullValue` (presence selects null), `boolValue`,
`intValue` (signed 64-bit), `floatValue`, `stringValue`, `bytesValue`,
`listValue` (with `values`) or `mapValue` (with `fields`).
For example, `{"mapValue":{"fields":{"balance":{"intValue":"25"}}}}`
stores an account document. Reads, previous-value responses and watch events
return document values in `typedValue`. Existing byte values use `value`.

A balance guard uses `target: "TARGET_VALUE"`, `path: [{"key":"balance"}]`,
`result: "RESULT_GREATER"` and `typedValue: {"intValue":"9"}` to require
an integer balance of at least ten. Operands follow the value type order
null, boolean, integer, float, string, bytes, list, map, then order within
that type. Integers and floats remain distinct types.

A missing field, wrong container type or out-of-bounds index fails every
field comparison, including inequality. An explicit null can equal a null
operand. Metadata comparisons retain their existing missing-key rules.
Paths accept at most 64 segments. Typed values accept at most 64 nested
containers and 64 KiB including structural accounting. All paths and
operands count toward the transaction's existing 256 KiB limit.

A compare must choose either its existing byte operand or `typedValue`.
A put with `typedValue` must leave `value` empty. A failed guard selects
the transaction's failure branch before any success-branch write occurs.

### Watch

Streams every put and delete in a range from `startRevision` on, one message per revision, in
revision order. It first replays the history the node holds, then follows new writes. A
`startRevision` of 0 means the writes after the node's current revision. Any node serves a watch.
A delete event has `"type":"EVENT_TYPE_DELETE"` and carries the key and its `modRevision` only.

`Watch` is a server-streaming call, so the Connect protocol frames its request and response
messages: one flags byte, a four-byte big-endian length, then the JSON. The two `perl` one-liners
below frame the request and unframe the stream, and `--max-time` ends the watch. This one starts at
revision 2 on the follower while a third append commits at revision 5:

```console
$ perl -e 'print pack("CN/a*", 0, $ARGV[0])' '{"key":"cy9yLw==","rangeEnd":"cy9yMA==","startRevision":"2"}' \
    | curl -sN --max-time 3 http://127.0.0.1:19092/basisdb.kv.v1.KvService/Watch \
        -H "Authorization: Bearer $CLIENT_TOKEN" -H 'Content-Type: application/connect+json' --data-binary @- \
    | perl -0777 -ne 'while (length) { my ($f, $n) = unpack "CN"; print substr($_, 5, $n), "\n"; substr($_, 0, 5 + $n) = "" }'
{"revision":"2","events":[{"kv":{"key":"cy9yLzAwMDAwMDAx","value":"ZXZlbnQtMQ==","createRevision":"2","modRevision":"2","version":"1"}}]}
{"revision":"3","events":[{"kv":{"key":"cy9yLzAwMDAwMDAy","value":"ZXZlbnQtMg==","createRevision":"3","modRevision":"3","version":"1"}}]}
{"revision":"5","events":[{"kv":{"key":"cy9yLzAwMDAwMDAz","value":"ZXZlbnQtMw==","createRevision":"5","modRevision":"5","version":"1"}}]}
```

A watcher that falls behind, because it reads slowly or the node writes other ranges faster than it
reads, or because the node replaces its state from a snapshot, catches up from the stored history
and then follows new writes again. A watcher falls behind once it trails the node's feed by
`[testing] watch_buffer` entries, 4,096 by default; tests set it as low as 4 so catch-up runs often.
It never skips or repeats a write. A watch ends only when
compaction passes the next revision it needs, when the connection drops, or when the node shuts
down. To resume, watch again from the revision after the last one received.

| Code | When |
|---|---|
| `invalid_argument` | The key is empty or too long. |
| `out_of_range` | `startRevision`, or the next revision a watcher that fell behind needs, is at or below the compaction watermark (`revision 42 is compacted; the compaction watermark is 50`). |

### Compact

Discards history below `revision` in one range on every node, through that range's log. `rangeId`
names the range, and 0 or leaving it out means range 1. Reads and watches below it then
fail with `out_of_range`. The newest version of each key at or below `revision` stays, so a range at
the watermark itself still reads every key. The response is the watermark afterwards. The leader
also compacts on its own: each time the store passes another tenth of `[storage] retain_versions`
(100,000 by default) revisions, it discards the history older than `retain_versions`. `Compact` is
admitted even when the store is full, since it frees the space that history holds.

```console
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Compact \
    -H "Authorization: Bearer $CLIENT_TOKEN" -H 'Content-Type: application/json' \
    -d '{"revision":"3"}'
{"revision":"3"}

$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Range \
    -H "Authorization: Bearer $CLIENT_TOKEN" -H 'Content-Type: application/json' \
    -d '{"key":"cy8=","rangeEnd":"czA=","revision":"2"}'
{"code":"out_of_range","message":"revision 2 is compacted; the compaction watermark is 3"}

$ perl -e 'print pack("CN/a*", 0, $ARGV[0])' '{"key":"cy9yLw==","rangeEnd":"cy9yMA==","startRevision":"2"}' \
    | curl -sN --max-time 2 http://127.0.0.1:19090/basisdb.kv.v1.KvService/Watch \
        -H "Authorization: Bearer $CLIENT_TOKEN" -H 'Content-Type: application/connect+json' --data-binary @- \
    | perl -0777 -ne 'while (length) { my ($f, $n) = unpack "CN"; print substr($_, 5, $n), "\n"; substr($_, 0, 5 + $n) = "" }'
{"error":{"code":"out_of_range","message":"revision 2 is compacted; the compaction watermark is 3"}}
```

| Code | When |
|---|---|
| `failed_precondition` | The node is not the leader. |
| `out_of_range` | `revision` is ahead of what the node applied, or below the current watermark. |
| `unavailable` | The proposal did not finish applying (with a `ProposalPending` detail if it reached the log), or the range is unavailable and never logged it. |

## Tables

The table routes are plain HTTP on the same `client_port`, with the client token. A table holds
JSON documents with no schema. [JSON in, SQL out](quickstart.md#json-in-sql-out) shows how to query
one.

### Ingest

`POST /v1/tables/<name>/ingest?client_id=<id>&sequence=<n>` appends the body's lines to the table,
one JSON object per line, as one log entry. `client_id` and `sequence` name a session and its next
request, as in `Put`, and both are required. A retry with the same `sequence` and body returns the
first reply and adds no rows. The table name matches `^[a-z][a-z0-9_]{0,62}$`. The examples
continue from the `RegisterSession` example, whose session is `1`.

```console
$ printf '{"kind":"commit"}\n{"kind":"identity"}\n' > events.ndjson

$ curl -sS 'http://127.0.0.1:19090/v1/tables/events/ingest?client_id=1&sequence=1' \
    -H "Authorization: Bearer $CLIENT_TOKEN" --data-binary @events.ndjson
{"index":3,"rows":2}

$ curl -sS 'http://127.0.0.1:19090/v1/tables/events/ingest?client_id=1&sequence=1' \
    -H "Authorization: Bearer $CLIENT_TOKEN" --data-binary @events.ndjson
{"index":3,"rows":2}

$ curl -sS 'http://127.0.0.1:19090/v1/tables/events/ingest?client_id=1&sequence=1' \
    -H "Authorization: Bearer $CLIENT_TOKEN" --data-binary '{"kind":"account"}'
{"code":"aborted","message":"sequence reused for different request"}

$ curl -sS http://127.0.0.1:19090/v1/tables/events/ingest \
    -H "Authorization: Bearer $CLIENT_TOKEN" --data-binary @events.ndjson
{"code":"invalid_argument","message":"An ingest names its session as ?client_id=<id>&sequence=<n>: Failed to deserialize query string: missing field `client_id`"}
```

| Code | When |
|---|---|
| `invalid_argument` | `client_id` or `sequence` is missing or 0, the session is unknown (`unknown client session`), the table name does not match, a line is not a JSON object, or the body is over 1 MiB or encodes to a log entry over the limit. |
| `failed_precondition` | The node is not the leader. |
| `aborted` | `sequence` is older than the session's latest (`stale client sequence`), or reuses it for a different body. |
| `resource_exhausted` | Four ingests are already in flight on this node. |
| `unavailable` | The proposal did not finish applying (with a `ProposalPending` detail if it reached the log; resolve with `ProposalStatus` or retry with the same `client_id` and `sequence`), or the range is unavailable and never logged it. |

### Count

`GET /v1/tables/<name>/count` returns the table's rows, read through a read index on the leader.

```console
$ curl -sS http://127.0.0.1:19090/v1/tables/events/count -H "Authorization: Bearer $CLIENT_TOKEN"
{"rows":2}

$ curl -sS http://127.0.0.1:19090/v1/tables/missing/count -H "Authorization: Bearer $CLIENT_TOKEN"
{"code":"not_found","message":"Table missing does not exist."}
```

| Code | When |
|---|---|
| `invalid_argument` | The table name does not match. |
| `failed_precondition` | The node is not the leader. |
| `not_found` | The table does not exist. |
| `unavailable` | The read index was not confirmed in time. |
