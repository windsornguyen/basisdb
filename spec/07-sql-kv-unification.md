# The Core Model and Its Dialects

BasisDB has one core model: typed values under ordered keys, changed by
transactions made of compares and operations. Every API is a dialect that
lowers into that model. A dialect decides what a request means and what its
values look like. Storage decides how they are encoded on disk
([14-storage.md](14-storage.md)), and physical projections such as columnar
segments derive from them.

This is the MLIR idea applied to databases. Source semantics stay visible
until a level can represent them without loss, and every level below the
dialect is shared.

## Levels

| Level | What it holds | Where it lives |
|---|---|---|
| Surface | A parsed request in the dialect's own terms | SQL syntax tree, KV and document requests |
| Logical | The dialect's typed plan | `basisdb-sql` `Command` and `Logical` |
| Transaction | Compares and operations on core values | `basisdb-mvcc` `Txn` ([08-transactions.md](08-transactions.md)) |
| Placement | Ranges and participants | the range directory ([06-sharding-partitioning.md](06-sharding-partitioning.md)) |
| Physical | Encoded versions, runs and projections | the storage engines ([14-storage.md](14-storage.md)) |
| Replication | Deterministic log entries | Raft ([10-consensus.md](10-consensus.md)) |

A dialect owns the first two levels. Everything from the transaction level
down is shared, and no dialect adds a private format below it.

Writes always lower to transactions. Reads lower to key and range scans at
one snapshot, or to a projection that is fresh at that snapshot, and the
dialect evaluates its filters and aggregates over what they return.

## The Core Model

### Values

```text
Value = Null | Bool | Int(i64) | Float(f64) | Str | Bytes | List | Map | Decimal
```

`Map` keys are strings, kept sorted. `Bytes` holds byte data or a 16-byte
UUID, and nothing else. `Decimal` is an exact, arbitrary-precision decimal that is always
finite and keeps its scale, so `1.00` stays `1.00` while comparing equal to
`1`. Each variant has a fixed tag in the wire and storage codecs, and new
variants only append tags.

`Value` also has a derived order, variant first and then contents. Only
in-memory structures that need some deterministic order use it. Compares use
the rules below, and keys use encodings that preserve their dialect's order.

### Paths

A path selects a field inside a value: a sequence of map keys and list
indexes. A path either finds a value, which may be `Null`, or finds nothing.
A missing map key, an index past the end, and a step into a non-container all
find nothing. Absent is not `Null`.

### Transactions

A transaction is a set of compares, a success branch and a failure branch
([08-transactions.md](08-transactions.md#transaction-shapes)). Compares are
preconditions on the whole transaction, never row filters. An operation is a
put, a range delete, an atomic mutation or a range read. A compare targets a
key's create version, mod version or version count, its whole value, one
field of its value by path, or "unchanged since `s`" over a key range, which
counts deletes ([08-transactions.md](08-transactions.md#transaction-shapes)).

### Compare Semantics

A value compare evaluates `stored <op> target` with these rules:

1. **Numbers compare by value.** `Int`, `Float` and `Decimal`, in any
   pairing, compare as numbers, exactly. An `i64` above 2^53 is never rounded
   through `f64`, and `-0.0` equals `+0.0`. Every NaN equals every other NaN
   and orders above `+Infinity`, as in Postgres.
2. **Other same variants compare by contents.** Strings and bytes compare
   bytewise, which for strings is Postgres's `C` collation, and `false` orders
   below `true`. `Null`, lists and maps support only `Equal` and `NotEqual`,
   applying these rules to each element.
3. **Equality across types is defined.** Values of two variants that are not
   both numeric are unequal. `Null` equals only `Null`.
4. **Ordering across types is refused.** Any ordering operator between two
   variants that are not both numeric, or on `Null`, lists or maps, refuses
   the whole transaction with a typed error naming both types. Every replica
   evaluates the same refusal at apply, and the transaction writes nothing.
5. **Absent fails every compare.** A path that finds nothing makes the
   compare false, whatever the operator.

A dialect whose semantics differ, such as SQL's three-valued logic, keeps
them in its own logical level and lowers only what these rules express
exactly.

## The Lowering Contract

Every dialect obeys these invariants. Each has a property that checks it
([Properties](#properties)).

1. **Dialects store core values.** A dialect writes values the core model can
   read field by field. It never stores its own byte encoding of a structured
   value. A row is a `Map`, a document is a `Map` or `List`, and only byte
   data and 16-byte UUIDs are `Bytes`.
2. **One catalog.** A name in the catalog names exactly one dataset, whatever
   dialect created it, and every dialect resolves names through it.
3. **Lower exactly or refuse.** A lowering either preserves the source
   semantics or refuses with a typed error in the dialect's own error model.
   It never approximates.
4. **Every dependency is a compare.** Each read that a write depends on
   appears as a compare in the same transaction, so the transaction commits
   only if what it read still holds
   ([08-transactions.md](08-transactions.md#interactive-transactions)).
5. **Apply is deterministic.** A lowered transaction applies as a pure
   function of the range's state, the transaction and the branch
   ([08-transactions.md](08-transactions.md#invariants)).
6. **A description binds every writer.** Every dialect lowers every insert,
   update, and delete of a dataset's rows through one shared dataset-write
   path. When the key or key range of a raw key-value write overlaps the
   catalog or any dataset's keys, BasisDB refuses the write with a typed error.
   That check depends on the key alone.

   The dataset-write path reads the catalog entry and the description at its
   snapshot. It compares both at the versions from that read.

   On a `table` dataset, the path:

   - reads each matched row and each target primary key, including absent keys,
     so an insert or primary-key change refuses a taken key
   - maps only the description's columns and refuses unknown columns
   - checks each value against its column's `type`, `not_null`, and `dialect`
     rules
   - evaluates `CHECK` expressions on each written row and refuses `false`
   - enforces unique indexes and foreign keys in both directions against the
     snapshot overlaid with the transaction's own writes
   - adds the compares that keep every read valid at commit
   - deletes vacated primary keys
   - writes and deletes the dataset's index entries with its rows

   On a `documents` dataset, the path accepts any shape the description allows.
   It maintains the dataset's indexes.

## Why Values and Transactions Suffice

Every dialect lowers to two primitives: `Value`, what data is, and the
transaction, how data changes. Keys, the catalog, indexes and every dialect
operation are functions over these two, not further primitives.

### Meaning of a transaction

A store state `σ` maps each key to its versions. A transaction
`t = (C, S, F)` committed at timestamp `τ` means:

```text
⟦t⟧(σ, τ) = (σ, error)              if any compare in C refuses in σ below τ, or the chosen branch refuses
            (apply(S, σ, τ), true)  if every compare in C holds in σ below τ
            (apply(F, σ, τ), false) otherwise
```

`apply` is a pure function of the state below `τ`, the timestamp `τ` and the
operations (contract 5), so every replica computes the same result. A refusal
writes nothing on either branch (compare rule 4,
[08-transactions.md](08-transactions.md#invariants)).

### Completeness

Any dialect operation `o` whose effect depends only on the store lowers to
reads at a snapshot `s` followed by one transaction:

```text
read at s:   R = keys and ranges o reads,   r = their values
compute:     W = f(r), the writes o would make
lower:       t = ( C = [unchanged since s over R],  S = W,  F = [] )
```

If `t` commits and takes its success branch at `τ`, nothing in `R` changed
between `s` and `τ`, so `f(r)` is exactly what `o` computes at `τ`, and `o`
ran atomically at `τ`. If a compare fails or hits `Compacted`, `o` reruns at a
new snapshot (or, inside an interactive transaction, reports the conflict so the
client retries,
[08-transactions.md](08-transactions.md#interactive-transactions)). This is
backward-validated optimistic concurrency, so every
serializable operation of every dialect lowers to `Value` and one transaction.
A transaction past the single-entry limit refuses under contract 3 or uses
intent mode ([08-transactions.md](08-transactions.md#intents)). A dialect adds
meaning, such as parsing, binding and its own logic, never a primitive.
Narrower compares, such as a key's `mod_version` or one field, replace
"unchanged since `s`" when the operation read only that much, and blind atomic
mutations on byte keys remove the read altogether
([01-mvcc.md](01-mvcc.md#blind-deltas)).

### Derivations

A SQL update by primary key in tenant 0, with
`cat = t/0/c/db/public/accounts`, `desc = t/0/d/42` and
`k = t/0/d/42/r/7`:

```text
UPDATE accounts SET balance = balance - 10 WHERE id = 7
  read at s:  cat → {id: 42} at mod_version u,  desc → d at mod_version w,
              k → row r at mod_version v
  SQL level:  r' = r with balance - 10,  CHECK holds on r' or 23514
              read new unique-index keys of r → r' at s, all absent or 23505
  lower:      C = [mod_version(cat) = u, mod_version(desc) = w, mod_version(k) = v]
                  + unique-index compares of r → r'
              S = [put(k, r')] + index changes of r → r'
              F = []                          retry on conflict
```

A MongoDB conditional increment keeps BSON type bracketing, array-element
matching, `NaN` order, and `$inc` type and overflow checks in the dialect's
logical level, and lowers through the same read-and-compare path:

```text
updateOne({_id: 7, qty: {$gte: 5}}, {$inc: {qty: -5}})
  read at s:   cat → {id: 42} at mod_version u,  desc → d at mod_version w,
               k → doc m at mod_version v
  BSON level:  m.qty (or an element of List m.qty) is numeric, not NaN, and >= 5 (else matched 0)
               m.qty is numeric (else 14 TypeMismatch)
               m' = m with qty - 5, checked for overflow
               read new unique-index keys of m → m' at s, all absent or 11000
  lower:       C = [mod_version(cat) = u, mod_version(desc) = w, mod_version(k) = v]
                   + unique-index compares of m → m'
               S = [put(k, m')] + index changes of m → m'
               F = []                          retry on conflict
```

A create-only write on a pinned key checks absence at `s` and uses the same
absence compare in S3 (on an unversioned bucket) and in DynamoDB, alongside
the dataset's catalog and description compares:

```text
PutObject with If-None-Match: *
PutItem with attribute_not_exists(pk)
  read at s:  cat at mod_version u,  desc at mod_version w,
              k → absent (else 412 or ConditionalCheckFailed, with ALL_OLD if requested),
              new unique-index keys absent
  lower:      C = [mod_version(cat) = u, mod_version(desc) = w,
                   create_version(k) = 0] + unique-index compares
              S = [put(k, v)] + index changes   object row or item
              F = []                            retry at a new snapshot (409 in S3 if k changed)
```

### Classification

Every dialect operation falls into one of seven classes, and each class has
one lowering schema. On an existing cataloged dataset, every read reads the
catalog entry and description at `s` (comparing them unchanged since `s`
inside an interactive transaction). Every row write on an existing cataloged
dataset reads and compares its catalog entry and description at their
`mod_version`s, checks the dataset's constraints against `s` overlaid with the
transaction's own writes, appends the foreign-key compares
([16-sql.md](16-sql.md#transactions)), and appends the index compares and
writes from [Indexes are a derived view](#indexes-are-a-derived-view). Raw
key-value operations act on `k` alone, and raw writes whose key or key range
overlaps the catalog or any dataset's keys are refused with a typed error.
Here `absent(k)` means `create_version(k) = 0`, `delete(k)` is a single-key
`DeleteRange`, and `v₀` is `k`'s `mod_version` at snapshot `s` (`0` when `k`
is absent at `s`). The table gives each class's single-statement lowering on
`k`. Inside an interactive transaction (`BEGIN` to `COMMIT`), statements check
constraints and preconditions against `s` overlaid with the transaction's own
writes, validate every read key and range against `s` (`mod_version(k) = v₀`
on a key or `unchanged since s`, so a `Create` on a key present at `s` and
deleted earlier in the same transaction compares `mod_version(k) = v₀` instead
of `absent(k)`), and coalesce buffered writes to at most one net write per key
at `COMMIT` ([08-transactions.md](08-transactions.md#interactive-transactions)).
In `Create`, cataloged writes read `k` and any new enforced unique-index keys
at `s` overlaid with the transaction's own writes so a taken key returns the
dialect's duplicate or precondition error before lowering. In `Replace` and
`Delete`, any precondition on `k` (`If-Match`, `ConditionExpression`, or an
upsert whose filter misses an existing `k`) is checked against `s` overlaid
with the transaction's own writes and refuses before lowering when false.
Their `guard` on `k` is empty only for a blind unconditional write that does
not read `k` (not a `table` dataset, and no indexes, foreign keys, dependent
part rows, condition, non-upsert match check, stream, or old-row or count
return). Otherwise `guard` is `mod_version(k) = v₀`, an unmatched non-upsert
`Replace` adds no write to `k` (`S = []` as a single statement), and an absent
or unmatched guarded `Delete` adds no write to `k` (`S = []` as a single
statement). A dialect spec lowers an operation by naming its class and filling
in the schema, so reducing a dialect means classifying its operations, never
writing new transaction logic.

| Class | Schema on `k` | SQL | MongoDB | S3 | DynamoDB |
|---|---|---|---|---|---|
| Point read | read `k` at `s` | `SELECT … WHERE pk = v` | `findOne({_id})` | `GetObject` | `GetItem` |
| Range read | read `[a, b)` at `s` | range or index scan | `find` on an index or `_id` range | `ListObjectsV2` | `Query`, `Scan` |
| Create | `C = [absent(k)]`, `S = [put(k, v)]` | `INSERT … VALUES` (no subquery or `ON CONFLICT`) | `insertOne` (existing collection) | unversioned `PutObject` with `If-None-Match: *` | `PutItem` with `attribute_not_exists(pk)` |
| Replace | `C = [guard on k]`, `S = [put(k, v)]` (or `[]` if unmatched) | `UPDATE` by pinned key (primary key unchanged, no subquery or join, guarded) | `replaceOne({_id})` (existing collection, guarded) | unversioned `PutObject` (unconditional or `If-Match`) | `PutItem` (unconditional or conditional) |
| Mutate | `C = []`, `S = [atomic(k, op, param)]` on raw `Bytes` | none | none | none | none |
| Delete | `C = [guard on k]`, `S = [delete(k)]` (or `[]` if absent or unmatched) | `DELETE` by pinned key (no subquery or join, guarded) | `deleteOne({_id})` (guarded) | unversioned `DeleteObject` | `DeleteItem` |
| Read-dependent write | reads `R` at `s`, then `C = [validation over R]`, `S = f(reads)` | `UPDATE` or `DELETE` on a scan, primary-key-changing `UPDATE`, DML with subqueries, joins or `ON CONFLICT`, `INSERT … SELECT`, DDL | `updateOne`, `updateMany`, non-`_id` `replaceOne` or `deleteOne`, implicit collection creation, `$merge` | `CopyObject`, `CompleteMultipartUpload`, versioned or suspended `PutObject` and `DeleteObject` | `UpdateItem`, `TransactWriteItems` |

Analytical queries are range reads over projections that are fresh at their
snapshot, so they need no class of their own.

Each supported dialect type embeds into `Value`:

| Value kind | SQL | MongoDB | S3 | DynamoDB |
|---|---|---|---|---|
| `Int` | `BIGINT`, `INTEGER`, `SMALLINT`, `SERIAL`, `BIGSERIAL`, `TIMESTAMPTZ`, `TIMESTAMP`, `DATE`, `TIME`, `JSONB` integer | `int32`, `int64` | size, part number, timestamps, version sequence | none |
| `Decimal` | finite `NUMERIC`, `JSONB` number | finite `decimal128` | none | `N` |
| `Float` | `DOUBLE PRECISION`, `REAL` | `double` | none | none |
| `Str` | `TEXT`, `VARCHAR`, enums, `JSON`, `JSONB` string | `string` | key, version and upload IDs, ETag, headers, checksums | `S` |
| `Bytes` | `BYTEA`, `UUID` (16 bytes) | generic `binData` (subtype 0) | object and part bytes | `B` |
| `Bool` | `BOOLEAN`, `JSONB` boolean | `bool` | `is_latest`, `is_delete_marker` | `BOOL` |
| `List` | one-dimensional arrays, `JSONB` array | array | `part_numbers`, `part_sizes` | `L`, and `SS`, `NS`, `BS` sorted and deduplicated |
| `Map` | row, `INTERVAL`, `JSONB` object | document, tagged BSON extended types (`date`, `objectId`, other `binData` subtypes, `timestamp`, `regex`, `minKey`, `maxKey`) | object row, user metadata, tags | item, `M` |
| `Null` | `JSONB` null, inside arrays | `null` | none | `NULL` |

On a `table` dataset, the column's catalog type distinguishes SQL types that
share a `Value` kind, such as `BIGINT` and `TIMESTAMPTZ`. In schemaless
datasets, `Value` carries no column metadata, so some types collide or use
tagged wrappers. MongoDB represents extended BSON types as reserved `$`-tagged `Map`s and
refuses colliding user documents and non-finite `decimal128` under contract 3.
It maps both `int32` and `int64` to `Int` without preserving their width
distinction, and normalizes document field order to sorted `Map` key order. DynamoDB sets
(`SS`, `NS`, `BS`) embed as `List` with set semantics enforced by the
dialect, and this embedding is neither injective against `L` nor
order-preserving for sets. Key encoding orders within one `Value` tag with
`NaN` last, so a dialect whose key order differs from core key order either
encodes canonical tuple keys (such as BSON rank-tagged tuples normalizing
finite numbers to `Decimal`) or keeps range filters and sorts in its logical
level (as SQL does for enum keys, [16-sql.md](16-sql.md#types)).

### Indexes are a derived view

An index maps each row `r` to a set of `(e, v)` entries `entries(r)` using
the layout in [The Catalog](#the-catalog). A sparse or partial index omits
unindexed rows from `entries(r)`. For an enforced unique entry (every entry
without `NULL` under SQL's default `NULLS DISTINCT`, or every indexed entry
under MongoDB's `unique: true` and SQL `NULLS NOT DISTINCT`, including `NULL`
or missing fields when indexed), `e` encodes the indexed fields and
`v = pk(r)`. Otherwise `e` ends with `pk(r)` and `v` holds `Null` (or the
index's projected attributes, as on a DynamoDB GSI). The index is a view of
the rows:

```text
Index(σ) = { e → v : r in rows(σ), (e, v) in entries(r) }
```

Across the net row changes of one transaction from `rows(σ)`, let `old` be
the index map of deleted and updated pre-images in `rows(σ)` and `new` be
the index map of inserted and updated post-images, after checking that `new`
has no duplicate enforced unique key and reading each enforced unique key in
`dom(new) - dom(old)` at `s` to refuse one already taken (`23505` or
`11000`). Lowering diffs `(e, v)` pairs and writes each index key at most
once:

```text
S += [delete(e) for e in dom(old) - dom(new)]
   + [put(e, v) for (e, v) in new if old.get(e) != Some(v)]
C += [absent(e) for e in dom(new) - dom(old)]   for enforced unique entries
```

When a primary key changes while a unique index key `e` stays the same, `e`
remains in `dom(new)` with `v = pk(r') != pk(r)`, so lowering emits
`put(e, pk(r'))` without a failing `absent(e)` compare. When one transaction
deletes a row and inserts another with the same unique key `e`, lowering
emits a single `put(e, pk(r'))` instead of both `delete(e)` and
`put(e, pk(r'))`, while the deleted row's `mod_version` compare guards `e`
against concurrent writers. If `Index(σ)` is the view of `rows(σ)` before the
transaction, it is the view of the rows after it, since the row and its index
changes commit together and no state holds one without the other. Index
maintenance commutes with apply:
`view(apply(row change)) = apply(index change)(view(σ))`.

### Lowering as a functor

Each dialect `D` is a category whose objects are its states and whose arrows
are its committed transactions (autocommit statements or whole `BEGIN` to
`COMMIT` blocks). The core is a category whose objects are store states and
whose arrows are transactions, composed by committing one after another. A
lowering `L_D` sends each state to its encoded values and each committed
transaction to one core transaction, and keeps the structure:

- `L_D(identity)` is the empty transaction.
- `L_D(g ∘ f) = L_D(g) ∘ L_D(f)` across sequential committed transactions:
  committing `f` then `g` in the dialect yields the same store state as
  committing `L_D(f)` then `L_D(g)` in the core. Inside `BEGIN` and `COMMIT`,
  statements compose in the session's overlaid read and write sets,
  coalescing to at most one write per key, and lower at `COMMIT` as one core
  transaction
  ([08-transactions.md](08-transactions.md#interactive-transactions)).
- Every read of every dialect is a function of the core state alone, so a
  write in dialect `A` followed by a read in dialect `B` gives the same answer
  as the same steps in the core. This commuting square is contract 1.
- "Lower exactly or refuse" makes `L_D` partial: an operation outside the
  supported subset has no image and returns a typed error.

The properties of contracts 1 and 4 check these laws on the running system.
They are tested, not proved.

## The Catalog

Every tenant key is a typed tuple that starts with its `Int` tenant id. Its
first byte is `01`. Keys use the key encoding below. Within a tenant, the
catalog maps a database, a schema, and a name to a dataset. Cluster keys
prepend byte `FF` to a typed tuple. They sort after every tenant and never
collide with tenant keys. A single-tenant deployment uses tenant 0. A
tenant transaction reads and writes only its own tenant's keys. Only cluster
transactions, such as creating a tenant, read and write cluster keys.

Putting the tenant first keeps each tenant's catalog, rows, and indexes
contiguous. Small tenants share a range in key order. Size splits spread
them like any other keys. A tenant that grows or runs hot gets ranges of its
own. Size splits prefer a nearby tenant boundary. A load split cuts at the
boundary that isolates the busiest tenant
([06-sharding-partitioning.md](06-sharding-partitioning.md)). Placement can
give those ranges dedicated nodes. A range that holds one tenant seals its
files under that tenant's key. Erasing a tenant splits it into ranges of its
own before destroying its key
([14-storage.md](14-storage.md#encryption-at-rest)).

| Notation | Tuple | Holds |
|---|---|---|
| `t/<tenant>/next` | `(tenant, 0)` | The tenant's next dataset id |
| `t/<tenant>/c/<database>` | `(tenant, 1, database)` | `{}`, the database exists |
| `t/<tenant>/c/<database>/<schema>` | `(tenant, 1, database, schema)` | `{}`, the schema exists |
| `t/<tenant>/c/<database>/<schema>/<name>` | `(tenant, 1, database, schema, name)` | `{ id: Int }`, the dataset's id |
| `t/<tenant>/d/<id>` | `(tenant, 2, id)` | The dataset's description |
| `t/<tenant>/d/<id>/r/<primary key>` | `(tenant, 2, id, 0, primary key...)` | One row or document |
| `t/<tenant>/d/<id>/i/<index id>/<index key>` | `(tenant, 2, id, index id, index key...)` | One index entry, with index ids from 1 |
| `sys/tenants/next` | `FF`, then `(0)` | The next tenant id |
| `sys/tenants/<name>` | `FF`, then `(1, name)` | `{ id: Int }`, a tenant's id |

Docs, logs, and debug output print the notation. Storage writes the tuple.
In each tuple, `tenant`, `id`, and `index id` are `Int`s. The values `0`,
`1`, and `2` are `Int`s naming the key kind. Names are `Str`s.

Each database and schema has its own entry, so an empty database or schema
exists. Dataset creation requires an existing schema. Creating a dataset
reads the tenant's next id and writes the incremented value and the catalog
entry. That transaction compares that the next id, the catalog entry, and
the schema entry are unchanged. A concurrent `DROP SCHEMA` and
`CREATE TABLE` cannot both commit. Ids are never reused, so dropping a
dataset and creating another under its name never mixes their histories, and
renaming a dataset changes only its catalog entry. A dataset's description,
rows and indexes share one prefix, so a write that checks its description
usually stays in one range.

A description is a `Map`:

```text
{
  kind: Str,
  primary_key: [Str],
  next_field: Int,
  next_index: Int,
  columns: [ { name: Str, field: Str, type: Str, not_null: Bool, dialect: Map? } ],
  indexes: [ { id: Int, name: Str, columns: [Str], unique: Bool, dialect: Map? } ],
}
```

`kind` is `table` or `documents`, and other dialects add kinds as they need
them. A row stores each column under its `field`, a key that never changes
and is never reused: renaming a column changes only `name`, and dropping one
retires its field. A row omits a field whose value is SQL `NULL`.
`primary_key` and an index's `columns` name fields. How a
column added to existing rows gets its value is decided with the statement
that adds it.

A column's `type` is one of `bool`, `int`, `float`, `decimal`, `text`,
`bytes`, `timestamp`, `date`, `time`, `interval`, `uuid` or `json`, or
`list<T>` for one of them. Any dialect reads any dataset through these types.
`dialect` holds rules the creating dialect adds, such as SQL's exact type and
its modifiers. Other dialects ignore it on reads. The shared dataset-write path
enforces it on writes.

A `documents` dataset holds documents whose shape may change from one to the
next. Each is stored whole as the row's value, and its `primary_key` names
its key fields, or is empty for a random row id.

Within one tag, a key encodes so that byte order is value order. Across
tags, keys sort by tag, so `NULL` sorts last. Each component writes a tag
and then its value, so a composite key is the concatenation of its
components:

| Tag | Value | Encoding |
|---|---|---|
| `01` | `Int` | One header byte that orders by sign and length, then the fewest big-endian bytes. Values 0 to 109 take the header byte alone. Any `i64` takes at most 9 bytes. |
| `02` | `Str` | Bytes with each NUL escaped as `00 FF`, then `00 01` |
| `03` | `Bool` | One byte |
| `04` | `Bytes` | As `Str` |
| `05` | `Float` | `-0.0` written as `+0.0` and every NaN as one positive NaN, then the IEEE bits big-endian, with the sign flipped for positives and all bits flipped for negatives, so NaN sorts last |
| `06` | `Decimal` | Trailing zeros dropped and `-0` written as `0`, then a sign byte, the exponent and the digits, each ordered and self-delimiting |
| `FF` | `Null` | Nothing, so `NULL` sorts last |

A dataset with no primary key gets a random 128-bit row id. A sparse or
partial index omits unindexed rows. An enforced unique index entry (one
without `NULL` under SQL's default `NULLS DISTINCT`, or any indexed entry
under MongoDB's `unique: true` or SQL `NULLS NOT DISTINCT`) encodes only the
indexed fields and holds the primary key as its value, so a second row with
the same key finds it taken. Every other index key ends with the row's
primary key and holds `Null` or projected attributes. Lists, maps, intervals
and `json` values cannot be key components (`table` datasets forbid them as
key columns, while `documents` datasets flatten indexed documents and arrays
into scalar component tuples).

## Physical Projections

Several physical projections may serve one logical dataset. A columnar
projection of a table derives from its core values. The catalog marks the
authoritative representation and records each derived projection's
freshness. A projection never holds data the core values lack.

## Properties

Each invariant above has a property with this exact name. The driver, the
Rust tests and the fault-injection runs report under these names, and
`ci/check-properties.sh` fails when a property listed here as checked has no
test that names it.

| Invariant | Property | Where | Status |
|---|---|---|---|
| Compare rule 1 | Numbers compare by value | `basisdb-mvcc` property | pending |
| Compare rule 4 | Ordering across types is refused and writes nothing | `basisdb-mvcc` tests | checked |
| Compare rule 5 | An absent field fails every compare | `basisdb-mvcc` tests | checked |
| Contract 1 | A row written in one dialect reads the same in every dialect | cluster driver | checked |
| Contract 1 | SQL stores rows as typed maps | `basisdb-sqltest` property | checked |
| Contract 2 | One name names one dataset | cluster driver | pending |
| Catalog | A renamed column keeps its values | `basisdb-sqltest` property | pending |
| Contract 3 | A refused SQL statement writes nothing | cluster driver | checked |
| Contract 4 | A concurrent predicate update conflicts | cluster driver | checked |
| Contract 4 | A primary key holds at most one row | cluster driver | checked |
| Contract 5 | Replicas agree on the store at a revision | cluster driver | checked |
| Contract 6 | A write to a table from any dialect honors its constraints or is refused | cluster driver | pending |
| Embedding | Each dialect's type embedding is injective given its catalog metadata (outside documented collisions), and order-preserving for key types that lower to core range scans | per-dialect property suites | pending |
| Key order | Within each tag, the key encoding is strictly monotone over value-order equivalence classes | `basisdb-sql` property | pending |
| Schemas | Each operation class's schema matches its dialect's reference system | differential tests | pending |
| Classification | Every supported operation has a class, and one with none is refused | dialect operations tables | pending |

## Rationale and Rejected Alternatives

**A private row encoding per dialect.** The first SQL engine stored each row
as an opaque byte encoding. It passed every differential test, since SQL
answered correctly. But no other dialect could read the rows, field compares
could not target a column, and columnar projections could not derive from
them. Differential tests compare answers, not layout, so this invariant
needs its own cross-dialect property.

**Keys named after the dialect and the table.** `sql/r/<table>` ties a
dataset's keys to one dialect and to its current name. A rename then
rewrites every key, and a dropped table's history mixes with a new table of
the same name. A numeric dataset id under a neutral catalog avoids both.

**Readable key prefixes.** BasisDB stores keys as typed tuples. Docs and
debug output keep the readable notation. String prefixes such as
`t/<tenant>/d/<id>/r/` with fixed 8-byte ids cost about 27 bytes before the
primary key. That overhead doubles a small key in memory, in the log, and on
the wire. A typed tuple uses one encoding rule for the whole key. Small
integers take 2 bytes each, so a row prefix costs about 8 bytes. Sorted
files compress shared prefixes, so memory and the log capture most of the
savings.

**Fixed-width integers in keys.** Keys use variable-length integers that
keep byte order equal to numeric order, like CockroachDB's ordered varints.
Fixed 8-byte integers keep the encoding trivial. They spend 7 extra bytes
per integer on the tenant, dataset, and index ids every key carries, and on
most integer primary keys.

**A tenant inside the catalog instead of first in the key.** BasisDB places
the tenant first in every tenant key. Putting the tenant inside the catalog
interleaves a tenant's rows with every other tenant's rows. A hot tenant
cannot get ranges of its own. No range holds one tenant's data alone, so a
range cannot seal that data under the tenant's key.

**Enforcing constraints in the SQL dialect alone.** One shared write path keeps
both the open key-value API and SQL's guarantees. If the SQL dialect enforces
constraints by itself, a key-value or document client writing a table's row
keys bypasses types, `NOT NULL`, unique indexes, and foreign keys. No Postgres
client can bypass those rules. Systems that layer tables over a key-value store
either hide the store from users or let any client bypass the schema.

**Variant order for compares.** One order for everything is simpler, but it
answers `100 > 10.0` with false. The derived order stays for in-memory use,
and compares use value semantics.

## Test Contract

Each dialect needs:

- parser and type tests
- legal and illegal lowering tests, each refusal with its typed error
- a differential test against a reference system
- the cross-dialect property, written through this dialect and read through
  another
- the fault-injection properties above, under the names above
- benchmarks against the reference system on the same hardware.

A performance result is valid only when the optimized and reference plans
have the same observable semantics.
