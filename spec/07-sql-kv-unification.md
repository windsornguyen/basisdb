# The Core Model and Its Dialects

BasisDB has one core model: typed values under ordered keys, changed by
transactions made of compares and operations. Every API is a dialect that
lowers into that model. A dialect decides what a request means. It never
decides how data is stored. Storage encodes core values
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

## The Core Model

### Values

```text
Value = Null | Bool | Int(i64) | Float(f64) | Str | Bytes | List | Map | Decimal
```

`Map` keys are strings, kept sorted. `Bytes` holds byte data the client gave
as bytes and nothing else. `Decimal` is an exact, arbitrary-precision
decimal. It follows `Map` because it was added last, and new variants only
ever append, so the storage order of existing data never changes.

Values have a **storage order**: variant first, in the order above, then
contents. Keys, sorted runs and indexes use it, where any total order works.
Compares never use it.

### Paths

A path selects a field inside a value: a sequence of map keys and list
indexes. A path either finds a value, which may be `Null`, or finds nothing.
A missing map key, an index past the end, and a step into a non-container all
find nothing. Absent is not `Null`.

### Transactions

A transaction is a set of compares, a success branch and a failure branch
([08-transactions.md](08-transactions.md#transaction-shapes)). An operation
is a put, a range delete, an atomic mutation, a blind delta
([01-mvcc.md](01-mvcc.md#blind-deltas)), or a range read. A compare targets a
key's create version, mod version or version count, its whole value, or one
field of its value by path.

### Compare Semantics

A value compare evaluates `stored <op> target` with these rules:

1. **Numbers compare by value.** `Int`, `Float` and `Decimal`, in any
   pairing, compare as numbers, exactly. An `i64` above 2^53 is never rounded through `f64`,
   and `-0.0` equals `+0.0`, as both equal `Int(0)`. NaNs follow the float
   total order: negative NaN below every number, positive NaN above.
2. **Other same variants compare by contents.** Strings compare bytewise,
   lists and maps lexicographically.
3. **Equality across types is defined.** Values of different non-numeric
   variants are unequal. `Null` equals only `Null`.
4. **Ordering across types is refused.** `Greater` or `Less` between
   different non-numeric variants, `Null` included, refuses the whole
   transaction with a typed error that names both types. Every replica
   evaluates the same refusal at apply, and the transaction writes nothing.
5. **Absent fails every compare.** A path that finds nothing makes the
   compare false, whatever the operator.

Rule 4 exists because a silent answer would be a guess. A dialect that wants
a different rule, such as SQL's three-valued logic, keeps it in its own
logical level and lowers only what these rules express exactly.

## The Lowering Contract

Every dialect obeys these invariants. Each one has a property that checks it
([Properties](#properties)).

1. **Dialects store core values.** A dialect writes values the core model can
   read field by field. It never stores its own byte encoding of a structured
   value. A row is a `Map`, a document is a `Map` or `List`, and only byte
   data is `Bytes`.
2. **One catalog.** A name in the catalog names exactly one dataset, whatever
   dialect created it. Creating a second dataset under a taken name is
   refused. Every dialect resolves names through the same catalog.
3. **Lower exactly or refuse.** A lowering either preserves the source
   semantics or refuses with a typed error in the dialect's own error model.
   It never approximates.
4. **Lowered predicates select the same rows.** When a dialect lowers a
   predicate into compares, the compares choose exactly the rows the source
   semantics choose.
5. **Every dependency is a compare.** Each read that a write depends on
   appears as a compare in the same transaction, so the transaction commits
   only if what it read still holds
   ([08-transactions.md](08-transactions.md#interactive-transactions)).
6. **Apply is deterministic.** A lowered transaction applies as a pure
   function of the range's state, the transaction and the branch
   ([08-transactions.md](08-transactions.md#invariants)).

## SQL

### Keys

Every SQL key sits under `sql/`, so one range can hold a table, its rows and
its description, and one transaction can check and change them together.

| Key | Holds |
|---|---|
| `sql/c/<table>` | The table's description |
| `sql/r/<table>\0<primary key>` | One row |

A table name holds no NUL, so `\0` ends it. The primary key encodes so that
byte order is value order:

- **Integer:** tag `01`, then the value with its sign bit flipped, big-endian.
- **Text:** tag `02`, then the bytes with each NUL escaped as `00 FF`, then
  `00 01`, which sorts below every escaped byte.

Other primary key types are refused.

### Rows

A row is a `Map` from column name to value:

| SQL type | Core value |
|---|---|
| `INT`, `INTEGER`, `BIGINT`, `INT8` | `Int` |
| `TEXT`, `VARCHAR` | `Str` |
| `BOOL`, `BOOLEAN` | `Bool` |
| `NULL` in any column | `Null` |

A write stores every column, `NULL` as an explicit `Null`. A read treats a
column the map lacks as `NULL`, so adding a nullable column needs no
backfill. Every other type, `VARCHAR(n)` included, is refused with SQLSTATE
`0A000` until it has a row in this table. [16-sql.md](16-sql.md#types) lists
the types SQL is adding and the core value each lowers to.

Columns are keyed by name, so the same row reads naturally through every
dialect. Renaming a column is refused until online schema changes exist
([11-indexes-schema.md](11-indexes-schema.md#schema-changes)).

### Descriptions

A table's description is a `Map`:

```text
{ name: Str, primary_key: Str, columns: [ { name: Str, type: Str, not_null: Bool } ] }
```

The catalog is data in the core model, readable by any dialect and by tools.

### Statements

Each statement is one transaction. A statement reads at a snapshot, then
commits its writes with compares that hold only if what it read is
unchanged.

| Statement | Compares | Writes |
|---|---|---|
| `CREATE TABLE` | The description's key does not exist | The description |
| `DROP TABLE` | The description's mod version | Deletes the description and the row range |
| `INSERT` | Each new row's key does not exist | Each row |
| `UPDATE`, `DELETE` with a pinned primary key | Each pinned key at the version read, absent included | Changed and deleted rows |
| `UPDATE`, `DELETE` with a scan | No version in the table's row range above the snapshot | Changed and deleted rows |
| `SELECT` | None | None |

A pinned key's compare covers a key the statement found absent, so an insert
racing an update conflicts instead of slipping past it.

| Outcome | SQLSTATE |
|---|---|
| A compare fails because another write landed | `40001` serialization failure |
| The commit's outcome is unknown | `40003` statement completion unknown |
| An `INSERT` finds its key taken | `23505` unique violation |
| A `NOT NULL` column receives `NULL` | `23502` not-null violation |
| A statement names a table the catalog lacks | `42P01` undefined table |
| `CREATE TABLE` names a taken name | `42P07` duplicate table |
| A statement touches more than 1,000 rows | `54000` program limit exceeded |
| The node cannot read what the statement needs | `57P03` cannot connect now |
| The statement is outside the supported subset | `0A000` feature not supported |

### Predicates

SQL evaluates `WHERE` with three-valued logic in its logical level. A
predicate lowers into core compares only when the result is exact: the
column is `NOT NULL` and the literal's type matches the column's type.
Otherwise a `NULL` would meet compare rule 4 and refuse where SQL answers
unknown. A predicate that cannot lower is evaluated by the row engine over
the snapshot, and invariant 5 still holds through the row range compare.

### Names

SQL resolves a table name through the one catalog. A document table created
by ingest and a SQL table never share a name: creating either under a taken
name is refused with `42P07` duplicate table.

### Transport

The Postgres wire protocol is an adapter, so existing clients, drivers and
tools can connect. It carries the SQL dialect over the simple query protocol,
with the client token as the password. Nothing below the SQL dialect depends
on it. BasisDB's native API is its own transaction RPC.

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
| Compare rule 1 | Numbers compare by value | `basisdb-mvcc` property | checked |
| Compare rule 4 | Ordering across types is refused and writes nothing | `basisdb-mvcc` tests | checked |
| Compare rule 5 | An absent field fails every compare | `basisdb-mvcc` tests | checked |
| Contract 1 | A row written in one dialect reads the same in every dialect | cluster driver | ENG-1208 |
| Contract 1 | SQL stores rows as typed maps | `basisdb-sqltest` property | ENG-1208 |
| Contract 2 | One name names one dataset | cluster driver | ENG-1200 |
| Contract 3 | A refused SQL statement writes nothing | cluster driver | checked |
| Contract 4 | A lowered predicate selects the rows SQL selects | `basisdb-sqltest` property | ENG-1209 |
| Contract 5 | A concurrent predicate update conflicts | cluster driver | checked |
| Contract 5 | A primary key holds at most one row | cluster driver | checked |
| Contract 6 | Replicas agree on the store at a revision | cluster driver | checked |
| SQL semantics | SQL answers match SQLite | cluster driver | checked |
| SQL semantics | SQL transfers conserve the bank's total | cluster driver | checked |

## Rationale and Rejected Alternatives

**A private row encoding per dialect.** The first SQL engine stored each row
as an opaque byte encoding. It passed every differential test, since SQL
answered correctly. But no other dialect could read the rows, field compares
could not target a column, and columnar projections could not derive from
them. Differential tests compare answers, not layout, so this invariant
needs its own cross-dialect property.

**Columns keyed by stable ids.** Ids make renames free, but every other
dialect then sees ids instead of names. Names keep rows readable, and
renames wait for online schema changes.

**Absent columns instead of explicit `NULL`.** It saves bytes, but a reader
cannot tell a `NULL` from a column added later. Writes store `Null`, and
reads accept absence only for columns added after the row.

**Variant order for compares.** One order for everything is simpler, but it
answers `100 > 10.0` with false. Storage keeps the variant order, and
compares use value semantics.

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
