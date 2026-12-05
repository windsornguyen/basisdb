# Implementation Roadmap

BasisDB ships by proving one correctness layer at a time. Later phases depend on
the invariants established earlier.

Dates are not part of this specification. A phase is complete when its exit
tests pass.

## Foundation

The foundation is:

- a pure Raft state machine;
- durable write-ahead log storage;
- a replicated key-value service;
- a process-level database interface;
- a Jepsen harness.

MVCC, distributed transactions, production interval time, and the additional
dialects are the phases below.

## Phase 1: Replication Kernel

Finish the smallest durable replicated state machine.

Deliver:

- snapshot installation and compaction;
- crash-safe log recovery;
- membership changes;
- deterministic application;
- explicit durability boundaries;
- metrics for term, commit index, apply index, and storage.

Exit tests:

- Raft model tests;
- crash and torn-write recovery;
- snapshot and log-prefix replacement;
- repeated leader changes;
- Jepsen linearizable register and key-value workloads.

## Phase 2: Bounded Time

Implement the `TimeSource` contract before transaction timestamps depend on it.

Deliver:

- typed time intervals and provider status;
- uncertainty policy;
- commit-wait primitive;
- deterministic mock provider;
- AWS ClockBound backend;
- startup and runtime capability checks.

Exit tests:

- interval contract and arithmetic;
- provider loss and recovery;
- excessive uncertainty rejection;
- suspend, clock-step, and leap-state handling;
- hardware integration on supported EC2;
- no silent consistency-mode transition.

## Phase 3: MVCC and Local Transactions

Build transaction semantics on one replicated range.

Deliver:

- versioned keys;
- snapshots and garbage collection;
- read-write conflict detection;
- atomic batches;
- retry identity;
- timestamp assignment and commit-wait;
- serializable local mode;
- timestamps as versions, with closed timestamps and transaction state in the
  log and binary entries, before any file format;
- the range manifest, with background snapshots at an applied index;
- sorted runs in object storage, flushed per replica at flush entries;
- shared compaction, and snapshots as manifests passed by reference;
- range tombstones and blind deltas;
- blobs, then columnar segments.

Exit tests:

- model-based transaction histories;
- write-write and read-write conflicts;
- crash recovery at every commit boundary;
- retry idempotency;
- snapshot retention and garbage collection;
- strict serializability with the bounded-time provider.

## Phase 4: Ranges and Distributed Transactions

Partition the database without changing transaction semantics.

Deliver:

- range metadata and routing;
- split, merge, and replica movement;
- load-based splits, leader and replica balancing, and hash-sharded keys
  ([06-sharding-partitioning.md](06-sharding-partitioning.md#hotspots));
- closed timestamps and pending transactions in each range's log;
- single-round timestamp commit across ranges;
- participant-driven recovery of coordinator failure;
- follower reads at closed timestamps.

Exit tests:

- split and merge under load;
- a skewed workload spreads across nodes, and time-ordered inserts into a
  hash-sharded table reach every bucket;
- participant and coordinator failure;
- ambiguous client outcomes;
- leader change during admission and commit-wait;
- cross-range Jepsen transactions;
- locality and residency policy enforcement.

## Phase 5: Database IR

Establish the multi-level lowering pipeline.

Deliver:

- versioned IR containers;
- types and effect declarations;
- Transaction IR;
- Placement IR;
- physical dialect interfaces;
- lowering legality checks;
- deterministic replication commands;
- plan tracing and validation.

Exit tests:

- legal and illegal conversion suites;
- optimizer equivalence tests;
- serialized IR compatibility;
- deterministic command generation;
- invariant validation after every pass.

## Phase 6: SQL and Key-Value Dialects

Prove the IR with relational and key-value workloads. The bar for SQL is
replacing Postgres under real production applications. That takes PostgreSQL semantics and the wire-protocol fidelity that
ORMs and migration tools rely on, not only a parser and planner. [16-sql.md](16-sql.md)
sets the levels and their exits.

Deliver:

- a SQL parser, catalog, planner, and wire protocol;
- DynamoDB-style item and conditional operations;
- row and point physical dialects;
- secondary indexes;
- explicit cross-dialect mappings;
- compatibility error models.

Exit tests:

- SQL logic and transaction suites;
- key-value compatibility tests;
- differential tests against reference systems;
- cross-dialect transaction histories;
- row and point-operation benchmarks.

## Phase 7: Branches

Make a database cheap to copy, so a test, a preview or a migration can run
against a branch of real data.

A branch is a new database whose ranges start from its parent's snapshot
manifests at one revision. A snapshot manifest names shared,
content-addressed files ([14-storage.md](14-storage.md#snapshots-are-manifests)),
so creating a branch copies no data: it writes one manifest per range. The
branch's writes go to its own log and runs, and everything it has not changed
is read from the files it shares with its parent. Compaction rewrites only a
branch's own runs, and garbage collection keeps a file while any manifest of
any branch names it.

Deliver:

- creating, listing and dropping a branch at a revision, as catalog operations
- ranges that start from the parent's snapshot manifests
- garbage collection across branches
- storage accounting that charges a branch only for the files it alone holds.

Exit tests:

- creating a branch of a large database writes only manifests, in time
  proportional to its range count, not its data
- a branch's writes never appear on its parent, and the parent's writes after
  the fork never appear on the branch
- dropping a branch or its parent frees exactly the files no other manifest
  names
- a branch passes a fault-injection run while its parent takes writes.

## Phase 8: Document and Object Dialects

Add document and object semantics without routing them through relational
compatibility layers. [19-objects.md](19-objects.md) sets the object dialect's
levels, lowering and exits.

Deliver:

- document paths, queries, updates, and indexes;
- object metadata, versions, ranges, and multipart state;
- document and object-extent physical dialects;
- transactional metadata and projection rules;
- garbage collection for versions and extents.

Exit tests:

- reference compatibility suites;
- versioning and conditional request histories;
- multipart recovery;
- range-read correctness;
- transactional cross-dialect mappings;
- document and object workload benchmarks.

## Phase 9: Analytical Dialect

Add ClickHouse-modeled analytical SQL over columnar projections with snapshot
consistency against transactional writes. [20-analytics.md](20-analytics.md)
sets the levels and their exits.

Deliver:

- analytical logical plans;
- columnar physical storage;
- vectorized operators;
- projection freshness rules;
- distributed scans and exchanges;
- cost-based physical selection.

Exit tests:

- query correctness against a reference engine;
- snapshot consistency during ingestion;
- projection recovery and rebuild;
- optimizer equivalence;
- named analytical benchmarks with full configuration.

### Vector Search

Build vector search on SQL and the derived-projection freshness machinery,
exposing pgvector-compatible SQL and a native RPC API.
[22-vectors.md](22-vectors.md) sets the levels, conformance checks and recall
reporting.

## Phase 10: Planetary Operations

Make placement and failure domains first-class.

Deliver:

- multi-region placement policy;
- online rebalancing;
- regional failure handling;
- backup and point-in-time recovery;
- admission control and workload isolation;
- upgrade and downgrade protocols;
- operational compatibility checks.

Exit tests:

- region-loss exercises;
- long-running Jepsen campaigns;
- restore and disaster-recovery drills;
- mixed-version operation;
- residency policy audits;
- sustained workload benchmarks.

## Release Gates

Every phase must provide:

1. A written invariant.
2. A test that fails without the implementation.
3. Fault injection at the durability boundary.
4. Metrics that reveal invariant health.
5. A recovery procedure.
6. Reproducible performance results for performance claims.

BasisDB does not trade a documented consistency guarantee for availability
without an explicit mode change.
