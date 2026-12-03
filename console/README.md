# BasisDB console

The console runs on your machine and connects to a BasisDB leader.
[Explore a database](../docs/guides/console.md) shows how to browse data,
run SQL and inspect a cluster.

## Develop

Start Vite from this directory with Node.js 22.12 or later.

```sh
npm ci
npm run dev
```

Open [the console](http://127.0.0.1:4173/). Set `BASISDB_API_URL` to the
leader's HTTP URL and `BASISDB_SQL_PORT` to the local leader's Postgres wire
port to enable SQL. The HTTP URL defaults to `http://127.0.0.1:19090`. In
token mode, the dev server reads `BASISDB_TOKEN` for client calls and
`BASISDB_ADMIN_TOKEN` to read cluster membership.

Run `npm run dev:preview` to try the console with sample data in the browser.
The connection reads **Preview**. Reloading resets its data.

## Checks

```sh
npm run check
npm test
npm run build
```

After a protocol change, install `protoc` and run `npm run generate` to update
the bindings in `src/gen/`.
