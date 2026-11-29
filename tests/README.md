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

Its exit status is Jepsen's verdict. Both scripts remove their containers and
volumes on exit. Run one instance per Docker engine because the cluster uses a
fixed subnet and fixed container names.

## Antithesis

Build the images and validate setup on a Linux x86-64 host:

```sh
tests/cluster/build.sh
snouty validate tests/cluster/config --timeout 3m
```

The driver reports setup complete after all three replicas answer Status
and a leader serves a read. Each timeline then runs one of two test
templates: `main` starts the Hegel driver, and `jepsen` runs one Jepsen
history with Antithesis injecting the faults, failing when Jepsen finds the
history invalid.

Launch from a machine where snouty is logged in and `DOCKER_HOST` reaches the
images:

```sh
tests/cluster/launch.sh 48 bdb-jepsen-v1 'one-line description'
```

Runs share the `bdb` source, so reports compare their property history.
