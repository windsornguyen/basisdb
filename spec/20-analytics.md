# Analytics

BasisDB's analytics dialect executes ClickHouse SQL over columnar projections
with snapshot consistency against transactional writes
([12-implementation-roadmap.md](12-implementation-roadmap.md)). Analytics is one
dialect over the core model and shared catalog
([07-sql-kv-unification.md](07-sql-kv-unification.md)). The dialect defines
statement semantics and row shapes, never storage layout. Columnar segments
derive from core values as physical projections
([14-storage.md](14-storage.md#engines)), never as a private storage format.

The dialect supports insert-only ingest of rows and JSON and analytical
queries. Queries include `SELECT` with `WHERE`, `GROUP BY`, `HAVING`,
`ORDER BY`, and `LIMIT BY`. They cover aggregates (`count`, `sum`, `avg`, `min`,
`max`, `uniq`, `uniqExact`, `quantile`, `argMin`, `argMax`, `groupArray`),
approximate and exact distinct counts, window functions, array functions, and
date functions.

This spec grows with the dialect. Each statement requires a row in
[Statements](#statements) naming its class, compares, writes, and errors before
implementation starts.

## Conformance

Analytics conforms to ClickHouse across three checks, in this order of
authority. Any construct outside the supported set returns ClickHouse error code
`48` (`NOT_IMPLEMENTED`). The dialect never approximates an unsupported
construct.

1. **ClickHouse on random data.** A differential generator runs every supported
   statement, type, expression, aggregate, and window function on BasisDB and
   ClickHouse over the same dataset. It stops at the first difference. Exact
   constructs return the same rows and errors as ClickHouse. Approximate
   functions (`uniq`, `quantile`) match ClickHouse where ClickHouse is exact.
   Above that threshold, they stay within ClickHouse's documented error bounds.
2. **ClickBench.** All 43 ClickBench queries over the `hits` schema return the
   same rows as ClickHouse on the same data.
3. **JSONBench.** All 5 JSONBench queries over the JSONBench event dataset
   return the same rows as ClickHouse on the same data.

## Levels

Analytics ships in four levels. Each level's exit requires only that level and
earlier levels.

| Level | Adds | Exit |
|---|---|---|
| 1. Ingest and scans | `CREATE DATABASE`, `DROP DATABASE`, `CREATE TABLE`, `DROP TABLE`, insert-only `INSERT INTO` for rows and JSON, every type in [Types](#types), `SELECT` with `WHERE`, projections, `ORDER BY`, `LIMIT`, `OFFSET`, date and array scalar functions, and columnar projections fresh at the snapshot | The differential generator passes on DDL, ingest, types, scalar expressions, filters, and sorts against ClickHouse. A transactional SQL write reads the same at the next snapshot |
| 2. Aggregates and JSON | `GROUP BY`, `HAVING`, `LIMIT BY`, `DISTINCT`, `count`, `sum`, `avg`, `min`, `max`, `uniq`, `uniqExact`, `quantile`, `argMin`, `argMax`, `groupArray`, JSON path extraction over `table` and `documents` datasets, and vectorized columnar execution | All 5 JSONBench queries match ClickHouse on the same data. The differential generator passes on grouped and ungrouped aggregates |
| 3. Analytical SQL | Window functions (`OVER` with `PARTITION BY`, `ORDER BY`, and frame clauses), subqueries, CTEs (`WITH`), `UNION ALL`, `UNION DISTINCT`, inner and left joins, and large-batch ingest through intents ([08-transactions.md](08-transactions.md#intents)) | All 43 ClickBench queries match ClickHouse on the same data. The differential generator passes on window functions, CTEs, subqueries, and joins |
| 4. Protocol and scale | ClickHouse HTTP and native TCP protocols, streaming formats (`Native`, `JSONEachRow`, `JSONAsObject`, `TabSeparated`, `CSV`, `ArrowStream`), `system.databases`, `system.tables`, and `system.columns`, `SET` limits, distributed columnar scans, and follower reads | Official ClickHouse clients run ClickBench, JSONBench, and the differential suite unchanged over HTTP and native TCP against a multi-range cluster under concurrent transactional writes |

## Types

Analytics maps each supported ClickHouse type to a core `Value` and a catalog
type so every dialect reads analytics tables without private codecs. Each
column's `dialect` map records its exact ClickHouse type, modifiers, time zone,
enum codes, and `LowCardinality` hint. A row is a `Map` from each column's
`field` to its value, omitting fields whose value is SQL `NULL`.

| ClickHouse type | Core value | Catalog type |
|---|---|---|
| `Int8`..`Int64`, `UInt8`..`UInt32` | `Int`, write checks width and sign range | `int` |
| `UInt64` | `Decimal`, scale 0, write checks `[0, 2^64 - 1]` | `decimal` |
| `Float64`, `Float32` | `Float`, write rounds `Float32` to IEEE 754 binary32 (`±Infinity` on overflow) | `float` |
| `Decimal(P, S)`, `Decimal32/64/128(S)` | `Decimal`, write truncates toward zero to scale `S` and checks precision (`0 <= S <= P`, `1 <= P <= 38`) | `decimal` |
| `Bool` | `Bool` | `bool` |
| `String`, `LowCardinality(String)`, `LowCardinality(Nullable(String))`, `Enum8`, `Enum16` | `Str`, write checks valid UTF-8 and enum labels | `text` |
| `FixedString(N)` | `Bytes`, write checks length `<= N` and zero-pads to `N` | `bytes` |
| `UUID` | `Bytes`, 16 bytes in big-endian RFC 9562 byte order, prints as 36 lowercase characters | `uuid` |
| `Date`, `Date32` | `Int`, days since the Unix epoch, write checks range | `date` |
| `DateTime`, `DateTime64(p)` (with optional `tz`) | `Int`, UTC microseconds since the Unix epoch, `p <= 6`, write checks range | `timestamp` |
| `JSON` | `Map` of nested `Bool`, `Int`, finite `Float`, `Decimal`, `Str`, `List` (allowing `Null` elements), or `Map` | `json` |
| `Array(T)`, `Array(Nullable(T))` | `List`, stores `Null` for a `NULL` element only when the element type is nullable | `list<T>` |

### Nullability, JSON, and Validation

Columns default to `not_null: true`. `Nullable(T)` sets `not_null: false` when
`T` is not `Array`, `JSON`, or `LowCardinality`. `LowCardinality(Nullable(String))`
sets `not_null: false`. Wrapping `Array`, `JSON`, or `LowCardinality` in
`Nullable` returns `43` (`ILLEGAL_TYPE_OF_ARGUMENT`), matching ClickHouse.

A `JSON` column accepts only JSON objects. Non-objects return `117`
(`INCORRECT_DATA`). On write, a `JSON` column omits object keys whose value is
JSON `null`. On read, it treats `Null` map entries from other dialects as
absent. It retains `Null` elements inside JSON arrays.

Untyped `JSON` subcolumn expressions (`col.path`) evaluate in analytics's
logical level and result formats as runtime `Dynamic` values over the supported
`JSON` value variants. Absent paths return `NULL`. Typed extraction
(`col.path.:T`) and casts (`col.path::T`) target types in [Types](#types).

Non-UTF-8 bytes in `String` return `117` (`INCORRECT_DATA`). `JSON`, `Array`,
and nullable columns cannot appear in `ORDER BY` or `PRIMARY KEY` of a
`CREATE TABLE`.

The following types return `48` (`NOT_IMPLEMENTED`):

- Declared `Dynamic` columns and casts to `Dynamic`
- `Decimal256` and `Decimal(P, S)` with `P > 38`
- `DateTime64` with `p > 6`
- Nested `Array(Array(T))` and `Array(JSON)`
- `Int128`, `Int256`, `UInt128`, and `UInt256`
- `Tuple`, `Map`, `Nested`, `Variant`, `IPv4`, `IPv6`, `Geo`, and
  `AggregateFunction`

### Ordering and Comparisons

Analytics never compares values of two different ClickHouse types through a core
compare. Enum and `UUID` ordering stays in analytics's logical level because
core storage order differs from ClickHouse order. Analytics stores enum labels
as `Str`, while ClickHouse orders enums by numeric code. Analytics stores
`UUID` in RFC 9562 byte order, while ClickHouse orders its second 8-byte half
before its first. `UInt64` sorts in numeric order via `Decimal` key encoding,
while its columnar projection packs 64-bit unsigned integers.

### Cross-Dialect Reads

Analytics shares the `public` schema with SQL ([16-sql.md](16-sql.md)) so both
dialects address the same tables through one catalog layout. Analytics maps
`<database>.<table>` to the typed catalog tuple
`(tenant, 1, database, "public", table)`
(`t/<tenant>/c/<database>/public/<table>`). Analytics tables use
`kind: "table"`. They store their description at `(tenant, 2, id)`
(`t/<tenant>/d/<id>`) and their core `Map` rows under the typed tuple
`(tenant, 2, id, 0, key...)` (`t/<tenant>/d/<id>/r/<key>`).

- **SQL reading analytics.** SQL reads analytics tables through their catalog
  types: `UInt64` as `NUMERIC`, `FixedString` as `BYTEA`, and `JSON` without
  `Float` values as `JSONB`. Scanning a `table` dataset `JSON` row that holds
  `Float` returns SQLSTATE `0A000` ([16-sql.md](16-sql.md#types)). SQL refuses a
  `String` or `Array(String)` containing a NUL byte with SQLSTATE `22021`. It
  refuses a `JSON` string containing a NUL byte with SQLSTATE `22P02`. On an
  analytics `INSERT` into a SQL table, the shared dataset-write path enforces
  SQL's `dialect` rules. It refuses `Float` values in SQL `JSONB` columns and
  NUL bytes in SQL text or JSON columns with `117` (`INCORRECT_DATA`).
- **Key-value and document dialects reading analytics.** Each row reads as a
  core `Map` projected through the description's column names. SQL `NULL` values
  appear as absent fields.
- **Object dialect reading analytics.** The object dialect refuses analytics
  tables with its typed error because a `table` dataset is not an object bucket.
- **Analytics reading SQL.** Analytics ignores foreign `dialect` metadata on
  reads ([07-sql-kv-unification.md](07-sql-kv-unification.md#the-catalog)).
  Scalar catalog types map to `Int64`, `Float64`, `String` (for `text`), `Bool`,
  `UUID`, `Date32`, and `DateTime64(6, 'UTC')`. Analytics wraps each in
  `Nullable` when `not_null` is `false`. A `not_null: true` `json` column maps
  to `JSON`. A `not_null: true` `list<T>` column maps to `Array(Nullable(T))`
  for any supported scalar `T`, because SQL arrays allow `NULL` elements.
  Selecting a foreign `decimal`, `time`, `interval`, or `bytes` column returns
  `48` (`NOT_IMPLEMENTED`). Selecting a `list<T>` with an unsupported element
  type `T`, or a `not_null: false` `json` or `list<T>` column, returns `48`
  (`NOT_IMPLEMENTED`). Scanning a row whose `json` value is not a `Map` returns
  `48` (`NOT_IMPLEMENTED`). Reading a SQL `date` outside
  `[1900-01-01, 2299-12-31]` or `timestamp` outside
  `[1900-01-01 00:00:00, 2299-12-31 23:59:59.999999]` UTC returns `321`
  (`VALUE_IS_OUT_OF_RANGE_OF_DATA_TYPE`). Two-part names address only tables in
  `public`. Addressing a table outside `public` returns `60` (`UNKNOWN_TABLE`).
- **Analytics reading `documents`.** A `documents` dataset binds as a table with
  one `JSON` column named `data`. That column holds each document `Map` whole,
  including its key fields such as `data._id`. Scanning a document that is not a
  `Map`, or that contains `Bytes` or non-finite `Float`, returns `48`
  (`NOT_IMPLEMENTED`). JSON path expressions read from the columnar leaf
  projection.
- **Analytics reading key-value or object datasets.** Any dataset whose `kind`
  is neither `table` nor `documents` returns `48` (`NOT_IMPLEMENTED`).

## Statements

Every analytical statement lowers to a typed core transaction with explicit
compares. Every `table` write routes through the shared dataset-write path
([07-sql-kv-unification.md](07-sql-kv-unification.md#the-lowering-contract)).
Shared lowering enforces SQL `type`, `not_null`, `dialect`, `CHECK`,
unique-index, and foreign-key rules on analytics inserts into SQL tables. It
enforces analytics column bounds on SQL writes into analytics tables.

### Catalog Compares and Write Rules

`INSERT INTO`, `DROP TABLE`, and every table statement inside `BEGIN` read the
dataset's catalog entry `(tenant, 1, database, "public", table)` and description
`(tenant, 2, id)` at their snapshot. They compare both at the versions read so a
concurrent `DROP`, `RENAME`, or `ALTER` fails the statement instead of acting on
a changed table.

- **Dataset kind.** `INSERT INTO` and `DROP TABLE` require `kind: "table"` and
  return `48` (`NOT_IMPLEMENTED`) on any other dataset kind.
- **Foreign keys on drop.** `DROP TABLE` returns `469` (`VIOLATED_CONSTRAINT`)
  when another table in `database` declares a foreign key referencing `id`.
- **Unsupported mutations.** `UPDATE`, `DELETE`, `ALTER TABLE`, `TRUNCATE`, and
  `OPTIMIZE` return `48` (`NOT_IMPLEMENTED`). Row mutations on a shared table
  run through SQL ([16-sql.md](16-sql.md#statements)). Their committed log
  entries update the columnar projection.
- **Unique constraints.** On a table with a unique primary key or unique index,
  `INSERT` checks the snapshot and batch first. An existing or duplicated key
  returns `469` (`VIOLATED_CONSTRAINT`), so only a concurrent writer triggers
  `650` (`SERIALIZATION_ERROR`).
- **Interactive writes.** An interactive transaction that writes commits at
  `COMMIT` as a `Read-dependent write`. It checks every read recorded since
  `BEGIN`.
- **Batch and key limits.** Until intents land at level 3, an `INSERT` larger
  than one log entry ([14-storage.md](14-storage.md#limits)) returns `158`
  (`TOO_MANY_ROWS`) or `307` (`TOO_MANY_BYTES`). `CREATE TABLE` returns `48`
  (`NOT_IMPLEMENTED`) when its fixed-width `ORDER BY` key cannot fit within the
  1,280-byte user-key limit ([14-storage.md](14-storage.md#keys)). `INSERT`
  returns `48` (`NOT_IMPLEMENTED`) when an encoded row or secondary-index user
  key exceeds 1,280 bytes.
- **Predicate evaluation.** Analytics evaluates expressions and `WHERE` predicates
  in its logical level using ClickHouse's nullability and coercion rules, never
  as core compares.

### Row Keys and Clustering

An analytics table's `ORDER BY (k1, ...)` defines a non-unique clustering key,
not a unique primary key. Analytics and SQL writes share one key layout so both
dialects allow duplicate sort keys on these tables.

The table description leaves `primary_key` empty and records the clustering
fields in `clustering_key` (empty for `ORDER BY tuple()`). For any `table`
dataset with an empty `primary_key`, the shared dataset-write path keys each row
by the typed tuple `(tenant, 2, id, 0, k1, ..., row_id)` using `clustering_key`.
When `clustering_key` is empty or absent, it keys each row by
`(tenant, 2, id, 0, row_id)`.

- `INSERT` generates a fresh version-4 16-byte `Bytes` UUID as `row_id`.
- `UPDATE` keeps the row's existing `row_id`.
- When an `UPDATE` changes any `clustering_key` field, the write path deletes
  the vacated row key and updates every secondary index entry referencing that
  row key.
- SQL treats `clustering_key` as a non-unique prefix for range scans, never as a
  unique constraint or pinned primary-key point lookup.

### Statement Lowering

| Statement | Class | Compares, besides the table's catalog entry and description (for `INSERT INTO`, `DROP TABLE`, and `BEGIN`) | Writes |
|---|---|---|---|
| `CREATE DATABASE` | `Create` | `(tenant, 1, database)` does not exist | `(tenant, 1, database)` and `(tenant, 1, database, "public")` |
| `DROP DATABASE` | `Read-dependent write` | `(tenant, 1, database)` exists at the version read, and the `(tenant, 1, database, ...)` prefix is unchanged since the snapshot | Deletes `(tenant, 1, database)` and its `(tenant, 1, database, ...)` subtree, and range-deletes each discovered dataset's `(tenant, 2, id)` description and `(tenant, 2, id, ...)` subtree |
| `CREATE TABLE` | `Read-dependent write` | `(tenant, 1, database, "public", table)` does not exist, `(tenant, 1, database, "public")` exists at the version read, and `(tenant, 0)` is unchanged | `(tenant, 1, database, "public", table)`, incremented `(tenant, 0)`, and `(tenant, 2, id)` description with columnar projection metadata |
| `DROP TABLE` | `Read-dependent write` | No other table in `database` declares a foreign key referencing `id`, the `(tenant, 1, database, ...)` prefix is unchanged since the snapshot, and each other `table` dataset's `(tenant, 2, other_id)` description matches the version read | Deletes `(tenant, 1, database, "public", table)` and range-deletes `(tenant, 2, id)` and its `(tenant, 2, id, ...)` subtree |
| `INSERT INTO` (rows or JSON) | `Create` | Each new row's `(tenant, 2, id, 0, ...)` key does not exist, plus unique-index absence and referenced parent keys at the versions read when the description declares them | Each row under `(tenant, 2, id, 0, ...)`, and each secondary-index entry `(tenant, 2, id, index_id, ...)` when declared |
| `SELECT` outside `BEGIN` | `Range read` | None | None |
| `SELECT` inside `BEGIN` | `Range read` | "Unchanged since the snapshot" over every key range and catalog entry read, checked at `COMMIT` | None |
| `SHOW DATABASES`, `SHOW TABLES` | `Range read` | None outside `BEGIN`. Inside `BEGIN`, "unchanged since the snapshot" over `(tenant, 1, ...)` for `SHOW DATABASES`, or over `(tenant, 1, database)`, `(tenant, 1, database, "public")`, and `(tenant, 1, database, "public", ...)` for `SHOW TABLES` | None |
| `DESCRIBE TABLE` | `Point read` | None outside `BEGIN`. Inside `BEGIN`, "unchanged since the snapshot" on `(tenant, 1, database, "public", table)` and `(tenant, 2, id)` | None |

### Errors

| Outcome | ClickHouse error code |
|---|---|
| A compare fails because another write commits | `650` `SERIALIZATION_ERROR` |
| The commit's outcome is unknown | `319` `UNKNOWN_STATUS_OF_INSERT` or `659` `UNKNOWN_STATUS_OF_TRANSACTION` |
| A statement, `COMMIT`, or `ROLLBACK` runs in a failed or inactive transaction, or a transaction begins inside an active one | `649` `INVALID_TRANSACTION` |
| The snapshot falls below retained history | `650` `SERIALIZATION_ERROR` |
| The deadline or `max_execution_time` expires | `159` `TIMEOUT_EXCEEDED` |
| The client cancels the query | `394` `QUERY_WAS_CANCELLED` |
| A non-`Nullable` column receives `NULL` | `349` `CANNOT_INSERT_NULL_IN_ORDINARY_COLUMN` |
| A write or `DROP TABLE` violates a `CHECK`, unique, or foreign-key constraint | `469` `VIOLATED_CONSTRAINT` |
| A type wrapper or argument is illegal (such as `Nullable(Array(...))`) | `43` `ILLEGAL_TYPE_OF_ARGUMENT` |
| Input fails type checking or parsing | `53` `TYPE_MISMATCH` or `117` `INCORRECT_DATA` |
| A value overflows its declared type | `407` `DECIMAL_OVERFLOW` (for `Decimal`) or `321` `VALUE_IS_OUT_OF_RANGE_OF_DATA_TYPE` |
| A database or table is absent from the catalog | `81` `UNKNOWN_DATABASE` or `60` `UNKNOWN_TABLE` |
| `CREATE` names an existing database or table | `82` `DATABASE_ALREADY_EXISTS` or `57` `TABLE_ALREADY_EXISTS` |
| An `INSERT` exceeds one log entry before intents land, or a query exceeds `max_rows_to_read` or `max_bytes_to_read` | `158` `TOO_MANY_ROWS` or `307` `TOO_MANY_BYTES` |
| A query exceeds `max_memory_usage` | `241` `MEMORY_LIMIT_EXCEEDED` |
| The node cannot reach a required range quorum | `285` `TOO_FEW_LIVE_REPLICAS` |
| A query has invalid syntax | `62` `SYNTAX_ERROR` |
| A write or DDL statement arrives over HTTP `GET` | `164` `READONLY` |
| A statement, type, engine, setting, function, or key size is outside the core | `48` `NOT_IMPLEMENTED` |

## Plans

Every `SELECT` binds to an analytical plan and runs at one snapshot `s` across
every range it touches
([01-mvcc.md](01-mvcc.md#snapshots-across-ranges-and-engines)). Columnar
segments materialize from each range's Raft log with commit timestamps and
delete marks ([14-storage.md](14-storage.md#engines)). A columnar scan at `s`
applies MVCC visibility and sees every transactional write at or below `s`. A
reference row-at-a-time evaluator defines every operator's semantics. A
vectorized operator replaces it only when it returns the same rows.

### Operators and Functions

- **Plan operators:** scan, filter, projection, join, aggregate, having, window,
  sort, `LIMIT BY`, and `LIMIT`/`OFFSET`
- **Aggregates:** `count`, `sum`, `avg`, `min`, `max`, `uniq`, `uniqExact`,
  `quantile`, `argMin`, `argMax`, and `groupArray`
- **Window functions:** `row_number`, `rank`, `dense_rank`, `lagInFrame`,
  `leadInFrame`, and core aggregates over `PARTITION BY`, `ORDER BY`, and `ROWS`
  or `RANGE` frames
- **Array functions:** `length`, `empty`, `has`, `hasAll`, `hasAny`, `indexOf`,
  `arrayJoin`, `arrayMap`, `arrayFilter`, `arrayDistinct`, `arraySort`,
  `arraySlice`, `arrayConcat`, `arrayFlatten`, and `arrayReduce`
- **Date functions:** `toYear`, `toMonth`, `toDayOfMonth`, `toDayOfWeek`,
  `toHour`, `toMinute`, `toSecond`, `toDate`, `toDateTime`, `toStartOfInterval`,
  `toStartOfDay`, `toStartOfHour`, `toStartOfMinute`, `toStartOfMonth`,
  `dateDiff`, `date_diff`, `dateAdd`, `dateSub`, `DATE_TRUNC`, `extract`,
  `toUnixTimestamp`, `fromUnixTimestamp64Micro`, and `formatDateTime`
- **String and JSON functions:** the string and JSON extraction functions
  ClickBench and JSONBench use

### Scan Execution

The planner runs scans in this order:

1. Prune unused columns. Prune columnar segments using ClickHouse-ordered column
   min/max metadata. Prune ranges by sort-key bounds only on `table` datasets.
   On `Enum8`, `Enum16`, and `UUID` key components, apply only equality
   predicates for range pruning and stop inequality pruning at the first such
   component. Evaluate predicates on `documents` datasets in analytics's logical
   level.
2. When a range's columnar projection has applied the entry that resolved `s`,
   run vectorized filters and partial aggregates on its columnar segments. When
   the projection lags `s`, wait for it to resolve `s` or scan the range's
   authoritative sorted runs at `s` once the range has resolved `s`
   ([01-mvcc.md](01-mvcc.md#snapshots-across-ranges-and-engines)).
3. When a dataset lacks a readable columnar projection
   ([11-indexes-schema.md](11-indexes-schema.md#online-backfill)), scan its
   authoritative sorted runs at `s`.
4. Merge partial states at the coordinator, then run `HAVING`, window functions,
   `ORDER BY`, `LIMIT BY`, and `LIMIT`/`OFFSET`.

Reads may run on followers that have resolved `s` and hold the required segments
([06-sharding-partitioning.md](06-sharding-partitioning.md#follower-reads)).

## Transactions

Every analytical transaction is serializable
([08-transactions.md](08-transactions.md#guarantees)). BasisDB promotes weaker
supported isolation requests to serializable because serializability satisfies
every guarantee those modes permit.

### Statement and Session Lifecycle

- **Standalone writes.** A standalone `INSERT` or DDL statement runs as one
  serializable transaction. BasisDB retries it on `650` (`SERIALIZATION_ERROR`)
  until the deadline before acknowledging.
- **Standalone reads.** A standalone `SELECT` runs as a read-only snapshot
  transaction at `now().latest` with commit-wait
  ([01-mvcc.md](01-mvcc.md#reads)). It sees every write acknowledged before it
  starts.
- **Interactive transactions.** Explicit `BEGIN TRANSACTION` (or
  `START TRANSACTION`) through `COMMIT` or `ROLLBACK` runs as a session-scoped
  interactive serializable transaction
  ([08-transactions.md](08-transactions.md#interactive-transactions)). Over
  HTTP, `session_id` binds the session.
- **Commit and rollback.** `COMMIT` returns `650` (`SERIALIZATION_ERROR`) on
  conflict and `659` (`UNKNOWN_STATUS_OF_TRANSACTION`) when its outcome is
  unknown. `ROLLBACK` or session close discards buffered writes and releases any
  protected timestamp.
- **Transaction errors.** DDL inside a transaction returns `48`
  (`NOT_IMPLEMENTED`). After any error inside a transaction, every statement
  except `ROLLBACK` returns `649` (`INVALID_TRANSACTION`). A nested
  `BEGIN TRANSACTION` or `START TRANSACTION` inside an active transaction
  returns `649` (`INVALID_TRANSACTION`). `COMMIT` or `ROLLBACK` outside a
  transaction returns `649` (`INVALID_TRANSACTION`).

### ClickHouse Modes and Settings

- Default single-statement `INSERT` (`async_insert = 0`) and
  `select_sequential_consistency = 1` run serializable at a current snapshot.
- `select_sequential_consistency = 0` and snapshot-isolation requests run
  serializable at a current snapshot.
- `async_insert = 1`, `insert_quorum` below a Raft majority, dirty reads, and
  `FINAL` return `48` (`NOT_IMPLEMENTED`).
- BasisDB enforces resource limits (`max_execution_time`, `max_memory_usage`,
  `max_rows_to_read`, `max_bytes_to_read`) with their ClickHouse error codes.
- Any unsupported setting returns `48` (`NOT_IMPLEMENTED`).

## Protocol

BasisDB serves ClickHouse's HTTP interface and native TCP binary protocol over
the shared catalog. Both transports use the same formats, DDL rules, and system
views.

### HTTP and Authentication

- **HTTP `GET`.** Runs read-only queries. Writes and DDL over `GET` return
  `164` (`READONLY`).
- **HTTP `POST`.** Runs queries and `INSERT`.
- **HTTP headers.** Supports `X-ClickHouse-Database`, `X-ClickHouse-Format`,
  `X-ClickHouse-Exception-Code`, and `X-ClickHouse-Summary`.
- **TLS and tokens.** When the node requires a client token, connections
  negotiate TLS before sending credentials. Local mode on loopback requires
  neither.

### Formats

Supported formats are `Values`, `JSONEachRow`, `JSONAsObject`, `TabSeparated`,
`TabSeparatedWithNames`, `CSV`, `CSVWithNames`, `JSON`, `JSONCompact`, `Native`,
and `ArrowStream`. Any other format returns `48` (`NOT_IMPLEMENTED`).

### Table DDL and System Views

`CREATE TABLE` accepts `ENGINE = MergeTree`, `ENGINE = MergeTree()`, or an
omitted `ENGINE` (defaulting to `MergeTree`). It accepts ClickHouse's standard
SQL column type and `[NOT] NULL` aliases. For key order, it accepts
`ORDER BY (...)`, `ORDER BY tuple()`, `ORDER BY ()`, or `PRIMARY KEY (...)`
without `ORDER BY` (setting `ORDER BY` to `PRIMARY KEY`). An optional
`PRIMARY KEY` may appear as a prefix of `ORDER BY`.

`system.databases`, `system.tables`, `system.columns`, and `system.one` project
the shared catalog and nothing else.

## Out of Scope

Analytics refuses constructs outside the core with `48` (`NOT_IMPLEMENTED`)
rather than approximating them.

- Table engines other than `MergeTree` (`ReplacingMergeTree`,
  `SummingMergeTree`, `AggregatingMergeTree`, `CollapsingMergeTree`,
  `Distributed`, `Memory`, and external engines)
- Row mutations (`ALTER TABLE ... UPDATE`, `ALTER TABLE ... DELETE`,
  lightweight `DELETE`, `TRUNCATE`, `OPTIMIZE`) and schema-altering `ALTER`
- Materialized views, dictionaries, SQL-declared projections, TTL rules,
  skipping indexes, `PREWHERE`, `SAMPLE`, and `FINAL`
- Asynchronous inserts (`async_insert = 1`), user-defined functions, table
  functions (`file`, `url`, `s3`, `remote`), and `ON CLUSTER` DDL
- Column types and casts to types outside [Types](#types) (untyped `JSON`
  subcolumn reads return runtime `Dynamic` values as in [Types](#types))
- Dirty reads and execution below serializable (BasisDB accepts
  snapshot-isolation and `select_sequential_consistency = 0` requests and
  promotes them to serializable as in [Transactions](#transactions))

## Properties

These named test properties verify the analytics invariants and track
implementation status.

| Invariant | Property | Where | Status |
|---|---|---|---|
| Conformance 1 | Analytical queries match ClickHouse | `tests/analytics/diff.sh` | pending |
| Conformance 2 | ClickBench queries match ClickHouse | `tests/analytics/clickbench.sh` | pending |
| Conformance 3 | JSONBench queries match ClickHouse | `tests/analytics/jsonbench.sh` | pending |
| Contract 1 | Analytics stores rows as core values | `basisdb-columnar` property | pending |
| Contract 3 | A refused analytical statement writes nothing | cluster driver | pending |
| Contract 6 | An analytical insert honors every table constraint or is refused | cluster driver | pending |
| Snapshot consistency | An analytical query at a snapshot matches a row scan at that snapshot | cluster driver | pending |
| Plans | Vectorized operators return the same rows as the reference evaluator | `basisdb-columnar` property | pending |
| Protocol | HTTP and native protocols return identical rows and errors | `tests/analytics/protocol.sh` | pending |
