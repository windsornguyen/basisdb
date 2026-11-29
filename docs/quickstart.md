# Quickstart

This guide installs `bdb`, runs one node, runs three nodes on one machine, and shows how to report a
bug. [`api.md`](api.md) documents every call.

## Install

Releases ship `bdb` for Linux on x86_64 and arm64 and for macOS on Apple silicon. The installer
detects the platform, checks the archive's SHA-256, and puts `bdb` in `~/.cargo/bin`:

<!-- x-release-please-start-version -->
```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/dedalus-labs/basisdb/releases/download/v0.1.0/basisdb-installer.sh | sh
```
<!-- x-release-please-end -->

Releases are prereleases, and GitHub's `releases/latest` link skips prereleases, so the URL names
the version. The [releases page](https://github.com/dedalus-labs/basisdb/releases) lists every
version.

To install by hand, download the archive for the platform, check it, and unpack it:

<!-- x-release-please-start-version -->
```sh
target=x86_64-unknown-linux-gnu  # or aarch64-unknown-linux-gnu, aarch64-apple-darwin
base=https://github.com/dedalus-labs/basisdb/releases/download/v0.1.0
curl -LO "$base/basisdb-$target.tar.xz" -LO "$base/basisdb-$target.tar.xz.sha256"
sha256sum -c "basisdb-$target.tar.xz.sha256"  # shasum -a 256 -c on macOS
tar -xJf "basisdb-$target.tar.xz" && cd "basisdb-$target"
```
<!-- x-release-please-end -->

The archive holds `bdb`, its man pages in `man/`, and completion scripts for bash, fish and zsh in
`completions/`. The installer installs only `bdb`. Read a page with `man ./man/bdb.1` on macOS or
`man -l man/bdb.1` on Linux.

<!-- x-release-please-start-version -->
```console
$ bdb --version
bdb 0.1.0
```
<!-- x-release-please-end -->

## Run one node

A node reads a TOML file. [`examples/single-node.toml`](../examples/single-node.toml) runs one voter
that elects itself:

```toml
[node]
id = 1
host = "127.0.0.1"
client_port = 19090
raft_port = 19091

[storage]
data_dir = "./data/single-node"

[durability]
disk = "stable"

[cluster]
raft_key = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"
peers = [
  { id = 1, host = "127.0.0.1", raft_port = 19091 },
]
```

Nodes sign Raft messages with `raft_key`. Replace the example key with a fresh one from
`openssl rand -hex 32` for anything but a local trial. `client_port` serves the API and
`raft_port` serves other nodes. Check the file, then start the node:

```console
$ bdb check-config --config examples/single-node.toml
 INFO configuration OK path=examples/single-node.toml
$ bdb start --config examples/single-node.toml
 INFO booting node path=examples/single-node.toml
 INFO launch: serving BasisDB KV API node_id=1 client_addr=127.0.0.1:19090 raft_addr=127.0.0.1:19091 peer_count=1 data_dir="./data/single-node"
```

In another terminal, open a session, write a key and read it back. Values are base64, and
`aGVsbG8=` is `hello`:

```console
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/RegisterSession \
    -H 'Content-Type: application/json' -d '{}'
{"clientId":"1"}
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Put \
    -H 'Content-Type: application/json' \
    -d '{"clientId":"1","sequence":"1","namespace":"flume","key":"stream/a","body":"aGVsbG8="}'
{"namespace":"flume","key":"stream/a","etag":"\"c9-1\"","generation":"1","size":"5"}
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/Get \
    -H 'Content-Type: application/json' -d '{"namespace":"flume","key":"stream/a"}'
{"namespace":"flume","key":"stream/a","etag":"\"c9-1\"","generation":"1","size":"5","body":"aGVsbG8="}
```

Stop the node with Ctrl-C. It keeps its data in `data_dir` and restores it on the next start.
Delete `data_dir` to start over.

## Run three nodes

[`examples/three-node`](../examples/three-node) holds one file per node. All three list the same
peers and the same `raft_key`, and each has its own ports and `data_dir`. Start each node in its own
terminal:

```sh
bdb start --config examples/three-node/node-1.toml
bdb start --config examples/three-node/node-2.toml
bdb start --config examples/three-node/node-3.toml
```

The nodes elect a leader within a few seconds. Ask each node for its role:

```console
$ for port in 19090 19092 19094; do
    curl -sS http://127.0.0.1:$port/basisdb.kv.v1.KvService/Status \
      -H 'Content-Type: application/json' -d '{}'; echo
  done
{"nodeId":"1","mode":"follower"}
{"nodeId":"2","mode":"follower"}
{"nodeId":"3","mode":"leader"}
```

Send KV calls to the leader. A follower refuses them and names the leader:

```console
$ curl -sS http://127.0.0.1:19090/basisdb.kv.v1.KvService/RegisterSession \
    -H 'Content-Type: application/json' -d '{}'
{"code":"failed_precondition","message":"not leader; leader is 3"}
$ curl -sS http://127.0.0.1:19094/basisdb.admin.v1.AdminService/Membership \
    -H 'Content-Type: application/json' -d '{}'
{"voters":["1","2","3"]}
```

A write commits once two of the three nodes have it, so the cluster keeps serving with one node
down. Stop the leader and the other two elect a new one within a few seconds.

## Report a bug

Open an issue with the
[bug report form](https://github.com/dedalus-labs/basisdb/issues/new?template=bug_report.yaml). It asks for:

- The output of `bdb --version`
- Each node's configuration file, with `raft_key` replaced
- Every command and request you ran, in order
- What you expected and what happened, with the error codes and each node's log

Report security issues privately through
[GitHub security advisories](https://github.com/dedalus-labs/basisdb/security/advisories/new).
