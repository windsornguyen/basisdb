# BasisDB tests

`raft/` runs the public Raft API in-process. The property suite feeds one
node arbitrary events. The simulation drives three nodes through randomized
schedules of message loss, duplication, reordering, partitions and
crash-restarts, and checks Figure 3.2's safety properties after every step.
Set `HEGEL_TEST_CASES` to search longer. Run both from the repository root:

```sh
cargo test --locked -p basisdb-tests --test property --test simulation
```

`cluster/` runs three instrumented `bdb` processes and one Hegel driver.
Each replica has a stable address and a separate persistent WAL volume. The
driver writes immutable keys and checks that acknowledged values remain
readable through the public KV API, including after a leader change.

`jepsen/` runs the [register and CAS linearizability checker](jepsen/README.md),
either against SSH-managed Linux nodes or, in its own container, against the
Compose cluster.

## Local cluster

Run the Compose smoke test with Docker and `jq`:

```sh
tests/cluster/smoke.sh
```

It writes a key, kills its leader, reads from a replacement leader, restarts
all three replicas, and checks the key again.

Run Jepsen against the same cluster while a random replica is killed and
restarted every five seconds:

```sh
tests/cluster/jepsen.sh 60
```

Its exit status is Jepsen's verdict.

Each node also serves `basisdb.admin.v1.AdminService` on its client port.
`Membership` reports the voters and learners a node follows, and
`ChangeMembership` moves one server at a time among the ids in
`cluster.peers`, returning once the change commits:

```sh
curl -s -X POST -H 'Content-Type: application/json' \
  -d '{"change":"MEMBERSHIP_CHANGE_REMOVE_VOTER","nodeId":"2"}' \
  http://node-3:19090/basisdb.admin.v1.AdminService/ChangeMembership
``` Both scripts remove their containers and
volumes on exit. Run one instance per Docker engine because the cluster uses a
fixed subnet and fixed container names.

## Antithesis

Build the images and validate setup on a Linux x86-64 host:

```sh
tests/cluster/build.sh
snouty validate tests/cluster/config --timeout 3m
```

The driver reports setup complete after all three replicas answer Status
and a leader serves a read. Besides writing and reading keys, its
`reconfigure` rule changes Raft membership through `AdminService` at most
every ten seconds: it promotes a learner, removes a voter from a full
cluster, or adds the missing node back as a learner. Antithesis then
injects faults while configurations change. Each timeline then runs one of two test
templates: `main` starts the Hegel driver, and `jepsen` runs one Jepsen
history with Antithesis injecting the faults, failing when Jepsen finds the
history invalid.

Launch from a machine where snouty is logged in and `DOCKER_HOST` reaches the
images:

```sh
tests/cluster/launch.sh 48 bdb-jepsen-v1 'one-line description'
```

Runs share the `bdb` source, so reports compare their property history.

## TLA+

`tla/RaftReconfig.tla` models Raft with single-server membership changes. It
is a fork of Jack Vanlightly's
[RaftWithReconfigAddRemove](https://github.com/Vanlightly/raft-tlaplus/tree/main/specifications/standard-raft)
spec at commit `69ad9d6`. The upstream spec covers elections, replication,
snapshots for new members and one-at-a-time add and remove. The fork adds a
`StepDown` action that models check-quorum, where a leader becomes a follower
in its own term, and an `ElectionSafety` invariant. It also counts
`ResetWithSameIdentity` against `MaxRestarts`, so `MaxRestarts = 0` disables
every restart.

The constant `IncludeThesisBug` selects the membership rule. When it is TRUE,
a leader may append a configuration change as soon as it wins an election.
That is the bug Diego Ongaro reported on
[raft-dev](https://groups.google.com/g/raft-dev/c/t4xj6dJTP6E) in 2015. When it
is FALSE, a leader first commits an entry in its own term, which is the fix.

`tla/check.sh` runs TLC from the v1.7.4 `tla2tools.jar` in the
`eclipse-temurin:21.0.13_9-jdk-noble` container. It downloads the jar into
`~/.cache/basisdb/tla`, checks it against the pinned SHA-256
`936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88`, and exits
with TLC's status. An optional second argument passes extra flags to TLC.
Every config uses four servers, one client value, two single-server removals,
no additions, no restarts and one step-down. TLC checks NoLogDivergence,
LeaderHasAllAckedValues, MaxOneReconfigurationAtATime and ElectionSafety.

```sh
tests/tla/check.sh RaftReconfigBug "-simulate num=2000000 -depth 60"
tests/tla/check.sh RaftReconfig
tests/tla/check.sh RaftReconfigSim "-simulate num=2000000 -depth 60"
```

- `RaftReconfigBug` turns the fix off and allows two elections. Random
  simulation violates LeaderHasAllAckedValues within a minute on 32 cores,
  with a 34-state trace. In the counterexample, a term-2 leader removes a
  server and commits a value under its new configuration. The term-1 leader then wins term 3 under its
  own uncommitted removal, with a quorum disjoint from the one that committed
  the value.
- `RaftReconfig` turns the fix on and allows one election. Breadth-first search
  finds no violation, but the full state space does not fit in 30 minutes on
  32 cores. In that time, TLC reaches depth 29 and 132 million distinct
  states.
- `RaftReconfigSim` turns the fix on and allows two elections, the same bounds
  as the bug config. Random simulation checks 309 million states in seven
  minutes and finds no violation, ten times the states the bug config needed.
