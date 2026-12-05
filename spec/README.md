# BasisDB Specifications

BasisDB is an open-source Spanner and MLIR for databases.

These documents define BasisDB's architecture.

## Product Contract

BasisDB combines one correctness plane with several database dialects and
physical engines:

- SQL for relational workloads.
- DynamoDB-style key-value operations.
- MongoDB-style document operations.
- S3-style object operations.
- ClickHouse-style analytical plans.

The dialects share transactions, timestamps, identity, placement, and
observability. They keep distinct semantics and physical layouts.

BasisDB targets local development and planetary deployment. Local mode should
feel like SQLite. Distributed mode partitions data into Raft-replicated ranges.

## Architectural Decisions

### Multi-level database IR

BasisDB has one core model: typed values under ordered keys, changed by
transactions of compares and operations. Every API is a dialect that lowers
into it. A dialect decides what a request means and never how data is stored,
so every dialect reads every dataset. Physical lowering may select row,
key-value, document, object, or columnar execution.

See [07-sql-kv-unification.md](07-sql-kv-unification.md).

### Capability-gated interval time

BasisDB exposes a bounded-time API:

```text
now() -> [earliest, latest]
```

Interval time starts only with a healthy, approved bounded-time provider. The
first production backend is AWS ClockBound on supported Linux EC2 hardware.
BasisDB does not substitute a Hybrid Logical Clock when that provider fails.

Local mode runs one process under an exclusive directory lock on a disk that
does not roll back. It orders every read and write through a process-wide
monotonic revision floor recovered from its range manifests and logs, so it is
externally consistent on one machine without clock hardware. A cluster claims
external consistency across machines only while a bounded-time provider is
healthy.

See [02-timestamps.md](02-timestamps.md),
[03-external-consistency.md](03-external-consistency.md), and
[05-aws-time-infrastructure.md](05-aws-time-infrastructure.md).

### Shared correctness, specialized execution

The shared plane owns transactions, multi-version concurrency control (MVCC),
replication, recovery, catalogs, and placement. Physical engines own their data
structures and hot paths.

Specialization is necessary for performance. It cannot weaken the shared
correctness contract.

## Reading Order

1. [Vision](00-vision.md)
2. [Multi-version concurrency control](01-mvcc.md)
3. [Timestamp model](02-timestamps.md)
4. [External consistency](03-external-consistency.md)
5. [Bounded-time analysis](04-truetime-analysis.md)
6. [AWS ClockBound backend](05-aws-time-infrastructure.md)
7. [Sharding and placement](06-sharding-partitioning.md)
8. [The core model and its dialects](07-sql-kv-unification.md)
9. [Transaction protocol](08-transactions.md)
10. [Product rationale](09-market-analysis.md)
11. [Consensus and replication](10-consensus.md)
12. [Catalogs, schemas, and projections](11-indexes-schema.md)
13. [Implementation roadmap](12-implementation-roadmap.md)
14. [Developer console](13-developer-console.md)
15. [Storage and durability](14-storage.md)
16. [Range runtime](15-range-runtime.md)
17. [SQL](16-sql.md)
18. [Answered questions](17-answered-questions.md)
19. [Analytics](20-analytics.md)

## Specification Map

| File | Decision |
|------|----------|
| [00-vision.md](00-vision.md) | Product and consistency contract |
| [01-mvcc.md](01-mvcc.md) | Timestamped versions, resolved reads and retention |
| [02-timestamps.md](02-timestamps.md) | Bounded time, timestamp assignment and closed timestamps |
| [03-external-consistency.md](03-external-consistency.md) | Commit timestamp and commit-wait protocol |
| [04-truetime-analysis.md](04-truetime-analysis.md) | Proof obligations and uncertainty cost |
| [05-aws-time-infrastructure.md](05-aws-time-infrastructure.md) | ClockBound deployment requirements |
| [06-sharding-partitioning.md](06-sharding-partitioning.md) | Ranges, replicas, and locality |
| [07-sql-kv-unification.md](07-sql-kv-unification.md) | Database dialects and lowering pipeline |
| [08-transactions.md](08-transactions.md) | Single-round timestamp commit and interactive validation |
| [09-market-analysis.md](09-market-analysis.md) | Product thesis and validation |
| [10-consensus.md](10-consensus.md) | Raft persistence and replication |
| [11-indexes-schema.md](11-indexes-schema.md) | Catalog, schema, index, and projection lifecycle |
| [12-implementation-roadmap.md](12-implementation-roadmap.md) | Dependency-ordered delivery plan |
| [13-developer-console.md](13-developer-console.md) | Public API client, data workflows, and capability boundaries |
| [14-storage.md](14-storage.md) | The log as the only write-ahead log, immutable files under one manifest, and incarnation fencing |
| [15-range-runtime.md](15-range-runtime.md) | One Ready loop per range on its own thread, joined to the WAL writer, applier and image writer by channels |
| [16-sql.md](16-sql.md) | PostgreSQL compatibility levels, types, plans and protocol, measured against reference applications' queries |
| [17-answered-questions.md](17-answered-questions.md) | The primitives, and how each hard design question is answered by them or by prior art |
| [19-objects.md](19-objects.md) | Full S3 object API levels, types, operations, conditional requests, GetPart, tagging, multipart uploads and versioning |
| [20-analytics.md](20-analytics.md) | ClickHouse-modeled analytical SQL over columnar projections, insert-only ingest and snapshot consistency |
| [22-vectors.md](22-vectors.md) | Vector types, distance operators, exact and HNSW search, freshness gating, pgvector-compatible SQL and native API |

## Performance Claims

A performance claim requires a reproducible benchmark. Every result names the
workload, hardware, topology, durability mode, and consistency mode.

## References

- [Spanner](https://research.google/pubs/pub39966/)
- [MLIR dialect conversion](https://mlir.llvm.org/docs/DialectConversion/)
- [AWS ClockBound](https://github.com/aws/clock-bound)
- [Amazon Time Sync on EC2](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/configure-ec2-ntp.html)
- [Raft](https://raft.github.io/)

## Credits

The range runtime (`15-range-runtime.md`) follows the Ready loop of etcd's raft
package and the level-triggered reconcile loop of Kubernetes controllers.
