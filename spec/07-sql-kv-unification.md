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

Writes always lower to transactions. Reads lower to scans at one snapshot,
which may run a dialect's filters and decomposable aggregates at each range,
or read a projection that is fresh at that snapshot.

## The Core Model

### Values

```text
Value = Null | Bool | Int(i64) | Float(f64) | Str | Bytes | List | Map | Decimal
```

`Map` keys are strings, kept sorted. `Bytes` holds byte data and nothing
else. `Decimal` is an exact, arbitrary-precision decimal that is always
finite. Each variant has a fixed tag in the wire and storage codecs, and new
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
put, a range delete, an atomic mutation, a blind delta on bytes
([01-mvcc.md](01-mvcc.md#blind-deltas)), or a range read. A compare targets a
key's create version, mod version or version count, its whole value, or one
field of its value by path.

### Compare Semantics

A value compare evaluates `stored <op> target` with these rules:

1. **Numbers compare by value.** `Int`, `Float` and `Decimal`, in any
   pairing, compare as numbers, exactly. An `i64` above 2^53 is never rounded
   through `f64`, and `-0.0` equals `+0.0`. Every NaN equals every other NaN
   and orders above `+Infinity`, as in Postgres.
2. **Other same variants compare by contents.** Strings compare bytewise,
   which is Postgres's `C` collation. Lists and maps support only `Equal` and
   `NotEqual`, applying these rules to each element.
3. **Equality across types is defined.** Values of two variants that are not
   both numeric are unequal. `Null` equals only `Null`.
4. **Ordering across types is refused.** `Greater` or `Less` between two
   variants that are not both numeric, or between lists or maps, refuses the
   whole transaction with a typed error naming both types. Every replica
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
   data is `Bytes`.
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

The catalog maps a schema and a name to a dataset:

| Key | Holds |
|---|---|
| `c/<schema>/<name>` | `{ id: Int }`, the dataset's id |
| `d/<id>/c` | The dataset's description |
| `d/<id>/r/<primary key>` | One row or document |
| `d/<id>/i/<index>/<index key>` | One index entry |

A dataset id is allocated once and never reused, so dropping a dataset and
creating another under its name never mixes their histories, and renaming a
dataset changes only its catalog entry. A dataset's description, rows and
indexes share one prefix, so a write that checks its description usually
stays in one range.

A description is a `Map` in dialect-neutral terms:

```text
{ kind: Str, primary_key: [Str], columns: [ { name: Str, type: Str, not_null: Bool } ] }
```

`kind` is `table` or `documents`. A column's `type` is one of `bool`, `int`,
`float`, `decimal`, `text`, `bytes`, `timestamp`, `date`, `time`, `interval`,
`uuid` or `json`. A dialect maps its own type names onto these, and any
dialect can read any dataset through its description. A `documents` dataset
has one column, `data` of type `json`, and holds documents whose shape may
change from row to row.

A primary key encodes so that byte order is value order. Each column of the
key writes a type tag and then its value, so a composite key is the
concatenation of its columns:

- **Integer:** tag `01`, then the value with its sign bit flipped, big-endian.
- **Text:** tag `02`, then the bytes with each NUL escaped as `00 FF`, then
  `00 01`, which sorts below every escaped byte.

A dataset with no primary key gets a random 128-bit row id. Other key types
gain tags as dialects need them.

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
| Contract 2 | One name names one dataset | cluster driver | ENG-1200 |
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
