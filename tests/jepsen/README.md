# BasisDB Jepsen

This harness drives BasisDB's public KV API with a linearizable register
workload and checks every history with Knossos. It runs in one of two modes:

- **SSH nodes.** A Jepsen `db/DB` wrapper uploads `target/release/bdb` to
  every DB node, writes a per-node `basisdb.toml` and starts it with Jepsen's
  `start-daemon!`.
- **Existing cluster.** `--existing-cluster --no-ssh` skips OS and DB setup
  and talks to running nodes over HTTP only. The Compose cluster in
  `tests/cluster` runs it this way, and the fault-injection harness injects
  the faults.

Each node requires the same 256-bit `cluster.raft_key`; peer RPC bodies are
authenticated with HMAC-SHA256 before deserialization. The checked-in example
key is only for local and Jepsen testing. The client sends a fixed test client
token as its bearer credential, and each node's config holds only the token's
SHA-256 digest.

BasisDB treats SQL, key-value, document, object, and analytical APIs as source
dialects. The KV API is the first implemented dialect and the smallest
interface Jepsen can drive today. It does not define the final storage model.

The workload maps each register to `namespace/key`, writes JSON values as
value bodies, and implements CAS with S3-style ETag preconditions. Three
client threads share each key, and a key takes at most 200 operations before
the workload moves to the next, so the linearizability search stays small as
runs get longer, and `--concurrency` must be a multiple of 3. The target
architecture lowers this request through the shared transaction IR into a
point-operation physical dialect.

`--workload append` runs Elle's list-append workload instead, checked strict
serializable. Each list is the key `append/<k>` holding a JSON array. A
transaction reads every key it touches in one read-only `Txn`, runs its reads
and appends against that snapshot, and commits the new lists in a second
`Txn` whose compares require every key it read to keep the mod revision it
read. A failed compare is a definite failure; a commit that never answered is
indeterminate, and its retry with the same session sequence returns the first
result.

## Build

Build on a Linux Jepsen control host with the same CPU architecture as the DB
nodes. The helper rejects host-native macOS builds because Jepsen uploads this
binary directly to Debian.

```bash
./tests/jepsen/scripts/build-target.sh
```

## Run

From `tests/jepsen/`, with SSH-reachable Jepsen DB nodes:

```bash
lein run test \
  --nodes-file ~/nodes \
  --username root \
  --time-limit 60 \
  --concurrency 3n \
  --stagger 0.01 \
  --binary ../../target/release/bdb
```

Useful knobs:

```bash
lein run test --help
lein run test --nodes-file ~/nodes --username root --time-limit 60 --concurrency 3n --nemesis-mode kill-leader
lein run serve
```

Against the Compose cluster, build the container and use the script in
`tests/cluster`:

```bash
tests/cluster/jepsen.sh 60
```

Each client registers its session on its first operation, so a client opened
while the cluster has no leader fails that operation instead of the run. The
harness finds the leader through Status, rediscovers it after failover, and
retries timeouts, 409 and 429 responses with the same session sequence, so the
server's deduplication keeps each write exactly-once. An operation that still
fails is recorded as indeterminate. Followers reject KV RPCs rather than
serving node-local state.

## Current Limit

Followers and candidates persist Raft hard state and log entries before they
reply, and a leader writes its own log while it replicates (§10.2.1). Every
`storage.snapshot_entries` applied entries a node snapshots its KV state and
compacts its log, keeping `storage.snapshot_catch_up_entries` entries behind the
snapshot for lagging followers, and a restart restores the snapshot and replays only the
entries after it. The Compose cluster snapshots every 64 entries, so every
history crosses snapshots. Read forwarding and richer nemesis coverage are
not complete yet.

Peer HMAC authenticates message bodies but does not provide confidentiality or
replay protection. Keep this transport on an isolated test network until it is
replaced with mutually authenticated, replay-resistant transport security.
