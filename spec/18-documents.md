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
`primary_key: ["_id"]`, under `(<database>, "public", <collection>)`. Each
document is stored whole as a core `Map` at `t/<tenant>/d/<id>/r/<primary key>`.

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
| `Binary` (other subtypes) | `Map` | `{ "$binary": Bytes, "$subType": Int }` (includes UUID subtype `4`) |
| `ObjectId` | `Map` | `{ "$oid": Str }`, 24 lowercase hex characters |
| `UTC Datetime` | `Map` | `{ "$date": Int }`, milliseconds since the Unix epoch |
| `Timestamp` | `Map` | `{ "$timestamp": { "t": Int, "i": Int } }` |
| `RegExp` | `Map` | `{ "$regex": Str, "$options": Str }` |
| `MinKey`, `MaxKey` | `Map` | `{ "$minKey": 1 }` and `{ "$maxKey": 1 }` |

Deprecated BSON types (`Undefined`, `DBPointer`, `JavaScript`, `Symbol`,
`JavaScriptWithScope`) return `115` (`CommandNotSupported`). A user document
matching one of the reserved `$`-wrapper shapes above returns `2` (`BadValue`).
`_id` cannot be an `Array` (`2` `BadValue`), and a missing `_id` on insert gets
a generated `ObjectId`. Because core `Map` keeps keys sorted, embedded document
field order is normalized to key order on write.

**Key encoding.** Primary keys (`_id`) and index keys are standard tuples of
core key components (`Int`, `Str`, `Bool`, `Bytes`, `Decimal`, `Null`), with no
private format. Each field value encodes as `(rank, value)` in MongoDB's BSON
comparison order: `MinKey` (`0`), `Null` or absent (`1`), `NaN` (`2`),
`-Infinity` (`3`), finite numbers normalized to `Decimal` (`4`, so `1`, `1.0`
and `Decimal128("1.00")` share one key), `+Infinity` (`5`), `String` (`6`),
`Document` (`7`, sorted `(Str, rank, value)` pairs terminated by `Int(0)`),
empty `Array` (`8`, for multikey indexes), `Binary` (`9`, `(length, subtype,
Bytes)`), `ObjectId` (`10`, 12-byte `Bytes`), `Boolean` (`11`), `UTC Datetime`
(`12`, `Int` ms), `Timestamp` (`13`, `(t, i)`), `RegExp` (`14`, `(pattern,
options)`), and `MaxKey` (`15`).

**Cross-dialect reads and writes.** SQL binds a `documents` dataset as `_id
JSONB` and `data JSONB` ([16-sql.md](16-sql.md#plans)), where `$oid`, `$date`,
`$timestamp`, `$regex`, `$minKey` and `$maxKey` are valid `JSONB`, and reading
a document holding `Bytes` or non-finite `Float` returns SQLSTATE `0A000`.
Key-value and analytical dialects read each core `Map` directly, and raw
key-value writes into a collection's keys are refused by lowering contract 6
([07-sql-kv-unification.md](07-sql-kv-unification.md#the-lowering-contract)).
In reverse, Documents reads any SQL `table` in the `public` schema as
`<database>.<table>`, mapping column `field` ids to their current `name`s,
omitted SQL `NULL`s to BSON `Null`, and primary keys to `_id` (scalar for
single-column keys, `Map` for composite keys, 16-byte `Binary` for keyless
tables). Catalog types map to BSON directly (`date` to midnight UTC, `decimal`
to `Decimal128` refusing out-of-range values with `2` `BadValue`, `timestamp`
to `UTC Datetime` refusing sub-millisecond values with `115`
`CommandNotSupported`). Reading `time`, `interval` or an `objects` dataset
returns `115` (`CommandNotSupported`). Writing a SQL `table` enters the shared
dataset-write path (contract 6), returning `121` (`DocumentValidationFailure`)
on schema or constraint violations and `11000` (`DuplicateKey`) on unique
violations.

## Operations

Every operation on an existing collection reads its catalog entry and
description at its snapshot and compares both at the versions read, so a
concurrent `drop`, `renameCollection` or index lifecycle step makes the
operation fail instead of writing into a changed collection.

| Operation | Compares, besides the catalog entry and description | Writes |
|---|---|---|
| `create` | Catalog entry absent, `t/<tenant>/next` unchanged, and database and `public` schema entries unchanged (or absent when created together) | Database and `public` schema entries if absent, catalog entry, incremented `t/<tenant>/next` and description |
| `drop` | None | Deletes the catalog entry and range-deletes `t/<tenant>/d/<id>/` |
| `renameCollection` | Target catalog entry absent (or target catalog entry and description at versions read when `dropTarget: true`) | Moves the catalog entry to the target name (and range-deletes the replaced target when `dropTarget: true`) |
| `createIndexes`, `dropIndexes` | None | Advances the description through the fenced lifecycle ([11-indexes-schema.md](11-indexes-schema.md#online-backfill)), backfilling versioned entries on create and range-deleting `t/<tenant>/d/<id>/i/<index id>/` on drop |
| `insert` | Each `_id` key absent and each unique index key absent (plus `create` compares on implicit creation) | Each document and its index entries (plus catalog and description on implicit creation) |
| `update`, `replace`, `delete`, `findAndModify` with pinned `_id` | Pinned `_id` key at the version read, absent included, and each added unique index key outside prior keys absent | Resulting document (or deletes `_id`), added index entries and deleted removed index entries |
| `update`, `replace`, `delete`, `findAndModify` with scan | Each matched or index-fetched document at the version read, each added unique index key outside prior keys absent, and no live entry above snapshot in the scanned range (or "unchanged since the snapshot" over all read keys and ranges when `sort`, no-match `upsert` or `$expr` decides the outcome) | Resulting documents (or deletes matched `_id`s), added index entries and deleted removed index entries |
| `find`, `aggregate` outside a transaction | None | None |
| `find`, `aggregate` inside a transaction | "Unchanged since the snapshot" over every catalog entry, description, key and range read, `$lookup` included, checked at `commitTransaction` | None |
| `$changeStream` | None | None |

An `insert`, `update` or `replace` reads each new `_id` and unique key at its
snapshot first and checks for duplicates within the write, so a key already
taken returns `11000` (`DuplicateKey`) and only a key taken after the snapshot
fails the compare with `112` (`WriteConflict`). A `bulkWrite` lowers each item
as its corresponding `insert`, `update`, `replace` or `delete` above. Non-unique
index entries append the `_id` key. Unique index entries omit `_id` and store it
as the value, indexing missing and `null` values under rank `1` unless the index
is sparse (which omits documents lacking every indexed field). Multikey indexes
emit one entry per distinct array element, deduplicating within one document and
returning `171` (`CannotIndexParallelArrays`) when two fields of a compound
index are arrays.

**Operators in scope:** query (`$eq`, `$ne`, `$gt`, `$gte`, `$lt`, `$lte`,
`$in`, `$nin`, `$and`, `$or`, `$not`, `$nor`, `$exists`, `$type`, `$expr`,
`$mod`, `$regex`/`$options`, `$all`, `$elemMatch`, `$size`, `$bitsAllClear`,
`$bitsAllSet`, `$bitsAnyClear`, `$bitsAnySet`, `$comment`), projection
(inclusion, exclusion, `_id` suppression, dot paths, `$`, `$elemMatch`,
`$slice`, computed expressions), update (`$set`, `$unset`, `$inc`, `$mul`,
`$min`, `$max`, `$rename`, `$setOnInsert`, `$currentDate`, `$`, `$[]`,
`$[<id>]` with `arrayFilters`, `$addToSet`/`$each`, `$pop`, `$pull`,
`$push`/`$each`/`$position`/`$slice`/`$sort`, `$pullAll`, `$bit`, pipeline
updates over core stages), and aggregation (`$match`, `$project`,
`$addFields`/`$set`, `$group` with all non-JavaScript accumulators, `$sort`,
`$limit`, `$skip`, `$unwind`, `$lookup` equality and pipeline forms, `$count`,
`$facet`, and standard expression operators).

| Outcome | MongoDB error code |
|---|---|
| A compare fails because another write landed | `112` `WriteConflict` (`TransientTransactionError` in transactions) |
| The commit's outcome is unknown | `89` `NetworkTimeout` or `50` `MaxTimeMSExpired` with `UnknownTransactionCommitResult` |
| A snapshot read falls below kept history | `246` `SnapshotTooOld` |
| A change stream's resume point falls below kept history | `286` `ChangeStreamHistoryLost` |
| The request's `maxTimeMS` deadline passed | `50` `MaxTimeMSExpired` |
| A write or `createIndexes` finds a unique key taken | `11000` `DuplicateKey` |
| An `update` modifies `_id` | `66` `ImmutableField` |
| Two array fields appear in one compound index | `171` `CannotIndexParallelArrays` |
| A write to a SQL `table` violates its constraints | `121` `DocumentValidationFailure` |
| Malformed command, operator, type input or array `_id` | `2` `BadValue` |
| A command names a missing collection where required | `26` `NamespaceNotFound` |
| `create` or `renameCollection` names an existing collection | `48` `NamespaceExists` |
| `createIndexes` conflicts with an existing index | `85` `IndexOptionsConflict` or `86` `IndexKeySpecsConflict` |
| `dropIndexes` names an unknown index | `27` `IndexNotFound` |
| `getMore` or `killCursors` names an unknown or expired cursor | `43` `CursorNotFound` |
| A document exceeds 16 MiB | `10334` `BSONObjectTooLarge` |
| A transaction writes more than one log entry holds | `257` `TransactionTooLarge` |
| `$sort`, `$group` or `$facet` buffers more than 100 MiB | `292` `QueryExceededMemoryLimitNoDiskUseAllowed` |
| The node cannot read what the command needs | `133` `FailedToSatisfyReadPreference` |
| A command, operator, stage, BSON type or option is outside the core | `115` `CommandNotSupported` |

A transaction larger than one log entry ([14-storage.md](14-storage.md#limits))
returns `257` (`TransactionTooLarge`) until intents land at level 4. Document
predicates and BSON type matching run in the documents logical level and do not
lower to core compares.

## Plans

A `find` or `aggregate` binds to a document plan. The planner applies rules,
not costs, in this order:

1. A filter on `_id` becomes a point read or range scan on `t/<tenant>/d/<id>/r/`.
2. A filter on a leading prefix of a unique index, then any other readable
   index, scans that index and fetches each document by `_id`, deduplicating
   multikey hits. A sparse index is skipped when the predicate can match
   missing fields or a `$sort` must include them.
3. A `$sort` matching the chosen index's leading fields in one direction scans
   forward or backward without buffering. Mixed-direction compound sorts use
   the index prefix and sort within each prefix group in the logical level.
   `$limit` pushes into `$sort` for top-K execution.
4. Every other filter, projection, `$unwind`, `$lookup`, `$group`, `$sort` and
   `$facet` runs in the documents logical level.

`$lookup` reads its target at the outer query's snapshot. On a SQL `table`
dataset, rules 1 and 2 do not apply: scans read `t/<tenant>/d/<id>/r/` and
evaluate predicates in the documents logical level.

**Change streams.** `$changeStream` lowers to BasisDB's MVCC change feed
([01-mvcc.md](01-mvcc.md#change-streams)). A collection stream watches
`t/<tenant>/d/<id>/r/` and its catalog entry. Multi-range, database and
deployment streams merge watched ranges in `(timestamp, key)` order up to the
minimum resolved timestamp across them. Versions map to `insert` (create equals
mod timestamp), `update` or `replace` (`updateDescription` diffed against
`t - 1`), `delete` (point tombstone), `drop` (range tombstone) and `rename`
(catalog move), with `invalidate` on drop or rename. `fullDocument` and
`fullDocumentBeforeChange` read at `t` and `t - 1`. Each `_id` resume token
encodes `(timestamp, key)` for `resumeAfter`, `startAfter` and
`startAtOperationTime`, and trailing pipeline stages filter the emitted stream.

## Transactions

A single-document write outside a transaction (`insertOne`, `updateOne`,
`replaceOne`, `deleteOne`, `findAndModify`) is one BasisDB transaction and
retries `112` (`WriteConflict`) at a new snapshot until `maxTimeMS`.
Multi-document `insert`, `update` (`multi: true`), `delete` (`limit: 0`) and
`bulkWrite` outside a transaction run per-document transactions, stopping on
the first error when `ordered: true` and collecting `writeErrors` when
`ordered: false`.

A multi-document transaction (`startTransaction: true` with `lsid` and
`txnNumber` through `commitTransaction` or `abortTransaction`) runs as an
interactive transaction
([08-transactions.md](08-transactions.md#interactive-transactions)), validating
every read key and range at commit and returning `112` (`WriteConflict`) with
`TransientTransactionError` on conflict. DDL inside a transaction returns `115`
(`CommandNotSupported`). Retryable writes derive a deterministic transaction
identity stored in session state
([08-transactions.md](08-transactions.md#identity-and-retries)), so retries
never apply twice.

Every transaction is serializable
([08-transactions.md](08-transactions.md#guarantees)). MongoDB's modes map as:

- **`readConcern`:** `"local"`, `"available"`, `"majority"`, `"linearizable"`
  and `"snapshot"` all run serializable. `"snapshot"` with `atClusterTime`
  reads at that timestamp and returns `246` (`SnapshotTooOld`) below the
  watermark.
- **`writeConcern`:** `{ w: "majority" }`, `{ w: 1 }`, numeric `w` within
  quorum and `{ j: true | false }` run as durable quorum commits. `{ w: 0 }`
  and custom write-concern tags return `115` (`CommandNotSupported`).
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
| Contract 3 | An unsupported document command returns CommandNotSupported and writes nothing | `basisdb-doctest` property | pending |
| Indexes | An indexed document query returns the same documents as a collection scan | `basisdb-doctest` property | pending |
| Transactions | A single-document write retries serialization failures until maxTimeMS | cluster driver | pending |
| Change streams | A resumed change stream emits every committed document change once in order | cluster driver | pending |
