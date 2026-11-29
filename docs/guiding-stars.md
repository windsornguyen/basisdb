# Guiding Stars

Each guiding star is a demonstration that BasisDB keeps working, not a feature
list. A star is done when its script runs from a clean checkout and prints the
result below. Each star answers a problem people hit with databases today.

| Star | Problem it answers | Script | Status |
|------|--------------------|--------|--------|
| JSON in, SQL out | Migrations, and a second database for analytics | `examples/demo.sh` | Done |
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

The script proves each of these on one host, or exits non-zero:

- One million events ingest into `bluesky` with no DDL, and its count is one
  million.
- Seven queries answer through `psql`: the five JSONBench queries, a
  projection with `WHERE`, `ORDER BY` and `LIMIT 5`, and `SELECT data LIMIT 3`,
  which returns whole documents. A `SELECT` over all one million rows is
  refused with the 100,000-row cap named.
- A second million events, each line numbered by the client, stream into
  `bluesky2` in 478 requests. The leader is killed with `SIGKILL` after 150
  of them. The client follows a refusing node's leader hint, or tries the
  next node. It resends a request whose reply was lost only after the new
  leader shows the request's first line absent.
- On the new leader, `bluesky2` holds exactly as many rows as were
  acknowledged or found committed. Its sequence numbers are distinct and run
  from 1 to the number of lines sent. `bluesky` still holds one million rows.
- The seven queries give the same answers on the new leader as on the old
  one.
- The script prints the election time after the kill, the longest stall
  between two finished requests, and the time of the final count check.

The second load runs while the leader dies, so a lost reply is possible in
every run. A request lost before its entry committed is resent. A request
whose entry committed before the reply was lost is counted, not resent. Runs
exercise both cases, depending on when the kill lands.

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
