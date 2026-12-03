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

## The Catalog

Every tenant key is a tuple of typed values, encoded with the key encoding
below, and starts with its tenant. Within a tenant, the catalog maps a database, a
schema and a name to a dataset:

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

The notation is how keys are written in docs, logs and debug output. The
tuple is what is stored: `tenant`, `id` and `index id` are `Int`s, `0`, `1`
and `2` are `Int`s naming the kind of key, and names are `Str`s. Every tenant
key starts with its tenant, an `Int`, so its first byte is `01`. Cluster keys
start with the byte `FF` instead, so they sort after every tenant and no
tenant key can collide with them. A single-tenant
deployment uses tenant 0. A tenant transaction reads and writes only its own
tenant's keys, and only cluster transactions, such as creating a tenant, read
and write cluster keys.

Putting the tenant first keeps each tenant's catalog, rows and indexes
contiguous. Small tenants share a range in key order, and size splits spread
them like any other keys. A tenant that grows or runs hot gets ranges of its
own, since size splits prefer a nearby tenant boundary and a load split cuts
at the boundary that isolates the busiest tenant
([06-sharding-partitioning.md](06-sharding-partitioning.md)), and
placement can give those ranges dedicated nodes. Sorted files cut frames at
tenant boundaries and seal each tenant's frames under its own key, while log
segments use the cluster's key until they are truncated
([14-storage.md](14-storage.md#encryption-at-rest)).

A database and a schema each have an entry, so an empty one exists and a
dataset is created only inside an existing schema. Creating a dataset reads
the tenant's next id, writes the incremented value and the catalog entry,
and compares that the next id, the catalog entry and the schema entry are
unchanged, so a concurrent `DROP SCHEMA` and `CREATE TABLE` cannot both
commit. Ids are never reused, so dropping a dataset and creating another
under its name never mixes their histories, and renaming a dataset changes
only its catalog entry. A dataset's description, rows and indexes share one
prefix, so a write that checks its description usually stays in one range.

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
`dialect` holds what only the creating dialect needs, such as SQL's exact type
and its modifiers, and other dialects ignore it.

A `documents` dataset holds documents whose shape may change from one to the
next. Each is stored whole as the row's value, and its `primary_key` names
its key fields, or is empty for a random row id.

Within one tag, a key encodes so that byte order is value order. Across
tags, keys sort by tag, so `NULL` sorts last. Each component writes a tag
and then its value, so a composite key is the concatenation of its
components:

| Tag | Value | Encoding |
|---|---|---|
| `01` | `Int` | One header byte that orders by sign and length, then the fewest big-endian bytes, so 0 to 109 take the header byte alone and any `i64` takes at most nine bytes |
| `02` | `Str` | Bytes with each NUL escaped as `00 FF`, then `00 01` |
| `03` | `Bool` | One byte |
| `04` | `Bytes` | As `Str` |
| `05` | `Float` | `-0.0` written as `+0.0` and every NaN as one positive NaN, then the IEEE bits big-endian, with the sign flipped for positives and all bits flipped for negatives, so NaN sorts last |
| `06` | `Decimal` | Trailing zeros dropped and `-0` written as `0`, then a sign byte, the exponent and the digits, each ordered and self-delimiting |
| `FF` | `Null` | Nothing, so `NULL` sorts last |

A dataset with no primary key gets a random 128-bit row id. A non-unique
index key, and a unique index key containing `NULL`, ends with the row's
primary key. A unique index key without `NULL` holds the primary key as its
value, so a second row with the same key finds it taken. Lists, maps,
intervals and `json` values cannot be keys.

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

**Readable key prefixes.** Strings such as `t/<tenant>/d/<id>/r/` with
fixed 8-byte ids cost about 27 bytes before the primary key, which doubles a
small key in memory, in the log and on the wire. A tuple of typed values
needs one encoding rule for the whole key, and its small integers take two
bytes each, so a row's prefix costs about eight. The readable notation
survives in docs and debug output. Sorted files compress shared prefixes, so
the saving is mostly in memory and in the log.

**Fixed-width integers in keys.** Eight bytes per integer keep the encoding
trivial but spend seven bytes on the tenant, dataset and index ids every
key carries, and on most integer primary keys. The variable-length encoding
keeps byte order equal to numeric order, as CockroachDB's ordered varints
do.

**A tenant inside the catalog instead of first in the key.** A tenant's rows
would interleave with every other tenant's, so a hot tenant could never get
ranges of its own, and one file's frames would mix tenants with no boundary to
seal them apart.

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
