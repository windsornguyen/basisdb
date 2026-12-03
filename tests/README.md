# BasisDB tests

The Raft simulator and property suite live with the library, in
[dedalus-labs/raft](https://github.com/dedalus-labs/raft).

`cluster/` runs four `bdb` processes and one Hegel driver.
Each replica has a stable address and a separate persistent volume. Nodes 1
to 3 boot as the voters and list only each other in `cluster.peers`. Node 4
sets `cluster.join = true`, so it boots outside the voter set until a leader
adds it. Each node waits for the storage limits the driver draws for it
(below), so a run snapshots, compacts and fills its store within minutes,
and a node that falls behind or joins late installs a snapshot. The driver
writes immutable keys and checks that acknowledged values remain readable
through the public KV API, including after a leader change.

`jepsen/` runs the [register and CAS linearizability checker](jepsen/README.md)
and Elle's list-append checker, either against SSH-managed Linux nodes or, in
its own container, against the Compose cluster.

## Local cluster

Run the Compose smoke test with Docker and `jq`:

```sh
tests/cluster/smoke.sh
```

It writes a key, kills its leader, reads from a replacement leader, restarts
every replica, and checks the key again.

Run Jepsen against the same cluster while a random voter is killed and
restarted every five seconds:

```sh
tests/cluster/jepsen.sh 60
```

Its exit status is Jepsen's verdict.

Both scripts remove their containers and volumes on exit. Run one instance
per Docker engine because the cluster uses a fixed subnet and fixed container
names.

Each node also serves `basisdb.admin.v1.AdminService` on its client port, and
the leader answers every change once it commits:

- `Membership` reports the voters and learners a node follows.
- `ChangeMembership` moves one server at a time. `ADD_LEARNER` of a node the
  cluster has no address for takes `raftAddr` and `clientAddr`, IP addresses
  and ports, and replicates them to every server first.
- `SetMembers` replaces the voters and learners in one request, through joint
  consensus when more than one voter changes.
- `TransferLeadership` hands leadership to a caught-up voter and returns the
  leader the old one knows of afterwards.

Node 4 joins the Compose cluster like this, sent to the leader with the fixed
test admin token from `driver/workload.py`:

```sh
curl -s -X POST -H 'Content-Type: application/json' \
  -H 'Authorization: Bearer ffeeddccbbaa99887766554433221100ffeeddccbbaa99887766554433221100' \
  -d '{"change":"MEMBERSHIP_CHANGE_ADD_LEARNER","nodeId":"17179869185","raftAddr":"10.237.0.14:19091","clientAddr":"10.237.0.14:19090"}' \
  http://10.237.0.11:19090/basisdb.admin.v1.AdminService/ChangeMembership
```

## Deterministic stress cases

The `stress` harness template runs the cycle contention and watch catch-up
cases separately from the randomized workload. It gives each case a quiet
window and leaves enough retained history for the watch to start 1,000
revisions back. The watch must replay the whole sequence and receive a
write committed after replay starts.

On a fresh Compose cluster, run `stress.py prepare` in the driver to set the
storage limits and wait for readiness. Then run `stress.py cycle_contention`
or `stress.py watch_catchup` in the same driver environment.

## Prefix retention

Use `tests/cluster/config/docker-compose.retention.yaml` alongside the base
Compose file to exercise retention with a shared sorted-run store. The
driver configures every replica with a seven-day window and a one-second
period on `retention/`. It writes immutable keys inside the window and
already-expired keys, checks retained values during the workload, and checks
expiry after faults stop. Other workload properties remain enabled.

Retention keys encode a Unix timestamp in milliseconds as eight big-endian
bytes immediately after the configured prefix, followed by an optional
suffix. Configure the same policies and shared `storage.run_store_dir` on
every replica. Changes to policies take effect when nodes restart. Logical
expiry is replicated once per period; physical reclamation waits for the
history watermark and for snapshots and transfers to release old runs.

## Mutual TLS

Run the same smoke and Jepsen workloads with mutual TLS on both HTTP ports:

```sh
BASISDB_TLS=1 tests/cluster/smoke.sh
BASISDB_TLS=1 tests/cluster/jepsen.sh 60
```

The TLS Compose overlay mounts a certificate volume. Before starting nodes,
the driver generates separate test peer and client CAs, node identities, and
a client identity. Python and Jepsen verify node names and present the client
certificate. All certificate material belongs to the test volume and is
removed with the run. These CAs and identities are for isolated tests only.

## SQL

Each cluster node serves SQL over the Postgres protocol on port 5433, with the
client token as the password. The range from `s/` holds every SQL key, under
`sql/`, so its leader serves statements on SQL tables. CREATE TABLE, and a
statement naming a table that is not a SQL table, also read the list of
ingested tables, which the first range holds, so they need a node that leads
both. A node that cannot read what a statement needs refuses with SQLSTATE
`57P03` before it reads or writes.

`tests/sql/` compares BasisDB with Postgres and SQLite on one node:

```sh
tests/cluster/build.sh
tests/sql/diff.sh 200
```

For each seed, `bdb-sqlcheck diff` generates a stream of statements and runs
each on BasisDB and on Postgres, then on BasisDB and on SQLite, and stops at
the first outcome that differs. Postgres runs in the C locale, so text compares
bytewise as in BasisDB. The script prints every stream's report, then how
many streams of each oracle matched, were cut short by an outcome the checker
cannot know, and mismatched. Nothing injects faults here, so it exits 1 on
any stream cut short as well as on any mismatch. `bdb-sqlcheck exec --target URL SQL` runs one statement and prints
`{"ok", "rows", "affected", "sqlstate", "message"}` as one JSON line.

## Fault-injection runs

The same Compose config runs under a fault-injection service, which injects
faults into the replicas while the driver and Jepsen run. Its test commands
live under `/opt/harness/test/v1/` in the driver and Jepsen images: `main`
starts the Hegel driver, and `jepsen` runs one Jepsen history. Runs are
submitted from a private overlay kept outside this repository, which adds the
service's coverage instrumentation to `bdb` and replaces
`driver/properties.py` with a module that reports to the service.

`driver/properties.py` is the driver's only interface to the harness. Each
`always`, `sometimes`, `reachable` and `unreachable` call names a property by
its message, and locally the module prints one JSON line the first time a
property holds and the first time it fails:

```json
{"property": "Acknowledged immutable key returns the written value", "kind": "always", "holds": true, "details": {"key": "smoke", "expected": "NDI=", "actual": "NDI=", "writer": 1, "reader": 2}}
```

A failed `always` or a reached `unreachable` makes the driver exit 1 when its
command ends, so `smoke.sh` fails on it.

The driver reports setup complete at once, because no node serves yet: each
node's `start-node` waits for its file in the shared `knobs` volume. Once
the timeline branches, the driver draws every node's limits from Hegel and
writes them, after FoundationDB's `BUGGIFY`: the node runs its one code path,
with limits at the extremes.

| Limit | Drawn from |
|---|---|
| `storage.snapshot_entries` | 4 to 64 |
| `storage.snapshot_catch_up_entries` | 16 to 8,192 |
| `storage.retain_versions` | 8 to 1,000 |
| `storage.max_store_bytes` | 1 MiB to 64 MiB, a power of two |
| `testing.watch_buffer` | 4 to 4,096 |

The Jepsen template's `first_draw_knobs` and the local scripts run `knobs.py`
before they start the nodes, drawing from the harness's randomness. The driver
then waits until every replica answers Status and a leader serves a read.

Besides writing and reading keys, it changes the Raft group through
`AdminService`. Its four group rules share one cooldown, so at most one change
starts every ten seconds:

| Rule | What it does | Property |
|---|---|---|
| `reconfigure` | Promotes a learner, removes a voter from a full cluster, or adds a missing node back as a learner | `A membership change commits` |
| `add_server` | Adds node 4 as a learner at its own address, then as a voter on a later call | `A node joins at a new address` |
| `set_members` | Replaces the voters with three or four of the ids, keeping the rest as learners | `A joint membership change commits`, when more than one voter moves |
| `transfer` | Hands leadership to another voter | `A leadership transfer completes`, when the target then reports itself leader |

The `abandon_session` rule registers up to eight sessions and never uses
them. Nodes expire a session after ten minutes of log time, sweeping once a
minute, so once a session has been idle for eleven minutes by the driver's
clock, a Put on it must be refused as an unknown session
(`An abandoned session is refused as unknown`, and
`An abandoned session expires` once that happens).

The versioned rules check the store the way FoundationDB's `Cycle` and
`ConsistencyCheck` and SQLite's `integrity_check` do. Every choice comes from
Hegel: the replica, the revision to read at, the keys, the sizes, the stall.

| Rule | What it does | Properties |
|---|---|---|
| `transfer_balance` | Transfers between two document accounts in one range, guarded by the source balance field and both accounts’ mod revisions, then reads both balances in one transaction | `Total balance is constant`, `Account balances stay nonnegative`, `A balance field guards a transfer` |
| `cycle_swap` | Keys `cycle/00` to `cycle/31` each name the next, one ring. A swap reads a->b->c->d and, in one Txn compared on the three keys' mod revisions, rewires them to a->c->b->d. It retries a lost compare, and starts among 1, 2 or 32 nodes so swaps contend | `A cycle swap commits`, `A cycle swap loses its compare`, `A cycle swap commits after ten compare losses`, `A leader changes while a Txn is in flight`, `A Txn outcome is unknown after a leader change` |
| `cycle_check` | Ranges the ring at a drawn revision on a drawn replica, or linearizably on the leader, and now and then below the compaction watermark | `The cycle is one ring of 32`, `A read below the compaction watermark is refused` |
| `compare_replicas` | Asks every replica for `AdminService.Digest` at one revision, and notes snapshot installs and restarts from `Status` | `Replicas agree on the store at a revision`, `A follower installs a snapshot`, `A node restarts three times in one timeline`, `The cluster has applied 5,000 entries` |
| `check_history` | Reads up to 64 keys at a drawn revision, then reads one at its create revision and just before its last write | `A key's revisions are ordered`, `A key reads as new at its create revision`, `A key's version counts its writes` |
| `fill_store` | Puts values of up to 64 KiB until the store refuses one, and sometimes deletes them all | `A put is refused because the store is full` |
| `slow_watch` | Watches a drawn range from up to 2,000 revisions back on a thread, pausing up to 5 ms between messages | `A watcher lags 1,000 revisions and catches up`, `A compaction passes a live watch`, `A follower installs a snapshot while a watch is open on it` |
| `eventually` | Now and then, in a group of its own: stops faults, waits for every replica, then checks within 10 s each that a write commits, a fresh watch on every member receives it, no member campaigns, every member applies through the leader's index and node 4 agrees on its membership, and that replicas agree. It then ends the timeline | `The liveness check ran` and one `always` each |

The SQL rules run statements through `bdb-sqlcheck exec` on the nodes in a
drawn order, moving on while a node answers `57P03`. A `40001` conflict wrote
nothing and the rule skips. A `40003`, a lost connection or a call past 30 s
may have applied, so it counts as possibly applied and never as success or
failure. Any other refusal fails `A valid SQL statement is never refused`,
unless the rule expects that code as an answer, such as `42P07` when it
creates a table that may exist. A checker that crashes fails it too, so a
rule cannot stop checking without a failed property.

| Rule | What it does | Properties |
|---|---|---|
| `sql_transfer` | Moves a drawn amount between two of 8 accounts that open at 100, in one UPDATE | `A SQL transfer commits` |
| `sql_audit` | Sums the bank | `SQL transfers conserve the bank's total`, `A SQL audit reads the bank` |
| `sql_increment` | Increments one of 4 counters, then reads it: at least the increments acknowledged before the read, at most those that may have applied by its end | `SQL increments are never lost or invented`, `A SQL counter is read after an increment` |
| `sql_increment` | Also compares each read with the largest value any read completed before it started | `SQL reads never go back in time`, `A SQL read is checked against an earlier read` |
| `sql_unique` | Inserts a key that other workers draw too, then counts it | `A primary key holds at most one row`, `An acknowledged SQL insert is readable`, `A SQL primary key is checked after an insert` |
| `sql_insert_fresh`, `sql_read_fresh` | Inserts a new key, then reads an acknowledged one, asking the node that wrote it last | `SQL reads see every acknowledged write`, `A SQL read on another node sees an acknowledged write` |
| `sql_delete_fresh`, `sql_read_deleted` | Deletes an acknowledged key, then counts a key whose delete was acknowledged | `A deleted SQL row never comes back`, `A deleted SQL row is checked` |
| `sql_refused_insert` | Inserts two new ids around one already taken, expects `23505`, then counts the new ids | `A refused SQL statement writes nothing`, `A refused SQL statement is checked` |
| `sql_drop`, `sql_read_dropped` | Creates, fills and drops a table, then runs a statement on a dropped one | `A dropped table is never readable`, `A dropped SQL table is checked` |
| `sql_skew` | Inserts a fresh pair of rows, runs two updates whose predicates each read the row the other writes at once on one node, then reads and deletes the pair | `Concurrent predicate updates are serializable`, `Concurrent predicate updates are checked`, `A concurrent predicate update conflicts` |
| `sql_differential` | Runs 30 generated statements on a serving node and on SQLite, until an outcome is unknown | `SQL answers match SQLite`, `SQL answers match SQLite under faults` |

`BASISDB_EVENTUALLY=off` turns the eventually off, as `soak.sh` does, and
`BASISDB_EVENTUALLY_AFTER=<seconds>` runs it after that much workload.

Every rule treats `failed_precondition` and `aborted` from the group
operations as an expected refusal, such as a learner that has not caught up
or another change still in progress. The harness injects faults while all of
this runs. Each timeline runs one of the two test templates. The `jepsen`
template runs one history against all four nodes and fails when Jepsen finds
it invalid, and the harness picks the register workload or the list-append
one for each Jepsen timeline. Run the list-append workload locally with
`WORKLOAD=append tests/cluster/jepsen.sh 120`.
