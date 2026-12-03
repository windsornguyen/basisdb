# Explore a database

Use `bdb` to find a table, inspect its columns, and read a few rows. The
commands below use the `events` table from the [quickstart](../quickstart.md#json-in-sql-out).

The CLI connects to `http://127.0.0.1:19090` by default. For another leader,
set `BASISDB_API_URL` to its HTTP client URL. In token mode, set
`BASISDB_TOKEN` to the client token.

```sh
bdb tables
bdb describe events
bdb rows events --limit 5
```

To explore interactively, run `bdb browse`. Type to filter tables, use the
arrow keys to choose one, and press Enter to see its columns. Choose
**Preview rows** to read up to 20 rows. Esc returns to the table list or
exits `bdb browse`.

For scripts and agents, use JSON output.

```sh
bdb rows events --limit 5 -o json
```

## Run SQL

Install `psql` and set `sql_port = 5433` in the `[node]` section of your
local leader's config before starting it. Run `bdb shell` to open `psql` on
that port. Set `BASISDB_SQL_PORT` if the listener uses a different port.

```sql
SELECT data ->> 'did' AS did FROM events LIMIT 5;
```

At the `psql` prompt, `\watch 2` repeats the last query every two seconds.
Press Ctrl+C to stop and `\q` to quit.

On BasisDB, psql’s `\dt` and `\d` fail because they query the PostgreSQL system catalog.
In another terminal, run `bdb tables` to list BasisDB tables or
`bdb describe events` to see the columns and types in `events`.

## Use the console

Start the console from a BasisDB checkout with Node.js 22.12 or later.
The console uses `BASISDB_API_URL` and `BASISDB_TOKEN` for HTTP calls.
Set `BASISDB_SQL_PORT` to enable SQL against a local listener.

```sh
cd console
npm ci
BASISDB_SQL_PORT=5433 npm run dev
```

Open [the local console](http://127.0.0.1:4173/). In **Query**, select a
table to see its columns. **Draft SELECT** fills the editor with a query for
up to 20 rows. Review it and choose **Run**. Each run opens a fresh SQL
session and displays up to 200 rows per result. Earlier statements in a batch
can commit before a later one fails.

In **Data**, open a key in a namespace to edit its value. Edits and deletes
check the ETag (version tag) you opened. If another writer changes the value
first, the console keeps your draft and offers to load the current value.

In **Cluster**, choose a range to see its voters and how many votes it needs.
The **Ranges** tab shows key boundaries and applied indexes. **Storage** shows
stored bytes, compaction watermarks and snapshots. In token mode, set
`BASISDB_ADMIN_TOKEN` on the console server to read membership.

## Repeat a read outside the console

Expand **API request** on a table, record, or cluster. **Copy as cURL** copies
the command. **Copy for agent** adds what the request reads and how to check
the response. In the SQL editor, **Copy for agent** includes a `psql` command
for the current draft when SQL is enabled. Review the SQL before running it.

To give an agent read access to one table, configure a
[table read token](../api.md#tokens) and pass it in `BASISDB_TOKEN`.
The agent can run `bdb rows events --limit 5 -o json` directly against the
leader, even when the console is closed.
