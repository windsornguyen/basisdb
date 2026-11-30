# Run BasisDB in a container

## Build the image

```sh
docker build -t basisdb .
```

## Make a config

Every request to a node outside this machine carries a bearer token. Make
one token for clients and one for administration. Each command prints a
token and its SHA-256 digest:

```sh
docker run --rm basisdb token new
docker run --rm basisdb token new
```

Make a Raft key, which signs traffic between nodes:

```sh
openssl rand -hex 32
```

Copy `examples/container/node.toml` and fill in the Raft key and the two
digests. The tokens themselves stay with whoever calls the node.

## Run one node

```sh
docker run -d --name basisdb -p 19090:19090 \
  -v basisdb-data:/data \
  -v "$PWD/node.toml:/etc/basisdb/node.toml:ro" \
  basisdb
```

Data lives in the `basisdb-data` volume, so the node keeps it across
restarts.

## Call it

Set the client token from `token new`:

```sh
export BASISDB_TOKEN=<client token>
```

```sh
curl -s http://localhost:19090/basisdb.kv.v1.KvService/Status \
  -H "Authorization: Bearer $BASISDB_TOKEN" \
  -H 'Content-Type: application/json' -d '{}'
```

```json
{"nodeId":"4294967297","mode":"leader","limitBytes":"4294967296","ranges":[{"rangeId":"1","mode":"leader","leaderSlot":"1"}]}
```

The [Go client](go-client.md) reads the same `BASISDB_TOKEN`:

```sh
go run ./examples/go-client
```

The [API reference](../api.md) lists every call, and
[Build an event log](event-log.md) shows transactions, ranges and watches
end to end.
