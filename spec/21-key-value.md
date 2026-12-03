# Key-Value

BasisDB's key-value dialect speaks DynamoDB: its items, its types, its
expressions, its secondary indexes, its TTL, its streams, its error codes and
its wire protocol. The bar is 100% coverage of DynamoDB's core API
([12-implementation-roadmap.md](12-implementation-roadmap.md#phase-6-sql-and-key-value-dialects)).
Key-value is one dialect over the core model and its catalog
([07-sql-kv-unification.md](07-sql-kv-unification.md)): it decides what a
request means and what its items look like, never how they are stored.

This spec grows with the dialect. An operation or parameter is implemented only
after its row in [Operations](#operations) gives its compares, writes and
errors.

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
| `N` (Number) | `Decimal`, exact base-10, up to 38 digits, exponent `-130` to `+126`, `-0` normalized to `0`, insignificant zeros stripped | `decimal` |
| `B` (Binary) | `Bytes`, raw bytes (base64 on the wire) | `bytes` |
| `BOOL` (Boolean) | `Bool` | Not a key type |
| `NULL` (Null) | `Null`, distinct from an absent attribute | Not a key type |
| `L` (List) | `List`, ordered heterogeneous elements | Not a key type |
| `M` (Map) | `Map`, string keys to attribute values | Not a key type |
| `SS`, `NS`, `BS` (Sets) | `Set`, non-empty sorted unique `Str`, `Decimal` or `Bytes` elements | Not a key type |

`Set` appends a tag to core `Value`
([07-sql-kv-unification.md](07-sql-kv-unification.md#values)), supporting
`Equal` and `NotEqual` and refusing ordering compares like `List` and `Map`.
Empty sets return `ValidationException`, and a `DELETE` update removing the
last element deletes the attribute. Empty `S` and `B` values are allowed in
non-key attributes and refused in primary and index key attributes with
`ValidationException`. Out-of-range numbers, `NaN`, infinities and malformed
input return `ValidationException`.

**Cross-dialect reads and writes.**

- **Other dialects reading `kv`.** SQL binds a `kv` dataset as a table with its
  declared primary key columns (`S` as `TEXT`, `N` as `NUMERIC`, `B` as
  `BYTEA`), so SQL's planner rules 1 and 2 scan primary keys, plus one `JSONB`
  column, `data`, holding the non-key attributes. Inside `data`, `SS` and `NS`
  read as sorted JSON arrays, and projecting `data` on an item with a `B` or
  `BS` non-key attribute returns SQLSTATE `0A000`. Document and analytical
  dialects read `kv` items through the same core values.
- **Key-value reading `table` and `documents`.** A SQL `table` with one or two
  primary key columns of catalog type `text`, `uuid`, `int`, `decimal` or
  `bytes` maps present columns by `name`: `text` and `uuid` to `S`, `int`,
  `decimal` and finite `float` in range to `N`, `bool` to `BOOL`, `bytes` to
  `B`, `timestamp`, `date` and `time` to `N`, `interval` to `M`, `json` to its
  matching DynamoDB value and `list<T>` to `L` with `NULL` for SQL `NULL`
  elements. SQL `NULL` columns are absent. Key lookups encode keys by the
  column's catalog type (`int` tag `01`, `decimal` tag `06`, `text` and `uuid`
  tag `02`, `bytes` tag `04`), hitting SQL's exact row keys. Any other `table`
  key shape, a `documents` dataset without fixed `S`/`N`/`B` keys or holding a
  top-level `List`, non-finite `Float` or out-of-range `Decimal` returns
  `ValidationException`.
- **Writes to foreign datasets.** Every insert, update or delete lowers through
  the shared dataset-write path
  ([07-sql-kv-unification.md](07-sql-kv-unification.md#the-lowering-contract)).
  Writing to a SQL `table` enforces column names, types, `not_null`, `dialect`
  rules, `CHECK`, unique indexes and foreign keys and maintains SQL's indexes,
  refusing violations with `ValidationException`. A raw key-value write
  overlapping the catalog or any dataset prefix is refused.

## Operations

Tables resolve through the tenant catalog at
`t/<tenant>/c/<database>/<schema>/<table>`, encoded as typed tuples starting
with the tenant
([07-sql-kv-unification.md](07-sql-kv-unification.md#the-catalog)). A table's
description at `t/<tenant>/d/<id>` sets `kind: "kv"`, `primary_key` to `[pk]`
or `[pk, sk]`, `columns` to the typed primary and index key attributes (`text`,
`decimal` or `bytes`), `indexes` to every LSI, GSI and TTL index, and `dialect`
to key roles, index projections, TTL settings and stream settings. Each item
stores whole as a core `Map` at `t/<tenant>/d/<id>/r/<pk>` or
`t/<tenant>/d/<id>/r/<pk>/<sk>`. Each LSI and GSI entry stores at
`t/<tenant>/d/<id>/i/<index_id>/<idx_pk>/[<idx_sk>/]<base_pk>[/<base_sk>]` with
a core `Map` of projected non-key attributes. Tags `02`, `06` and `04` match
DynamoDB sort-key order for `S`, `N` and `B`.

Every table operation reads the catalog entry and description at its snapshot
and compares both at the versions read, so a concurrent `DeleteTable` or
`UpdateTable` fails the operation instead of writing into a changed table.

| Operation | Compares, besides the catalog entry and description | Writes |
|---|---|---|
| `CreateTable` | Schema entry exists at the version read, catalog entry does not exist and `t/<tenant>/next` is unchanged | Incremented `t/<tenant>/next`, catalog entry and description |
| `DeleteTable` | None | Deletes catalog entry and range-deletes `t/<tenant>/d/<id>/` |
| `UpdateTable` | Description unchanged at each lifecycle step | Updated description, and on GSI delete range-deletes `t/<tenant>/d/<id>/i/<index_id>/` |
| `UpdateTimeToLive` | None | Updated description with TTL attribute and TTL index |
| `DescribeTable`, `ListTables`, `DescribeTimeToLive` | None | None |
| `GetItem`, `Query`, `Scan`, `BatchGetItem`, `TransactGetItems` | None | None |
| `PutItem` | Row key at the version read, absent included, when a condition, `ReturnValues`, index or foreign constraint applies | Row, deletes vacated index entries and writes new index entries |
| `UpdateItem` | Row key at the version read, absent included | Resulting row, deletes vacated index entries and writes new index entries |
| `DeleteItem` | Row key at the version read, absent included | Deletes row and its index entries |
| `BatchWriteItem` | Per item as `PutItem` or `DeleteItem`, after up-front validation of all tables and items | Per item as `PutItem` or `DeleteItem` |
| `TransactWriteItems` | Every touched table's catalog entry and description, every `ConditionCheck`, `Put`, `Update` and `Delete` row key at the version read (absent included), and `ClientRequestToken` when supplied | Every `Put`, `Update` and `Delete` row, its index entries and the leased `ClientRequestToken` record |
| TTL sweeper delete | Expired row key at the version read | Deletes row and its index and TTL entries |
| `ListStreams`, `DescribeStream`, `GetShardIterator`, `GetRecords` | None | None |

A write whose `ConditionExpression` fails at its snapshot writes nothing and
returns `ConditionalCheckFailedException` (or `TransactionCanceledException`),
carrying the item read when `ReturnValuesOnConditionCheckFailure: ALL_OLD` is
set. Secondary indexes are sparse: an item missing an index key attribute
writes no entry for that index, and a wrong scalar type for a declared index
key attribute returns `ValidationException`. Online GSI creation in
`UpdateTable` follows [11-indexes-schema.md](11-indexes-schema.md#online-backfill)
with the description-compare fence of
[17-answered-questions.md](17-answered-questions.md).

| Outcome | DynamoDB error | HTTP |
|---|---|---|
| Single-item `ConditionExpression` fails | `ConditionalCheckFailedException` | 400 |
| `TransactWriteItems` fails a condition or loses retries at deadline | `TransactionCanceledException` (`CancellationReasons`) | 400 |
| Single-item write loses serialization retries at deadline | `TransactionConflictException` | 400 |
| Concurrent request with the same `ClientRequestToken` is in flight | `TransactionInProgressException` | 400 |
| Repeated `ClientRequestToken` carries different parameters | `IdempotentParameterMismatchException` | 400 |
| Table, index or stream does not exist | `ResourceNotFoundException` | 400 |
| `CreateTable` names a taken table, or a table transition is active | `ResourceInUseException` | 400 |
| Invalid expression, type, key, duplicate batch/transaction key, item over 400 KiB, `ConsistentRead: true` on a GSI, foreign constraint violation or unsupported parameter | `ValidationException` | 400 |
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
  `t/<tenant>/d/<id>/i/<index_id>/<idx_pk>`. An LSI query requesting
  unprojected attributes fetches each base row at the same snapshot. A GSI
  query requesting unprojected attributes returns `ValidationException`.
- **`Scan`.** Lowers to a range scan of `t/<tenant>/d/<id>/r/` or
  `t/<tenant>/d/<id>/i/<index_id>/`. Parallel scan (`Segment`, `TotalSegments`)
  partitions the key space into `TotalSegments` disjoint segments. `Limit` and
  the 1 MiB evaluated-size cap apply before `FilterExpression`.
  `LastEvaluatedKey` carries the base primary key plus the index key on an
  index scan.
- **TTL.** Enabling TTL maintains
  `t/<tenant>/d/<id>/i/<ttl_index_id>/<ttl_seconds>/<base_pk>[/<base_sk>]` for
  items with a valid `N` TTL attribute in DynamoDB's expiration window. A
  sweeper scans entries with `ttl_seconds <= floor(now().earliest / 1_000_000)`
  and deletes each item in a transaction comparing its row key at the version
  read, so concurrent updates cancel the sweep and bounded time
  ([02-timestamps.md](02-timestamps.md#provider-contract)) never deletes an
  item early. Reads see expired items until the sweeper commits their delete.
- **Streams.** Enabling a stream attaches a BasisDB change feed
  ([01-mvcc.md](01-mvcc.md#change-streams)) to `t/<tenant>/d/<id>/r/` with a
  24-hour protected-timestamp window
  ([01-mvcc.md](01-mvcc.md#garbage-collection)). Each range covering the prefix
  is one shard, and a split closes the parent shard and opens two child shards
  naming `ParentShardId`. Sequence numbers encode `(revision, key_ordinal)` in
  fixed-width decimal. `INSERT`, `MODIFY` and `REMOVE` records read the new
  version at `revision` and the prior version below `revision` per
  `StreamViewType`, tagging TTL deletes with the TTL service identity.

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
  whose compare fails reruns from a new snapshot until its deadline, returning
  a condition failure if the condition now fails or a conflict error if the
  deadline passes. `TransactGetItems` runs as one multi-range snapshot read and
  never aborts on contention. `ClientRequestToken` lowers to a leased
  idempotency record (`t/<tenant>/s/<token>`,
  [17-answered-questions.md](17-answered-questions.md)) written in the same
  transaction for 10 minutes, returning the recorded outcome on identical retry
  and `IdempotentParameterMismatchException` on mismatch.
- **Large transactions.** Values above the 32 KiB blob threshold store as
  content-addressed blobs ([14-storage.md](14-storage.md#limits)), so 400 KiB
  items fit in one log entry. A `TransactWriteItems` past one log entry returns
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
[14-storage.md](14-storage.md#keys) returns `ValidationException`.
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
