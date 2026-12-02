# SQL

BasisDB's SQL dialect speaks PostgreSQL: its types, its `NULL` logic, its
error codes and its wire protocol. The bar is replacing Postgres for
Dedalus's own services, so BasisDB can host our own databases
([12-implementation-roadmap.md](12-implementation-roadmap.md)). SQL is one
dialect over the core model ([07-sql-kv-unification.md](07-sql-kv-unification.md)):
it decides what a statement means and never how rows are stored.

## Conformance

Three checks define "replaces Postgres", in this order of authority:

1. **Our own queries.** Every statement our services run, captured from the
   databases they use today, returns the same rows and errors on BasisDB as on
   Postgres. The captured corpus orders the work below.
2. **Postgres on random data.** The generator from `basisdb-sqltest` runs each
   supported construct on BasisDB and on Postgres and stops at the first
   difference.
3. **The sqllogictest corpus.** The `select1` to `select5` files pass, as
   `tests/sql/CONFORMANCE.md` records.

A construct outside the supported set returns SQLSTATE `0A000`. It never
approximates.

## Levels

SQL grows in levels. Each level ends when its exit holds, and the captured
corpus may reorder them.

| Level | Adds | Exit |
|---|---|---|
| 1. Relational core | Joins, subqueries, `UNION`, `INTERSECT`, `EXCEPT`, CTEs including recursive, `DISTINCT`, `HAVING` | sqllogictest `select1` to `select5` pass |
| 2. Schema | Secondary indexes, `UNIQUE`, defaults, identity columns, `CHECK`, foreign keys, `ALTER TABLE` | Our services' migrations apply |
| 3. Types | Every type in [Types](#types) | Our services' tables load from a Postgres dump |
| 4. Protocol and transactions | The extended query protocol, `BEGIN`, `COMMIT`, `ROLLBACK`, `SAVEPOINT`, `RETURNING`, `ON CONFLICT`, the catalogs our ORMs read | Our services run against BasisDB unchanged |
| 5. Analytics | Window functions, `LATERAL` | The captured corpus passes in full |

## Types

| SQL type | Core value | Note |
|---|---|---|
| `BIGINT`, `INTEGER`, `SMALLINT` | `Int` | Range checked at write for the narrower types |
| `NUMERIC`, `DECIMAL` | `Decimal` | Exact, arbitrary precision |
| `REAL`, `DOUBLE PRECISION` | `Float` | |
| `TEXT`, `VARCHAR`, `VARCHAR(n)` | `Str` | Length checked at write for `VARCHAR(n)` |
| `BOOLEAN` | `Bool` | |
| `BYTEA` | `Bytes` | |
| `UUID` | `Bytes` | 16 bytes |
| `TIMESTAMPTZ` | `Int` | Microseconds since the Unix epoch, UTC |
| `DATE` | `Int` | Days since the Unix epoch |
| `JSONB` | Any value | Objects are `Map`, arrays are `List` |
| Arrays | `List` | |

`Decimal` is the one type the core model gains for SQL, because an exact
decimal has no exact form in `Int` or `Float`. It joins the numbers of compare
rule 1: `Int`, `Float` and `Decimal` compare by exact value. In the storage
order it follows `Map`, so the order of data already stored never changes.
Every other type reuses a core value, and the column's type in the table's
description says how to read it, for any dialect.

## Plans

A statement binds to a relational plan: a tree of scans, filters,
projections, joins, aggregates, set operations, distinct, sorts, limits and
windows. A subquery becomes a join before planning. A CTE that is not
recursive is inlined, and a recursive CTE runs to its fixed point.

The planner applies rules, not costs:

- A filter on a key prefix becomes a range scan.
- A filter on an indexed column reads the index instead of the table.
- Filters and partial aggregates run at each range, and the results merge at
  the top.

The plan runs interpreted, one operator at a time. A faster executor replaces
an operator only when it returns the same rows.

## Transactions

A statement outside `BEGIN` is one transaction. When every row it touches is
known up front, it runs as a one-shot transaction at the ranges that own them
([08-transactions.md](08-transactions.md#transaction-shapes)), so it never
retries on conflict. `BEGIN` to `COMMIT` runs as an interactive transaction:
it reads at one snapshot and commits only if nothing it read has changed.

Every transaction is serializable
([08-transactions.md](08-transactions.md#guarantees)). A conflict returns
`40001`, and the client retries.

## Protocol

BasisDB serves the Postgres wire protocol, simple and extended. Prepared
statements, parameters and portals behave as Postgres's do. The catalogs
`pg_catalog` and `information_schema` hold what the ORMs and migration tools
our services use read, and nothing more. The client token is the password.

## Out of Scope

These are outside the bar unless the captured corpus shows our services
depend on them:

- Supabase's platform features: auth, storage, realtime and row-level
  security
- Postgres extensions, such as `pgvector`
- Stored procedures, triggers and `LISTEN`/`NOTIFY`
- Isolation levels other than serializable

## Properties

| Invariant | Property | Where | Status |
|---|---|---|---|
| Conformance 2 | SQL answers match SQLite | cluster driver | checked |
| Conformance 1 | A captured query returns the rows Postgres returns | lab | ENG-1177 |
| Types | Numbers compare by value across Int, Float and Decimal | `basisdb-mvcc` property | pending |
| Protocol | A prepared statement answers as its simple query does | `basisdb-sqltest` property | pending |
