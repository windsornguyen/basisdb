# BasisDB tests

`raft/` runs the public Raft API in-process. The property suite generates
events, and the state-machine suite delivers and drops messages between three
voters using reproducible schedules. Run both from the repository root:

```sh
cargo test --locked -p basisdb-tests --test property --test state_machine
```

`cluster/` runs three instrumented `bdb` processes and one Hegel driver.
Each replica has a stable address and a separate persistent WAL volume. The
driver writes immutable keys and checks that acknowledged values remain
readable through the public KV API, including after a leader change.

`jepsen/` runs the [register and CAS linearizability checker](jepsen/README.md)
against SSH-managed Linux nodes.

## Local cluster

Run the Compose smoke test with Docker and `jq`:

```sh
tests/cluster/smoke.sh
```

It writes a key, kills its leader, reads from a replacement leader, restarts
all three replicas, and checks the key again. The smoke test removes its
containers and volumes on exit. Run one instance per Docker engine because
the cluster uses a fixed subnet.

## Antithesis

Use the same Compose topology to validate setup:

```sh
tests/cluster/build.sh
snouty validate tests/cluster/config --timeout 2m
```

The driver reports setup complete after all three replicas answer Status
and a leader serves a read. The test template starts Hegel when the
simulation starts injecting faults. Launching uploads the two images and
the Compose config to the configured Antithesis registry.

```sh
snouty launch --launcher basic_test --config tests/cluster/config \
  --test-name basisdb-raft-durability --max-compute-hours 4 \
  --fault-tolerance high_availability --fault-exclusions '^driver$' --no-vcs
```
