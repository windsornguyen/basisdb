# Documents

BasisDB's documents dialect speaks MongoDB's core: its BSON types, its query,
projection and update languages, its indexes, its core aggregation stages, its
multi-document transactions, its change streams and its wire protocol.
Documents is one dialect over the core model and its catalog
([07-sql-kv-unification.md](07-sql-kv-unification.md)): it decides what a
command means and what its documents look like, never how they are stored.

This spec grows with the dialect. A command, operator or stage is implemented
only after its row in [Operations](#operations) gives its compares, writes and
errors.

## Conformance

Two checks define conformance to MongoDB's core, in this order of authority:

1. **Differential generator against MongoDB.** The generator from
   `basisdb-doctest` runs random documents, CRUD operations, query, projection
   and update operators, indexes, aggregation pipelines and transactions on
   BasisDB and on a real MongoDB instance, comparing returned documents,
   counts, write errors and error codes, and stops at the first difference.
2. **MongoDB's published `jstests`.** The upstream `jstests/core` and
   `jstests/change_streams` suites for the commands, operators, index types,
   aggregation stages, transactions and change streams in scope pass over the
   wire protocol, as `tests/documents/CONFORMANCE.md` records.

A command, operator, stage or option outside the core returns MongoDB error
code `115` (`CommandNotSupported`). It never approximates.

## Levels

Documents grows in levels, and each level's exit needs only that level and the
ones before it.

| Level | Adds | Exit |
|---|---|---|
| 1. CRUD | Wire protocol (`OP_MSG`, BSON, handshake, cursors), collections (`create`, `drop`, `renameCollection`, implicit create), every type in [Types](#types), `insert`, `find`, `update`, `replace`, `delete`, `findAndModify`, bulk writes (`ordered: true` and `false`), and every query, projection and update operator in scope, over `_id` keys alone | The differential generator and MongoDB's CRUD and operator `jstests` pass |
| 2. Indexes | `createIndexes`, `dropIndexes`, `listIndexes`, single-field, compound, unique, multikey and sparse indexes, fenced online backfill, and index-backed scans and sorts | Indexed plans match collection scans and MongoDB under the generator, and MongoDB's index `jstests` pass |
| 3. Aggregation | `aggregate` with `$match`, `$project`, `$addFields` (`$set`), `$group` and its accumulators, `$sort`, `$limit`, `$skip`, `$unwind`, `$lookup`, `$count`, `$facet`, and expression operators | The differential generator and MongoDB's `jstests` for all eleven stages pass |
| 4. Transactions and Streams | Multi-document transactions (`lsid`, `txnNumber`, `startTransaction`, `commitTransaction`, `abortTransaction`), retryable writes, consistency options, the intent protocol for large transactions, and `$changeStream` with resume tokens and pre/post images | MongoDB's transaction and change-stream `jstests` pass, and concurrent histories stay strictly serializable under fault injection |

## Types

Every collection is a `documents` dataset in the shared catalog with
`primary_key: ["_id"]`, under `(<database>, "public", <collection>)`. Keys use
the typed tuples of
[07-sql-kv-unification.md](07-sql-kv-unification.md#the-catalog):

- `(tenant, 0)` (`t/<tenant>/next`) holds the tenant's next dataset id
- `(tenant, 1, database)` and `(tenant, 1, database, "public")` mark the
  database and `public` schema
- `(tenant, 1, database, "public", collection)` holds `{ id: Int }`
- `(tenant, 2, id)` (`t/<tenant>/d/<id>`) holds the dataset description
- `(tenant, 2, id, -1, primary key...)` (`t/<tenant>/d/<id>/m/<primary key>`)
  holds `{}` on a `replace` of an existing document so change streams separate
  `replace` from `update`
- `(tenant, 2, id, 0, primary key...)` (`t/<tenant>/d/<id>/r/<primary key>`)
  holds each document whole as a core `Map`
- `(tenant, 2, id, index id, index key...)`
  (`t/<tenant>/d/<id>/i/<index id>/<index key>`, `index id >= 1`) holds each
  index entry

| BSON type | Core value | Notes |
|---|---|---|
| `Document` | `Map` | String keys kept sorted, duplicate keys return `2` (`BadValue`) |
| `Array` | `List` | Elements mapped recursively |
| `String` | `Str` | UTF-8 text |
| `Boolean` | `Bool` | `false` or `true` |
| `Null` | `Null` | Distinct from an absent field |
| `Double` | `Float` | IEEE 754 `f64`, including `-0.0`, `±Infinity` and `NaN` |
| `Int32`, `Int64` | `Int` | `Int32` range checked on input, stored as `i64`, returned as `Int32` when in `i32` range |
| `Decimal128` | `Decimal` | Finite only, `NaN` and infinities return `115` (`CommandNotSupported`) |
| `Binary` (subtype `0`) | `Bytes` | Generic binary payload |
| `Binary` (subtypes `1..=255`) | `Map` | `{ "$binary": Bytes, "$subType": Int }` (unsigned subtype, includes UUID subtype `4`) |
| `ObjectId` | `Map` | `{ "$oid": Str }`, 24 lowercase hex characters |
| `UTC Datetime` | `Map` | `{ "$date": Int }`, milliseconds since the Unix epoch |
| `Timestamp` | `Map` | `{ "$timestamp": { "t": Int, "i": Int } }`, unsigned 32-bit `t` and `i` |
| `RegExp` | `Map` | `{ "$regex": Str, "$options": Str }`, without NUL bytes |
| `MinKey`, `MaxKey` | `Map` | `{ "$minKey": 1 }` and `{ "$maxKey": 1 }` |

Unsupported and deprecated BSON types (`Undefined`, `DBPointer`, `Symbol`,
`JavaScript`, `JavaScriptWithScope`) return `115` (`CommandNotSupported`). A
user document matching one of the reserved `$`-wrapper shapes above returns `2`
(`BadValue`). `_id` cannot be an `Array` (`2` `BadValue`) or `RegExp` (`53`
`InvalidIdField`), and on a `documents` dataset a missing `_id` on insert gets
a generated `ObjectId`. Because core `Map` keeps keys sorted, embedded document
field order is normalized to key order on write.

**Key encoding.** Primary keys (`_id`) and index keys are standard tuples of
core key components (`Int`, `Str`, `Bool`, `Bytes`, `Decimal`, `Null`), with no
private format. Each field value encodes as `(rank, value...)` in MongoDB's
BSON comparison order, with no value component for singleton ranks: `MinKey`
(`0`), `Null` or absent (`1`), `NaN` (`2`), `-Infinity` (`3`), finite numbers
normalized to their exact `Decimal` value (`4`, so `1`, `1.0` and
`Decimal128("1.00")` share one key while `0.1` keeps its exact `f64` value),
`+Infinity` (`5`), `String` (`6`), `Document` (`7`, sorted `(Str, rank,
value...)` pairs terminated by `Int(0)`), `Array` (`8`, element `(rank,
value...)` tuples in index order terminated by `Int(-1)`, so `[]` is `(8, -1)`
and sorts before `[MinKey]` at `(8, 0, -1)`), `Binary` (`9`, `(length, subtype,
Bytes)`), `ObjectId` (`10`, 12-byte `Bytes`), `Boolean` (`11`), `UTC Datetime`
(`12`, `Int` ms), `Timestamp` (`13`, `(t, i)`), `RegExp` (`14`, `(pattern,
options)`), and `MaxKey` (`15`). Any write or `createIndexes` whose encoded
`_id` or index user key exceeds 1,280 bytes
([14-storage.md](14-storage.md#keys)) returns `115` (`CommandNotSupported`).

**Cross-dialect reads and writes.** SQL binds a `documents` dataset as `_id
JSONB` and `data JSONB` ([16-sql.md](16-sql.md#plans)), where `$oid`, `$date`,
`$timestamp`, `$regex`, `$minKey` and `$maxKey` are valid `JSONB`, and reading
a document holding `Bytes` (`Binary` subtype `0` or `$binary`) or non-finite
`Float` returns SQLSTATE `0A000`. Key-value and analytical dialects read each
core `Map` directly, and raw key-value writes whose key or key range overlaps
the catalog or any dataset's keys are refused by lowering contract 6
([07-sql-kv-unification.md](07-sql-kv-unification.md#the-lowering-contract)).
In reverse, Documents reads any SQL `table` in the `public` schema as
`<database>.<table>`, mapping column `field` ids to their current `name`s,
omitted SQL `NULL`s to BSON `Null`, and primary keys to `_id` alongside the key
columns' own `name`s (scalar for single-column keys, `Map` of key column names
for composite keys, 16-byte subtype-`0` `Binary` for keyless tables). A `table`
with a column named `_id` that is not its sole primary key returns `115`
(`CommandNotSupported`) rather than hiding that column. Catalog types map to
BSON directly (`date` to midnight UTC `UTC Datetime`, `timestamp` to `UTC
Datetime` refusing sub-millisecond values with `115` `CommandNotSupported`,
`decimal` to `Decimal128` refusing out-of-range values with `115`
`CommandNotSupported`, `uuid` to 36-character `String`, and `json` to its BSON
equivalent). Reading `time`, `interval` or an `objects` dataset returns `115`
(`CommandNotSupported`). Every insert, update, replace or delete on either a `documents` dataset or a
SQL `table` lowers through the shared dataset-write path (contract 6). On a
`documents` dataset it maintains BSON indexes. On a SQL `table`, it translates
`_id` back to the `primary_key` columns and never generates an `ObjectId` for
declared keys. Conflicting `_id` and key column values return `121`
(`DocumentValidationFailure`), and keyless tables use or generate the 16-byte
`Bytes` row id in the key alone. It maps field `name`s to `description.columns`
`field` ids (refusing unknown fields with `121`), omits BSON `Null` and absent
fields as SQL `NULL` on non-`json` columns, and converts BSON values to each
column's catalog `type` (`UTC Datetime` to `timestamp` microseconds or
midnight-UTC `date` days, and `String` to `uuid`). The shared write path then
encodes `table` keys, enforces `not_null`, `dialect`, `CHECK`, `UNIQUE` and
bidirectional `FOREIGN KEY` rules and their compares, and maintains SQL-encoded
indexes with SQL `NULL` semantics. Unique violations return `11000`
(`DuplicateKey`), and all other schema or constraint violations return `121`
(`DocumentValidationFailure`).

## Operations

Every operation on an existing dataset reads its catalog entry and description
at its snapshot and compares both at the versions read, so a concurrent `drop`,
`renameCollection`, `ALTER` or index lifecycle step makes the operation fail
instead of writing into a changed dataset. `drop`, `renameCollection` (source
and any `dropTarget: true` target), `createIndexes` and `dropIndexes` require
`description.kind == "documents"` and return `115` (`CommandNotSupported`) on
other dataset kinds. `dropIndexes` on `"_id_"` returns `72` (`InvalidOptions`),
and `dropIndexes: "*"` drops every non-`_id` index. On a missing collection,
`find`, `aggregate`, non-upsert `update`, `delete` and `drop` return empty or
zero results without creating it. `renameCollection`, `dropIndexes` and
`listIndexes` return `26` (`NamespaceNotFound`) on a missing collection.
`insert`, `createIndexes` and `upsert: true` writes (`update`, `replace`,
`findAndModify`) on a missing collection implicitly apply `create`'s compares
and writes, including `(tenant, 0)` and missing database and `public` schema
entries.

| Operation | Class | Compares, besides the catalog entry and description | Writes |
|---|---|---|---|
| `create` | Read-dependent write | Catalog entry `(tenant, 1, db, "public", coll)` absent, `(tenant, 0)` unchanged (or absent on the tenant's first dataset), and `(tenant, 1, db)` and `(tenant, 1, db, "public")` unchanged (or absent when created together) | Database and `public` schema entries if absent, catalog entry, incremented `(tenant, 0)` and description `(tenant, 2, id)` |
| `drop` | Delete | None | Deletes the catalog entry and range-deletes `[(tenant, 2, id), (tenant, 2, id + 1))` |
| `renameCollection` | Read-dependent write | Target catalog entry absent (or target catalog entry and description at versions read when `dropTarget: true`), plus target `(tenant, 1, target_db)` and `(tenant, 1, target_db, "public")` unchanged (or absent when created together). Self-rename returns `20` (`IllegalOperation`) | Target database and `public` schema entries if absent, moves the catalog entry to the target name, and range-deletes `[(tenant, 2, target_id), (tenant, 2, target_id + 1))` when `dropTarget: true` |
| `createIndexes` | Read-dependent write | On metadata steps: none (plus `create` compares on implicit creation). On each backfill batch: each backfilled document's `_id` key at its `t_fence` version (skipping documents modified after `t_fence`), plus each backfilled unique index key absent or already holding that document's `_id` | Advances the description through the fenced lifecycle ([11-indexes-schema.md](11-indexes-schema.md#online-backfill)) and writes missing index entries for unmodified `t_fence` documents (or retires the descriptor and range-deletes `[(tenant, 2, id, index id), (tenant, 2, id, index id + 1))` on `11000`) |
| `dropIndexes` | Read-dependent write | None | Retires and removes the index from `(tenant, 2, id)` and range-deletes `[(tenant, 2, id, index id), (tenant, 2, id, index id + 1))` |
| `insert` into an existing `documents` collection | Create | Via the shared dataset-write path: each `_id` key absent and each unique index key absent | Each document and its index entries |
| `update` with pinned `_id`, `upsert: false`, unindexed non-key path op, and no BSON-typed filter (or scalar filter on constrained non-null `table` columns without affected constraints) | Mutate | Pinned `_id` key present (`create_version != 0`), plus scalar field compares on constrained non-null `table` columns | Atomic path mutation on `(tenant, 2, id, 0, primary key...)` |
| `replace`, `update`, `findAndModify` (non-delete) with pinned `_id` on an existing `documents` collection | Replace | Via the shared dataset-write path: pinned `_id` key at the version read, absent included, and each added unique index key outside prior keys absent | Resulting document when changed (plus `{}` at `(tenant, 2, id, -1, primary key...)` when `replace` modifies an existing document), added index entries and deleted removed index entries |
| `delete`, `findAndModify` (`remove: true`) with pinned `_id` on an existing `documents` collection | Delete | Via the shared dataset-write path: pinned `_id` key at the version read, absent included | Deletes `(tenant, 2, id, 0, primary key...)`, any replace marker at `(tenant, 2, id, -1, primary key...)` (elided when absent), and the document's index entries |
| Single-document `insert` (implicit creation or on a `table`), and single-document `update`, `replace`, `delete`, `findAndModify` with scan, on a `table` dataset, or with implicit `upsert` creation (outside a transaction) | Read-dependent write | Via the shared dataset-write path: each matched or index-fetched row at the version read, each added unique index key outside prior keys absent, `table` foreign-key compares on a `table` dataset, `create` compares on implicit creation, and no live entry above snapshot in the scanned range (or "unchanged since the snapshot" over all read keys and ranges when `sort`, no-match `upsert` or `$expr` decides the outcome) | Resulting row or delete (plus `create` writes on implicit creation, replace marker on `documents` `replace` or delete of it on `delete`, and index entries) |
| `find` with pinned `_id`, `listIndexes` | Point read | None outside a transaction. Inside a transaction, "unchanged since the snapshot" over the catalog entry, description and read key, checked at `commitTransaction` | None |
| `find` with scan, `aggregate`, `listDatabases`, `listCollections`, `$changeStream` | Range read | None outside a transaction. Inside a transaction, "unchanged since the snapshot" over every catalog entry, description, key and range read (`$lookup` and absent collections included), checked at `commitTransaction` | None |

An `insert`, `update` or `replace` reads each new `_id` and unique key at its
snapshot first and checks for duplicates within the write, so a key already
taken returns `11000` (`DuplicateKey`) and only a key taken after the snapshot
fails the compare with `112` (`WriteConflict`). During `createIndexes` on a
unique index, each backfill batch compares each backfilled document's `_id` key
at its `t_fence` version (skipping documents modified after `t_fence`, whose
foreground writes already maintain the index) and compares each written unique
index key absent or already holding that document's `_id`. Validation verifies
every live document's unique keys point to its `_id`. If any duplicate exists
at or after `t_fence`, `createIndexes` retires and removes the index descriptor
from `(tenant, 2, id)`, range-deletes `[(tenant, 2, id, index id), (tenant, 2,
id, index id + 1))`, and returns `11000` (`DuplicateKey`). A `bulkWrite` lowers
each item as its corresponding `insert`, `update`, `replace` or `delete` above.
Non-unique index entries append the `_id` key. Unique index entries omit `_id`
and store it as the value, indexing missing and `null` values under rank `1`
unless the index is sparse (which omits documents having none of the indexed
fields). Multikey indexes unroll one array level per indexed path, pairing
fields within each element when compound index paths share an array prefix,
deduplicating identical index keys within one document, and returning `171`
(`CannotIndexParallelArrays`) when a document traverses arrays along two
indexed paths that do not share an array prefix.

**Operators in scope:** query (`$eq`, `$ne`, `$gt`, `$gte`, `$lt`, `$lte`,
`$in`, `$nin`, `$and`, `$or`, `$not`, `$nor`, `$exists`, `$type`, `$expr`,
`$mod`, `$regex`/`$options`, `$all`, `$elemMatch`, `$size`, `$bitsAllClear`,
`$bitsAllSet`, `$bitsAnyClear`, `$bitsAnySet`, `$comment`), projection
(inclusion, exclusion, `_id` suppression, dot paths, `$`, `$elemMatch`,
`$slice`, computed expressions), update (`$set`, `$unset`, `$inc`, `$mul`,
`$min`, `$max`, `$rename`, `$setOnInsert`, `$currentDate`, `$`, `$[]`,
`$[<id>]` with `arrayFilters`, `$addToSet`/`$each`, `$pop`, `$pull`,
`$push`/`$each`/`$position`/`$slice`/`$sort`, `$pullAll`, `$bit`, pipeline
updates with `$addFields`/`$set`, `$project`/`$unset` and
`$replaceRoot`/`$replaceWith`), and aggregation (`$match`, `$project`/`$unset`,
`$addFields`/`$set`, `$group` with all non-JavaScript accumulators, `$sort`,
`$limit`, `$skip`, `$unwind`, `$lookup` equality and pipeline forms, `$count`,
`$facet`, and standard expression operators).

| Outcome | MongoDB error code |
|---|---|
| A compare fails because another write landed | `112` `WriteConflict` (`TransientTransactionError` in transactions) |
| The commit's outcome is unknown | `89` `NetworkTimeout` or `50` `MaxTimeMSExpired` with `UnknownTransactionCommitResult` |
| A snapshot read falls below kept history | `239` `SnapshotTooOld` (`TransientTransactionError` in transactions without explicit `atClusterTime`) |
| A change stream's resume point falls below kept history | `286` `ChangeStreamHistoryLost` |
| The request's `maxTimeMS` deadline passed | `50` `MaxTimeMSExpired` |
| A write or `createIndexes` finds a unique key taken | `11000` `DuplicateKey` |
| An `update`, `replace` or `findAndModify` modifies `_id` | `66` `ImmutableField` |
| An operator receives an incompatible BSON type | `14` `TypeMismatch` |
| A document supplies a `RegExp` `_id` | `53` `InvalidIdField` |
| Two independent array paths appear in one compound index | `171` `CannotIndexParallelArrays` |
| A write to a SQL `table` violates its constraints | `121` `DocumentValidationFailure` |
| Malformed command, operator, type input or `Array` `_id` | `2` `BadValue` |
| `renameCollection` targets its own source collection | `20` `IllegalOperation` |
| A command names a missing collection where required | `26` `NamespaceNotFound` |
| `create` or `renameCollection` names an existing collection | `48` `NamespaceExists` |
| `createIndexes` conflicts with an existing index | `85` `IndexOptionsConflict` or `86` `IndexKeySpecsConflict` |
| `dropIndexes` names `"_id_"` or an invalid option is given | `72` `InvalidOptions` |
| `dropIndexes` names an unknown index | `27` `IndexNotFound` |
| `getMore` or `killCursors` names an unknown or expired cursor | `43` `CursorNotFound` |
| A command targets an aborted or unknown transaction | `251` `NoSuchTransaction` |
| A document exceeds 16 MiB | `10334` `BSONObjectTooLarge` |
| A transaction writes more than one log entry holds | `257` `TransactionTooLarge` |
| `$sort`, `$group` or `$facet` buffers more than 100 MiB | `292` `QueryExceededMemoryLimitNoDiskUseAllowed` |
| The node cannot read what the command needs | `133` `FailedToSatisfyReadPreference` |
| A command, operator, stage, BSON type, option, non-`documents` DDL target or key past 1,280 bytes is outside the core | `115` `CommandNotSupported` |

A transaction larger than one log entry ([14-storage.md](14-storage.md#limits))
returns `257` (`TransactionTooLarge`) until intents land at level 4. Inside a
multi-document transaction, every read and write records the catalog entries,
descriptions, keys and ranges it read (`$lookup` and absent collections
included) and validates "unchanged since the snapshot" over all of them at
`commitTransaction`. Predicates that depend on BSON type bracketing, missing
fields matching `null`, or array traversal run in the documents logical level
and do not lower to core compares. Scalar compares on `table` columns whose
schema fixes a non-null scalar type may lower directly under `Mutate`.

## Plans

A `find` or `aggregate` binds to a document plan. The planner applies rules,
not costs, in this order:

1. A filter on `_id` becomes a point read or range scan on
   `(tenant, 2, id, 0, ...)`.
2. A filter on a leading prefix of a unique index, then any other readable
   index, scans that index and fetches each document by `_id`, deduplicating
   multikey hits. On a multikey field, multiple range bounds intersect only
   when they lie inside one `$elemMatch`. Otherwise the scan bounds at most one
   predicate on that field and evaluates the remaining predicates in the
   documents logical level. A sparse index is skipped when the predicate can
   match missing fields or a `$sort` must include them.
3. A `$sort` matching the chosen index's leading non-multikey fields in one
   direction scans forward or backward without buffering. Sorts on a multikey
   field run in the documents logical level so bounded filters and array
   min/max semantics match a collection scan. Mixed-direction compound sorts
   use the non-multikey index prefix and sort within each prefix group in the
   logical level. `$limit` pushes into `$sort` for top-K execution.
4. Every other filter, projection, `$unwind`, `$lookup`, `$group`, `$sort` and
   `$facet` runs in the documents logical level.

`$lookup` reads its target at the outer query's snapshot. On a SQL `table`
dataset, rules 1 and 2 do not apply: scans read `(tenant, 2, id, 0, ...)` and
evaluate predicates in the documents logical level.

**Change streams.** `$changeStream` lowers to BasisDB's MVCC change feed
([01-mvcc.md](01-mvcc.md#change-streams)). No-op updates and replacements write
nothing (`modifiedCount: 0`). On an existing document in a `documents` dataset,
`replace` writes `{}` at `(tenant, 2, id, -1, primary key...)` in the same
transaction, and `delete` deletes that marker (elided when absent per
[14-storage.md](14-storage.md#garbage-collection)). A collection stream watches
`[(tenant, 2, id, -1), (tenant, 2, id, 1))` and its catalog entry.
Database and deployment streams watch `(tenant, 1, database, "public")` or
`(tenant, 1)` to track `documents` dataset ids and merge watched spans in
`(timestamp, key)` order up to the minimum resolved timestamp across them. On a
catalog-entry delete at `t` without a matching dataset range tombstone at `t`,
the stream looks up `id` under `(tenant, 1)` at `t` to populate
`to: { db, coll }` for `rename`. Versions map to `insert` (create equals mod timestamp),
`replace` (marker written at `t`, emitting `fullDocument` at `t` with no
`updateDescription`), `update` (`updateDescription` diffed against `t - 1`, no
`fullDocument` unless requested), `delete` (point tombstone), `drop` (dataset
range tombstone) and `rename` (catalog move), followed by `invalidate` on drop
or rename. `fullDocument` and `fullDocumentBeforeChange` read at `t` and
`t - 1`. A stream starting or resuming at `s` requires `s > watermark`
(returning `286` `ChangeStreamHistoryLost` when `s <= watermark`) and registers
its protected timestamp at `s - 1`
([01-mvcc.md](01-mvcc.md#garbage-collection)), so `t - 1` stays readable. Each
`_id` resume token encodes `(timestamp, key, seq)` (with distinct `seq` for
`drop` or `rename` and its trailing `invalidate`) for `resumeAfter`,
`startAfter` and `startAtOperationTime`, and trailing pipeline stages filter
the emitted stream.

## Transactions

A single-document write (`insertOne`, `updateOne`, `replaceOne`, `deleteOne`,
`findAndModify`) or standalone DDL outside a transaction is one BasisDB
transaction and retries `112` (`WriteConflict`) and internal `Compacted`
failures at a new snapshot until `maxTimeMS`. Multi-document `insert`, `update`
(`multi: true`), `delete` (`limit: 0`) and `bulkWrite` outside a transaction
scan for candidate `_id`s and lower each item or matched document as a
per-document pinned-`_id` transaction above, stopping on the first error when
`ordered: true` and collecting `writeErrors` when `ordered: false`.

A multi-document transaction (`startTransaction: true` with `lsid` and
`txnNumber` through `commitTransaction` or `abortTransaction`) runs as an
interactive transaction
([08-transactions.md](08-transactions.md#interactive-transactions)), buffering
every read and write, validating "unchanged since the snapshot" over every read
catalog entry, description, key and range at `commitTransaction`, and returning
`112` (`WriteConflict`) with `TransientTransactionError` on conflict. Command
errors inside a transaction (such as `11000` `DuplicateKey`) abort the
transaction so subsequent commands return `251` (`NoSuchTransaction`). DDL
inside a transaction returns `115` (`CommandNotSupported`). Retryable writes
deduplicate by `(tenant, lsid, txnNumber, stmtId)` in client session state
([08-transactions.md](08-transactions.md#identity-and-retries),
[14-storage.md](14-storage.md#the-manifest)). Each commit attempt uses a fresh
128-bit transaction identity so retries after an admission refusal or `112`
(`WriteConflict`) can commit, resolving any in-flight attempt through `Status`
before starting a new one so a statement never applies twice. Session state
retains each committed statement's write result (including `findAndModify`'s
returned document) until a higher `txnNumber` on `lsid` retires it, so client
retries return the recorded result without applying twice.

Every transaction is serializable
([08-transactions.md](08-transactions.md#guarantees)). BasisDB `Revision`
(`(us << 11) | logical` in [02-timestamps.md](02-timestamps.md#the-revision))
maps order-preservingly to BSON `Timestamp(t, i)` with `t = us / 1_000_000` and
`i = ((us % 1_000_000) << 11) | logical` for `operationTime`, `atClusterTime`
and `startAtOperationTime`. MongoDB's modes map as:

- **`readConcern`:** `"local"`, `"available"`, `"majority"`, `"linearizable"`
  and `"snapshot"` all run serializable. `"snapshot"` with `atClusterTime`
  reads at that timestamp and returns `239` (`SnapshotTooOld`) below the
  watermark.
- **`writeConcern`:** `{ w: "majority" }`, `{ w: 1 }`, numeric `w` within
  quorum and `{ j: true | false }` run as durable quorum commits. `{ w: 0 }`,
  numeric `w` above quorum and custom write-concern tags return `115`
  (`CommandNotSupported`).
- **`readPreference`:** `"primary"`, `"primaryPreferred"`, `"secondary"`,
  `"secondaryPreferred"` and `"nearest"` serve exact serializable reads, using
  followers only at resolved timestamps
  ([06-sharding-partitioning.md](06-sharding-partitioning.md#follower-reads)),
  with `"secondary"` returning `133` (`FailedToSatisfyReadPreference`) when no
  follower exists. Tag sets and `maxStalenessSeconds` return `115`
  (`CommandNotSupported`).

## Protocol

BasisDB serves MongoDB's wire protocol over `OP_MSG` with BSON framing, plus
`OP_QUERY` only for legacy `hello`/`isMaster` handshakes. Sessions accept the
commands official drivers require: `hello`, `isMaster`, `ping`, `buildInfo`,
`listDatabases`, `listCollections`, `listIndexes`, `getMore`, `killCursors`,
`endSessions`, `refreshSessions`, `commitTransaction`, `abortTransaction`,
`saslStart` and `saslContinue`. Cursors pin a snapshot within retention, batch
by `batchSize` and expire after an idle timeout. When the node requires a
client token, connections negotiate TLS before `SCRAM-SHA-256` authentication.
Local mode on loopback needs neither.

## Out of Scope

These are outside the core and return `115` (`CommandNotSupported`):

- Legacy opcodes other than the initial `OP_QUERY` handshake
- Server-side JavaScript (`$where`, `$function`, `$accumulator`, `mapReduce`)
- Full-text search (`$text`, text indexes, `$meta`) and vector search
  (`$search`, `$vectorSearch`)
- Geospatial queries and indexes (`2d`, `2dsphere`, `$geoNear`, `$geoWithin`,
  `$geoIntersects`, `$near`)
- Hashed, wildcard, partial, TTL, clustered and hidden indexes, and non-binary
  collations
- Capped collections, time-series collections, views, collection schema
  validators (`$jsonSchema`) and GridFS
- Aggregation stages outside the eleven core stages (such as `$out`, `$merge`,
  `$graphLookup`, `$unionWith`, `$setWindowFields`, `$bucket`, `$densify` and
  `$fill`)
- Sharding administration commands (`shardCollection`, `moveChunk`), since
  BasisDB partitions ranges automatically
  ([06-sharding-partitioning.md](06-sharding-partitioning.md))
- Unacknowledged writes (`w: 0`), custom write-concern tags, read-preference
  tags and isolation weaker than serializable

## Properties

| Invariant | Property | Where | Status |
|---|---|---|---|
| Conformance 1 | Document answers match MongoDB | `tests/documents/diff.sh` | pending |
| Conformance 2 | In-scope MongoDB jstests pass | `tests/documents/jstests.sh` | pending |
| Contract 1 | Documents store as typed maps | `basisdb-doctest` property | pending |
| Contract 1 | A document written in one dialect reads the same in SQL and Documents | cluster driver | pending |
| Contract 3 | An unsupported document command returns CommandNotSupported and writes nothing | `basisdb-doctest` property | pending |
| Indexes | An indexed document query returns the same documents as a collection scan | `basisdb-doctest` property | pending |
| Transactions | A single-document write retries serialization failures until maxTimeMS | cluster driver | pending |
| Change streams | A resumed change stream emits every committed document change once in order | cluster driver | pending |
