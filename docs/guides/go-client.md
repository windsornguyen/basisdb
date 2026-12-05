# Call BasisDB from Go

`github.com/dedalus-labs/basisdb/go` is BasisDB's Go client. It sends each
call to the leader of the range holding its keys, following a follower's
`NotLeader` refusal on its own, and carries the generated types of every
client and admin call.

```sh
go get github.com/dedalus-labs/basisdb/go@main
```

## Write and read a key

Start one node:

```sh
bdb start --config examples/single-node.toml
```

Set the client token:

```sh
export BASISDB_TOKEN=00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff
```

From `go/`, run the example, which writes `greeting` in a transaction and
reads it back:

```sh
go run ./examples/hello
```

```text
greeting = hello from Go at revision 2
```

The heart of it is a client over every node's URL:

```go
client, err := basisdb.New([]string{"http://10.0.0.1:19090", "http://10.0.0.2:19090"}, token)

put := &kvv1.PutOp{Key: []byte("greeting"), Value: []byte("hello from Go")}
_, err = client.Txn(ctx, &kvv1.TxnRequest{
	Success: []*kvv1.Op{{Request: &kvv1.Op_RequestPut{RequestPut: put}}},
})

read, err := client.Range(ctx, &kvv1.RangeRequest{Key: []byte("greeting")})
```

`Put`, `Get`, `Delete`, `Range`, `Txn`, `Watch`, `Compact` and `ProposalStatus`
take the request types of the [API reference](../api.md). `RegisterSession`
takes a key of the range the session writes to.

## Errors

- **Refused calls.** A refusal is a `*connect.Error`, and `connect.CodeOf(err)`
  is the code the API reference lists. A call whose keys span ranges is
  refused with `CodeInvalidArgument` and a `*kvv1.CrossRange` detail.
- **Pending proposals and unknown outcomes.** A write the node could not
  confirm returns an `*basisdb.OutcomeUnknownError`. The client never sends a
  write twice.
  - When `unknown.Pending != nil` (also accessible with
    `basisdb.ProposalPending(err)`), the leader appended the proposal at
    `(RangeId, Term, Index)` before failing to finish applying it. Call
    `client.ProposalStatus(ctx, p.GetRangeId(), p.GetTerm(), p.GetIndex())`
    until it returns `STATE_COMMITTED` or `STATE_SUPERSEDED` (or fails with
    `CodeOutOfRange` and `basisdb.Compacted(err)` if a snapshot compacted past
    that index).
  - A server-returned `CodeUnavailable` without `ProposalPending` happens only
    for real unavailability (such as a range stopped after a disk error) where
    the write never reached a Raft log.
  - If the error came from a dropped connection or client-side timeout, no
    server response arrived and `Pending` is nil; retry only when the write
    carries a session or idempotent compares.
- **Reads** (including `ProposalStatus`) move to the next node on their own
  when one stops answering.

[Build an event log](event-log.md) shows transactions, ranges and watches in
use.
