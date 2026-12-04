# Documents

BasisDB's documents dialect speaks MongoDB's core: its BSON types, its query,
projection and update languages, its indexes, its core aggregation stages, its
multi-document transactions, its change streams and its wire protocol.
Documents is one dialect over the core model and its catalog
([07-sql-kv-unification.md](07-sql-kv-unification.md)): it decides what a
command means and what its documents look like, never how they are stored.

This spec grows with the dialect. A command, operator or stage is implemented
only after its row in [Operations](#operations) gives its class, compares,
writes and errors.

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
`primary_key: ["_id"]` and `next_index` starting at `2`, under
`(<database>, "public", <collection>)`. Keys use the typed tuples of
[07-sql-kv-unification.md](07-sql-kv-unification.md#the-catalog):

- `(tenant, 0)` (`t/<tenant>/next`) holds the tenant's next dataset id
- `(tenant, 1, database)` and `(tenant, 1, database, "public")` mark the
  database and `public` schema
- `(tenant, 1, database, "public", collection)` holds `{ id: Int }`
- `(tenant, 2, id)` (`t/<tenant>/d/<id>`) holds the dataset description
- `(tenant, 2, id, 0, primary key...)` (`t/<tenant>/d/<id>/r/<primary key>`)
  holds each document whole as a core `Map`
- `(tenant, 2, id, index id, index key...)`
  (`t/<tenant>/d/<id>/i/<index id>/<index key>`, `index id >= 1`) holds each
  index entry. On `documents` datasets, `index id = 1` is reserved for `{}` at
  `(tenant, 2, id, 1, primary key...)` when `replace` modifies an existing
  document, and user indexes start at `index id = 2`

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
| `RegExp` | `Map` | `{ "$regex": Str, "$options": Str }`, options sorted alphabetically, without NUL bytes |
| `MinKey`, `MaxKey` | `Map` | `{ "$minKey": 1 }` and `{ "$maxKey": 1 }` |

Unsupported and deprecated BSON types (`Undefined`, `DBPointer`, `Symbol`,
`JavaScript`, `JavaScriptWithScope`) return `115` (`CommandNotSupported`). A
user document matching one of the reserved `$`-wrapper shapes above returns `2`
(`BadValue`). `_id` cannot be an `Array` or `RegExp` (`53` `InvalidIdField`) or
an embedded `Document` containing `$`-prefixed field names (`52`
`DollarPrefixedFieldName`). On a `documents` dataset, a missing `_id` on insert
gets a generated `ObjectId`. Because core `Map` keeps keys sorted, embedded
document field order is normalized to key order on write.

**Key encoding.** Primary keys (`_id`) and index keys are standard tuples of
core key components (`Int`, `Str`, `Bool`, `Bytes`, `Decimal`), with no
private format. Each field value encodes as `(rank, value...)` in MongoDB's
BSON comparison order, with no value component for singleton ranks: `MinKey`
(`0`), empty multikey `Array` (`1`, emitted only when an indexed path
terminates at `[]`), `Null` or absent (`2`), `Numbers` (`3`, followed by
numeric sub-rank `0` for `NaN`, `1` for `-Infinity`, `2` and exact `Decimal`
for finite numbers so `1`, `1.0` and `Decimal128("1.00")` share one key while
`0.1` keeps its exact `f64` value, or `3` for `+Infinity`), `String` (`4`,
`Str`), `Document` (`5`, `(field_rank, Str, field_value...)` tuples in `Map`
key order terminated by `Int(-1)`, comparing each field's BSON type rank before
its name and value so `{}` is `(5, -1)`, `{ b: 1 }` sorts before `{ a: "x" }`
and `{ a: 1 }` sorts before `{ b: NaN }`), `Array` (`6`, element `(rank,
value...)` tuples in index order terminated by `Int(-1)` for arrays inside
`Document` or directly nested inside an indexed array, so `[]` is `(6, -1)` and
sorts before `[MinKey]` at `(6, 0, -1)`), `Binary` (`7`, `(length, subtype,
Bytes)`), `ObjectId` (`8`, 12-byte `Bytes`), `Boolean` (`9`, `Bool`), `UTC
Datetime` (`10`, `Int` ms), `Timestamp` (`11`, `(t, i)`), `RegExp` (`12`,
`(pattern, options)`), and `MaxKey` (`13`). Any write or `createIndexes` whose
encoded `_id` or index user key exceeds 1,280 bytes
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
omitted SQL `NULL`s on non-`json` columns to BSON `Null` (leaving omitted
`json` columns absent so SQL `NULL` stays distinct from JSON `null`), and
primary keys to `_id` alongside the key columns' own `name`s (scalar for
single-column keys, `Map` of key column names for composite keys, 16-byte
subtype-`0` `Binary` for keyless tables). A `table` with a column named `_id`
that is not its sole primary key returns `115` (`CommandNotSupported`) rather
than hiding that column. Catalog types map to BSON directly (element-wise on
`list<T>`, preserving `Null` elements: `date` to midnight UTC `UTC Datetime`,
`timestamp` to `UTC Datetime` refusing sub-millisecond values with `115`
`CommandNotSupported`, `decimal` (and `Decimal` numbers inside `json`) to
`Decimal128` refusing out-of-range values with `115` `CommandNotSupported`,
`uuid` to 36-character lowercase `String`, and `json` to its BSON equivalent).
Reading or writing any dataset whose `kind`
is neither `"documents"` nor `"table"`, or any `table` with `time`, `interval`,
`list<time>` or `list<interval>` columns, returns `115`
(`CommandNotSupported`). Every insert, update, replace or delete on either a
`documents` dataset or a SQL `table` lowers through the shared dataset-write
path (contract 6). On a `documents` dataset it enforces `Map` documents with
valid `_id` and size limits, maintains BSON indexes, and deletes any replace
marker at `(tenant, 2, id, 1, primary key...)` (elided when absent) on delete.
On a SQL `table`, it translates `_id` back to the `primary_key` columns and
never generates an `ObjectId` for declared keys. Conflicting `_id` and key
column values return `121` (`DocumentValidationFailure`), and keyless tables
use or generate the 16-byte `Bytes` row id in the key alone. It maps field
`name`s to `description.columns` `field` ids (refusing unknown fields with
`121`), omits absent fields on all columns and BSON `Null` on non-`json`
columns as SQL `NULL` (storing BSON `Null` on `json` columns as JSON `null`),
and converts BSON values to each column's catalog `type` (element-wise on
`list<T>`, preserving `Null` elements: `UTC Datetime` to `timestamp`
microseconds or midnight-UTC `date` days, `String` to 16-byte `uuid` `Bytes`,
and inside `json` columns finite `Double` to `Decimal`, refusing `Bytes` and
non-finite `Float` with `121`). The shared write path then
encodes `table` keys, enforces `not_null`, `dialect`, `CHECK`, `UNIQUE` and
bidirectional `FOREIGN KEY` rules and their compares, and maintains SQL-encoded
indexes with SQL `NULL` semantics. Unique violations return `11000`
(`DuplicateKey`), and all other schema or constraint violations return `121`
(`DocumentValidationFailure`).

## Operations

Every operation on an existing dataset reads its catalog entry and description
at its snapshot and compares both at the versions read, so a concurrent `drop`,
`renameCollection`, `ALTER` or index lifecycle step makes the operation fail
instead of writing into a changed dataset. Every row below names one of the
seven operation classes of
[07-sql-kv-unification.md](07-sql-kv-unification.md#classification). Documents
evaluates filters and updates in its logical level over `Map` rows, so no
operation uses `Mutate`. `drop`, `renameCollection` (source and any existing
`dropTarget: true` target), `createIndexes`, `dropIndexes`, `listIndexes` and
collection `$changeStream` require `description.kind == "documents"` and return
`115` (`CommandNotSupported`) on other dataset kinds. `dropIndexes` on `"_id_"`
returns `72` (`InvalidOptions`),
and `dropIndexes: "*"` drops every user index (`index id >= 2`). On a missing
collection, `find`, non-`$changeStream` `aggregate`, non-upsert `update`,
`replace`, `delete` and `findAndModify`, and `drop` return empty or zero
results without creating it. `renameCollection`, `dropIndexes` and
`listIndexes` return `26` (`NamespaceNotFound`) on a missing collection.
Outside a transaction, `insert`, `createIndexes` and `upsert: true` writes
(`update`, `replace`, `findAndModify`) on a missing collection implicitly apply
`create`'s compares and writes, including `(tenant, 0)` and missing database
and `public` schema entries.

| Operation | Class | Compares, besides the catalog entry and description | Writes |
|---|---|---|---|
| `create` | Read-dependent write | Catalog entry `(tenant, 1, db, "public", coll)` absent, `(tenant, 0)` unchanged (or absent on the tenant's first dataset), and `(tenant, 1, db)` and `(tenant, 1, db, "public")` unchanged (or absent when created together) | Database and `public` schema entries if absent, catalog entry, incremented `(tenant, 0)` and description `(tenant, 2, id)` with `next_index: 2` |
| `drop` | Read-dependent write | None | Deletes the catalog entry and range-deletes `[(tenant, 2, id), (tenant, 2, id + 1))` when the collection exists |
| `renameCollection` | Read-dependent write | Target catalog entry absent (or target catalog entry and description at versions read when `dropTarget: true` and target exists), plus target `(tenant, 1, target_db)` and `(tenant, 1, target_db, "public")` unchanged (or absent when created together). Self-rename returns `20` (`IllegalOperation`) | Target database and `public` schema entries if absent, moves the catalog entry to the target name, and range-deletes `[(tenant, 2, target_id), (tenant, 2, target_id + 1))` when `dropTarget: true` and target exists |
| `createIndexes` | Read-dependent write | On metadata steps: none (plus `create` compares on implicit creation). On each backfill batch: each backfilled document's `_id` key at its `t_fence` version (skipping documents modified or deleted after `t_fence`), plus each backfilled unique index key absent (`create_version = 0` when absent at the batch snapshot) or at its `mod_version` (when already holding that document's `_id`) | Advances the description through the fenced lifecycle ([11-indexes-schema.md](11-indexes-schema.md#online-backfill)), records observed `dialect.multikey_paths`, and writes missing index entries for unmodified `t_fence` documents (or retires and removes the descriptor, range-deletes `[(tenant, 2, id, index id), (tenant, 2, id, index id + 1))`, and releases its `t_fence` protection on `11000`, `171` or `115`) |
| `dropIndexes` | Read-dependent write | None | Retires and removes each named user index (`index id >= 2`) from `(tenant, 2, id)` and range-deletes `[(tenant, 2, id, index id), (tenant, 2, id, index id + 1))` |
| `insert` into an existing `documents` collection (without new `multikey_paths`) | Create | Via the shared dataset-write path: each `_id` key absent and each unique index key absent | Each document and its index entries |
| `replace` with pinned `_id` on an existing `documents` collection (without new `multikey_paths`) | Replace | Via the shared dataset-write path: pinned `_id` key at the version read, absent included, each added `Readable` unique index key outside prior keys absent, and for each non-`Readable` unique index every post-image key absent or at its `mod_version` when already holding `_id` and every vacated key at its `mod_version` (`0` when absent) | Resulting document when changed (plus `{}` at `(tenant, 2, id, 1, primary key...)` when modifying an existing document), all post-image entries for non-`Readable` indexes (skipping a unique key already holding `_id`), added `Readable` index entries, and deleted vacated index entries (deleting a non-`Readable` unique key only when it holds `_id`) |
| `update`, `findAndModify` (non-delete) with pinned `_id` on an existing `documents` collection | Read-dependent write | Via the shared dataset-write path: pinned `_id` key at the version read, absent included, each added `Readable` unique index key outside prior keys absent, and for each non-`Readable` unique index every post-image key absent or at its `mod_version` when already holding `_id` and every vacated key at its `mod_version` (`0` when absent) | Resulting document when changed (plus `{}` at `(tenant, 2, id, 1, primary key...)` when `findAndModify` replaces an existing document, and updated `(tenant, 2, id)` when adding `multikey_paths`), all post-image entries for non-`Readable` indexes (skipping a unique key already holding `_id`), added `Readable` index entries, and deleted vacated index entries (deleting a non-`Readable` unique key only when it holds `_id`) |
| `delete`, `findAndModify` (`remove: true`) with pinned `_id` on an existing `documents` collection | Delete | Via the shared dataset-write path: pinned `_id` key at the version read, absent included, plus `mod_version` (`0` when absent) on each non-`Readable` unique index key read to verify `_id` | When matched, deletes `(tenant, 2, id, 0, primary key...)`, any replace marker at `(tenant, 2, id, 1, primary key...)` (elided when absent), and the document's index entries (deleting a non-`Readable` unique key only when it holds `_id`) |
| `insert` (implicit creation outside a transaction, new `multikey_paths`, or on a `table`), and `update`, `replace`, `delete`, `findAndModify` with scan, new `multikey_paths` on `replace`, on a `table` dataset, or with implicit `upsert` creation (outside a transaction) | Read-dependent write | Via the shared dataset-write path: each matched or index-fetched row at the version read, each new `_id` or target primary key absent, unique-index absence or `mod_version` compares as above, `table` foreign-key compares on a `table` dataset, `create` compares on implicit creation, and no live entry above snapshot in each scanned row or index range (or "unchanged since the snapshot" over all read keys and ranges when `sort`, no-match `upsert` or `$expr` decides the outcome) | Resulting row or delete (plus `create` writes on implicit creation, updated `(tenant, 2, id)` when adding `multikey_paths`, `{}` at `(tenant, 2, id, 1, primary key...)` on an existing `documents` `replace` or delete of it on `delete`, and index entries) |
| `find` with pinned `_id` | Point read | None outside a transaction. Inside a transaction, "unchanged since the snapshot" over the catalog entry, description and read key, checked at `commitTransaction` | None |
| `listIndexes` | Point read | None (refused inside a transaction with `263` `OperationNotSupportedInTransaction`) | None |
| `find` with scan, `aggregate` (non-`$changeStream`) | Range read | None outside a transaction. Inside a transaction, "unchanged since the snapshot" over every catalog entry, description, key and range read (`$lookup` and absent collections included), checked at `commitTransaction` | None |
| `listDatabases`, `listCollections`, `$changeStream` | Range read | None (refused inside a transaction with `263` `OperationNotSupportedInTransaction`) | None |

An `insert`, `update` or `replace` reads each new `_id` and enforced unique key
at its snapshot first and checks for duplicates within the write, so a key
already taken returns `11000` (`DuplicateKey`) and only a key taken after the
snapshot fails the compare with `112` (`WriteConflict`). While an index in
`description` is in `Declared`, `Backfilling` or `Validating` (not yet
`Readable`), foreground `insert`, `update` and `replace` write every post-image
entry for that index. On a non-`Readable` unique index, they read each
post-image unique key at the snapshot to return `11000` if held by another
`_id`, compare `mod_version` and skip the write if already holding this `_id`,
or compare `create_version = 0` and write `_id` when absent. Foreground
`update`, `replace` and `delete` also read each vacated unique key on a
non-`Readable` index at the snapshot, compare its `mod_version` (`0` when
absent), and delete it only when it holds this `_id`. `createIndexes` registers
a protected timestamp at `t_fence`
([01-mvcc.md](01-mvcc.md#garbage-collection)) until publication or retirement.
Each backfill batch scans `t_fence`, skips documents modified or deleted after
`t_fence` (whose foreground writes maintained every post-image entry), compares
each backfilled document's `_id` key at its `t_fence` version, and on a unique
index checks for duplicates within the batch and reads each target unique key
at the batch snapshot. It aborts with `11000` if another `_id` in the batch or
snapshot holds that key, skips the write and compares `mod_version` if it
already holds this `_id`, or writes `_id` and compares `create_version = 0`
when absent. Validation verifies at one snapshot that every live document's
entries exist in the new index and, on a unique index, point to its `_id`. On
any `11000` (`DuplicateKey`), `171` (`CannotIndexParallelArrays`) or `115`
(`CommandNotSupported`, key past 1,280 bytes) failure at or after `t_fence`,
`createIndexes` retires and removes the index descriptor from `(tenant, 2,
id)`, range-deletes `[(tenant, 2, id, index id), (tenant, 2, id, index id +
1))`, releases its `t_fence` protection, and returns that error. A `bulkWrite`
lowers each item as its corresponding `insert`, `update`, `replace` or `delete`
above. Non-unique index entries append the `_id` key, while unique index
entries omit `_id` and store it as the value. Both index missing and `null`
values under rank `2` unless the index is sparse. A sparse index omits any
expanded entry where every indexed field path is absent, including paths whose
remaining segments traverse an empty array or non-document. Each `documents`
index descriptor records its observed array path
prefixes in `dialect.multikey_paths`. `createIndexes` merges all array paths
observed during backfill into `(tenant, 2, id)` before publication, and every
CRUD write (inside or outside a transaction) extends `dialect.multikey_paths`
on `(tenant, 2, id)` whenever it traverses a new array path. An indexed field
is multikey once any prefix of its path (including the field itself) is in
`multikey_paths`. Multikey indexes expand each array encountered along
embedded-object segments of an indexed path, stopping after one array level
only when an array element is directly another array (encoded under rank `6`)
and encoding a terminal empty array `[]` under rank `1`. They pair fields
within each element when compound paths traverse the same array, deduplicate
identical index keys within one document, and return `171`
(`CannotIndexParallelArrays`) when a document traverses two array paths across
a compound index where neither path is a prefix of the other.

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
| `resumeAfter` names an `invalidate` or malformed resume token | `260` `InvalidResumeToken` |
| The request's `maxTimeMS` deadline passed | `50` `MaxTimeMSExpired` |
| A write or `createIndexes` finds a unique key taken | `11000` `DuplicateKey` |
| An `update`, `replace` or `findAndModify` modifies `_id` | `66` `ImmutableField` |
| An operator receives an incompatible BSON type | `14` `TypeMismatch` |
| A document supplies an `Array` or `RegExp` `_id` | `53` `InvalidIdField` |
| An embedded `Document` `_id` contains a `$`-prefixed field | `52` `DollarPrefixedFieldName` |
| Two array paths in one compound index are not a prefix of each other | `171` `CannotIndexParallelArrays` |
| A write to a SQL `table` violates its constraints | `121` `DocumentValidationFailure` |
| Malformed command, operator, type input or multi-write `txnNumber` | `2` `BadValue` |
| `renameCollection` targets its own source collection | `20` `IllegalOperation` |
| A command names a missing collection where required | `26` `NamespaceNotFound` |
| `create` or `renameCollection` names an existing collection | `48` `NamespaceExists` |
| `createIndexes` conflicts with an existing index | `85` `IndexOptionsConflict` or `86` `IndexKeySpecsConflict` |
| `dropIndexes` names `"_id_"` or an invalid option is given | `72` `InvalidOptions` |
| `dropIndexes` names an unknown index | `27` `IndexNotFound` |
| `getMore` names an unknown or expired cursor | `43` `CursorNotFound` |
| A retryable write or transaction carries a retired `txnNumber` | `225` `TransactionTooOld` |
| `startTransaction` or a retryable write conflicts with `max_txnNumber` | `117` `ConflictingOperationInProgress` |
| A command targets an aborted or unknown transaction | `251` `NoSuchTransaction` |
| A non-commit command targets an already committed transaction | `256` `TransactionCommitted` |
| A command is forbidden inside a multi-document transaction | `263` `OperationNotSupportedInTransaction` |
| A document exceeds 16 MiB | `10334` `BSONObjectTooLarge` |
| A transaction writes more than one log entry holds | `257` `TransactionTooLarge` |
| `$sort`, `$group` or `$facet` buffers more than 100 MiB | `292` `QueryExceededMemoryLimitNoDiskUseAllowed` |
| The node cannot read what the command needs | `133` `FailedToSatisfyReadPreference` |
| A command, operator, stage, BSON type, option, non-`documents` DDL, index or stream target or key past 1,280 bytes is outside the core | `115` `CommandNotSupported` |

A transaction larger than one log entry ([14-storage.md](14-storage.md#limits))
returns `257` (`TransactionTooLarge`) until intents land at level 4. Inside a
multi-document transaction, every read and write records the catalog entries,
descriptions, keys and ranges it read (`$lookup` and absent collections
included) and validates "unchanged since the snapshot" over all of them at
`commitTransaction`. Query predicates and update operators evaluate in the
documents logical level at the read snapshot and do not lower to core compares
or `Mutate`. Every dataset write lowers through the shared dataset-write path
(contract 6).

## Plans

A `find` or `aggregate` binds to a document plan. The planner applies rules,
not costs, in this order:

1. A filter on `_id` becomes a point read or range scan on
   `(tenant, 2, id, 0, ...)`.
2. A filter on a leading prefix of a unique index, then any other readable
   index, scans that index, fetches each document by `_id` (deduplicating
   multikey hits), and re-evaluates the full filter in the documents logical
   level. Multiple bounds on a multikey field, or bounds across compound index
   fields that share an array path in `multikey_paths`, combine in the scan
   only when those bounds lie inside one `$elemMatch` for each shared array
   path (for multiple bounds on one multikey field, every prefix of that field
   in `multikey_paths`, including the field itself). Otherwise at most one
   predicate narrows that array path, leaving remaining predicates and trailing
   fields on that array path unbounded in the scan. Equality on an `Array`
   literal scans both its first element's key (or rank `1` for `[]`) and its
   rank-`6` `Array` key, while range bounds (`$gt`, `$gte`, `$lt`, `$lte`)
   against an `Array` do not narrow a multikey field's span. A sparse index is
   skipped when the predicate can match missing fields or a `$sort` must include
   them.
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
`replace` writes `{}` at `(tenant, 2, id, 1, primary key...)` in the same
transaction, and any delete of the document deletes that marker (elided when
absent per [14-storage.md](14-storage.md#garbage-collection)). A collection
stream watches `(tenant, 1, database, "public", collection)` (including before
creation or across recreation after `startAfter`, returning `115`
`CommandNotSupported` whenever that entry names a non-`documents` dataset) and,
while bound to a `documents` dataset `id`, watches row span `[(tenant, 2, id,
0), (tenant, 2, id, 1))`. Database and deployment streams watch `(tenant, 1,
database, "public")` or `(tenant, 1)` to track `documents` dataset ids. Every
stream merges its watched row and catalog spans up to the minimum resolved
timestamp across them and emits each timestamp's events in `(timestamp, key,
seq)` resume-token order.

On a catalog-entry delete at `src_key = (tenant, 1, db, "public", coll)` for a
`documents` dataset `id` at `t`, the stream checks whether `id` has a dataset
range tombstone at `t`. If it does, the stream emits `drop` keyed at `src_key`
(`seq = 0`, deduplicated against `id`'s `t` range tombstone), follows it with
`invalidate` keyed at `src_key` (`seq = 1`) on a collection stream, and unbinds
`id`. Otherwise it looks up `id` under `(tenant, 1)` at `t` to find
`to = { dst_db, dst_coll }`, emits `rename` (`ns: { db, coll }`,
`to: { dst_db, dst_coll }`) keyed at `src_key` (`seq = 0`, followed on a
collection stream by `invalidate` at `seq = 1`), and unbinds `id` when `to`
lies outside the stream's watched catalog prefix. When `(tenant, 1, db,
"public", coll)` is written with `{ id }` for a `documents` dataset at `t` and
`(tenant, 2, id)` has `create_timestamp == t`, the stream binds `coll` to `id`.
When `(tenant, 2, id)` has `create_timestamp < t` (an existing collection
renamed onto `coll`), any `documents` dataset `old_id` replaced at `t - 1`
(`dropTarget: true`) is unbound and its `t` range tombstone is suppressed
without emitting `drop`. The stream looks up `id` under `(tenant, 1)` at
`t - 1` for its source `src_key = (tenant, 1, src_db, "public", src_coll)`. If
`src_key` lies outside the stream's watched catalog prefix, the stream emits
`rename` (`ns: { src_db, src_coll }`, `to: { db, coll }`) keyed at `src_key`
(`seq = 0`, followed on a collection stream by `invalidate` at `seq = 1`).
Database and deployment streams bind `coll` to `id` after `t`.

Row versions map to `insert` (create equals mod timestamp), `replace` or
`update` when `create < t`, and `delete` (row point tombstone). When
`create < t`, the stream point-reads `(tenant, 2, id, 1, primary key...)` at
`t`. It emits `replace` (with `fullDocument` at `t` and no `updateDescription`)
when that key holds a live value with `mod_timestamp == t`, and otherwise emits
`update` (with `updateDescription` diffed against `t - 1` and no `fullDocument`
unless requested). Dataset range tombstones and catalog moves map to `drop` and
`rename`. On a collection stream, `drop` or `rename` is followed by
`invalidate`, which closes the cursor when emitted (after `resumeAfter` or
`startAfter` filtering). Database and deployment streams emit `drop` or
`rename` without `invalidate` and stay open. `fullDocument` and
`fullDocumentBeforeChange` read at `t` and `t - 1`.

An unresumed stream takes a current snapshot `s >= watermark` (`286`
`ChangeStreamHistoryLost` otherwise), registers its protected timestamp at `s`
across `(tenant, 1)` and `(tenant, 2)`
([01-mvcc.md](01-mvcc.md#garbage-collection)), binds its watched `documents`
datasets at `s`, and emits `t > s`. `startAtOperationTime` (inclusive of its
least revision `s >= T`) and `resumeAfter` or `startAfter` on a
non-`invalidate` token (exclusive of `(s, key, seq)`) require `s > watermark`
(`286` when `s <= watermark`), register their protected timestamp at `s - 1`
across `(tenant, 1)` and `(tenant, 2)`, bind watched `documents` datasets at
`s - 1`, and start the MVCC feed after `s - 1` (filtering events at or below
`(s, key, seq)` for `resumeAfter` and `startAfter`), so `t - 1` pre-images, `t`
replace markers and rename sources and targets stay readable. On an
`invalidate` token at `s`, `startAfter` instead requires `s >= watermark`
(`286` otherwise), registers its protected timestamp at `s` across `(tenant, 1)`
and `(tenant, 2)`, binds watched `documents` datasets at `s` (binding a
collection stream to whatever `documents` dataset `id`, if any, `(tenant, 1,
database, "public", collection)` holds at `s`), and starts the MVCC feed after
`s` (`t > s`). A collection renamed onto `coll` at `s` is therefore watched at
once without replaying the closing `invalidate` or any dropped dataset's range
tombstone. Each `_id` resume token encodes `(timestamp, key, seq)` with
distinct `seq` for multiple events from one key at `t` (such as `drop` or
`rename` and its trailing `invalidate`) and an `invalidate` flag on
`invalidate`. Passing an `invalidate` or malformed token to `resumeAfter`
returns `260` (`InvalidResumeToken`), while `startAfter` starts a new stream
after it. Trailing pipeline stages filter the emitted stream.

## Transactions

A single-document write (`insertOne`, `updateOne`, `replaceOne`, `deleteOne`,
`findAndModify`) or single-step standalone DDL outside a transaction is one
BasisDB transaction and retries `112` (`WriteConflict`) and internal `Compacted`
failures at a new snapshot until `maxTimeMS`. Multi-document `insert`, `update`
(`multi: true`), `delete` (`limit: 0`) and `bulkWrite` outside a transaction
scan for candidate `_id`s on `multi: true` and `limit: 0` and lower each item
or candidate as a single-document transaction above, stopping on the first
error when `ordered: true` and collecting `writeErrors` when `ordered: false`.
Each `multi: true` candidate runs with `upsert: false`. When `upsert: true` and
zero candidates are found or all candidates fail to match, the update runs one
`Read-dependent write` scan-upsert transaction.

A multi-document transaction (`startTransaction: true` with `lsid` and
`txnNumber` through `commitTransaction` or `abortTransaction`) runs as an
interactive transaction
([08-transactions.md](08-transactions.md#interactive-transactions)), buffering
every read and write, validating "unchanged since the snapshot" over every read
catalog entry, description, key and range at `commitTransaction`, and returning
`112` (`WriteConflict`) with `TransientTransactionError` on conflict. CRUD
command and write errors inside a transaction (such as `11000` `DuplicateKey`,
`14` `TypeMismatch` or `2` `BadValue`) abort the transaction so subsequent
commands return `251` (`NoSuchTransaction`). Commands forbidden in transactions
(`listDatabases`, `listCollections`, `listIndexes`, `$changeStream` and
informational commands with `autocommit: false`) return `263`
(`OperationNotSupportedInTransaction`) without aborting an active transaction.
DDL or implicit collection creation inside a transaction aborts the transaction
and returns `115` (`CommandNotSupported`). Passing `txnNumber` without
`autocommit: false` on `multi: true` updates or `limit: 0` deletes returns `2`
(`BadValue`). Retryable writes and `commitTransaction` deduplicate by `(tenant,
lsid, txnNumber, stmtId)` in replicated session state
([08-transactions.md](08-transactions.md#identity-and-retries),
[14-storage.md](14-storage.md#the-manifest)) committed atomically with the
write or transaction commit and routed deterministically by `(tenant, lsid)`.
Each commit attempt uses a fresh 128-bit transaction identity so retries after
an admission refusal or `112` (`WriteConflict`) can commit, resolving any
in-flight attempt through `Status` before starting a new one so a statement
never applies twice.

Replicated session state records the highest `txnNumber` on `(tenant, lsid)`
with its state (`retryable`, `in_progress`, `committed` or `aborted`), refuses
`txnNumber < max_txnNumber` with `225` (`TransactionTooOld`), and retains
`max_txnNumber`'s committed statement results (including `findAndModify`'s
returned document) and transaction outcome until a higher `txnNumber` retires
them. Every session-state write, retryable write and `commitTransaction`
compares `(tenant, lsid)`'s session state at its `mod_version` (`0` when
absent) and re-checks on conflict so an aborted, superseded or retired
`txnNumber` cannot commit.

When `txnNumber > max_txnNumber` (or no session state exists), the session
advances `(tenant, lsid)` before returning:

- `startTransaction: true` (`autocommit: false`) durably records
  `(max_txnNumber = txnNumber, in_progress)` before taking snapshot `s`, or
  `(max_txnNumber = txnNumber, aborted)` when that first command fails
  (including `263` or `115`).
- Any command with `autocommit: false` and no `startTransaction: true`
  (including `abortTransaction` and `commitTransaction`) durably records
  `(max_txnNumber = txnNumber, aborted)` and returns `251`
  (`NoSuchTransaction`).
- A retryable write without `autocommit: false` durably advances `(tenant,
  lsid)` to `(max_txnNumber = txnNumber, retryable)` atomically with its write,
  or before returning when it matches zero rows or fails.

Aborting an active `in_progress` transaction durably records `(max_txnNumber,
aborted)` before returning. This applies to `abortTransaction` (returning
`{ ok: 1 }`), a CRUD or `115` error, a `commitTransaction` failure such as
`112` `WriteConflict` (returning that error), and an `autocommit: false`
command arriving at a coordinator without that transaction's buffer (returning
`251` `NoSuchTransaction`).

When `txnNumber == max_txnNumber`, `startTransaction: true` returns `117`
(`ConflictingOperationInProgress`). Without `startTransaction: true`, a
repeated `commitTransaction` on a `committed` `max_txnNumber` returns
`{ ok: 1 }`, while `abortTransaction` or further CRUD commands with
`autocommit: false` on a `committed` `max_txnNumber` return `256`
(`TransactionCommitted`). Any command with `autocommit: false` on an `aborted`
or `retryable` `max_txnNumber` returns `251` (`NoSuchTransaction`). A retryable
write without `autocommit: false` reuses `max_txnNumber` only when its state is
`retryable`, returning `117` if `in_progress`, `256` if `committed` or `251` if
`aborted`.

Every transaction is serializable
([08-transactions.md](08-transactions.md#guarantees)). BasisDB `Revision`
(`(us << 11) | logical` in [02-timestamps.md](02-timestamps.md#the-revision),
up to `t <= u32::MAX`) maps order-preservingly to BSON `Timestamp(t, i)` with
`t = us / 1_000_000` and `i = ((us % 1_000_000) << 11) | logical` for
`operationTime`, `atClusterTime`, `afterClusterTime` and
`startAtOperationTime`. Decoding a client `Timestamp(t, i)` refuses
`Timestamp(0, 0)` with `2` (`BadValue`). When `(i >> 11) >= 1_000_000`,
`atClusterTime` clamps to `((t * 1_000_000 + 999_999) << 11) | 2047`, and
`afterClusterTime` or `startAtOperationTime` advances to `((t + 1) *
1_000_000) << 11`. MongoDB's modes map as:

- **`readConcern`:** `"local"`, `"available"`, `"majority"`, `"linearizable"`
  and `"snapshot"` all run serializable, with `afterClusterTime` reading at or
  above that revision. `"snapshot"` with `atClusterTime` reads at that
  timestamp and returns `239` (`SnapshotTooOld`) below the watermark.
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
by `batchSize` and expire after an idle timeout. `killCursors` reports unknown
or expired cursor ids in `cursorsNotFound` with `ok: 1`, and `getMore` cannot
cross a multi-document transaction boundary (`263`
`OperationNotSupportedInTransaction`). When the node requires a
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
- Unacknowledged writes (`w: 0`), write-concern `w` above quorum, custom
  write-concern tags, read-preference tag sets and `maxStalenessSeconds`
  (weaker `readConcern` levels run serializable rather than weakening
  isolation)

## Properties

| Invariant | Property | Where | Status |
|---|---|---|---|
| Conformance 1 | Document answers match MongoDB | `tests/documents/diff.sh` | pending |
| Conformance 2 | In-scope MongoDB jstests pass | `tests/documents/jstests.sh` | pending |
| Contract 1 | Documents store as typed maps | `basisdb-doctest` property | pending |
| Contract 1 | A document written in one dialect reads the same in SQL and Documents | cluster driver | pending |
| Contract 3 | An unsupported document command returns CommandNotSupported and writes nothing | `basisdb-doctest` property | pending |
| Contract 6 | A document write to a SQL table honors its constraints or is refused | cluster driver | pending |
| Indexes | An indexed document query returns the same documents as a collection scan | `basisdb-doctest` property | pending |
| Transactions | A single-document write retries serialization failures until maxTimeMS | cluster driver | pending |
| Change streams | A resumed change stream emits every committed document change once in order | cluster driver | pending |
