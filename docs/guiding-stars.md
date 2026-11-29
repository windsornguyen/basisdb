# Guiding Stars

Each guiding star is a demonstration that BasisDB keeps working, not a feature
list. A star is done when its script runs from a clean checkout and prints the
result below. Each star answers a problem people hit with databases today.

| Star | Problem it answers | Script | Status |
|------|--------------------|--------|--------|
| JSON in, SQL out | Migrations, and a second database for analytics | `examples/demo.sh` | Planned |
| ClickHouse speed, no ClickHouse | Postgres JSON is slow, ETL into a warehouse | `bench/jsonbench/run.sh` | Measured |
| An event log on BasisDB | `LISTEN`/`NOTIFY` and outbox tables for change feeds | `examples/event-log.sh` | Planned |
| Shapes change, queries keep working | `ALTER TABLE` on a live system | `examples/evolving-shapes.sh` | Planned |
| Read the past | Point-in-time restore to answer "what did it say then" | `examples/time-travel.sh` | Planned |
| One binary, zero to cluster | HA needs Patroni, etcd, a pooler and replicas | `docs/quickstart.md` | Planned |
| Machines sleep and wake safely | Serverless databases that lose state or consistency | `examples/sleep-and-wake.sh` | Planned |

## JSON in, SQL out

Start three nodes, send one million raw Bluesky events as NDJSON with no
`CREATE TABLE`, and run SQL from `psql`. Then kill the leader and run the same
queries against another node. The answers do not change.

## ClickHouse speed, no ClickHouse

The JSONBench queries over 10 million Bluesky events, on the same 32 cores as
ClickHouse. BasisDB is faster than ClickHouse when neither declares a schema
on three of the five queries: Q1 to Q3 run 8 to 30 times faster than
ClickHouse's JSON table. Q4 and Q5, which group by a high-cardinality string,
are still 2.7 and 2.9 times slower. With the DDL JSONBench publishes, which
declares field types and a sort order, ClickHouse is 2.7 to 9 times faster
than BasisDB on every query. The star is done when BasisDB without a schema
is within 2x of ClickHouse with one.

These numbers come from the standalone `bdb-columnar` tool, not the replicated
database. Load times are not comparable yet: BasisDB loaded the ten files in
parallel and ClickHouse loaded them one after another. See
[RESULTS.md](../bench/jsonbench/RESULTS.md).

## An event log on BasisDB

Append events to a stream with one conditional transaction that writes the
events, the per-producer high-water marks and the stream head together. A
follower tails the stream through `Watch` from a revision. Kill the leader
mid-stream. The follower resumes from its last revision with no gap and no
duplicate.

## Shapes change, queries keep working

Ingest documents whose shape drifts: new fields appear, a field changes from a
number to a string, a nested object becomes an array. Every query written
against the first shape keeps returning correct results. No migration runs.

## Read the past

Write a key many times, then read it at any retained revision. A read below
the retained history fails with `Compacted` instead of returning an older
value.

## One binary, zero to cluster

Install with one command, start one node, then grow to three nodes, all with
the same binary and configuration format. Kill any node and keep serving.

## Machines sleep and wake safely

Run a cluster on machines that sleep and resume from storage snapshots. A
graceful sleep resumes every node as itself. A machine restored from an older
snapshot rejoins as a new member instead of voting twice, so the cluster never
elects two leaders.
