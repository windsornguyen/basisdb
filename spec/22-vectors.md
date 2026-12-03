# Vectors

BasisDB supports vector search out of the box across two surfaces:
pgvector-compatible SQL and a native RPC API. The core covers fixed-dimension
dense, half-precision and binary vector columns, five distance operators, exact
k-nearest-neighbor search, approximate HNSW indexes, filtered search combined
with ordinary predicates, and online index build while writes continue
([12-implementation-roadmap.md](12-implementation-roadmap.md)). Vectors is one
dialect over the core model and its catalog
([07-sql-kv-unification.md](07-sql-kv-unification.md)): it defines vector
types, distance metrics, search plans and index projections, never a separate
row format or write-ahead log.

Authoritative vector values live in core `Bytes` columns of `table` datasets.
Approximate indexes are derived physical projections materialized from each
range's Raft log with explicit freshness watermarks
([11-indexes-schema.md](11-indexes-schema.md#vector-indexes),
[14-storage.md](14-storage.md#engines)).

This spec grows with the dialect. An operation, operator or index option is
implemented only after its row in [Operations](#operations) gives its class,
compares, writes and errors.

## Conformance

Three checks define conformance, in this order of authority:

1. **Differential exact search against pgvector on Postgres.** A generator in
   `basisdb-vectortest` runs DDL, writes, casts, exact k-nearest-neighbor
   queries, filtered queries, joins, tie cases and invalid inputs over
   `vector`, `halfvec` and `bit` columns on BasisDB and on PostgreSQL with
   pgvector, and stops at the first difference in returned rows, tie order or
   error codes. Distance results match IEEE 754 `float8` values within 1 ULP
   for square roots and bit-for-bit for sums and popcounts.
2. **Approximate recall against exact search on ann-benchmarks.** Approximate
   HNSW indexes are measured against BasisDB's own exact search at the same
   snapshot `s` on standard `ann-benchmarks` datasets (Aumüller, Bernhardsson
   and Faithfull 2020): `sift-128-euclidean` (L2), `glove-100-angular`
   (cosine), `nytimes-256-angular` (cosine and inner product), `halfvec`
   quantizations of those corpora, and binary-quantized corpora for Hamming and
   Jaccard.
3. **Native API parity and cross-dialect fault checks.** Every native API call
   returns the same rows, exact distances and typed errors as the equivalent
   SQL statement at the same snapshot. Vectors written through either surface
   read as core `Bytes` through other dialects, writes from every dialect honor
   the column's vector rules, and online backfills stay consistent under
   concurrent writes and crashes.

Recall is measured, not guaranteed. For a query set `Q` and cutoff `k` (default
`k = 10` and `k = 100`), exact search at snapshot `s` defines the `k`-th
smallest exact distance `d_k(q)` for each query `q` in `Q`. A row returned by
approximate search counts as a hit when its exact distance at `s` is at most
`d_k(q) + 1e-6`, matching `ann-benchmarks` tie handling. Mean `Recall@k` is the
average of `hits(q) / k` across `Q`. Every recall report publishes the dataset
name and cardinality, vector type and metric, `m`, `ef_construction`,
`ef_search`, `iterative_scan`, `k`, mean `Recall@k`, p50/p95/p99 latency,
queries per second, build time, index memory, hardware, topology, durability
mode and consistency mode.

A construct outside the supported core returns SQLSTATE `0A000`
(`feature_not_supported`) on SQL and `UNSUPPORTED` on the native API. It never
approximates silently.

## Levels

Vectors grows in levels, and each level's exit needs only that level and the
ones before it.

| Level | Adds | Exit |
|---|---|---|
| 1. Types and exact search | `vector(d)`, `halfvec(d)` and `bit(d)` columns, text and binary casts, distance operators (`<->`, `<#>`, `<=>`, `<~>`, `<%>`), helper functions, exact k-NN scan and exact filtered search | The differential exact-search suite matches pgvector on Postgres across all three types, all five operators, filters, `NULL`s and error codes |
| 2. HNSW indexes | `CREATE INDEX ... USING hnsw` with all eight operator classes, `m` and `ef_construction`, `hnsw.ef_search`, freshness watermark gating, exact distance recomputation at `s`, and online backfill while writes continue | Every HNSW query at `s` returns only live rows at `s` with exact distances under concurrent writes and crashes, and `ann-benchmarks` reports Recall@10 at least 0.95 on `sift-128-euclidean` and at least 0.90 on `glove-100-angular` |
| 3. Filtered search and iterative scan | Filtered HNSW search with ordinary `WHERE` predicates, selective B-tree pre-filtering, `hnsw.iterative_scan` (`off`, `relaxed_order`, `strict_order`), `hnsw.max_scan_tuples`, `hnsw.scan_mem_multiplier` and partial HNSW indexes (`WHERE`) | Filtered HNSW search matches exact predicate evaluation on every returned row, returns up to `k` matching rows under iterative scan, and publishes measured Recall@10 across 1% to 50% selectivity |
| 4. Native API and scale | Native Connect/gRPC `VectorService`, batch upsert through intents ([08-transactions.md](08-transactions.md#intents)), multi-range parallel fan-out with coordinator top-k merge, follower reads at closed timestamps and index retirement GC | Native clients match SQL exact and HNSW answers at shared snapshots on a multi-range cluster under concurrent writes, range splits and node restarts |

## Types

Every vector column declares a fixed positive dimension `d`. Undeclared
dimension columns (`vector` or `halfvec` without `(d)`, and `bit varying` or
`varbit`) return `0A000` on SQL and `INVALID_ARGUMENT` on the native API.
Unparameterized `bit` follows PostgreSQL as `bit(1)`.

| Vector type | Core value | Catalog type | Encoding and limits |
|---|---|---|---|
| `vector(d)` | `Bytes` | `bytes` | `4 * d` bytes of packed little-endian IEEE 754 `f32`, finite only, `-0.0` canonicalized to `+0.0`, `1 <= d <= 16000` |
| `halfvec(d)` | `Bytes` | `bytes` | `2 * d` bytes of packed little-endian IEEE 754 `f16`, finite only, `-0.0` canonicalized to `+0.0`, `1 <= d <= 16000` |
| `bit(d)` | `Bytes` | `bytes` | `ceil(d / 8)` bytes of `d` bits packed MSB-first per byte, unused trailing bits zeroed, `1 <= d <= 64000` |

This extends the core type embedding table
([07-sql-kv-unification.md](07-sql-kv-unification.md)) under `Bytes`:

| Value kind | Vectors dialect |
|---|---|
| `Bytes` | `vector(d)` as packed little-endian `f32`, `halfvec(d)` as packed little-endian `f16`, `bit(d)` as MSB-first packed bits with trailing zeros |

The column's `dialect` map in the dataset description records `{ vector: "f32"
| "f16" | "bit", dim: d }`. Because every element is finite, `-0.0` maps to
`+0.0` and unused trailing bits of `bit(d)` are zero, two vectors of the same
column are semantically equal if and only if their core `Bytes` values are
bytewise equal. The embedding into `Bytes` is therefore strictly injective.

Vectors are never keys. A vector column cannot appear in `PRIMARY KEY`,
`UNIQUE` or B-tree secondary indexes, and attempting to do so returns `0A000`
(`INVALID_ARGUMENT` on the native API). Because vectors are never keys, their
embedding requires injectivity only and never order preservation. Equality (`=`
and `<>`) between two vectors of the same type and dimension evaluates
bytewise in the dialect's logical level. Lexicographic ordering (`<`, `<=`, `>`,
`>=`) on raw vector columns returns `0A000`.

### Cross-Dialect Reads and Writes

Vector columns live in `table` datasets under the shared tenant catalog
(`t/<tenant>/c/<database>/<schema>/<name>`), with row values stored at
`t/<tenant>/d/<id>/r/<primary key>`.

- **Other dialects reading vector columns.** Key-value, document and analytics
  dialects read vector columns through their `bytes` catalog type, receiving
  the exact packed little-endian or MSB-first byte string.
- **Any dialect writing vector columns.** Every insert, update or delete lowers
  through the shared dataset-write path (contract 6 of
  [07-sql-kv-unification.md](07-sql-kv-unification.md#the-lowering-contract)).
  The write path checks the column's `dialect` rule, verifies exact byte
  length, rejects `NaN`, infinities and non-zero trailing bits, and
  canonicalizes `-0.0` to `+0.0`.

### Distance Operators and Helper Functions

All distance operators return `DOUBLE PRECISION` (`Float`). Accumulation for
`vector` and `halfvec` runs in `f64`. Any `NULL` operand returns SQL `NULL`.
Operands with different dimensions return `22000` (`INVALID_ARGUMENT`). Mixing
`vector` and `halfvec` without an explicit cast returns `42883`.

| Operator | Metric | Types | Definition | Edge cases |
|---|---|---|---|---|
| `<->` | Euclidean (L2) | `vector(d)`, `halfvec(d)` | `sqrt(sum((a_i - b_i)^2))` | Exact `0.0` for equal vectors |
| `<#>` | Negative inner product | `vector(d)`, `halfvec(d)` | `-sum(a_i * b_i)` | Negated so `ASC` finds maximum inner product |
| `<=>` | Cosine distance | `vector(d)`, `halfvec(d)` | `1 - sum(a_i * b_i) / (norm(a) * norm(b))` | Returns `NaN` when either vector is all-zero |
| `<~>` | Hamming distance | `bit(d)` | `popcount(a XOR b)` | Exact integer count as `f64` |
| `<%>` | Jaccard distance | `bit(d)` | `1 - popcount(a AND b) / popcount(a OR b)` | Returns `0.0` when both vectors are all-zero |

Named functions mirror the operators: `l2_distance`, `inner_product` (positive
dot product), `cosine_distance`, `hamming_distance` and `jaccard_distance`.
Core helper functions are `vector_dims`, `l2_norm`, `l2_normalize`, `subvector`
and `binary_quantize`, plus explicit casts between `vector(d)`, `halfvec(d)`,
`real[]`, `double precision[]` and `text`. Values larger than the blob
threshold (32 KiB, [14-storage.md](14-storage.md#the-log-is-the-write-ahead-log))
store as content-addressed blobs transparently.

## Operations

Every operation falls into one of the core model's seven classes
([07-sql-kv-unification.md](07-sql-kv-unification.md)): `Point read`,
`Range read`, `Create`, `Replace`, `Mutate`, `Delete` and
`Read-dependent write`. Vector columns are atomic `Bytes` values, so no vector
operation uses `Mutate`. Every table operation reads the dataset's catalog
entry (`t/<tenant>/c/<database>/<schema>/<name>`) and description
(`t/<tenant>/d/<id>`) at its snapshot and compares both at the versions read.

| Operation (SQL / Native) | Class | Compares, besides catalog entry and description | Writes |
|---|---|---|---|
| `CREATE TABLE` / `CreateTable` | `Create` | Catalog entry absent, `t/<tenant>/next` and schema entry unchanged | Catalog entry, incremented `t/<tenant>/next` and description with vector column metadata |
| `INSERT` / `Insert` | `Create` | Each new primary key absent, plus unique-index absence and referenced parent keys when declared | Rows under `t/<tenant>/d/<id>/r/<pk>` and synchronous secondary index entries |
| `INSERT ... ON CONFLICT DO UPDATE` / `Upsert` | `Read-dependent write` | Each target primary key at the version read (absent included), plus unique-index and foreign-key compares | Resulting rows and synchronous secondary index diffs |
| `UPDATE` by pinned primary key / `Update` | `Replace` | Each pinned primary key at the version read (absent included), plus unique-index and foreign-key compares | Resulting rows and synchronous secondary index diffs |
| `UPDATE`, `DELETE` by scan | `Read-dependent write` | Matched and index-read rows at versions read, new primary keys absent, and unchanged since `s` over scanned row or index ranges | Resulting rows, vacated key deletes and synchronous secondary index diffs |
| `DELETE` by pinned primary key / `Delete` | `Delete` | Pinned primary key at version read, plus child foreign-key range unchanged since `s` when referenced | Deletes row key and synchronous secondary index entries |
| `SELECT` by primary key / `Get` | `Point read` | None outside `BEGIN`, or unchanged since `s` on the row key inside `BEGIN` | None |
| Exact k-NN `SELECT` / `Search(EXACT)` | `Range read` | None outside `BEGIN`, or unchanged since `s` over scanned row or index ranges inside `BEGIN` | None |
| Approximate HNSW `SELECT` / `Search(APPROXIMATE)` | `Range read` | None outside `BEGIN`, or unchanged since `s` over the dataset's row range inside `BEGIN` | None |
| `CREATE INDEX ... USING hnsw` / `CreateIndex` | `Read-dependent write` | Description at version read, index name unused, column matches operator class, and descriptor still `Validating` at publication | Updates `indexes` in `t/<tenant>/d/<id>` through `Declared -> Backfilling -> Validating -> Readable` |
| `DROP INDEX` / `DropIndex` | `Replace` | Description at version read and index exists in `indexes` | Transitions index descriptor to `Retiring` and removes its active name in `t/<tenant>/d/<id>` |
| Catalog query / `DescribeIndex` | `Point read` | None outside `BEGIN`, or unchanged since `s` on the description key inside `BEGIN` | None |

HNSW graph updates are never synchronous writes in a user's row transaction.
They materialize asynchronously from committed Raft log entries into each
range's derived vector projection.

| Outcome | SQLSTATE | Native error |
|---|---|---|
| A compare fails because another write landed | `40001` serialization failure | `ABORTED` |
| The commit's outcome is unknown | `40003` statement completion unknown | `UNKNOWN` |
| The snapshot fell below the history kept | `40001` serialization failure | `ABORTED` |
| The request's deadline passed | `57014` query canceled | `DEADLINE_EXCEEDED` |
| A primary or unique key is already taken | `23505` unique violation | `ALREADY_EXISTS` |
| A `NOT NULL` column receives `NULL` | `23502` not-null violation | `INVALID_ARGUMENT` |
| A table or index is absent from the catalog | `42P01` or `42704` | `NOT_FOUND` |
| A table or index name is already taken | `42P07` duplicate table | `ALREADY_EXISTS` |
| Vector dimensions do not match column or operand | `22000` data exception | `INVALID_ARGUMENT` |
| Invalid syntax, `NaN`, `Infinity` or `halfvec` overflow | `22P02` or `22003` | `INVALID_ARGUMENT` |
| Invalid dimension bound or index option value | `22023` invalid parameter value | `INVALID_ARGUMENT` |
| Operator class does not match the column type | `42804` datatype mismatch | `INVALID_ARGUMENT` |
| `CREATE INDEX` or `DROP INDEX` inside `BEGIN` | `25001` active SQL transaction | `FAILED_PRECONDITION` |
| Write exceeds one log entry before intents land | `54000` program limit exceeded | `RESOURCE_EXHAUSTED` |
| Result buffer exceeds 100,000 rows (`k + offset`) | `54000` program limit exceeded | `RESOURCE_EXHAUSTED` |
| Range quorum unavailable or projection cannot resolve `s` | `57P03` cannot connect now | `UNAVAILABLE` |
| Construct, operator, index method or setting outside core | `0A000` feature not supported | `UNSUPPORTED` |

## Plans

Every search runs at one snapshot `s` across every range it touches
([01-mvcc.md](01-mvcc.md#snapshots-across-ranges-and-engines)). Exact search
defines the ground-truth result set: rows that exist at `s`, satisfy every
`WHERE` predicate in the dialect's logical level, and are ordered by
`(exact_distance ASC, primary_key ASC)` with `NaN` distances sorting last and
`NULL` vector rows sorted last by SQL `NULLS LAST` rules.

### Approximate Indexes as Derived Projections

An HNSW index (Malkov and Yashunin 2018) is a derived physical projection
maintained per range from that range's Raft log
([11-indexes-schema.md](11-indexes-schema.md#vector-indexes),
[14-storage.md](14-storage.md#engines)). The range manifest names each
projection's immutable graph files, its applied log index and its freshness
watermark `w`. No HNSW projection keeps a write-ahead log of its own.

Each node in an HNSW projection stores `(primary_key, vector_bytes, t_ins,
t_del)`, where `t_ins` is the commit revision that wrote the vector and `t_del`
is the commit revision that replaced or deleted it (or unset while live).
Layer assignment uses a deterministic hash of `(index_id, primary_key, t_ins)`
so rebuilds assign identical levels. At freshness watermark `w`, the set of
nodes with `t_ins <= w` and (`t_del` unset or `t_del > w`) contains **exactly**
the non-`NULL` vectors of the authoritative rows at revision `w` (filtered by
the index's partial `WHERE` predicate when declared). Projection compaction
drops nodes with `t_del` at or below the range's garbage-collection watermark
and repairs neighbor lists into new immutable files swapped atomically into the
manifest.

### Online Backfill

Index creation follows the fenced lifecycle of
[11-indexes-schema.md](11-indexes-schema.md#online-backfill):

```text
Declared -> Backfilling -> Validating -> Readable -> Retiring
```

1. Commit the index descriptor in `t/<tenant>/d/<id>` in state `Declared` with
   fence timestamp `t_fence`, target column field, operator class, optional
   partial predicate, `m` (default `16`, range `2..=100`) and `ef_construction`
   (default `64`, range `4..=1000`, requiring `ef_construction >= 2 * m`).
2. Writes continue uninterrupted at and after `t_fence`. Each range records
   committed mutations in its Raft log as usual.
3. Transition to `Backfilling`. Each range scans its authoritative rows at
   snapshot `t_fence`, builds the initial HNSW graph segment, and persists
   durable progress checkpoints so a crash resumes rather than restarting.
4. Tail the Raft log from `t_fence` through a high-water revision `t_catchup`,
   applying inserts, vector replacements and deletes in commit-revision order
   so an older backfill entry never overwrites a newer write.
5. Transition to `Validating`. Check that the projection's live node count and
   order-independent digest of `(primary_key, sha256(vector_bytes))` at
   `t_catchup` equal the authoritative rows at `t_catchup`.
6. Commit `Readable` with the publication timestamp. No query may use the index
   before `Readable`. A failed or dropped backfill transitions to `Retiring`
   and its files are swept once no active manifest or read references them.

### Planner Rules and Freshness Gating

A search at snapshot `s` may select an HNSW projection only when all of the
following hold:

1. The request permits approximation: in SQL, `ORDER BY <col> <op> <query> ASC
   LIMIT k` (with optional `OFFSET`) matching the index's column and operator
   class, or in the native API, `mode = APPROXIMATE` or `mode = AUTO`.
2. The query vector is non-`NULL` and finite, and non-zero for cosine distance.
3. The index is `Readable` at `s`, and its partial `WHERE` predicate (if any)
   is implied by the query's `WHERE` predicate.
4. For every touched range, the projection's freshness watermark satisfies
   `w >= s`, and its retained history covers `s`.

When a range's projection lags `s` (`w < s`), the node waits up to its catch-up
budget (bounded by the request deadline) for the applier to advance `w` to `s`.
If the projection does not resolve `s` in time, is not `Readable`, or has
compacted past `s`, the range runs an exact scan over its authoritative sorted
runs at `s` instead of reading a stale graph.

The planner chooses between exact scan, pre-filtered exact scan and HNSW
traversal in this order:

1. **Exact required or no usable index.** Scan via any matching primary-key or
   B-tree secondary index ([16-sql.md](16-sql.md#plans)), evaluate `WHERE` in
   the logical level, compute exact `f64` distances and retain a bounded top
   `k + offset` heap.
2. **Selective B-tree pre-filter.** When a `WHERE` predicate uses a primary-key
   or B-tree secondary index whose matched row count is at most
   `hnsw.ef_search`, score those rows directly by exact distance at `s`.
3. **HNSW traversal with exact verification.** Traverse the fresh HNSW graph at
   snapshot `s`, visiting only nodes visible at `s` (`t_ins <= s` and `t_del`
   unset or `t_del > s`), with search queue width `hnsw.ef_search` (default
   `40`, range `1..=1000`). For each candidate primary key, fetch the
   authoritative row at `s`, verify existence and every `WHERE` predicate in
   the dialect's logical level, and recompute the exact `f64` distance from the
   authoritative vector before adding the row to the top-`k` heap.

When `WHERE` filters out candidates during HNSW traversal:

- With `hnsw.iterative_scan = off` (default), traversal stops after the initial
  `ef_search` beam and returns the matching rows found (which may be fewer than
  `k`).
- With `hnsw.iterative_scan = relaxed_order` or `strict_order`, traversal
  resumes from the unexpanded frontier until it gathers `k + offset` matching
  rows, exhausts the reachable graph, or reaches `hnsw.max_scan_tuples`
  (default `20000`) or `work_mem * hnsw.scan_mem_multiplier` (default `1`).
  Under `relaxed_order`, expansion stops as soon as `k + offset` matching rows
  are collected, and those rows are returned sorted by exact distance. Under
  `strict_order`, expansion continues until no unvisited frontier candidate can
  have a smaller distance than the `(k + offset)`-th matching row, matching
  pgvector's strict iterative scan.

Across multiple ranges, the coordinator dispatches the search at snapshot `s`
to every non-pruned range (using follower reads when closed timestamps allow,
[06-sharding-partitioning.md](06-sharding-partitioning.md#follower-reads)),
receives each range's top `k + offset` verified hits with exact distances, and
merges them by `(exact_distance ASC, primary_key ASC)`.

## Transactions

Every transaction is serializable
([08-transactions.md](08-transactions.md#guarantees)). A standalone write or
DDL statement runs as one serializable transaction and retries `40001`
(`ABORTED`) until its deadline before acknowledging. A standalone search runs
as a read-only snapshot transaction at `now().latest` with commit-wait
([01-mvcc.md](01-mvcc.md#reads)), seeing every write acknowledged before it
started.

Inside an interactive `BEGIN` to `COMMIT` block
([08-transactions.md](08-transactions.md#interactive-transactions)):

- A search on a table with uncommitted writes in the same transaction runs an
  exact scan overlaying the transaction's write buffer onto snapshot `s`, so
  read-your-own-writes holds without mutating shared HNSW projections.
- Any HNSW search on an unmodified table records an `unchanged since s` compare
  over the dataset's row range so a concurrent closer vector conflicts at
  `COMMIT` instead of producing a phantom.
- `CREATE INDEX` and `DROP INDEX` return `25001` inside `BEGIN` because online
  backfill commits multiple lifecycle transitions outside the user's
  transaction.

## Surfaces and Protocol

### pgvector-Compatible SQL

BasisDB serves vector SQL over the PostgreSQL wire protocol
([16-sql.md](16-sql.md#protocol)), simple and extended, with text and binary
formats. Vector types and operators are built in. `CREATE EXTENSION [IF NOT
EXISTS] vector` is accepted as a no-op so existing migrations run unchanged,
while other extensions still return `0A000`.

- **Wire encodings.** Text input accepts `'[1.5, -2.0, 0]'` for `vector` and
  `halfvec` and `'10110'` for `bit`. Binary Postgres wire format matches
  pgvector (big-endian dimension header and elements on the wire), translated
  at the protocol boundary to and from core little-endian `Bytes`.
- **Index DDL.** `CREATE INDEX [CONCURRENTLY] [IF NOT EXISTS] <name> ON
  <table> USING hnsw (<col> <opclass>) [WITH (m = <int>, ef_construction =
  <int>)] [WHERE <pred>]` and `DROP INDEX [CONCURRENTLY] [IF EXISTS] <name>`.
  `CONCURRENTLY` is accepted because all vector index builds and drops are
  online.
- **Operator classes.** `vector_l2_ops`, `vector_ip_ops`, `vector_cosine_ops`,
  `halfvec_l2_ops`, `halfvec_ip_ops`, `halfvec_cosine_ops`, `bit_hamming_ops`
  and `bit_jaccard_ops`.
- **Session settings.** `SET`, `SET LOCAL`, `SHOW` and `RESET` accept
  `hnsw.ef_search`, `hnsw.iterative_scan`, `hnsw.max_scan_tuples` and
  `hnsw.scan_mem_multiplier`. Any unknown `hnsw.*` or `ivfflat.*` setting
  returns `0A000`.
- **Catalog views.** `pg_type`, `pg_am`, `pg_opclass`, `pg_index` and
  `pg_indexes` expose built-in vector types and HNSW indexes for ORMs and
  migration tools.

### Native API

BasisDB exposes `basisdb.vector.v1.VectorService` over Connect/gRPC with TLS
and client token authentication (optional on loopback in local mode). Requests
pass and receive packed little-endian `f32`/`f16` or MSB-first `bit` bytes
directly without text parsing:

- `CreateTable` and `DropTable` manage tables with typed scalar and vector
  columns in the shared tenant catalog.
- `Upsert`, `Insert`, `Update`, `Delete` and `Get` read and write rows through
  the shared dataset-write path, enforcing every column and table constraint.
- `Search` accepts table name, vector column, metric (`L2`, `INNER_PRODUCT`,
  `COSINE`, `HAMMING`, `JACCARD`), query bytes, `k`, optional `offset`,
  optional structured filter predicate (`=`, `<>`, `<`, `<=`, `>`, `>=`, `IN`,
  `IS NULL`, `IS NOT NULL`, `AND`, `OR`, `NOT` over scalar columns), search
  `mode` (`EXACT`, `APPROXIMATE`, `AUTO`), `ef_search`, `iterative_scan`,
  `max_scan_tuples` and optional snapshot revision. It returns hits `(primary_key,
  exact_distance, columns)`, `snapshot_revision` and `index_used`.
- `CreateIndex`, `DescribeIndex` and `DropIndex` manage HNSW projections and
  expose lifecycle state, `t_fence`, freshness watermark `w` and indexed node
  count.

## Out of Scope

These are outside the vector core and return `0A000` on SQL and `UNSUPPORTED`
on the native API:

- IVF indexes (`USING ivfflat`), `ivfflat.*` session settings, and internal
  product or scalar quantization inside the index engine (deferred until a
  memory benchmark shows `halfvec` and `bit` HNSW graphs cannot meet a workload
  budget)
- Sparse vectors (`sparsevec`), undeclared-dimension vector columns, and
  dimensions past the limits in [Types](#types)
- Vector columns in `PRIMARY KEY`, `UNIQUE` or B-tree indexes, and
  lexicographic comparisons (`<`, `<=`, `>`, `>=`) on raw vector columns
- Vector arithmetic (`+`, `-`, `*`, `||`) and vector aggregates (`AVG`, `SUM`)
- Distance metrics outside L2, inner product, cosine, Hamming and Jaccard (such
  as L1 / Manhattan `<+>`)
- Expression HNSW indexes (such as indexing `col::halfvec(d)` or
  `binary_quantize(col)` instead of a stored column)
- Full-text BM25 hybrid scoring, learned rerankers and in-database embedding
  generation
- Bounded-staleness reads that serve an HNSW projection whose watermark `w` is
  below the query snapshot `s`

## Properties

| Invariant | Property | Where | Status |
|---|---|---|---|
| Conformance 1 | Exact vector search matches pgvector on Postgres | `tests/vectors/diff.sh` | pending |
| Conformance 2 | Approximate HNSW recall is measured against exact search on ann-benchmarks | `tests/vectors/recall.sh` | pending |
| Conformance 3 | Native vector API matches SQL results and errors at the same snapshot | `tests/vectors/native.sh` | pending |
| Contract 1 | Vector columns embed injectively as core Bytes with dimension in the description | `basisdb-vectortest` property | pending |
| Contract 3 | A refused vector statement or RPC writes nothing | cluster driver | pending |
| Contract 6 | Any dialect writing a vector column enforces dimension and finite encoding or is refused | cluster driver | pending |
| Projection watermark | An HNSW projection at its watermark holds exactly the authoritative vectors at that revision | `basisdb-vector` property | pending |
| Freshness gating | A search at a snapshot uses an HNSW projection only when fresh at that snapshot | cluster driver | pending |
| Result exactness | Every approximate search result exists at the snapshot, satisfies all predicates and carries its exact distance | cluster driver | pending |
| Online backfill | An HNSW index backfills and validates under concurrent writes and crashes without serving before publication | cluster driver | pending |

## Rationale and Rejected Alternatives

**HNSW alone instead of HNSW plus IVF.** HNSW needs no separate k-means
training step, absorbs incremental inserts and deletes as Raft log entries
apply, and sits ahead of IVF on the recall-latency curve across
`ann-benchmarks`. IVF adds centroid training, distribution drift and a second
compaction format. `halfvec` (2x smaller) and `bit` (32x smaller) cover memory
reduction without a second index engine. IVF remains deferred until a
reproducible benchmark justifies it, and the projection descriptor already
leaves room for a training version
([11-indexes-schema.md](11-indexes-schema.md#vector-indexes)).

**Packed little-endian `Bytes` instead of a new core `Value` variant or
`List<Float>`.** A `List` of `Float` spends a type tag and eight bytes per
coordinate, defeating SIMD distance kernels and tripling storage size. A new
core `Value` variant forces every storage engine and dialect to handle another
primitive even though vectors are never keys. Fixed-width `Bytes` with column
metadata in `dialect` is injective, zero-copy for SIMD kernels and readable as
bytes by every dialect.

**Recomputing exact distances from authoritative rows.** Graph-cached distances
can drift from updated rows or quantized links and cannot prove visibility at
snapshot `s`. Verifying each candidate against the authoritative row at `s` and
recomputing its exact `f64` distance isolates approximation strictly to
candidate selection, never to visibility, filter compliance or distance values.

**Failing back to exact scan instead of querying a stale projection.** Reading
a graph at `w < s` silently drops recent committed writes and violates snapshot
consistency. Waiting briefly for `w >= s` or falling back to exact scan at `s`
keeps the consistency contract intact under bursty ingestion.

## References

- Yu. A. Malkov and D. A. Yashunin, "Efficient and Robust Approximate Nearest
  Neighbor Search Using Hierarchical Navigable Small World Graphs", IEEE
  Transactions on Pattern Analysis and Machine Intelligence 42(4), 2020
  (arXiv:1603.09320, 2018).
- A. Kane, "pgvector: Open-source vector similarity search for Postgres",
  https://github.com/pgvector/pgvector.
- M. Aumüller, E. Bernhardsson and A. Faithfull, "ANN-Benchmarks: A
  Benchmarking Tool for Approximate Nearest Neighbor Algorithms", Information
  Systems 87, 2020.
- H. Jégou, M. Douze and C. Schmid, "Product Quantization for Nearest Neighbor
  Search", IEEE Transactions on Pattern Analysis and Machine Intelligence
  33(1), 2011.
