# SQL

BasisDB's SQL dialect speaks PostgreSQL: its types, its `NULL` logic, its
error codes and its wire protocol. The bar is replacing Postgres for
Dedalus's own services, so BasisDB can host our own databases
([12-implementation-roadmap.md](12-implementation-roadmap.md)). SQL is one
dialect over the core model and its catalog
([07-sql-kv-unification.md](07-sql-kv-unification.md)): it decides what a
statement means and what its rows look like, never how they are stored.

## Conformance

Three checks define "replaces Postgres", in this order of authority:

1. **Our own queries.** Every statement our services run, captured from the
   databases they use today, returns the same rows and errors on BasisDB as on
   Postgres. The captured corpus orders the work below.
2. **Postgres on random data.** The generator from `basisdb-sqltest` runs each
   supported construct on BasisDB and on Postgres, in the `C` collation, and
   stops at the first difference.
3. **The sqllogictest corpus.** The `select1` to `select5` files pass, as
   `tests/sql/CONFORMANCE.md` records.

A construct outside the supported set returns SQLSTATE `0A000`. It never
approximates.

## Levels

SQL grows in levels, and each level needs only the levels before it.

| Level | Adds | Exit |
|---|---|---|
| 1. Tables | Every type in [Types](#types), composite and absent primary keys, schemas and `search_path` | Our services' tables load from a Postgres dump |
| 2. Queries | Joins, subqueries, `UNION`, non-recursive CTEs, aggregates, `DISTINCT`, `HAVING`, `SELECT` without `FROM` | sqllogictest `select1` to `select5` pass |
| 3. Schema | Secondary indexes, `UNIQUE`, defaults, sequences and identity, `CHECK`, foreign keys, `ALTER TABLE` | Our services' migrations apply |
| 4. Sessions | The extended protocol, transactions, `SET` and `SHOW`, `COPY`, `RETURNING`, `ON CONFLICT`, the catalogs our ORMs read | Our services run against BasisDB unchanged |
| 5. Corpus | Whatever else the captured corpus uses, such as recursive CTEs, `INTERSECT`, `EXCEPT`, windows and `LATERAL` | The captured corpus passes in full |

## Types

| SQL type | Core value | Catalog type |
|---|---|---|
| `BIGINT`, `INTEGER`, `SMALLINT`, `SERIAL`, `BIGSERIAL` | `Int`, range checked for the narrower types | `int` |
| `NUMERIC`, `NUMERIC(p, s)` | `Decimal`, precision and scale checked at write | `decimal` |
| `DOUBLE PRECISION` | `Float` | `float` |
| `REAL` | `Float`, rounded to 32 bits and range checked at write | `float` |
| `TEXT`, `VARCHAR`, `VARCHAR(n)`, enums | `Str`, `n` counted in characters, enum labels checked at write | `text` |
| `BOOLEAN` | `Bool` | `bool` |
| `BYTEA` | `Bytes` | `bytes` |
| `UUID` | `Str`, 36 lowercase characters | `uuid` |
| `TIMESTAMPTZ`, `TIMESTAMP` | `Int`, microseconds since the Unix epoch | `timestamp` |
| `DATE` | `Int`, days since the Unix epoch | `date` |
| `TIME` | `Int`, microseconds since midnight | `time` |
| `INTERVAL` | `Map` of `months`, `days` and `micros` | `interval` |
| `JSONB` | Any value but `Bytes`, numbers as `Int` or `Decimal` | `json` |
| `JSON` | `Str`, the text as given | `json` |
| One-dimensional arrays | `List` | the element's type |

A row is a `Map` from column name to value. SQL `NULL` is a column the map
lacks, so a JSON `null` inside `JSONB` stays distinct from SQL `NULL`. SQL
never compares values of two different SQL types through a core compare.

## Statements

Each statement reads the dataset's description at its snapshot and compares
it at the version read, so a concurrent `DROP` or `ALTER` makes the statement
fail instead of writing into a changed table.

| Statement | Compares | Writes |
|---|---|---|
| `CREATE TABLE` | The catalog entry does not exist | Catalog entry and description |
| `DROP TABLE` | The description's mod version | Deletes the catalog entry, the description and the dataset's prefix |
| `INSERT` | The description, and each new row's key does not exist | Each row |
| `UPDATE`, `DELETE` with a pinned primary key | The description, and each pinned key at the version read, absent included | Changed and deleted rows |
| `UPDATE`, `DELETE` with a scan | The description, and no version in the row range above the snapshot | Changed and deleted rows |
| `SELECT` | None | None |

A pinned key's compare covers a key the statement found absent, so an insert
racing an update conflicts instead of slipping past it. The scan compare sees
live rows only, which suffices while each statement's predicate reads one row
at a time. A statement whose decision depends on other rows, such as a
subquery, compares that nothing in what it read changed since the snapshot
([08-transactions.md](08-transactions.md#transaction-shapes)).

| Outcome | SQLSTATE |
|---|---|
| A compare fails because another write landed | `40001` serialization failure |
| The commit's outcome is unknown | `40003` statement completion unknown |
| An `INSERT` finds its key taken | `23505` unique violation |
| A `NOT NULL` column receives `NULL` | `23502` not-null violation |
| A statement names a table the catalog lacks | `42P01` undefined table |
| `CREATE TABLE` names a taken name | `42P07` duplicate table |
| A transaction writes more rows than one log entry holds | `54000` program limit exceeded |
| The node cannot read what the statement needs | `57P03` cannot connect now |
| The statement is outside the supported subset | `0A000` feature not supported |

SQL evaluates `WHERE` with three-valued logic in its own logical level.
Predicates do not lower to core compares.

## Plans

A statement binds to a relational plan: scans, filters, projections, joins,
semi-joins, anti-joins, aggregates, set operations, distinct, sorts and
limits. `IN` and `EXISTS` become semi-joins, `NOT IN` and `NOT EXISTS` become
anti-joins that keep `NULL` semantics, and any other correlated subquery runs
through a dependent join, checking that a scalar subquery returns at most one
row. A CTE is inlined when it is referenced once, or has no side effects and
calls no volatile function, and is not marked `MATERIALIZED`. Otherwise it
runs once.

The planner applies rules, not costs, in this order:

1. A filter on a primary key prefix becomes a range scan.
2. A filter on a unique index, then on any other index, reads the index and
   then each matching row by its primary key.
3. Filters and decomposable aggregates run at each range, and the results
   merge at the top. An aggregate that does not decompose, such as
   `COUNT(DISTINCT x)`, runs at the top.

The plan runs interpreted, one operator at a time. A faster executor replaces
an operator only when it returns the same rows.

A `documents` dataset binds as a table with one `json` column, `data`.
Predicates on its fields run in SQL's logical level, where a field that
changes type between documents compares by SQL's rules, never by core compare
rule 4.

## Transactions

A statement outside `BEGIN` is one transaction. If it fails with `40001`
before any row reaches the client, the session reruns it at a new snapshot,
so a single statement never surfaces a conflict. `BEGIN` to `COMMIT` runs as
an interactive transaction ([08-transactions.md](08-transactions.md#interactive-transactions))
and returns `40001` to the client. A transaction that writes more than one
log entry holds commits through intents
([08-transactions.md](08-transactions.md#intents)).

Every transaction is serializable
([08-transactions.md](08-transactions.md#guarantees)). A request for a weaker
level runs serializable, which the SQL standard allows. `SELECT ... FOR
UPDATE` adds the rows it reads to the transaction's compares.

After an error inside `BEGIN`, every statement returns `25P02` until
`ROLLBACK` or `ROLLBACK TO SAVEPOINT`. Rolling back to a savepoint discards
the writes since it and keeps the reads, since later statements may depend
on them.

Sequences and identity columns hand out values outside the user's
transaction, in blocks cached per node, so concurrent inserts never conflict
on a counter. A `UNIQUE` index allows many `NULL`s. A foreign key compares
the parent row's key at the version read, so a concurrent delete of the
parent fails one of the two transactions.

## Protocol

BasisDB serves the Postgres wire protocol, simple and extended, with text and
binary formats for every supported type. Prepared statements, parameters and
portals behave as Postgres's do. A connection negotiates TLS before it sends
the client token as its password. The session accepts the `SET`, `SHOW` and
`DISCARD` commands drivers and `pg_dump` send, `COPY ... FROM STDIN` for
loading, and the parts of `pg_catalog` and `information_schema` our ORMs and
migration tools read, and nothing more.

## Out of Scope

These are outside the bar unless the captured corpus shows our services
depend on them:

- Supabase's platform features: auth, storage, realtime and row-level
  security
- Postgres extensions, such as `pgvector`
- Stored procedures, triggers, `LISTEN`/`NOTIFY` and data-modifying CTEs
- Multidimensional arrays
- Isolation levels other than serializable

## Properties

| Invariant | Property | Where | Status |
|---|---|---|---|
| Conformance 1 | A captured query returns the rows Postgres returns | lab | ENG-1177 |
| Conformance 2 | SQL answers match Postgres | `tests/sql/diff.sh` | pending |
| Conformance 2 | SQL answers match SQLite | cluster driver | checked |
| Types | Numbers compare by value across Int, Float and Decimal | `basisdb-mvcc` property | pending |
| Protocol | A prepared statement answers as its simple query does | `basisdb-sqltest` property | pending |
| Transactions | A single statement never returns a serialization failure | cluster driver | pending |
