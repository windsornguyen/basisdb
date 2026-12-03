# SQL

BasisDB's SQL dialect speaks PostgreSQL: its types, its `NULL` logic, its
error codes and its wire protocol. The bar is replacing Postgres under real
production applications
([12-implementation-roadmap.md](12-implementation-roadmap.md)). A set of
reference applications, with their captured queries, migrations and data,
makes that bar testable. SQL is one
dialect over the core model and its catalog
([07-sql-kv-unification.md](07-sql-kv-unification.md)): it decides what a
statement means and what its rows look like, never how they are stored.

This spec grows with the dialect. A statement or constraint is implemented
only after its row in [Statements](#statements) gives its compares, writes
and errors.

## Conformance

Three checks define "replaces Postgres", in this order of authority:

1. **Reference workloads.** Every statement the reference applications run,
   captured from the Postgres databases they use today, returns the same rows
   and errors on BasisDB as on Postgres. The captured corpus orders the work below.
2. **Postgres on random data.** The generator from `basisdb-sqltest` runs each
   supported construct on BasisDB and on Postgres, in the `C` collation, and
   stops at the first difference.
3. **The sqllogictest corpus.** The `select1` to `select5` files pass, as
   `tests/sql/CONFORMANCE.md` records.

A construct outside the supported set returns SQLSTATE `0A000`. It never
approximates.

## Levels

SQL grows in levels, and each level's exit needs only that level and the ones
before it.

| Level | Adds | Exit |
|---|---|---|
| 1. Tables | Every type in [Types](#types) but serials and enums, composite and absent primary keys, in the `public` schema | The reference applications' `CREATE TABLE` statements, without constraints, run and accept their rows |
| 2. Queries | Joins, subqueries, `UNION`, non-recursive CTEs, aggregates, `DISTINCT`, `HAVING`, `SELECT` without `FROM` | sqllogictest `select1` to `select5` pass |
| 3. Schema | Secondary indexes, `UNIQUE`, defaults, sequences, serials and identity, `CHECK`, foreign keys, `ALTER TABLE`, `TRUNCATE`, enums, schemas and `search_path` | The reference applications' migration DDL applies over the simple protocol |
| 4. Sessions | The extended protocol, transactions, `SET`, `SHOW` and `DISCARD`, `COPY`, `RETURNING`, `ON CONFLICT`, the catalogs ORMs read, the intent protocol for large transactions | The reference applications and their migration tools run against BasisDB unchanged, and a `pg_dump` of their data loads |
| 5. Corpus | Whatever else the captured corpus uses, such as recursive CTEs, `INTERSECT`, `EXCEPT`, windows, `LATERAL` and advisory locks, which first need a session lease in [08-transactions.md](08-transactions.md) | The captured corpus passes in full |

## Types

| SQL type | Core value | Catalog type |
|---|---|---|
| `BIGINT`, `INTEGER`, `SMALLINT`, `SERIAL`, `BIGSERIAL` | `Int`, range checked for the narrower types | `int` |
| `NUMERIC`, `NUMERIC(p, s)` | `Decimal`, rounded to scale `s`, then precision checked | `decimal` |
| `DOUBLE PRECISION` | `Float` | `float` |
| `REAL` | `Float`, rounded to 32 bits and range checked at write | `float` |
| `TEXT`, `VARCHAR`, `VARCHAR(n)`, enums | `Str`, `n` counted in characters, enum labels checked at write | `text` |
| `BOOLEAN` | `Bool` | `bool` |
| `BYTEA` | `Bytes` | `bytes` |
| `UUID` | `Bytes`, 16 bytes, printed as 36 lowercase characters | `uuid` |
| `TIMESTAMPTZ`, `TIMESTAMP` | `Int`, microseconds since the Unix epoch | `timestamp` |
| `DATE` | `Int`, days since the Unix epoch | `date` |
| `TIME` | `Int`, microseconds since midnight | `time` |
| `INTERVAL` | `Map` of `months`, `days` and `micros` | `interval` |
| `JSONB` | `Null`, `Bool`, `Int`, `Decimal`, `Str`, `List` or `Map`, and finite `Float` when read from a `documents` dataset | `json` |
| `JSON` | `Str`, the text as given after a syntax check, with no equality or order | `text` |
| One-dimensional arrays | `List`, with `Null` for a `NULL` element | `list<T>` |

The column's `dialect` map records the exact SQL type and its modifiers. A
row is a `Map` from each column's field to its value. SQL `NULL` is a field
the map lacks, so a JSON `null` inside `JSONB` stays distinct from SQL
`NULL`. `NUMERIC` `NaN` and infinities, timestamp and date infinities,
arrays of `JSONB`, and arrays of more than one dimension return `0A000`, and
a timestamp outside the `i64` range returns `22008`. Invalid input returns
`22P02`. Intervals, `JSON`, `JSONB` and arrays cannot be key or index
columns of a `table` dataset, and a range filter on an enum key stays in SQL's logical level,
since labels sort as text there. SQL never compares values of two different
SQL types through a core compare.

### UUID

SQL stores each `UUID` as 16 bytes. Its byte order matches Postgres `uuid`
order and lowercase text order. A value uses 16 bytes instead of 36. Key
encoding adds a tag, a terminator, and one escape byte per zero byte. A key
uses 19 bytes plus any escape bytes instead of 39.

Every UUID version uses the same 16-byte layout. RFC 9562 encodes the version
inside those 16 bytes. A later UUID version needs nothing beyond a new
generator.

`uuid_v7()` returns a version 7 UUID. Its first 48 bits hold creation time in
milliseconds. Its byte order follows creation time to the millisecond, up to
clock skew between nodes. `uuid_v4()` returns a random version 4 UUID.

A table without a primary key uses a version 4 UUID as its random row id. Keys
that grow with time land on the table's last range. Load-based splits move
older keys off that range and leave new writes on it
([06-sharding-partitioning.md](06-sharding-partitioning.md#hotspots)).

## Statements

Each statement reads the dataset's catalog entry and description at its
snapshot and compares them at the versions read, so a concurrent `DROP`,
`RENAME` or `ALTER` makes the statement fail instead of writing into a
changed table.

| Statement | Compares, besides the catalog entry and description | Writes |
|---|---|---|
| `CREATE TABLE` | The catalog entry does not exist, and the tenant's next id and the schema entry are unchanged | Catalog entry, next id and description |
| `DROP TABLE` | None | Deletes the catalog entry and the dataset's prefix |
| `INSERT` | Each new row's key does not exist | Each row |
| `UPDATE`, `DELETE` with a pinned primary key | Each pinned key at the version read, absent included, and each new primary key outside the matched keys does not exist | Each resulting row, and deletes each vacated primary key |
| `UPDATE`, `DELETE` with a scan | Each matched row and each row read through an index at the version read, each new primary key outside the matched keys does not exist, and no live entry above the snapshot in the scanned row or index range | Each resulting row, and deletes each vacated primary key |
| `SELECT` outside `BEGIN` | None | None |
| `SELECT` inside `BEGIN` | "Unchanged since the snapshot" over every key and range it read, checked at `COMMIT` | None |

An `INSERT` or `UPDATE` reads each new key outside its matched keys at its
snapshot first, and checks that no two rows write one key, so a key already
taken returns `23505` and only a key taken after the snapshot fails the
compare with `40001`. A pinned key's compare covers a key the statement found
absent, so an insert racing an update conflicts instead of slipping past it.
A scan statement pins every row it writes and every row it reads through an
index, so a concurrent delete or unindexed update of one of them conflicts,
and its range compare catches any other row that started to match. A deleted
row the statement did not write cannot change its outcome while its
predicate reads one row at a time. A statement whose outcome depends on
other rows, such as
one with a subquery, compares "unchanged since the snapshot" over what it
read. Inside `BEGIN`, every statement records what it read instead, and
`COMMIT` checks all of it at once.

| Outcome | SQLSTATE |
|---|---|
| A compare fails because another write landed | `40001` serialization failure |
| The commit's outcome is unknown | `40003` statement completion unknown |
| The snapshot fell below the history kept | `40001` serialization failure |
| The request's deadline passed | `57014` query canceled |
| An `INSERT` or `UPDATE` finds a new key taken | `23505` unique violation |
| A `NOT NULL` column receives `NULL` | `23502` not-null violation |
| A statement names a table the catalog lacks | `42P01` undefined table |
| `CREATE TABLE` names a taken name | `42P07` duplicate table |
| A transaction writes more than one log entry holds | `54000` program limit exceeded |
| A `SELECT` would buffer more than 100,000 rows | `54000` program limit exceeded |
| The node cannot read what the statement needs | `57P03` cannot connect now |
| The statement is outside the supported subset | `0A000` feature not supported |

A transaction larger than one log entry
([14-storage.md](14-storage.md#limits)) returns `54000` until the intent
protocol lands at level 4. `RETURNING` sends its rows only after the commit.
SQL evaluates `WHERE` with three-valued logic in its own logical level.
Predicates do not lower to core compares.

## Plans

A statement binds to a relational plan: scans, filters, projections, joins,
semi-joins, anti-joins, dependent joins, aggregates, set operations, distinct,
sorts and limits. An `IN` or `EXISTS` that is a top-level conjunct of `WHERE`
or of an inner join's `ON` becomes a semi-join, a `NOT IN` or `NOT EXISTS` there becomes an
anti-join that keeps `NULL` semantics, and any other subquery runs through a
dependent join, which checks that a scalar subquery returns at most one row.
A CTE is inlined only when it is not marked `MATERIALIZED`, has no side
effects, calls no volatile function, and is referenced once or marked `NOT
MATERIALIZED`. Otherwise it runs once.

The planner applies rules, not costs, in this order:

1. A filter on a primary key prefix becomes a range scan.
2. A filter on a unique index, then on any other index, reads the index and
   then each matching row by its primary key.
3. Every other filter and every aggregate runs over the scanned rows in SQL's
   logical level.

Running filters and decomposable aggregates at each range waits until a
benchmark shows the need for a shared scan expression below the dialect. The
plan runs interpreted, one operator at a time, and streams its rows. A faster
executor replaces an operator only when it returns the same rows.

A `documents` dataset binds as a table with its key fields, each as `JSONB`,
and one `JSONB` column, `data`. Planner rules 1 and 2 do not apply to it:
predicates on its key fields and `data` run in SQL's logical level, where a
field that changes type between documents compares by SQL's rules, never by
key tag order or core compare rule 4.

## Transactions

A statement outside `BEGIN` is one transaction. If it fails with `40001`
before any row reaches the client, the session reruns it at a new snapshot
until the request's deadline. The rerun returns whatever the statement meets
then, such as `23505` for a key now taken. `BEGIN` to `COMMIT` runs as an
interactive transaction
([08-transactions.md](08-transactions.md#interactive-transactions)) and
returns `40001` to the client.

Every transaction is serializable
([08-transactions.md](08-transactions.md#guarantees)). A request for a weaker
level runs serializable, which the SQL standard allows. `SELECT ... FOR
UPDATE` is validated at `COMMIT` like any read and never blocks, and `SKIP
LOCKED` and `NOWAIT` return `0A000`.

After an error inside `BEGIN`, every statement returns `25P02` until
`ROLLBACK` or `ROLLBACK TO SAVEPOINT`. Rolling back to a savepoint discards
the writes since it and keeps the reads, since later statements may depend
on them.

Sequences and identity columns hand out values outside the user's
transaction, in blocks cached per node, so concurrent inserts never conflict
on a counter. A `UNIQUE` index allows many `NULL`s. A child write compares
the parent row's key at the version read, and a parent delete or key update
compares "unchanged since the snapshot" over the child index range, or the
child's row range when it has no index, so one of two racing transactions
fails.

## Protocol

BasisDB serves the Postgres wire protocol, simple and extended, with text and
binary formats for every supported type. Prepared statements, parameters and
portals behave as Postgres's do. When the node requires a client token, a
connection negotiates TLS before it sends the token as its password. Local
mode on loopback needs neither. The session accepts the `SET`, `SHOW` and
`DISCARD` commands drivers and `pg_dump` send, `COPY ... FROM STDIN` for
loading, and the parts of `pg_catalog` and `information_schema` that ORMs
and migration tools read, and nothing more.

## Out of Scope

These are outside the bar unless the captured corpus shows the reference
applications depend on them:

- Hosted-platform features around Postgres: auth, storage, realtime and
  row-level security
- Postgres extensions, such as `pgvector`
- Stored procedures, triggers, `LISTEN`/`NOTIFY` and data-modifying CTEs
- Isolation levels other than serializable

## Properties

| Invariant | Property | Where | Status |
|---|---|---|---|
| Conformance 1 | A captured query returns the rows Postgres returns | lab | pending |
| Conformance 2 | SQL answers match Postgres | `tests/sql/diff.sh` | pending |
| Semantics shared with SQLite | SQL answers match SQLite | cluster driver | checked |
| Protocol | A prepared statement answers as its simple query does | `basisdb-sqltest` property | pending |
| Transactions | A single statement reruns its serialization failures until its deadline | cluster driver | pending |
