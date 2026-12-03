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
in [Statements](#statements) gives its compares, writes and errors.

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
| 4. Protocol and scale | ClickHouse HTTP and native TCP protocols, streaming formats (`Native`, `JSONEachRow`, `TabSeparated`, `CSV`, `ArrowStream`), `system.databases`, `system.tables` and `system.columns`, `SET` limits, distributed columnar scans and follower reads | Official ClickHouse clients run ClickBench, JSONBench and the differential suite unchanged over HTTP and native TCP against a multi-range cluster under concurrent transactional writes |

## Types

| ClickHouse type | Core value | Catalog type |
|---|---|---|
| `Int8`..`Int64`, `UInt8`..`UInt32` | `Int`, range checked at write for width and sign | `int` |
| `UInt64` | `Decimal`, scale 0, range checked to `[0, 2^64 - 1]` | `decimal` |
| `Float64`, `Float32` | `Float`, `Float32` rounded to 32 bits and range checked | `float` |
| `Decimal(P, S)`, `Decimal32/64/128(S)` | `Decimal`, rounded to scale `S`, then precision checked | `decimal` |
| `Bool` | `Bool` | `bool` |
| `String`, `LowCardinality(String)`, `Enum8`, `Enum16` | `Str`, valid UTF-8 and enum labels checked at write | `text` |
| `FixedString(N)` | `Bytes`, length checked to `<= N` and zero-padded to `N` | `bytes` |
| `UUID` | `Str`, normalized to 36 lowercase characters | `uuid` |
| `Date`, `Date32` | `Int`, days since the Unix epoch, range checked | `date` |
| `DateTime`, `DateTime64(p)` (with optional `tz`) | `Int`, UTC microseconds since the Unix epoch, `p <= 6` | `timestamp` |
| `JSON` | `Null`, `Bool`, `Int`, finite `Float`, `Decimal`, `Str`, `List` or `Map` | `json` |
| `Array(T)` | `List`, with `Null` for a `NULL` element | `list<T>` |

The column's `dialect` map records the exact ClickHouse type, modifiers, time
zone, enum codes and `LowCardinality` hint. Columns default to `not_null: true`,
and `Nullable(T)` sets `not_null: false`. A row is a `Map` from each column's
`field` to its value, omitting a field whose value is SQL `NULL`, so JSON
`null` stays distinct from SQL `NULL`. `DateTime64` with `p > 6`, nested
`Array(Array(T))`, `Array(JSON)`, `Int128`, `Int256`, `UInt128`, `UInt256`,
`Tuple`, `Map`, `Nested`, `Variant`, `Dynamic`, `IPv4`, `IPv6`, `Geo` and
`AggregateFunction` return `48` (`NOT_IMPLEMENTED`). Non-UTF-8 bytes in
`String` return `117` (`INCORRECT_DATA`). `JSON`, `Array` and `Nullable`
columns cannot appear in `ORDER BY` or `PRIMARY KEY` of a `CREATE TABLE`. Enum
ordering stays in analytics's logical level, since labels store as `Str`, and
`UInt64` sorts numerically via `Decimal` key encoding while its columnar
projection packs 64-bit unsigned integers. Analytics never compares values of
two different ClickHouse types through a core compare.

### Cross-Dialect Reads

Analytics maps `<database>.<table>` to `t/<tenant>/c/<database>/public/<table>`,
sharing the `public` schema with SQL ([16-sql.md](16-sql.md)). Analytics tables
have `kind: "table"` and store core `Map` rows under
`t/<tenant>/d/<id>/r/<primary key>`.

- **SQL reading analytics.** SQL reads every analytics table through its
  catalog types (`UInt64` as `NUMERIC`, `FixedString` as `BYTEA`, `JSON` as
  `JSONB`). A `String` containing a NUL byte is refused by SQL with `22021`.
- **Key-value and document dialects reading analytics.** Each row reads as a
  core `Map` projected through the description's column names, with absent
  fields for `NULL`.
- **Object dialect reading analytics.** Refused with the object dialect's typed
  error, since a `table` dataset is not an object bucket.
- **Analytics reading SQL.** Catalog types map to `Int64`, `Decimal`,
  `Float64`, `String` (for `text` and `bytes`), `Bool`, `UUID`, `Date32`,
  `DateTime64(6, 'UTC')`, `JSON` and `Array(T)`, wrapped in `Nullable` when
  `not_null` is `false`. Selecting a `time` or `interval` column returns `48`
  (`NOT_IMPLEMENTED`). Tables outside `public` are not addressable by two-part
  names and return `60` (`UNKNOWN_TABLE`).
- **Analytics reading `documents`.** A `documents` dataset binds as a table
  with its key fields (as `JSON`) and one `JSON` column, `data`, matching SQL
  ([16-sql.md](16-sql.md#plans)). JSON path expressions read from the columnar
  leaf projection.
- **Analytics reading key-value or object datasets.** A dataset whose `kind` is
  neither `table` nor `documents` returns `48` (`NOT_IMPLEMENTED`).

## Statements

Every table statement reads the dataset's catalog entry and description at its
snapshot and compares both at the versions read, so a concurrent `DROP` or
`ALTER` fails the statement instead of writing into a changed table. Every
write lowers through the shared dataset-write path
([07-sql-kv-unification.md](07-sql-kv-unification.md#the-lowering-contract)),
so an analytics `INSERT` into a SQL table enforces its `type`, `not_null`,
`dialect`, `CHECK`, unique-index and foreign-key rules, and a SQL write into an
analytics table enforces its column bounds.

An analytics table's `ORDER BY (k1, ...)` is a clustering key, not a unique
constraint. To allow duplicate sort keys while preserving clustering order,
each row's storage key appends a fresh random 128-bit row id:
`(k1, ..., row_id)`, or `(row_id)` for `ORDER BY tuple()`.

| Statement | Compares, besides the table's catalog entry and description | Writes |
|---|---|---|
| `CREATE DATABASE` | `t/<tenant>/c/<database>` does not exist | The database entry and its `public` schema entry |
| `DROP DATABASE` | The database entry exists at the version read, and `t/<tenant>/c/<database>/` is unchanged since the snapshot | Deletes the database entry, its schema and dataset entries, and each dataset's prefix |
| `CREATE TABLE` | The catalog entry does not exist, and `t/<tenant>/next` and the `public` schema entry are unchanged | Catalog entry, next id and description with columnar projection metadata |
| `DROP TABLE` | None | Deletes the catalog entry and the dataset's prefix |
| `INSERT INTO` (rows or JSON) | Each new row's key does not exist, plus unique-index absence and referenced parent keys at the versions read when the description declares them | Each row, and each secondary-index entry when declared |
| `SELECT` outside `BEGIN` | None | None |
| `SELECT` inside `BEGIN` | "Unchanged since the snapshot" over every key range and catalog entry read, checked at `COMMIT` | None |
| `SHOW DATABASES`, `SHOW TABLES`, `DESCRIBE TABLE` | None outside `BEGIN`, or "unchanged since the snapshot" over the catalog range read inside `BEGIN` | None |

`UPDATE`, `DELETE`, `ALTER TABLE`, `TRUNCATE` and `OPTIMIZE` return `48`
(`NOT_IMPLEMENTED`). Row mutations on a shared table run through SQL
([16-sql.md](16-sql.md#statements)), and their committed log entries update the
columnar projection. On a table with a unique key, `INSERT` checks the snapshot
and the batch first so an existing key returns `471` (`VIOLATED_CONSTRAINT`)
and only a concurrent writer triggers `650` (`SERIALIZATION_ERROR`).

| Outcome | ClickHouse error code |
|---|---|
| A compare fails because another write landed | `650` `SERIALIZATION_ERROR` |
| The commit's outcome is unknown | `319` `UNKNOWN_STATUS_OF_INSERT` |
| The snapshot fell below the history kept | `650` `SERIALIZATION_ERROR` |
| The deadline or `max_execution_time` passed | `159` `TIMEOUT_EXCEEDED` |
| The client canceled the query | `394` `QUERY_WAS_CANCELLED` |
| A non-`Nullable` column receives `NULL` | `349` `CANNOT_INSERT_NULL_IN_ORDINARY_COLUMN` |
| A row violates a `CHECK`, unique or foreign-key constraint | `471` `VIOLATED_CONSTRAINT` |
| Input fails type checking or parsing | `53` `TYPE_MISMATCH` or `117` `INCORRECT_DATA` |
| A value overflows its declared type | `321` `VALUE_IS_OUT_OF_RANGE_OF_DATA_TYPE` |
| A database or table is absent from the catalog | `81` `UNKNOWN_DATABASE` or `60` `UNKNOWN_TABLE` |
| `CREATE` names a taken database or table | `82` `DATABASE_ALREADY_EXISTS` or `57` `TABLE_ALREADY_EXISTS` |
| An `INSERT` exceeds one log entry before intents land | `158` `TOO_MANY_ROWS` or `307` `TOO_MANY_BYTES` |
| A query exceeds `max_memory_usage` | `241` `MEMORY_LIMIT_EXCEEDED` |
| The node cannot reach a required range quorum | `285` `TOO_FEW_LIVE_REPLICAS` |
| A query has invalid syntax | `62` `SYNTAX_ERROR` |
| A statement, type, engine, setting or function is outside the core | `48` `NOT_IMPLEMENTED` |

An `INSERT` larger than one log entry ([14-storage.md](14-storage.md#limits))
returns `158` (`TOO_MANY_ROWS`) or `307` (`TOO_MANY_BYTES`) until intents land
at level 3. Expressions and `WHERE` predicates evaluate in analytics's logical
level using ClickHouse's nullability and coercion rules, never as core
compares.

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
`toStartOfMinute`, `toStartOfMonth`, `dateDiff`, `dateAdd`, `dateSub`,
`toUnixTimestamp`, `formatDateTime`), and the string and JSON extraction
functions ClickBench and JSONBench use.

Every query runs at one snapshot `s` across every range it touches
([01-mvcc.md](01-mvcc.md#snapshots-across-ranges-and-engines)). Columnar
segments materialize from each range's Raft log with commit timestamps and
delete marks ([14-storage.md](14-storage.md#engines)), so a columnar scan at
`s` applies MVCC visibility directly and sees every transactional write at or
below `s`.

The planner runs scans in this order:

1. Prune unused columns, then prune segments and ranges by sort-key bounds and
   column min/max metadata.
2. When a range's columnar projection has resolved `s`, run vectorized filters
   and partial aggregates on its columnar segments. When the projection lags
   `s`, wait for it to resolve `s` or merge its segments with the sorted-run
   tail through `s`.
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
before it starts. Explicit `BEGIN TRANSACTION` to `COMMIT` runs as an
interactive serializable transaction
([08-transactions.md](08-transactions.md#interactive-transactions)) and returns
`650` (`SERIALIZATION_ERROR`) on conflict.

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

BasisDB serves ClickHouse's HTTP interface (`GET` for read-only queries, `POST`
for queries and `INSERT`, `X-ClickHouse-Database`, `X-ClickHouse-Format`,
`X-ClickHouse-Exception-Code` and `X-ClickHouse-Summary`) and ClickHouse's
native TCP binary protocol. Supported formats are `Values`, `JSONEachRow`,
`TabSeparated`, `TabSeparatedWithNames`, `CSV`, `CSVWithNames`, `JSON`,
`JSONCompact`, `Native` and `ArrowStream`. Any other format returns `48`
(`NOT_IMPLEMENTED`). When the node requires a client token, connections
negotiate TLS before sending credentials. Local mode on loopback needs neither.
`CREATE TABLE` accepts `ENGINE = MergeTree` with `ORDER BY (...)` or `ORDER BY
tuple()`, and optional `PRIMARY KEY` as a prefix of `ORDER BY`.
`system.databases`, `system.tables`, `system.columns` and `system.one` project
the shared catalog, and nothing more.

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
- Types outside [Types](#types) and isolation modes weaker than serializable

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
