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
   `vector`, `halfvec` and `bit` columns (within supported dimension bounds) on
   BasisDB and on PostgreSQL with pgvector. It stops at the first difference in
   error codes, `bit` distances (bit-for-bit), `vector` and `halfvec` distances
   beyond `f32` reduction tolerance (matching identically on `Infinity` and
   `NaN` overflow and clamped cosine bounds), or row and tie order on queries
   whose distinct distances are separated above that tolerance.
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
`varbit`) return `0A000` on SQL and `UNSUPPORTED` on the native API.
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
(`UNSUPPORTED` on the native API). Because vectors are never keys, their
embedding requires injectivity only and never order preservation. Equality (`=`
and `<>`) between two vectors of the same type compares dimensions and then
bytes in the dialect's logical level, returning `false` for `=` and `true` for
`<>` when dimensions differ. Lexicographic ordering (`<`, `<=`, `>`, `>=`) on
raw vector columns returns `0A000`.

### Cross-Dialect Reads and Writes

Vector columns live in `table` datasets under the shared tenant catalog
(`t/<tenant>/c/<database>/<schema>/<name>`), with descriptions at
`t/<tenant>/d/<id>` and row values at `t/<tenant>/d/<id>/r/<primary key>`.
These store as the typed tuples `(tenant, 1, database, schema, name)`,
`(tenant, 2, id)` and `(tenant, 2, id, 0, primary key...)`.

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

All distance operators return `DOUBLE PRECISION` (`Float`). Matching pgvector,
`vector` and `halfvec` distance kernels (`<->`, `<#>`, `<=>`) accumulate
element products and squared differences in `f32` before widening to `f64`,
preserving `f32` overflow to `Infinity` or `NaN`. `vector_norm` and `l2_norm`
accumulate in `f64`. Any `NULL` operand returns SQL `NULL`. Distance operands
with different dimensions return `22000` (`INVALID_ARGUMENT`). As in pgvector,
`vector` casts implicitly to `halfvec` (failing with `22003` on `f16`
overflow) and `halfvec` casts to `vector` on assignment or explicit cast.
Mixing `bit` with `vector` or `halfvec` returns `42883`.

| Operator | Metric | Types | Definition | Edge cases |
|---|---|---|---|---|
| `<->` | Euclidean (L2) | `vector(d)`, `halfvec(d)` | `sqrt(sum((a_i - b_i)^2))` | Exact `0.0` for equal vectors, `+Infinity` on `f32` sum overflow |
| `<#>` | Negative inner product | `vector(d)`, `halfvec(d)` | `-sum(a_i * b_i)` | Negated so `ASC` finds maximum inner product, `Infinity` or `NaN` on `f32` overflow |
| `<=>` | Cosine distance | `vector(d)`, `halfvec(d)` | `1 - clamp(sum(a_i * b_i) / sqrt(sum(a_i^2) * sum(b_i^2)), -1.0, 1.0)` | Returns `NaN` when either vector is all-zero or `f32` overflow produces `NaN` |
| `<~>` | Hamming distance | `bit(d)` | `popcount(a XOR b)` | Exact integer count as `f64` |
| `<%>` | Jaccard distance | `bit(d)` | `1 - popcount(a AND b) / popcount(a OR b)` | Returns `1.0` when `popcount(a AND b) = 0`, including when both vectors are all-zero |

Named functions mirror the operators: `l2_distance`, `inner_product` (positive
dot product), `cosine_distance`, `hamming_distance` and `jaccard_distance`.
Core helper functions on `vector` and `halfvec` are `vector_dims`,
`vector_norm(vector)`, `l2_norm(halfvec)`, `l2_normalize`, `subvector` and
`binary_quantize`. `bit(d)` uses PostgreSQL's built-in `bit_length`, `length`
and `substring`. Casts
follow pgvector: `integer[]`, `real[]`, `double precision[]` and `numeric[]`
cast to `vector(d)` and `halfvec(d)`, `vector(d)` and `halfvec(d)` cast to
`real[]`, and all three vector types cast to and from `text`. Values larger
than the blob threshold (32 KiB,
[14-storage.md](14-storage.md#the-log-is-the-write-ahead-log)) store as
content-addressed blobs transparently.

## Operations

Every operation falls into one of the core model's seven classes
([07-sql-kv-unification.md](07-sql-kv-unification.md)): `Point read`,
`Range read`, `Create`, `Replace`, `Mutate`, `Delete` and
`Read-dependent write`. Vector columns are atomic `Bytes` values, so no vector
operation uses `Mutate`. Every write on an existing table reads the dataset's
catalog entry (`t/<tenant>/c/<database>/<schema>/<name>`) and description
(`t/<tenant>/d/<id>`) at its snapshot and compares both at the versions read.
When a SQL write resolves an unqualified table name along `search_path`, it
also compares any earlier absent schema or catalog entries checked during
resolution. A write that reads any other table from a source query, join,
subquery or foreign-key check compares that table's resolved catalog entry,
description and earlier absent `search_path` entries the same way, plus
`unchanged since s` over every key and range it reads. Inside `BEGIN`, every
table read records `unchanged since s` over the resolved catalog entry,
description and any earlier absent `search_path` entries it checked. Standalone
read-only operations read at one snapshot with no compares.

| Operation (SQL / Native) | Class | Compares, besides catalog entry and description | Writes |
|---|---|---|---|
| `CREATE TABLE` / `CreateTable` | `Read-dependent write` | Schema entry `t/<tenant>/c/<database>/<schema>` exists at version read, schema catalog range unchanged since `s` and schema table descriptions at versions read (verifying `<name>` is unused by any catalog entry or active index in `<schema>`), `t/<tenant>/next` unchanged (absent included), and any referenced parent table's catalog entry and description at versions read | Catalog entry, incremented `t/<tenant>/next` and description `t/<tenant>/d/<id>` with vector column metadata |
| `DROP TABLE` / `DropTable` | `Read-dependent write` | Tenant catalog range `[(tenant, 1), (tenant, 2))` unchanged since `s` and every other table's description `t/<tenant>/d/<other_id>` at version read after verifying at `s` that none references `id` | Deletes catalog entry and range-deletes `[(tenant, 2, id), (tenant, 2, id + 1))`. Applying that deletion retires the dataset's per-range HNSW projections in each range's manifest for GC once no active snapshot references them |
| `INSERT ... VALUES` (no subquery or `ON CONFLICT`) / `Insert` | `Create` | Each new primary key absent, plus unique-index absence and referenced parent keys when declared | Rows under `t/<tenant>/d/<id>/r/<pk>` and synchronous secondary index entries |
| `INSERT ... ON CONFLICT` (`DO NOTHING` or `DO UPDATE`) / `Upsert` | `Read-dependent write` | Each target primary key and conflict-target or declared unique key (and any matched row) at the version read (absent included), each new primary key outside matched keys absent, unique-index and foreign-key compares, plus catalog entry, description, earlier absent `search_path` entries and `unchanged since s` over any read source or subquery keys and ranges | Resulting inserted or updated rows (none for `DO NOTHING` or unmatched `DO UPDATE` conflicts), vacated primary key deletes and synchronous secondary index diffs |
| `UPDATE` by pinned primary key (primary key unchanged, no subquery, join or cascading foreign key) / `Update` | `Replace` | Each pinned primary key at the version read (absent included), plus unique-index and foreign-key compares | Resulting rows (empty when unmatched) and synchronous secondary index diffs |
| `INSERT ... SELECT`, primary-key-changing `UPDATE`, `UPDATE` or `DELETE` by scan, or DML with subqueries, joins or cascading foreign keys | `Read-dependent write` | Matched and index-read rows at versions read (absent included for pinned keys), new primary keys outside matched keys absent, unique-index absence and foreign-key compares, plus catalog entry, description, earlier absent `search_path` entries and `unchanged since s` over every scanned, source, joined or subquery row or index key and range read | Resulting rows (empty when unmatched), deleted or vacated primary keys and synchronous secondary index diffs |
| `DELETE` by pinned primary key (no subquery, join or cascading foreign key) / `Delete` | `Delete` | Pinned primary key at version read (absent included), plus child foreign-key range unchanged since `s` when referenced and matched | Deletes row key and synchronous secondary index entries (none when absent or unmatched) |
| `SELECT` by primary key / `Get` | `Point read` | None outside `BEGIN`, or unchanged since `s` on the row key inside `BEGIN` | None |
| Exact k-NN `SELECT` / `Search(EXACT)` | `Range read` | None outside `BEGIN`, or unchanged since `s` over every row key and every row or index range read inside `BEGIN` | None |
| Approximate HNSW `SELECT` / `Search(APPROXIMATE \| AUTO)` | `Range read` | None outside `BEGIN`, or unchanged since `s` over the dataset's row range and any other key or range read inside `BEGIN` | None |
| `CREATE INDEX ... USING hnsw` / `CreateIndex` | `Read-dependent write` | At `Declared`: schema catalog range unchanged since `s` and schema table descriptions at versions read after verifying at `s` that `<name>` is unused in `<schema>` (or none when `IF NOT EXISTS` finds `<name>` already taken at `s`). At each later step: none beyond catalog entry and description at versions read (verified at `s` to hold the expected prior state, `Validating` at publication) | Commits separate lifecycle transitions updating `indexes` in `t/<tenant>/d/<id>` through `Declared -> Backfilling -> Validating -> Readable` (or none when `IF NOT EXISTS` finds `<name>` already taken) |
| `DROP INDEX` / `DropIndex` | `Read-dependent write` | For SQL name resolution: inspected schema entries at versions read (absent included), inspected schema catalog ranges unchanged since `s`, and inspected table descriptions at versions read, plus target catalog entry and `t/<tenant>/d/<id>` at versions read after verifying at `s` that the active index exists (or none when `IF EXISTS` finds no active index at `s`) | Transitions index descriptor to `Retiring` and removes its active name in `t/<tenant>/d/<id>` (or none when `IF EXISTS` finds no active index) |
| `DescribeIndex` | `Point read` | None | None |
| SQL catalog query (`pg_type`, `pg_am`, `pg_opclass`, `pg_index`, `pg_indexes`) | `Range read` | None outside `BEGIN`, or unchanged since `s` over every catalog and description range read inside `BEGIN` | None |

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
| A `CHECK` constraint evaluates to `false` | `23514` check violation | `INVALID_ARGUMENT` |
| A foreign-key constraint is violated, or `DROP TABLE` has referencing foreign keys | `23503` or `2BP01` | `FAILED_PRECONDITION` |
| A table, schema or index is absent from the catalog | `42P01`, `3F000` or `42704` | `NOT_FOUND` |
| A table or index name is already taken | `42P07` duplicate table | `ALREADY_EXISTS` |
| Dimension mismatch on distance or `vector` or `halfvec` input, empty `vector` or `halfvec`, `NaN`, `Infinity`, or non-zero trailing bits on raw `Bytes` input | `22000` data exception | `INVALID_ARGUMENT` |
| `bit(d)` input or implicit cast bit-length mismatch (including empty `''`) | `22026` string data length mismatch | `INVALID_ARGUMENT` |
| Array cast to `vector` or `halfvec` contains `NULL` | `22004` null value not allowed | `INVALID_ARGUMENT` |
| Invalid text or binary wire representation, or `vector` or `halfvec` numeric overflow | `22P02`, `22P03` or `22003` | `INVALID_ARGUMENT` |
| Dimension typmod `< 1`, `vector` or `halfvec` typmod `> 16000`, or invalid index or session option | `22023` invalid parameter value | `INVALID_ARGUMENT` |
| Incompatible vector types or undefined operator | `42883` undefined function | `INVALID_ARGUMENT` |
| Operator class does not match the column type, or partial index predicate is not boolean | `42804` datatype mismatch | `INVALID_ARGUMENT` |
| Non-`IMMUTABLE` function or operator, aggregate or window function in partial index predicate | `42P17`, `42803` or `42P20` | `INVALID_ARGUMENT` |
| `CREATE INDEX` or `DROP INDEX` inside `BEGIN` | `25001` active SQL transaction | `FAILED_PRECONDITION` |
| Write exceeds one log entry before intents land, or dynamic vector exceeds 16,000 dimensions | `54000` program limit exceeded | `RESOURCE_EXHAUSTED` |
| Result buffer exceeds 100,000 rows (`k + offset`) | `54000` program limit exceeded | `RESOURCE_EXHAUSTED` |
| Range quorum unavailable or authoritative store cannot resolve `s` | `57P03` cannot connect now | `UNAVAILABLE` |
| Construct, operator, index method or setting outside core | `0A000` feature not supported | `UNSUPPORTED` |

## Plans

Every search runs at one snapshot `s` across every range it touches
([01-mvcc.md](01-mvcc.md#snapshots-across-ranges-and-engines)). Exact search
defines the ground-truth result set: rows that exist at `s`, satisfy every
`WHERE` predicate in the dialect's logical level, and are ordered by
`(exact_distance ASC, primary_key ASC)`. `NaN` distances sort after `+Infinity`
and before SQL `NULL`, which sorts last under SQL `NULLS LAST` rules.

### Approximate Indexes as Derived Projections

An HNSW index (Malkov and Yashunin 2018) is a derived physical projection
maintained per range from that range's Raft log
([11-indexes-schema.md](11-indexes-schema.md#vector-indexes),
[14-storage.md](14-storage.md#engines)). The range manifest names each
projection's immutable graph files, its applied log index and its freshness
watermark `w`. A projection's freshness watermark `w` never exceeds the range's
resolved timestamp ([01-mvcc.md](01-mvcc.md#resolved-timestamps)). No HNSW
projection keeps a write-ahead log of its own.

A row is indexable when its vector column is non-`NULL`, satisfies the index's
immutable partial `WHERE` predicate if declared, and has non-zero L2 norm for
cosine operator classes (`vector_cosine_ops` and `halfvec_cosine_ops`),
matching pgvector. Each node in an HNSW projection stores `(primary_key,
vector_bytes, t_ins, t_del)`, where `t_ins` is the commit revision that made
the row indexable with that vector and `t_del` is the commit revision that
replaced the vector, removed indexability, or deleted the row (or unset while
live). Layer assignment uses a deterministic hash of `(index_id, primary_key,
t_ins)` so rebuilds assign identical levels. At freshness watermark `w`, the
set of nodes in the range's key span with `t_ins <= w` and (`t_del` unset or
`t_del > w`) contains **exactly** the range's indexable authoritative rows at
revision `w`. Projection compaction drops out-of-span nodes and nodes with
`t_del` at or below the range's garbage-collection watermark and repairs
neighbor lists into new immutable files swapped atomically into the manifest.

### Online Backfill

Index creation follows the fenced lifecycle of
[11-indexes-schema.md](11-indexes-schema.md#online-backfill):

```text
Declared -> Backfilling -> Validating -> Readable -> Retiring
```

1. Register a bounded-expiry protected timestamp at a current snapshot `t_prot`
   in each range's `Manifest.protected`
   ([01-mvcc.md](01-mvcc.md#garbage-collection),
   [14-storage.md](14-storage.md#the-manifest)), renewing it periodically until
   catch-up completes, and then commit the index descriptor in
   `t/<tenant>/d/<id>` in state `Declared` with fence timestamp
   `t_fence >= t_prot`, target column field, operator class, optional partial
   predicate, `m` (default `16`, range `2..=100`) and `ef_construction`
   (default `64`, range `4..=1000`, requiring `ef_construction >= 2 * m`).
   Protecting every range before committing `Declared` ensures garbage
   collection retains versions at and above `t_fence`.
2. Writes continue uninterrupted at and after `t_fence`. Each range records
   committed mutations in its Raft log and sorted runs as usual.
3. Transition to `Backfilling`. Each range scans its indexable authoritative
   rows at snapshot `t_fence`, builds the initial HNSW graph segment, and
   persists durable progress checkpoints so a transient crash resumes rather
   than restarting.
4. Consume each range's MVCC change stream
   ([01-mvcc.md](01-mvcc.md#change-streams)) from `t_fence` through a resolved
   high-water revision `t_catchup`, advancing the range's protected timestamp
   as checkpoints commit. Consuming the change stream survives Raft log
   truncation and snapshot installs, applies inserts, vector replacements,
   indexability changes and deletes in resolved-timestamp order so an older
   backfill entry never overwrites a newer write, and hands off to the live
   projection applier at `t_catchup`.
5. Transition to `Validating`. Check in each range that the projection's live
   in-span node count and order-independent digest of
   `(primary_key, sha256(vector_bytes))` at `t_catchup` equal the range's
   indexable authoritative rows at `t_catchup`.
6. Commit `Readable` with the publication timestamp and release the backfill's
   protected timestamps. No query may use the index before `Readable`. A
   transient failure stays unreadable and resumes from durable checkpoints
   ([11-indexes-schema.md](11-indexes-schema.md#online-backfill)). If a
   prolonged outage lets a protection expire and any range returns `Compacted`
   for `t_fence`, a checkpoint or `t_catchup`, the backfill discards its
   partial segments, registers a fresh protected timestamp on every range,
   updates `t_fence` in `t/<tenant>/d/<id>` in state `Backfilling`, and
   restarts. A canceled or dropped backfill releases its protected timestamps,
   transitions to `Retiring`, and has its files swept once no active manifest
   or read references them.

### Planner Rules and Freshness Gating

A search at snapshot `s` may select an HNSW projection only when all of the
following hold:

1. The request permits approximation: in SQL, `ORDER BY <col> <op> <query> ASC
   NULLS LAST LIMIT k` (where `ASC NULLS LAST` is the default, commuted
   `<query> <op> <col>` is accepted, and `OFFSET` is optional) matching the
   index's column and operator class, or in the native API, `mode =
   APPROXIMATE` or `mode = AUTO`.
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
   the logical level, compute exact distances and retain a bounded top
   `k + offset` heap.
2. **Selective B-tree pre-filter.** When a `WHERE` predicate uses a primary-key
   or B-tree secondary index whose matched row count is at most
   `hnsw.ef_search`, evaluate any remaining `WHERE` predicates in the logical
   level and score the matching rows directly by exact distance at `s`.
3. **HNSW traversal with exact verification.** Traverse the fresh HNSW graph at
   snapshot `s` with search queue width `hnsw.ef_search` (default `40`, range
   `1..=1000`). Traversal steps through all graph nodes as routing hops while
   counting toward `ef_search` and emitting as candidates only nodes in the
   range's key span that are visible at `s` (`t_ins <= s` and (`t_del` unset or
   `t_del > s`)). For each candidate primary key, fetch the authoritative row
   at `s`, verify existence and every `WHERE` predicate in the dialect's
   logical level, and recompute the exact distance from the authoritative
   vector before adding the row to the top `k + offset` heap.

When the initial `ef_search` beam yields fewer than `k + offset` matching rows
(because `WHERE` filters out candidates or `k + offset > hnsw.ef_search`):

- With `hnsw.iterative_scan = off` (default), traversal stops after the initial
  `ef_search` beam and returns the matching rows found (which may be fewer than
  `k`).
- With `hnsw.iterative_scan = relaxed_order` or `strict_order`, traversal
  resumes from the unexpanded frontier until it gathers `k + offset` matching
  rows, exhausts the reachable graph, or reaches `hnsw.max_scan_tuples`
  (default `20000`, range `1..=2147483647`) or `work_mem *
  hnsw.scan_mem_multiplier` (`real`, default `1.0`, range `1.0..=1000.0`).
  Under `relaxed_order`, expansion accepts closer candidates discovered in
  later batches, stops as soon as `k + offset` matching rows are collected, and
  returns them sorted by exact distance. Under `strict_order`, matching
  pgvector's strict iterative scan, candidates stream in monotonically
  non-decreasing distance order across iterations by discarding any
  later-iteration candidate whose exact distance is strictly less than the last
  emitted distance, stopping once `k + offset` matching rows are emitted or the
  tuple or memory budget is reached.

Across multiple ranges, the coordinator dispatches the search at snapshot `s`
to every non-pruned range (using follower reads when closed timestamps allow,
[06-sharding-partitioning.md](06-sharding-partitioning.md#follower-reads)).
For a single-table search without grouping or `DISTINCT`, each range returns
its top `k + offset` verified hits with exact distances and the coordinator
merges them by `(exact_distance ASC, primary_key ASC)`. When a join, grouping
or `DISTINCT` sits above an HNSW scan, each range streams verified candidates
to the coordinator instead of truncating at `k + offset`.

## Transactions

Every transaction is serializable
([08-transactions.md](08-transactions.md#guarantees)). A standalone write or
single-step DDL statement runs as one serializable transaction and retries
`40001` (`ABORTED`) until its deadline before acknowledging, while
`CREATE INDEX` commits each lifecycle transition as its own serializable
transaction. A standalone search runs as a read-only snapshot transaction at
`now().latest` with commit-wait ([01-mvcc.md](01-mvcc.md#reads)), seeing every
write acknowledged before it started.

Inside an interactive `BEGIN` to `COMMIT` block
([08-transactions.md](08-transactions.md#interactive-transactions)):

- A search on a table with uncommitted writes in the same transaction runs an
  exact scan overlaying the transaction's write buffer onto snapshot `s`, so
  read-your-own-writes holds without mutating shared HNSW projections.
- Any HNSW search on an unmodified table records an `unchanged since s` compare
  over the dataset's row range and any other key or range read so a concurrent
  closer vector or joined-row update conflicts at `COMMIT` instead of producing
  a phantom.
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
  `halfvec` and `'10110'` for `bit`. Binary Postgres wire format encodes
  `vector(d)` and `halfvec(d)` as big-endian `(int16 dim, int16 unused = 0)`,
  refusing `unused != 0` with `22000`, followed by `d` big-endian `f32` or
  `f16` elements translated to and from core little-endian `Bytes`. It encodes
  `bit(d)` in PostgreSQL `varbit` wire format: a big-endian `int32` bit length
  `d` (rejecting negative or out-of-range lengths with `22P03` and typmod
  mismatches with `22026`) followed by `ceil(d / 8)` MSB-first bytes with
  unused trailing bits masked to zero as in `bit_recv`. Explicit SQL casts
  `::bit(d)` truncate or zero-pad on the right as in PostgreSQL.
- **Index DDL.** `CREATE INDEX [CONCURRENTLY] [[IF NOT EXISTS] <name>] ON
  <table> USING hnsw (<col> <opclass>) [WITH (m = <int>, ef_construction =
  <int>)] [WHERE <pred>]` and `DROP INDEX [CONCURRENTLY] [IF EXISTS] <name>`.
  `CONCURRENTLY` is accepted because all vector index builds and drops are
  online. A partial index `<pred>` must be an `IMMUTABLE` boolean expression
  over `<table>`'s columns alone without subqueries, aggregates or window
  functions (refusing subqueries with `0A000`, non-boolean expressions with
  `42804`, non-`IMMUTABLE` functions or operators with `42P17`, and aggregates
  or window functions with `42803` or `42P20`, as in PostgreSQL).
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
operate on `table` datasets (refusing other catalog dataset kinds with
`UNSUPPORTED`) and pass and receive packed little-endian `f32`/`f16` or
MSB-first `bit` bytes directly without text parsing:

- `CreateTable` and `DropTable` manage tables with typed scalar and vector
  columns in the shared tenant catalog.
- `Upsert`, `Insert`, `Update`, `Delete` and `Get` read and write rows through
  the shared dataset-write path, enforcing every column and table constraint.
- `Search` accepts table name, vector column, metric (`L2`, `INNER_PRODUCT`,
  `COSINE`, `HAMMING`, `JACCARD`), query bytes, `k`, optional `offset`,
  optional structured filter predicate (`=`, `<>`, `<`, `<=`, `>`, `>=`, `IN`,
  `IS NULL`, `IS NOT NULL`, `AND`, `OR`, `NOT` over scalar columns), search
  `mode` (`EXACT`, `APPROXIMATE`, `AUTO`), `ef_search`, `iterative_scan`,
  `max_scan_tuples` and optional snapshot revision. It returns hits
  `(primary_key, exact_distance, columns)` ordered by `(exact_distance ASC,
  primary_key ASC)` (using negative inner product `-sum(a_i * b_i)` for
  `INNER_PRODUCT` to match `<#>`), `snapshot_revision` and `index_used`.
- `CreateIndex`, `DescribeIndex` and `DropIndex` manage HNSW projections (with
  optional deterministic scalar partial predicates over the table's columns) and
  expose lifecycle state, `t_fence`, freshness watermark `w` and indexed node
  count.

## Out of Scope

These are outside the vector core and return `0A000` on SQL and `UNSUPPORTED`
on the native API:

- IVF indexes (`USING ivfflat`), `ivfflat.*` session settings, and internal
  product or scalar quantization inside the index engine (deferred until a
  memory benchmark shows `halfvec` and `bit` HNSW graphs cannot meet a workload
  budget)
- Sparse vectors (`sparsevec`), undeclared-dimension vector columns (`vector`,
  `halfvec`, `bit varying`, `varbit`), and `bit(d)` columns with `d > 64000`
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
| Projection watermark | An HNSW projection's live in-span nodes at its watermark hold exactly the range's indexable authoritative vectors at that revision | `basisdb-vector` property | pending |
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
recomputing its exact distance isolates approximation strictly to
candidate selection, never to visibility, filter compliance or distance values.

**Falling back to exact scan instead of querying a stale projection.** Reading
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
