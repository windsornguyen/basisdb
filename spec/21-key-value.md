# Key-Value

BasisDB's key-value dialect speaks DynamoDB: its items, its types, its
expressions, its secondary indexes, its TTL, its streams, its error codes and
its wire protocol. The bar is 100% coverage of DynamoDB's core API
([12-implementation-roadmap.md](12-implementation-roadmap.md#phase-6-sql-and-key-value-dialects)).
Key-value is one dialect over the core model and its catalog
([07-sql-kv-unification.md](07-sql-kv-unification.md)): it decides what a
request means and what its items look like, never how they are stored.

This spec grows with the dialect. An operation or parameter is implemented only
after its row in [Operations](#operations) gives its class, compares, writes
and errors.

## Conformance

Three checks define conformance, in this order of authority:

1. **DynamoDB Local on random data.** The differential generator in
   `basisdb-kvtest` runs random sequences of every supported operation on
   BasisDB and on DynamoDB Local, and stops at the first difference in items,
   pagination keys, stream records or error codes.
2. **Official SDK suite.** Official DynamoDB SDK clients run the core
   operations, pagination, conditional writes, retries, transactions and
   streams against BasisDB unchanged.
3. **Cross-dialect and fault checks.** Items written through key-value read the
   same through SQL and other dialects, writes to foreign datasets honor their
   descriptions, and histories stay strictly serializable under faults.

An operation outside the core returns `UnknownOperationException`, and an
unsupported parameter or construct returns `ValidationException`. It never
approximates.

## Levels

Key-value grows in levels, and each level's exit needs only that level and the
ones before it.

| Level | Adds | Exit |
|---|---|---|
| 1. Items | `CreateTable`, `DeleteTable`, `DescribeTable`, `ListTables`, `PutItem`, `GetItem`, `DeleteItem`, `BatchGetItem`, `BatchWriteItem`, every type in [Types](#types) | The differential generator passes on table lifecycle, point operations and batches against DynamoDB Local |
| 2. Expressions and Scans | `UpdateItem` with `SET`, `REMOVE`, `ADD` and `DELETE`, `ConditionExpression`, `ReturnValues`, `ReturnValuesOnConditionCheckFailure`, `Query` and `Scan` with key conditions, `FilterExpression`, `ProjectionExpression`, `Select`, parallel scan and pagination | The differential generator passes on expressions, queries, scans and pagination against DynamoDB Local |
| 3. Secondary Indexes | Local and global secondary indexes (`KEYS_ONLY`, `INCLUDE`, `ALL`), `UpdateTable` online GSI backfill and deletion, `Query` and `Scan` over indexes | The differential generator passes on LSI and GSI writes, projections, queries, scans and online index changes against DynamoDB Local |
| 4. Transactions, TTL and Streams | `TransactGetItems`, `TransactWriteItems` with `ConditionCheck` and `ClientRequestToken`, `UpdateTimeToLive`, `DescribeTimeToLive`, TTL expiration, streams (`ListStreams`, `DescribeStream`, `GetShardIterator`, `GetRecords`) and intents for large transactions | The full differential generator, the official SDK suite and the cross-dialect fault-injection checks pass |

## Types

| DynamoDB type | Core value | Catalog type (key attributes) |
|---|---|---|
| `S` (String) | `Str`, UTF-8 byte order | `text` |
| `N` (Number) | `Decimal`, exact base-10, up to 38 significant digits, `0` or `1E-130 <= |x| < 1E+126` (scientific exponent `-130` to `+125`, up to `9.9999999999999999999999999999999999999E+125`), `-0` normalized to `0`, insignificant zeros stripped | `decimal` |
| `B` (Binary) | `Bytes`, raw bytes (base64 on the wire) | `bytes` |
| `BOOL` (Boolean) | `Bool` | Not a key type |
| `NULL` (Null) | `Null`, distinct from an absent attribute | Not a key type |
| `L` (List) | `List`, ordered heterogeneous elements | Not a key type |
| `M` (Map) | `Map`, string keys to attribute values | Not a key type |
| `SS`, `NS`, `BS` (Sets) | `Set`, non-empty sorted unique `Str`, `Decimal` or `Bytes` elements | Not a key type |

`Set` appends a tag to core `Value`
([07-sql-kv-unification.md](07-sql-kv-unification.md#values)), supporting
`Equal` and `NotEqual` and refusing ordering compares like `List` and `Map`.
Empty sets or input sets with duplicate elements (after `N` normalization)
return `ValidationException`, and a `DELETE` update removing the last element
deletes the attribute. Empty `S` and `B` values are allowed in
non-key attributes and refused in primary, LSI and GSI key attributes with
`ValidationException` (or `TransactionCanceledException` `ValidationError` in
`TransactGetItems` and `TransactWriteItems`). Out-of-range numbers, `NaN`, infinities and malformed
input return `ValidationException`.

**Cross-dialect reads and writes.**

- **Other dialects reading `kv`.** SQL binds a `kv` dataset as a table with its
  declared primary key columns (`S` as `TEXT`, `N` as `NUMERIC`, `B` as
  `BYTEA`), so SQL's planner rule 1 scans primary keys while planner rule 2
  skips sparse `kv` and TTL indexes. SQL adds one `JSONB` column, `data`,
  holding the non-primary-key attributes, and refuses binding with SQLSTATE `0A000` if
  a primary key column is named `data`. Inside `data`, `SS` and `NS` read as
  sorted JSON arrays, and reading `data` on an item with a `B` or `BS`
  value anywhere inside `data` (including nested inside `L` or `M`) returns
  SQLSTATE `0A000`. Document and analytical dialects read `kv` items through
  the same core values.
- **Key-value reading `table` and `documents`.** A SQL `table` with one or two
  primary key columns of catalog type `text`, `uuid`, `int`, `decimal` or
  `bytes` maps present columns by `name`: `text` to `S`, `int`, `decimal` and
  finite `float` within `N`'s precision and range to `N`, `bool` to `BOOL`,
  `bytes` and `uuid` (16 bytes) to `B`, `timestamp`, `date` and `time` to `N`,
  `interval` to `M`, `json` to its matching DynamoDB value and `list<T>` to `L`
  with `NULL` for SQL `NULL` elements. SQL `NULL` columns are absent. Key
  lookups encode keys by the column's catalog type (`int` tag `01`, `decimal`
  tag `06`, `text` tag `02`, `bytes` and `uuid` tag `04`), hitting SQL's exact
  row keys. On a foreign `int` key column, a non-integer or out-of-`i64` `N`
  key matches no row on equality, and a `Query` sort-key bound narrows to the
  matching `i64` range. Any other `table` key shape, a `documents` dataset
  without one or two fixed `S`/`N`/`B` keys or holding a top-level `List`, an empty `S`
  or `B` key, or a non-finite, over-precision or out-of-range `Float` or
  `Decimal` returns `ValidationException`.
- **Shared dataset-write path.** Every insert, update or delete lowers through
  the shared dataset-write path
  ([07-sql-kv-unification.md](07-sql-kv-unification.md#the-lowering-contract)).
  Writing to a SQL `table` or `documents` dataset enforces its column names,
  types, `not_null`, `dialect` rules, `CHECK`, unique indexes and foreign keys,
  adds the unique-index absence, referenced-parent version and
  referencing-child range compares of [16-sql.md](16-sql.md#transactions), and
  maintains its indexes, refusing violations with `ValidationException`.
  Writing to a `kv` dataset from any dialect requires a top-level item `Map`
  (in SQL, a non-null `JSONB` object `data` without primary-key column names,
  merged with non-null primary-key columns) and normalizes every `Int`, finite
  `Float` and `Decimal` value in the item to canonical DynamoDB `Decimal`
  within `N`'s precision and range, refusing non-finite, over-precision or
  out-of-range numbers and empty or duplicate `Set`s. It enforces the dataset's
  required primary key and present LSI and GSI key scalar types, non-empty
  `S`/`B` keys, 1,280-byte encoded key cap and 400 KiB item limit, and
  maintains its sparse LSI, GSI and TTL index entries (leaving non-qualifying
  TTL attributes unindexed without rejecting the write). `DeleteTable`,
  `UpdateTable` and `UpdateTimeToLive` refuse datasets whose `kind` is not
  `"kv"` with `ValidationException`. A raw key-value write overlapping the catalog or any
  dataset prefix is refused.

## Operations

Tables resolve through the tenant catalog at
`t/<tenant>/c/<database>/<schema>/<table>`, stored as typed tuples starting
with the tenant
([07-sql-kv-unification.md](07-sql-kv-unification.md#the-catalog)). A table's
description at `t/<tenant>/d/<id>` (`(tenant, 2, id)`) sets `kind: "kv"`,
`primary_key` to `[pk]` or `[pk, sk]`, `columns` to the typed primary, LSI
and GSI key attributes (`text`, `decimal` or `bytes`), `indexes` to every
LSI, GSI and TTL index, and `dialect` to key roles, index projections, TTL
settings and stream settings. Each item stores whole as a core `Map` at
`t/<tenant>/d/<id>/r/<pk>` or `t/<tenant>/d/<id>/r/<pk>/<sk>` (tuple
`(tenant, 2, id, 0, pk[, sk])`). Each LSI and GSI entry stores at
`t/<tenant>/d/<id>/i/<index_id>/<idx_pk>/[<idx_sk>/]<base_pk>[/<base_sk>]`
(tuple `(tenant, 2, id, index_id, ...)` with `index_id = 1` reserved for
TTL-delete markers and LSI, GSI and TTL indexes allocated from `index_id >= 2`)
with a core `Map` of projected non-key attributes. Tags `02`, `06` and `04`
match DynamoDB sort-key order for `S`, `N` and `B`.

Every writing operation on an existing table lowers through the shared
dataset-write path
([07-sql-kv-unification.md](07-sql-kv-unification.md#the-lowering-contract)).
It reads the catalog entry and description at its snapshot and compares both at
the versions read, so a concurrent `DeleteTable` or `UpdateTable` fails the
write instead of writing into a changed table. On a foreign `table` dataset it
also adds the unique-index absence, referenced-parent version and
referencing-child range compares required by
[16-sql.md](16-sql.md#transactions). Read-only operations read the catalog
entry, description and data at one snapshot with no compares. Every row below
names one of the seven operation classes of
[07-sql-kv-unification.md](07-sql-kv-unification.md#classification). Key-value
evaluates `UpdateExpression` in its logical level, so no operation uses
`Mutate`.

| Operation | Class | Compares, besides the catalog entry and description | Writes |
|---|---|---|---|
| `CreateTable` | `Read-dependent write` | Schema entry exists at the version read, catalog entry does not exist and `t/<tenant>/next` is unchanged | Incremented `t/<tenant>/next`, catalog entry and description |
| `DeleteTable` | `Read-dependent write` | Dataset `kind` is `"kv"` and no table transition is active | Deletes catalog entry and range-deletes rows and non-marker indexes (deletes description and any marker index when no `ENABLED` or unexpired `DISABLED` stream remains, or transitions any active stream to `DISABLED` and retains the description and TTL-marker index until every `DISABLED` stream descriptor expires 24 hours after disable) |
| `UpdateTable` | `Read-dependent write` | Dataset `kind` is `"kv"`, description unchanged at each lifecycle step, and during GSI backfill each scanned base row at the version read | Updated description across lifecycle steps (including opening a new stream or closing an active stream to `DISABLED` for 24 hours), backfilled GSI entries on create, and range-delete of `t/<tenant>/d/<id>/i/<index_id>/` on GSI delete |
| `UpdateTimeToLive` | `Read-dependent write` | Dataset `kind` is `"kv"`, description unchanged at each lifecycle step, and on enable each scanned base row at the version read | Updated description across lifecycle steps and backfilled TTL entries on enable, or updated description and range-delete of `t/<tenant>/d/<id>/i/<ttl_index_id>/` on disable |
| `DescribeTable`, `DescribeTimeToLive`, `GetShardIterator` | `Point read` | None | None |
| `ListTables`, `ListStreams`, `DescribeStream` | `Range read` | None | None |
| `GetItem`, `BatchGetItem`, `TransactGetItems` | `Point read` | None | None |
| `Query`, `Scan`, `GetRecords` | `Range read` | None | None |
| `PutItem` with `attribute_not_exists` on primary key | `Create` | Row key absent (`create_version = 0`), plus foreign-dataset unique-index absence and referenced-parent compares | Row and its new index entries |
| `PutItem` | `Replace` | Row key at the version read, absent included, on a foreign dataset or when a condition, `ReturnValues`, index or stream applies, plus foreign-dataset unique-index and parent/child foreign-key compares | Row, added or updated index entries and vacated index-entry deletes, or nothing when the row key is compared and the row read equals the written item |
| `UpdateItem` | `Read-dependent write` | Row key at the version read, absent included, plus foreign-dataset unique-index and parent/child foreign-key compares | Resulting row, added or updated index entries and vacated index-entry deletes, or nothing when the row read equals the resulting row or an absent key receives only `REMOVE` or `DELETE` |
| `DeleteItem` | `Delete` | Row key at the version read, absent included, plus foreign-dataset referencing-child range compares | Deletes row and its index entries when present at the snapshot, or nothing when absent |
| `BatchWriteItem` (`PutRequest`) | `Replace` | Per item as unconditional `PutItem`, after up-front validation of all tables and items | Per item as unconditional `PutItem` |
| `BatchWriteItem` (`DeleteRequest`) | `Delete` | Per item as unconditional `DeleteItem`, after up-front validation of all tables and items | Per item as unconditional `DeleteItem` |
| `TransactWriteItems` | `Read-dependent write` | Every touched table's catalog entry and description, every `ConditionCheck`, `Put`, `Update` and `Delete` row key at the version read (absent included), foreign-dataset unique-index and parent/child foreign-key compares, and `ClientRequestToken` when supplied | Every changed `Put` and `Update` row, every present `Delete` row's delete, added, updated and vacated index entries, and the leased `ClientRequestToken` record |
| TTL sweeper delete | `Read-dependent write` | Expired row key at the version read | Deletes row and its index and TTL entries, and writes a TTL-delete marker when a stream is active |

A write whose `ConditionExpression` fails at its snapshot writes nothing and
returns `ConditionalCheckFailedException` (or `TransactionCanceledException`),
carrying the item read when `ReturnValuesOnConditionCheckFailure: ALL_OLD` is
set. Secondary indexes are sparse: an item projects into an LSI or GSI only when
every key attribute of that index is present with its declared scalar type,
non-empty `S`/`B` bytes and an encoded index tuple of at most 1,280 bytes.
Foreground writes reject a resulting item that violates any declared LSI or
GSI key's type, non-emptiness or 1,280-byte tuple cap (`ValidationException`,
or `TransactionCanceledException` `ValidationError` in `TransactWriteItems`).
Deletes and overwrites treat pre-existing violating items as having no prior
entry in that index. TTL indexes never reject a write for a non-qualifying
TTL attribute and simply omit the TTL index entry. Online GSI creation in `UpdateTable` and TTL index
creation in `UpdateTimeToLive` follow
[11-indexes-schema.md](11-indexes-schema.md#online-backfill), skipping
pre-existing items that do not qualify for the index. They fence foreground
writers by rewriting the description at each lifecycle step
([16-sql.md](16-sql.md#statements)) and compare each scanned base row at the
version read when writing backfill entries, so concurrent updates or deletes
with elided index tombstones
([14-storage.md](14-storage.md#garbage-collection)) are never overwritten.

| Outcome | DynamoDB error | HTTP |
|---|---|---|
| Single-item `ConditionExpression` fails | `ConditionalCheckFailedException` | 400 |
| `TransactWriteItems` or `TransactGetItems` fails a per-action key or item check (primary, LSI or GSI key presence, type, non-emptiness or 1,280-byte tuple cap, item over 400 KiB, nesting limit or `UpdateExpression` path, type or overflow), or `TransactWriteItems` fails a condition or loses retries at deadline | `TransactionCanceledException` (`CancellationReasons`) | 400 |
| Single-item write loses serialization retries at deadline | `TransactionConflictException` | 400 |
| Concurrent request with the same `ClientRequestToken` is in flight | `TransactionInProgressException` | 400 |
| Repeated `ClientRequestToken` carries different parameters | `IdempotentParameterMismatchException` | 400 |
| Table or stream does not exist, or `UpdateTable` deletes a missing GSI | `ResourceNotFoundException` | 400 |
| `CreateTable` names a taken table, or a table transition is active | `ResourceInUseException` | 400 |
| Invalid expression, malformed attribute value, non-transactional key or item check, unknown or non-`Readable` LSI or GSI `IndexName` on `Query` or `Scan`, duplicate batch or `TransactWriteItems` key, `ConsistentRead: true` on a GSI, foreign constraint violation or unsupported parameter | `ValidationException` | 400 |
| Operation outside the core | `UnknownOperationException` | 400 |
| Transaction exceeds one log entry before intents land | `LimitExceededException` | 400 |
| Stream position fell below retention | `TrimmedDataAccessException` | 400 |
| Stream shard iterator expired | `ExpiredIteratorException` | 400 |
| Commit outcome unknown, snapshot compacted or request deadline passed | `InternalServerError` | 500 |
| Node cannot read what the request needs | `ServiceUnavailable` | 503 |

## Plans

`ConditionExpression`, `FilterExpression` and `UpdateExpression` evaluate in
the dialect's logical level at the read snapshot, never lowered to core
compares, preserving DynamoDB's strict per-type comparisons and expression
functions (`attribute_exists`, `attribute_not_exists`, `attribute_type`,
`begins_with`, `contains`, `size`, `if_not_exists`, `list_append`).

- **`Query`.** On a base table, lowers to a range scan of
  `t/<tenant>/d/<id>/r/<pk>` bounded by the sort-key condition (`=`, `<`, `<=`,
  `>`, `>=`, `BETWEEN`, `begins_with`), forward or reverse per
  `ScanIndexForward`. On an LSI or GSI, lowers to a range scan of
  `t/<tenant>/d/<id>/i/<index_id>/<idx_pk>`. An LSI `Query` or `Scan`
  requesting unprojected attributes fetches each base row at the same snapshot.
  On a GSI, `Select: "ALL_ATTRIBUTES"` on a `KEYS_ONLY` or `INCLUDE` index
  returns `ValidationException`. Unprojected attributes named in
  `ProjectionExpression` or `FilterExpression` on a GSI read as absent and are
  never fetched from the base table. `Limit` and the 1 MiB evaluated-size cap
  apply before `FilterExpression`, and `LastEvaluatedKey` carries the base
  primary key plus the index key on an index query.
- **`Scan`.** Lowers to a range scan of `t/<tenant>/d/<id>/r/` or
  `t/<tenant>/d/<id>/i/<index_id>/` using the same index-projection rules as
  `Query`. Parallel scan (`Segment`, `TotalSegments`) partitions the key space
  into `TotalSegments` disjoint segments. `Limit` and the 1 MiB evaluated-size
  cap apply before `FilterExpression`. `LastEvaluatedKey` carries the base
  primary key plus the index key on an index scan.
- **TTL.** Enabling TTL in `UpdateTimeToLive` creates and backfills
  `t/<tenant>/d/<id>/i/<ttl_index_id>/<ttl_seconds>/<base_key_sha256>`
  (with `<ttl_seconds>` set to `ceil(ttl)` as `Int` epoch seconds, tag `01`,
  `<base_key_sha256>` the 32-byte SHA-256 of the encoded `<base_pk>[/<base_sk>]`
  tuple under tag `04`, and the entry value holding the primary key `Map`, so
  TTL index keys never exceed the storage user-key cap) through the fenced
  online backfill lifecycle of
  [11-indexes-schema.md](11-indexes-schema.md#online-backfill). The TTL index
  indexes pre-existing and newly written items whose TTL attribute is a
  `Decimal` `N` with `0 <= ttl` and `ceil(ttl) <= i64::MAX` (larger future `N`
  values never expire before `Revision`'s 2112 ceiling and omit the index
  entry). Disabling TTL removes the TTL index from the description and
  range-deletes `t/<tenant>/d/<id>/i/<ttl_index_id>/`. Enabling when already
  enabled or disabling when already disabled returns `ValidationException`.
  Once the TTL index is `Readable`, a sweeper scans entries from the 5-year
  past cutoff at `now().latest` through
  `ttl_seconds <= floor((now().earliest - 1) / 1_000_000)` and deletes each
  item whose TTL attribute is still within 5 years of `now().latest` in a
  transaction comparing the catalog entry, table description and row key at the
  versions read. Concurrent updates or TTL disables therefore cancel the sweep,
  and bounded time ([02-timestamps.md](02-timestamps.md#provider-contract))
  never deletes an item early or past the 5-year cutoff. Reads see expired
  items until the sweeper commits their delete.
- **Streams.** Enabling a stream in `CreateTable` or `UpdateTable` creates a
  stream descriptor bounded below by its enable revision and attaches a BasisDB
  change feed ([01-mvcc.md](01-mvcc.md#change-streams)) to
  `t/<tenant>/d/<id>/r/`. Enabling when a stream is already enabled or
  disabling when no stream is enabled returns `ValidationException`. A rolling
  24-hour protected-timestamp window
  ([01-mvcc.md](01-mvcc.md#garbage-collection)) covers both
  `t/<tenant>/d/<id>/r/` and the reserved TTL-marker index prefix (`index_id =
  1`), holding `watermark` strictly below every retained stream revision so
  reading the prior visible version at `revision - 1` never hits `Compacted`,
  while any stream on the dataset is `ENABLED` or within its 24-hour `DISABLED`
  window. Each range covering `t/<tenant>/d/<id>/r/` is one shard. A split
  closes the parent shard and opens a child shard naming `ParentShardId` for
  each child range still covering `t/<tenant>/d/<id>/r/` (two when the split
  falls inside that prefix), and ranges covering `t/<tenant>/d/<id>/r/` do not
  merge while any `ENABLED` or unexpired `DISABLED` stream exists so every
  child shard has at most one parent. Sequence numbers encode `(revision, key_ordinal)` in fixed-width
  decimal (21 to 40 digits). `INSERT`, `MODIFY` and `REMOVE` records read the
  version at `revision` and the prior visible version below `revision` per
  `StreamViewType` within the stream descriptor's `[start_revision,
  end_revision]` bounds, omitting no-op versions, tombstones with no prior
  visible item and `DeleteTable` range-delete events. When a stream is active,
  each TTL sweeper delete writes a marker key `<base_pk>[/<base_sk>]` under
  reserved `index_id = 1` (same 2-byte `Int` encoding as row prefix `0`, so
  marker keys match their base row key length) in the same transaction (pruned
  past 24 hours). The stream reader checks whether that marker's `mod_version`
  at `revision` equals `revision`, so the TTL service `userIdentity` attaches
  only to sweeper deletes for the full 24-hour window. Disabling a stream in
  `UpdateTable` sets its `end_revision`, closes its open shards and retains its
  descriptor in `DISABLED` status for 24 hours without blocking a later
  `UpdateTable` from enabling a new stream descriptor at a higher
  `start_revision`. `DeleteTable`
  transitions any active stream to `DISABLED` at the delete revision,
  range-deletes rows and non-marker indexes, and emits a `delete-range` event
  on `t/<tenant>/d/<id>/r/` that closes its open shards at that revision without
  emitting `REMOVE` records. When any `ENABLED` or unexpired `DISABLED` stream
  exists, `DeleteTable` retains the description and the TTL-marker index until
  every `DISABLED` stream descriptor expires 24 hours after it was disabled,
  then deletes both.

## Transactions

Every transaction is serializable
([08-transactions.md](08-transactions.md#guarantees)) and externally consistent
under interval time ([02-timestamps.md](02-timestamps.md#commit-wait)).

- **`ConsistentRead: false`.** Eventual reads run as serializable current
  snapshot reads, which DynamoDB's eventual-consistency contract allows.
- **GSIs.** GSI entries commit synchronously in the base item's transaction, so
  GSI reads are serializable. `Query` and `Scan` with `ConsistentRead: true` on
  a GSI still return `ValidationException` to match DynamoDB's API.
- **Batches.** `BatchGetItem` runs as one multi-range snapshot read and returns
  overflow keys past 16 MiB in `UnprocessedKeys`. `BatchWriteItem` validates
  all tables and items up front, then commits each item as its own serializable
  transaction and returns unfinished items in `UnprocessedItems`.
- **Retries and idempotency.** A single-item write or `TransactWriteItems`
  whose compare fails or whose uncommitted snapshot hits `Compacted` reruns
  from a new snapshot until its deadline, returning a condition failure if the
  condition now fails or a conflict error if the deadline passes.
  `TransactGetItems` runs as one multi-range snapshot read and never aborts on
  contention. `ClientRequestToken` lowers to a leased idempotency record
  (`t/<tenant>/s/<token>`, [02-timestamps.md](02-timestamps.md)) written in the
  same transaction for 10 minutes. An identical retry returns the
  recorded outcome, a differing retry returns
  `IdempotentParameterMismatchException`, and an overlapping in-flight request
  with the same token returns `TransactionInProgressException`.
- **Large transactions.** Values above the 32 KiB blob threshold store as
  content-addressed blobs
  ([14-storage.md](14-storage.md#the-log-is-the-write-ahead-log)), so 400 KiB
  items fit in one log entry. A transaction exceeding the 256 KiB inline
  log-entry limit or 1,024-operation cap of
  [14-storage.md](14-storage.md#limits) (including a `TransactWriteItems` or a
  single-item write with many inline index projections) returns
  `LimitExceededException` until intents land at level 4.

## Protocol

BasisDB serves DynamoDB JSON 1.0 over HTTP/1.1 and HTTP/2, dispatching on
`X-Amz-Target` (`DynamoDB_20120810.<Operation>` and
`DynamoDBStreams_20120810.<Operation>`) with `Content-Type:
application/x-amz-json-1.0`. Authenticated connections negotiate TLS and
present Signature Version 4 credentials or a bearer token bound to a tenant,
database and schema. Local mode on loopback accepts unsigned requests and
defaults to tenant 0, the default database and the `public` schema.

Limits follow DynamoDB: 400 KiB per item, 1 MiB per `Query` or `Scan` page, 16
MiB and 100 keys per `BatchGetItem`, 16 MiB and 25 writes per `BatchWriteItem`,
and 4 MiB and 100 actions per `TransactGetItems` or `TransactWriteItems`. A key
whose encoded tuple exceeds the 1,280-byte user-key cap of
[14-storage.md](14-storage.md#keys) returns `ValidationException` (or
`TransactionCanceledException` `ValidationError` in `TransactGetItems` and
`TransactWriteItems`).
`CreateTable` and `UpdateTable` accept `BillingMode: "PAY_PER_REQUEST"` and
validate `ProvisionedThroughput` shape when supplied without metering capacity.

## Out of Scope

- PartiQL (`ExecuteStatement`, `BatchExecuteStatement`, `ExecuteTransaction`)
- Legacy non-expression parameters (`Expected`, `AttributeUpdates`,
  `KeyConditions`, `QueryFilter`, `ScanFilter`, `AttributesToGet`,
  `ConditionalOperator`)
- Capacity metering, throttling, auto-scaling, `ReturnConsumedCapacity` and
  `ReturnItemCollectionMetrics`
- Backups, point-in-time recovery APIs, export and import jobs, global tables,
  external streaming sinks, contributor insights, tags, resource policies and
  caching accelerators
- Isolation levels weaker than serializable

## Properties

| Invariant | Property | Where | Status |
|---|---|---|---|
| Conformance 1 | Key-value answers match DynamoDB Local | `basisdb-kvtest` | pending |
| Conformance 2 | Official DynamoDB SDK clients run the core suite unchanged | `tests/kv/sdk.sh` | pending |
| Contract 1 | Key-value stores items as typed maps of core values | `basisdb-kvtest` property | pending |
| Contract 1 | An item written in key-value reads the same in SQL | cluster driver | pending |
| Contract 3 | An unsupported operation or parameter refuses with a DynamoDB error and writes nothing | `basisdb-kvtest` | pending |
| Contract 6 | A key-value write to a SQL table honors its constraints or is refused | cluster driver | pending |
| Transactions | TransactWriteItems commits atomically across tables and deduplicates ClientRequestToken | cluster driver | pending |
| Streams | A table stream emits every committed item change once in timestamp order across splits | cluster driver | pending |
| TTL | An expired item is never deleted before bounded time passes its expiry | cluster driver | pending |
