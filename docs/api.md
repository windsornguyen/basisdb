# API reference

A node serves two Connect services on its `client_port`: `basisdb.kv.v1.KvService` for keys and
`basisdb.admin.v1.AdminService` for the Raft group. The schemas are in
[`basisdb-proto/proto`](../basisdb-proto/proto). Every example below ran against
[`examples/single-node.toml`](../examples/single-node.toml), and each response is the node's real
output except where a section names another configuration.

## Conventions

Every call is an HTTP `POST` to `/<package>.<Service>/<Method>` with
`Content-Type: application/json` and a JSON request body. Requests and responses use the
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
| `failed_precondition` | 400 | The node is not the leader, or a condition in the request does not hold. |
| `not_found` | 404 | The key does not exist. |
| `aborted` | 409 | The request lost a race with another request or a leader change. |
| `resource_exhausted` | 429 | A limit was reached, such as the value size or the proposal queue. |
| `unavailable` | 503 | The node could not commit or confirm in time. The outcome of a write is unknown. |
| `internal` | 500 | A bug. Report it with the node's log. |

### Leaders and followers

Only the leader serves KV calls. A follower answers every KV call except `Status` with
`failed_precondition` and the leader's node id. On the cluster in
[`examples/three-node`](../examples/three-node), with node 3 leading:

```console
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Get \
    -H 'Content-Type: application/json' -d '{"namespace":"flume","key":"stream/a"}'
{"code":"failed_precondition","message":"not leader; leader is 3"}
```

Find the leader with `Status`, which every node answers. Reads go through a Raft read index
(dissertation §6.4), so a read on the leader observes every write that committed before it.

### Sessions and retries

`Put` and `Delete` carry a `clientId` from `RegisterSession` and a `sequence` that the client
increases with every request. The node keeps the result of each session's latest request. A retry of
that exact request returns the stored result without applying it again, so a write that ended in
`unavailable` is safe to retry with the same `clientId` and `sequence`. An older `sequence`
returns `aborted`, and so does the latest `sequence` with a different request.

## Health

`GET /healthz` returns `ok` once the node serves requests.

```console
$ curl -sS http://127.0.0.1:19090/healthz
ok
```

## KvService

Keys live in namespaces. A namespace is 1 to 255 bytes, a key is 1 to 1024 bytes, and a value is at
most 65,536 bytes. A namespace must not contain a NUL byte. Each write gives the key a new
`generation`, the revision of the write (see [Versioned KV](#versioned-kv)), and an `etag` naming
it, which conditional writes compare against.

### RegisterSession

Allocates a `clientId` for mutating calls. It goes through Raft, so it needs the leader.

```console
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/RegisterSession \
    -H 'Content-Type: application/json' -d '{}'
{"clientId":"1"}
```

| Code | When |
|---|---|
| `failed_precondition` | The node is not the leader. |
| `resource_exhausted` | The client id space is exhausted. |
| `unavailable` | The proposal did not commit in time. |

### Put

Creates or replaces a value. `ifMatch` applies the write only if the current ETag matches, and
`ifNoneMatch: true` applies it only if the key is absent. The two are mutually exclusive.

```console
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Put \
    -H 'Content-Type: application/json' \
    -d '{"clientId":"1","sequence":"1","namespace":"flume","key":"stream/a","body":"aGVsbG8="}'
{"namespace":"flume","key":"stream/a","etag":"\"c9-3\"","generation":"3","size":"5"}

$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Put \
    -H 'Content-Type: application/json' \
    -d '{"clientId":"1","sequence":"2","namespace":"flume","key":"stream/a","body":"d29ybGQ=","ifMatch":"\"c9-3\""}'
{"namespace":"flume","key":"stream/a","etag":"\"c9-4\"","generation":"4","size":"5"}

$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Put \
    -H 'Content-Type: application/json' \
    -d '{"clientId":"1","sequence":"3","namespace":"flume","key":"stream/a","body":"d29ybGQ=","ifMatch":"\"c9-3\""}'
{"code":"failed_precondition","message":"ETag precondition failed"}

$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Put \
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
| `unavailable` | The proposal did not commit in time. Retry with the same `clientId` and `sequence`. |

### Head

Returns a key's metadata without its value.

```console
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Head \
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
    -H 'Content-Type: application/json' -d '{"namespace":"flume","key":"stream/a"}'
{"namespace":"flume","key":"stream/a","etag":"\"c9-3\"","generation":"3","size":"5","body":"aGVsbG8="}

$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Get \
    -H 'Content-Type: application/json' -d '{"namespace":"flume","key":"stream/b"}'
{"code":"not_found","message":"key not found"}

$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Get \
    -H 'Content-Type: application/json' -d '{"namespace":"","key":"stream/b"}'
{"code":"invalid_argument","message":"namespace must not be empty"}
```

The errors are the same as `Head`.

### Delete

Deletes a key, with an optional `ifMatch`. Deleting an absent key succeeds and returns no
`deleted` field.

```console
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Delete \
    -H 'Content-Type: application/json' \
    -d '{"clientId":"1","sequence":"6","namespace":"flume","key":"stream/b"}'
{"namespace":"flume","key":"stream/b","etag":"\"c9-7\"","generation":"7","deleted":true}

$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Delete \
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
    -H 'Content-Type: application/json' -d '{"namespace":"flume","prefix":"stream/","limit":1}'
{"entries":[{"namespace":"flume","key":"stream/a","etag":"\"c9-4\"","generation":"4","size":"5"}],"nextStartAfter":"stream/a"}

$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/List \
    -H 'Content-Type: application/json' -d '{"namespace":"flume","prefix":"stream/","startAfter":"stream/a"}'
{"entries":[{"namespace":"flume","key":"stream/b","etag":"\"c9-7\"","generation":"7","size":"5"}]}

$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/List \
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
`Compact` are always admitted, so a full database can free space. Every node answers from local
state, without a read index.

```console
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Status \
    -H 'Content-Type: application/json' -d '{}'
{"nodeId":"4294967297","mode":"leader","keyCount":"1","storeBytes":"71","limitBytes":"4294967296"}
```

`Status` has no error cases of its own.

## AdminService

Membership changes go through the leader and return once the new configuration commits. Every
response carries the `index` of the committed configuration entry.

### Membership

Returns the configuration this node follows. `joint` is true between two configurations (§4.3).

```console
$ curl -sS http://127.0.0.1:19090/basisdb.admin.v1.AdminService/Membership \
    -H 'Content-Type: application/json' -d '{}'
{"voters":["1"],"learners":["2"]}
```

`Membership` has no error cases of its own.

### ChangeMembership

Moves one server (§4.1). `change` is one of `MEMBERSHIP_CHANGE_ADD_LEARNER`,
`MEMBERSHIP_CHANGE_ADD_VOTER`, `MEMBERSHIP_CHANGE_REMOVE_VOTER` or
`MEMBERSHIP_CHANGE_REMOVE_LEARNER`. Add a new server as a learner first, with `raftAddr` as an IP
address and port, then promote it with `ADD_VOTER` once it has caught up.

```console
$ curl -sS http://127.0.0.1:19090/basisdb.admin.v1.AdminService/ChangeMembership \
    -H 'Content-Type: application/json' \
    -d '{"change":"MEMBERSHIP_CHANGE_ADD_LEARNER","nodeId":"2","raftAddr":"127.0.0.1:19093"}'
{"index":"16"}

$ curl -sS http://127.0.0.1:19090/basisdb.admin.v1.AdminService/ChangeMembership \
    -H 'Content-Type: application/json' -d '{"change":"MEMBERSHIP_CHANGE_REMOVE_LEARNER","nodeId":"2"}'
{"index":"17"}

$ curl -sS http://127.0.0.1:19090/basisdb.admin.v1.AdminService/ChangeMembership \
    -H 'Content-Type: application/json' -d '{"change":"MEMBERSHIP_CHANGE_ADD_LEARNER","nodeId":"4"}'
{"code":"invalid_argument","message":"unknown node needs raft_addr"}

$ curl -sS http://127.0.0.1:19090/basisdb.admin.v1.AdminService/ChangeMembership \
    -H 'Content-Type: application/json' \
    -d '{"change":"MEMBERSHIP_CHANGE_ADD_LEARNER","nodeId":"4","raftAddr":"localhost:19097"}'
{"code":"invalid_argument","message":"raft_addr is not an IP address and port"}
```

| Code | When |
|---|---|
| `invalid_argument` | `change` is missing (`membership change is unspecified`), or `ADD_LEARNER` names a new node without a valid `raftAddr`. |
| `failed_precondition` | The node is not the leader, or the change does not apply to the current configuration. |
| `aborted` | Another configuration change or a leadership transfer is in progress. |
| `unavailable` | The leader has not committed an entry in its term yet, or the change did not commit in time. |

### SetMembers

Replaces the voters and learners in one request. A change of more than one voter goes through
joint consensus (§4.3). Every named node must already have a Raft address.

```console
$ curl -sS http://127.0.0.1:19090/basisdb.admin.v1.AdminService/SetMembers \
    -H 'Content-Type: application/json' -d '{"voters":["1"]}'
{"code":"failed_precondition","message":"configuration unchanged"}

$ curl -sS http://127.0.0.1:19090/basisdb.admin.v1.AdminService/SetMembers \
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
    -H 'Content-Type: application/json' -d '{"nodeId":"1"}'
{"code":"invalid_argument","message":"cannot transfer to self"}

$ curl -sS http://127.0.0.1:19090/basisdb.admin.v1.AdminService/TransferLeadership \
    -H 'Content-Type: application/json' -d '{"nodeId":"2"}'
{"code":"failed_precondition","message":"target is not a voter"}
```

| Code | When |
|---|---|
| `invalid_argument` | The target is this node. |
| `failed_precondition` | The node is not the leader, or the target is not a voter. |
| `aborted` | Another transfer is in progress. |
| `unavailable` | The transfer did not finish in time. |

## Versioned KV

TODO: `Range`, `Txn`, `Watch` and `Compact` on `basisdb.kv.v1.KvService`.
