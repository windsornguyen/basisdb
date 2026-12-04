# Analytics

BasisDB's analytics dialect speaks ClickHouse SQL over columnar projections:
`SELECT` with `WHERE`, `GROUP BY`, `HAVING`, `ORDER BY` and `LIMIT BY`,
aggregates (`count`, `sum`, `avg`, `min`, `max`, `uniq`, `uniqExact`,
`quantile`, `argMin`, `argMax`, `groupArray`), window functions, array and date
functions, approximate and exact distinct counts, insert-only ingest of JSON
and rows, and snapshot consistency with transactional writes
([12-implementation-roadmap.md](12-implementation-roadmap.md)). Analytics is
one dialect over the core model and its catalog
([07-sql-kv-unification.md](07-sql-kv-unification.md)): it decides what a
statement means and what its rows look like, never how they are stored.
Columnar segments are physical projections derived from core values
([14-storage.md](14-storage.md#engines)), never a private storage format.

This spec grows with the dialect. A statement is implemented only after its row
in [Statements](#statements) gives its class, compares, writes and errors.

## Conformance

Three checks define conformance, in this order of authority:

1. **ClickHouse on random data.** A differential generator runs each supported
   statement, type, expression, aggregate and window function on BasisDB and
   ClickHouse over the same dataset, and stops at the first difference. Exact
   constructs return identical rows and errors. Approximate functions (`uniq`,
   `quantile`) match ClickHouse where ClickHouse is exact and stay within its
   documented error bounds above that.
2. **ClickBench.** All 43 ClickBench queries over the `hits` schema return the
   same rows as ClickHouse on the same data.
3. **JSONBench.** All 5 JSONBench queries over the JSONBench event dataset
   return the same rows as ClickHouse on the same data.

A construct outside the supported set returns ClickHouse error code `48`
(`NOT_IMPLEMENTED`). It never approximates.

## Levels

Analytics grows in levels, and each level's exit needs only that level and the
ones before it.

| Level | Adds | Exit |
|---|---|---|
| 1. Ingest and scans | `CREATE DATABASE`, `DROP DATABASE`, `CREATE TABLE`, `DROP TABLE`, insert-only `INSERT INTO` for rows and JSON, every type in [Types](#types), `SELECT` with `WHERE`, projections, `ORDER BY`, `LIMIT`, `OFFSET`, date and array scalar functions, and columnar projections fresh at the snapshot | The differential generator passes on DDL, ingest, types, scalar expressions, filters and sorts against ClickHouse, and a transactional SQL write reads identically at the next snapshot |
| 2. Aggregates and JSON | `GROUP BY`, `HAVING`, `LIMIT BY`, `DISTINCT`, `count`, `sum`, `avg`, `min`, `max`, `uniq`, `uniqExact`, `quantile`, `argMin`, `argMax`, `groupArray`, JSON path extraction over `table` and `documents` datasets, and vectorized columnar execution | All 5 JSONBench queries match ClickHouse on the same data, and the differential generator passes on grouped and ungrouped aggregates |
| 3. Analytical SQL | Window functions (`OVER` with `PARTITION BY`, `ORDER BY` and frame clauses), subqueries, CTEs (`WITH`), `UNION ALL`, `UNION DISTINCT`, inner and left joins, and large-batch ingest through intents ([08-transactions.md](08-transactions.md#intents)) | All 43 ClickBench queries match ClickHouse on the same data, and the differential generator passes on window functions, CTEs, subqueries and joins |
| 4. Protocol and scale | ClickHouse HTTP and native TCP protocols, streaming formats (`Native`, `JSONEachRow`, `JSONAsObject`, `TabSeparated`, `CSV`, `ArrowStream`), `system.databases`, `system.tables` and `system.columns`, `SET` limits, distributed columnar scans and follower reads | Official ClickHouse clients run ClickBench, JSONBench and the differential suite unchanged over HTTP and native TCP against a multi-range cluster under concurrent transactional writes |

## Types

| ClickHouse type | Core value | Catalog type |
|---|---|---|
| `Int8`..`Int64`, `UInt8`..`UInt32` | `Int`, range checked at write for width and sign | `int` |
| `UInt64` | `Decimal`, scale 0, range checked to `[0, 2^64 - 1]` | `decimal` |
| `Float64`, `Float32` | `Float`, `Float32` rounded to IEEE 754 binary32 (`±Infinity` on overflow) | `float` |
| `Decimal(P, S)`, `Decimal32/64/128(S)` | `Decimal`, truncated toward zero to scale `S`, then precision checked (`0 <= S <= P`, `1 <= P <= 38`) | `decimal` |
| `Bool` | `Bool` | `bool` |
| `String`, `LowCardinality(String)`, `LowCardinality(Nullable(String))`, `Enum8`, `Enum16` | `Str`, valid UTF-8 and enum labels checked at write | `text` |
| `FixedString(N)` | `Bytes`, length checked to `<= N` and zero-padded to `N` | `bytes` |
| `UUID` | `Bytes`, 16 bytes in big-endian RFC 9562 byte order, printed as 36 lowercase characters | `uuid` |
| `Date`, `Date32` | `Int`, days since the Unix epoch, range checked | `date` |
| `DateTime`, `DateTime64(p)` (with optional `tz`) | `Int`, UTC microseconds since the Unix epoch, `p <= 6`, range checked | `timestamp` |
| `JSON` | `Map` of nested `Bool`, `Int`, finite `Float`, `Decimal`, `Str`, `List` (allowing `Null` elements) or `Map` | `json` |
| `Array(T)`, `Array(Nullable(T))` | `List`, with `Null` for a `NULL` element only when the element type is nullable | `list<T>` |

The column's `dialect` map records the exact ClickHouse type, modifiers, time
zone, enum codes and `LowCardinality` hint. Columns default to `not_null: true`.
`Nullable(T)` (for non-`Array`, non-`JSON`, non-`LowCardinality` `T`) and
`LowCardinality(Nullable(String))` set `not_null: false`. Wrapping `Array`,
`JSON` or `LowCardinality` in `Nullable` returns `43`
(`ILLEGAL_TYPE_OF_ARGUMENT`), matching ClickHouse. A row is a `Map` from each
column's `field` to its value, omitting a field whose value is SQL `NULL`. A
`JSON` column accepts only JSON objects (non-objects return `117`
`INCORRECT_DATA`). It omits object keys whose value is JSON `null` on write and
treats `Null` map entries from other dialects as absent on read, while keeping
`Null` elements inside JSON arrays. Untyped `JSON` subcolumn expressions
(`col.path`) evaluate in analytics's logical level and result formats as
runtime `Dynamic` values over the supported `JSON` value variants, returning
`NULL` when absent. Typed extraction (`col.path.:T`) and casts (`col.path::T`)
target types in [Types](#types). Declared `Dynamic` columns, casts to
`Dynamic`, `Decimal256`, `Decimal(P, S)` with `P > 38`, `DateTime64` with
`p > 6`, nested `Array(Array(T))`, `Array(JSON)`, `Int128`, `Int256`,
`UInt128`, `UInt256`, `Tuple`, `Map`, `Nested`, `Variant`, `IPv4`, `IPv6`,
`Geo` and `AggregateFunction` return `48` (`NOT_IMPLEMENTED`).
Non-UTF-8 bytes in `String` return `117` (`INCORRECT_DATA`). `JSON`, `Array`
and nullable columns cannot appear in `ORDER BY` or `PRIMARY KEY` of a `CREATE
TABLE`. Enum and `UUID` ordering stay in analytics's logical level, since enum
labels store as `Str` while ClickHouse orders them by numeric code and `UUID`
stores in RFC 9562 byte order while ClickHouse orders its second 8-byte half
before its first. `UInt64` sorts numerically via `Decimal` key encoding while
its columnar projection packs 64-bit unsigned integers. Analytics never compares
values of two different ClickHouse types through a core compare.

### Cross-Dialect Reads

Analytics maps `<database>.<table>` to the typed catalog tuple
`(tenant, 1, database, "public", table)` (`t/<tenant>/c/<database>/public/<table>`),
sharing the `public` schema with SQL ([16-sql.md](16-sql.md)). Analytics tables
have `kind: "table"`, store their description at `(tenant, 2, id)`
(`t/<tenant>/d/<id>`), and store core `Map` rows under the typed tuple
`(tenant, 2, id, 0, key...)` (`t/<tenant>/d/<id>/r/<key>`).

- **SQL reading analytics.** SQL reads analytics tables through their catalog
  types (`UInt64` as `NUMERIC`, `FixedString` as `BYTEA`, and `JSON` without
  `Float` values as `JSONB`). Scanning a `JSON` row on a `table` dataset that
  holds `Float` returns SQLSTATE `0A000` ([16-sql.md](16-sql.md#types)). A
  `String` or `Array(String)` containing a NUL byte is refused by SQL with
  `22021`, and a `JSON` string containing a NUL byte is refused with `22P02`.
  On an analytics `INSERT` into a SQL table, the shared dataset-write path
  enforces SQL's `dialect` rules, refusing `Float` values in SQL `JSONB`
  columns and NUL bytes in SQL text or JSON columns with `117`
  (`INCORRECT_DATA`).
- **Key-value and document dialects reading analytics.** Each row reads as a
  core `Map` projected through the description's column names, with absent
  fields for `NULL`.
- **Object dialect reading analytics.** Refused with the object dialect's typed
  error, since a `table` dataset is not an object bucket.
- **Analytics reading SQL.** Analytics ignores foreign `dialect` metadata on
  reads ([07-sql-kv-unification.md](07-sql-kv-unification.md#the-catalog)).
  Scalar catalog types map to `Int64`, `Float64`, `String` (for `text`),
  `Bool`, `UUID`, `Date32` and `DateTime64(6, 'UTC')`, wrapped in `Nullable`
  when `not_null` is `false`. A `not_null: true` `json` column maps to `JSON`.
  A `not_null: true` `list<T>` column maps to `Array(Nullable(T))` for any
  supported scalar `T`, since SQL arrays allow `NULL` elements. Selecting a
  foreign `decimal`, `time`, `interval` or `bytes` column, a `list<T>` with an
  unsupported element type `T`, or a `not_null: false` `json` or `list<T>`
  column returns `48` (`NOT_IMPLEMENTED`). Scanning a row whose `json` value
  is not a `Map` also returns `48` (`NOT_IMPLEMENTED`). Reading a SQL `date`
  outside `[1900-01-01, 2299-12-31]` or `timestamp` outside
  `[1900-01-01 00:00:00, 2299-12-31 23:59:59.999999]` UTC returns `321`
  (`VALUE_IS_OUT_OF_RANGE_OF_DATA_TYPE`). Tables outside `public` are not
  addressable by two-part names and return `60` (`UNKNOWN_TABLE`).
- **Analytics reading `documents`.** A `documents` dataset binds as a table
  with one `JSON` column, `data`, holding each document `Map` whole (including
  its key fields such as `data._id`). Scanning a document that is not a `Map`
  or contains `Bytes` or non-finite `Float` returns `48` (`NOT_IMPLEMENTED`).
  JSON path expressions read from the columnar leaf projection.
- **Analytics reading key-value or object datasets.** A dataset whose `kind` is
  neither `table` nor `documents` returns `48` (`NOT_IMPLEMENTED`).

## Statements

`INSERT INTO`, `DROP TABLE` and every table statement inside `BEGIN` read the
dataset's catalog entry `(tenant, 1, database, "public", table)` and
description `(tenant, 2, id)` at their snapshot and compare both at the
versions read, so a concurrent `DROP`, `RENAME` or `ALTER` fails the statement
instead of acting on a changed table. `INSERT INTO` and `DROP TABLE` require
`kind: "table"` and return `48` (`NOT_IMPLEMENTED`) on any other dataset kind.
`DROP TABLE` returns `469` (`VIOLATED_CONSTRAINT`) when another table in
`database` declares a foreign key referencing `id`. Every `table` write lowers
through the shared dataset-write path
([07-sql-kv-unification.md](07-sql-kv-unification.md#the-lowering-contract)),
so an analytics `INSERT` into a SQL table enforces its `type`, `not_null`,
`dialect`, `CHECK`, unique-index and foreign-key rules, and a SQL write into an
analytics table enforces its column bounds.

An analytics table's `ORDER BY (k1, ...)` is a non-unique clustering key, not a
unique primary key. Its description leaves `primary_key` empty and records the
clustering fields in `clustering_key` (empty for `ORDER BY tuple()`). For any
`table` dataset with `primary_key` empty, the shared dataset-write path keys
each row by the typed tuple `(tenant, 2, id, 0, k1, ..., row_id)` using
`clustering_key`, or `(tenant, 2, id, 0, row_id)` when `clustering_key` is
empty or absent. `INSERT` generates a fresh version-4 16-byte `Bytes` UUID as
`row_id`. `UPDATE` keeps the row's existing `row_id`. When an `UPDATE` changes
any `clustering_key` field, the path deletes the vacated row key and updates
every secondary index entry that references the row key. Writes from both
analytics and SQL share one key layout and allow duplicate sort keys. SQL
treats `clustering_key` as a non-unique prefix (range scan only, never a unique
constraint or pinned primary-key point lookup).

| Statement | Class | Compares, besides the table's catalog entry and description (for `INSERT INTO`, `DROP TABLE` and `BEGIN`) | Writes |
|---|---|---|---|
| `CREATE DATABASE` | `Create` | `(tenant, 1, database)` does not exist | `(tenant, 1, database)` and `(tenant, 1, database, "public")` |
| `DROP DATABASE` | `Read-dependent write` | `(tenant, 1, database)` exists at the version read, and the `(tenant, 1, database, ...)` prefix is unchanged since the snapshot | Deletes `(tenant, 1, database)` and its `(tenant, 1, database, ...)` subtree, and range-deletes each discovered dataset's `(tenant, 2, id)` description and `(tenant, 2, id, ...)` subtree |
| `CREATE TABLE` | `Read-dependent write` | `(tenant, 1, database, "public", table)` does not exist, `(tenant, 1, database, "public")` exists at the version read, and `(tenant, 0)` is unchanged | `(tenant, 1, database, "public", table)`, incremented `(tenant, 0)`, and `(tenant, 2, id)` description with columnar projection metadata |
| `DROP TABLE` | `Read-dependent write` | No other table in `database` declares a foreign key referencing `id`, with the `(tenant, 1, database, ...)` prefix unchanged since the snapshot and each other `table` dataset's `(tenant, 2, other_id)` description at the version read | Deletes `(tenant, 1, database, "public", table)` and range-deletes `(tenant, 2, id)` and its `(tenant, 2, id, ...)` subtree |
| `INSERT INTO` (rows or JSON) | `Create` | Each new row's `(tenant, 2, id, 0, ...)` key does not exist, plus unique-index absence and referenced parent keys at the versions read when the description declares them | Each row under `(tenant, 2, id, 0, ...)`, and each secondary-index entry `(tenant, 2, id, index_id, ...)` when declared |
| `SELECT` outside `BEGIN` | `Range read` | None | None |
| `SELECT` inside `BEGIN` | `Range read` | "Unchanged since the snapshot" over every key range and catalog entry read, checked at `COMMIT` | None |
| `SHOW DATABASES`, `SHOW TABLES` | `Range read` | None outside `BEGIN`, or "unchanged since the snapshot" over `(tenant, 1, ...)` for `SHOW DATABASES`, or over `(tenant, 1, database)`, `(tenant, 1, database, "public")` and `(tenant, 1, database, "public", ...)` for `SHOW TABLES` inside `BEGIN` | None |
| `DESCRIBE TABLE` | `Point read` | None outside `BEGIN`, or "unchanged since the snapshot" on `(tenant, 1, database, "public", table)` and `(tenant, 2, id)` inside `BEGIN` | None |

An interactive transaction that writes commits at `COMMIT` as a `Read-dependent
write`, checking every read recorded since `BEGIN`. `UPDATE`, `DELETE`, `ALTER
TABLE`, `TRUNCATE` and `OPTIMIZE` return `48` (`NOT_IMPLEMENTED`). Row
mutations on a shared table run through SQL
([16-sql.md](16-sql.md#statements)), and their committed log entries update the
columnar projection. On a table with a unique primary key or unique index,
`INSERT` checks the snapshot and the batch first so an existing or duplicated
key returns `469` (`VIOLATED_CONSTRAINT`) and only a concurrent writer triggers
`650` (`SERIALIZATION_ERROR`).

| Outcome | ClickHouse error code |
|---|---|
| A compare fails because another write landed | `650` `SERIALIZATION_ERROR` |
| The commit's outcome is unknown | `319` `UNKNOWN_STATUS_OF_INSERT` or `659` `UNKNOWN_STATUS_OF_TRANSACTION` |
| A statement, `COMMIT` or `ROLLBACK` runs in a failed or inactive transaction, or a transaction begins inside an active one | `649` `INVALID_TRANSACTION` |
| The snapshot fell below the history kept | `650` `SERIALIZATION_ERROR` |
| The deadline or `max_execution_time` passed | `159` `TIMEOUT_EXCEEDED` |
| The client canceled the query | `394` `QUERY_WAS_CANCELLED` |
| A non-`Nullable` column receives `NULL` | `349` `CANNOT_INSERT_NULL_IN_ORDINARY_COLUMN` |
| A write or `DROP TABLE` violates a `CHECK`, unique or foreign-key constraint | `469` `VIOLATED_CONSTRAINT` |
| A type wrapper or argument is illegal (such as `Nullable(Array(...))`) | `43` `ILLEGAL_TYPE_OF_ARGUMENT` |
| Input fails type checking or parsing | `53` `TYPE_MISMATCH` or `117` `INCORRECT_DATA` |
| A value overflows its declared type | `407` `DECIMAL_OVERFLOW` (for `Decimal`) or `321` `VALUE_IS_OUT_OF_RANGE_OF_DATA_TYPE` |
| A database or table is absent from the catalog | `81` `UNKNOWN_DATABASE` or `60` `UNKNOWN_TABLE` |
| `CREATE` names a taken database or table | `82` `DATABASE_ALREADY_EXISTS` or `57` `TABLE_ALREADY_EXISTS` |
| An `INSERT` exceeds one log entry before intents land, or a query exceeds `max_rows_to_read` or `max_bytes_to_read` | `158` `TOO_MANY_ROWS` or `307` `TOO_MANY_BYTES` |
| A query exceeds `max_memory_usage` | `241` `MEMORY_LIMIT_EXCEEDED` |
| The node cannot reach a required range quorum | `285` `TOO_FEW_LIVE_REPLICAS` |
| A query has invalid syntax | `62` `SYNTAX_ERROR` |
| A write or DDL statement arrives over HTTP `GET` | `164` `READONLY` |
| A statement, type, engine, setting, function or key size is outside the core | `48` `NOT_IMPLEMENTED` |

An `INSERT` larger than one log entry ([14-storage.md](14-storage.md#limits))
returns `158` (`TOO_MANY_ROWS`) or `307` (`TOO_MANY_BYTES`) until intents land
at level 3. A `CREATE TABLE` whose fixed-width `ORDER BY` key cannot fit
within the 1,280-byte user-key limit ([14-storage.md](14-storage.md#keys))
returns `48` (`NOT_IMPLEMENTED`). An `INSERT` whose encoded row or
secondary-index user key exceeds 1,280 bytes also returns `48`
(`NOT_IMPLEMENTED`). Expressions and `WHERE` predicates evaluate in
analytics's logical level using ClickHouse's nullability and coercion rules,
never as core compares.

## Plans

A `SELECT` binds to an analytical plan: scan, filter, projection, join,
aggregate, having, window, sort, `LIMIT BY` and `LIMIT`/`OFFSET`. The core
covers aggregates (`count`, `sum`, `avg`, `min`, `max`, `uniq`, `uniqExact`,
`quantile`, `argMin`, `argMax`, `groupArray`), window functions (`row_number`,
`rank`, `dense_rank`, `lagInFrame`, `leadInFrame` and core aggregates over
`PARTITION BY`, `ORDER BY` and `ROWS` or `RANGE` frames), array functions
(`length`, `empty`, `has`, `hasAll`, `hasAny`, `indexOf`, `arrayJoin`,
`arrayMap`, `arrayFilter`, `arrayDistinct`, `arraySort`, `arraySlice`,
`arrayConcat`, `arrayFlatten`, `arrayReduce`), date functions (`toYear`,
`toMonth`, `toDayOfMonth`, `toDayOfWeek`, `toHour`, `toMinute`, `toSecond`,
`toDate`, `toDateTime`, `toStartOfInterval`, `toStartOfDay`, `toStartOfHour`,
`toStartOfMinute`, `toStartOfMonth`, `dateDiff`, `date_diff`, `dateAdd`,
`dateSub`, `DATE_TRUNC`, `extract`, `toUnixTimestamp`,
`fromUnixTimestamp64Micro`, `formatDateTime`), and the string and JSON extraction
functions ClickBench and JSONBench use.

Every query runs at one snapshot `s` across every range it touches
([01-mvcc.md](01-mvcc.md#snapshots-across-ranges-and-engines)). Columnar
segments materialize from each range's Raft log with commit timestamps and
delete marks ([14-storage.md](14-storage.md#engines)), so a columnar scan at
`s` applies MVCC visibility directly and sees every transactional write at or
below `s`.

The planner runs scans in this order:

1. Prune unused columns. Prune columnar segments using ClickHouse-ordered
   column min/max metadata, and prune ranges by sort-key bounds only on `table`
   datasets. On `Enum8`, `Enum16` and `UUID` key components, range pruning uses
   only equality predicates and stops inequality pruning at the first such
   component. Predicates on `documents` datasets evaluate in analytics's
   logical level.
2. When a range's columnar projection has applied the entry that resolved `s`,
   run vectorized filters and partial aggregates on its columnar segments.
   When the projection lags `s`, wait for it to resolve `s` or scan the range's
   authoritative sorted runs at `s` once the range has resolved `s`
   ([01-mvcc.md](01-mvcc.md#snapshots-across-ranges-and-engines)).
3. When a dataset has no readable columnar projection yet
   ([11-indexes-schema.md](11-indexes-schema.md#online-backfill)), scan its
   authoritative sorted runs at `s`.
4. Merge partial states at the coordinator, then run `HAVING`, window
   functions, `ORDER BY`, `LIMIT BY` and `LIMIT`/`OFFSET`.

Reads may run on followers that have resolved `s` and hold the required
segments ([06-sharding-partitioning.md](06-sharding-partitioning.md#follower-reads)).
A reference row-at-a-time evaluator defines every operator's semantics, and a
vectorized operator replaces it only when it returns identical rows.

## Transactions

Every transaction is serializable
([08-transactions.md](08-transactions.md#guarantees)). A standalone `INSERT` or
DDL statement is one serializable transaction, retried on `650`
(`SERIALIZATION_ERROR`) until the deadline before acknowledgment. A standalone
`SELECT` runs as a read-only snapshot transaction at `now().latest` with
commit-wait ([01-mvcc.md](01-mvcc.md#reads)), seeing every write acknowledged
before it starts. Explicit `BEGIN TRANSACTION` (or `START TRANSACTION`) to
`COMMIT` or `ROLLBACK` runs as a session-scoped interactive serializable
transaction ([08-transactions.md](08-transactions.md#interactive-transactions)),
bound over HTTP by `session_id`. `COMMIT` returns `650` (`SERIALIZATION_ERROR`)
on conflict and `659` (`UNKNOWN_STATUS_OF_TRANSACTION`) when its outcome is
unknown. `ROLLBACK` or session close discards buffered writes and releases any
protected timestamp. DDL inside a transaction returns `48` (`NOT_IMPLEMENTED`).
After any error inside a transaction, every statement except `ROLLBACK` returns
`649` (`INVALID_TRANSACTION`). A nested `BEGIN TRANSACTION` or `START
TRANSACTION` inside an active transaction, or `COMMIT` or `ROLLBACK` outside a
transaction, also returns `649` (`INVALID_TRANSACTION`).

ClickHouse's weaker modes map as follows:

- Default single-statement `INSERT` (`async_insert = 0`) and
  `select_sequential_consistency = 1` run serializable at a current snapshot.
- `select_sequential_consistency = 0` and snapshot-isolation requests also run
  serializable at a current snapshot, which satisfies every guarantee those
  modes permit.
- `async_insert = 1`, `insert_quorum` below a Raft majority, dirty reads and
  `FINAL` return `48` (`NOT_IMPLEMENTED`).
- Resource limits (`max_execution_time`, `max_memory_usage`,
  `max_rows_to_read`, `max_bytes_to_read`) are enforced with their ClickHouse
  error codes. Any unsupported setting returns `48` (`NOT_IMPLEMENTED`).

## Protocol

BasisDB serves ClickHouse's HTTP interface (`GET` for read-only queries, with
writes and DDL over `GET` returning `164` (`READONLY`), `POST` for queries and
`INSERT`, `X-ClickHouse-Database`, `X-ClickHouse-Format`,
`X-ClickHouse-Exception-Code` and `X-ClickHouse-Summary`) and ClickHouse's
native TCP binary protocol. Supported formats are `Values`, `JSONEachRow`,
`JSONAsObject`, `TabSeparated`, `TabSeparatedWithNames`, `CSV`, `CSVWithNames`,
`JSON`, `JSONCompact`, `Native` and `ArrowStream`. Any other format returns
`48` (`NOT_IMPLEMENTED`). When the node requires a client token, connections
negotiate TLS before sending credentials. Local mode on loopback needs neither.
`CREATE TABLE` accepts `ENGINE = MergeTree`, `ENGINE = MergeTree()` or an
omitted `ENGINE` (defaulting to `MergeTree`), together with ClickHouse's
standard SQL column type and `[NOT] NULL` aliases, with `ORDER BY (...)`,
`ORDER BY tuple()`, `ORDER BY ()`, or `PRIMARY KEY (...)` alone (which sets
`ORDER BY` to `PRIMARY KEY`), and optional `PRIMARY KEY` as a prefix of
`ORDER BY`. `system.databases`, `system.tables`, `system.columns` and
`system.one` project the shared catalog, and nothing more.

## Out of Scope

These are outside the analytics core and return `48` (`NOT_IMPLEMENTED`):

- Table engines other than `MergeTree` (`ReplacingMergeTree`,
  `SummingMergeTree`, `AggregatingMergeTree`, `CollapsingMergeTree`,
  `Distributed`, `Memory` and external engines)
- Row mutations (`ALTER TABLE ... UPDATE`, `ALTER TABLE ... DELETE`,
  lightweight `DELETE`, `TRUNCATE`, `OPTIMIZE`) and schema-altering `ALTER`
- Materialized views, dictionaries, SQL-declared projections, TTL rules,
  skipping indexes, `PREWHERE`, `SAMPLE` and `FINAL`
- Asynchronous inserts (`async_insert = 1`), user-defined functions, table
  functions (`file`, `url`, `s3`, `remote`) and `ON CLUSTER` DDL
- Column types and casts to types outside [Types](#types) (untyped `JSON`
  subcolumn reads return runtime `Dynamic` values as in [Types](#types)),
  dirty reads, and executing below serializable (snapshot-isolation and
  `select_sequential_consistency = 0` requests are accepted and promoted to
  serializable as in [Transactions](#transactions))

## Properties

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
