# Call BasisDB from Go

BasisDB's API is a set of Connect services defined in `basisdb-proto/proto`.
Any Connect or gRPC client can call it. This guide generates a Go client with
`buf` and `connect-go` and calls the key-value service.

## Generate the client

Install the generators once:

```sh
go install google.golang.org/protobuf/cmd/protoc-gen-go@latest
go install connectrpc.com/connect/cmd/protoc-gen-connect-go@latest
brew install bufbuild/buf/buf   # or see buf.build for other platforms
```

Then generate into `gen/`:

```sh
cd examples/go-client
./generate.sh
```

`generate.sh` sets the Go package path of every generated file, so the proto
files stay free of language-specific options. Point `MODULE` at your own module
path when you copy it into another repository.

## Call the service

`examples/go-client/main.go` registers a session, writes one key and reads it
back. An interceptor sends the client token from `BASISDB_TOKEN` as a bearer
credential on every call:

```go
client := kvv1connect.NewKvServiceClient(
	http.DefaultClient, "http://127.0.0.1:19090", connect.WithInterceptors(bearer(token)),
)
session, err := client.RegisterSession(ctx, connect.NewRequest(&kvv1.RegisterSessionRequest{}))
put, err := client.Put(ctx, connect.NewRequest(&kvv1.PutRequest{
	ClientId: session.Msg.ClientId, Sequence: 1,
	Namespace: "demo", Key: "greeting", Body: []byte("hello from Go"),
}))
got, err := client.Get(ctx, connect.NewRequest(&kvv1.GetRequest{Namespace: "demo", Key: "greeting"}))
```

Run it against a single node:

```sh
bdb start --config examples/single-node.toml &
export BASISDB_TOKEN=00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff
go run ./examples/go-client
# put etag "c9-1", read "hello from Go"
```

## Errors

A failed call returns a `*connect.Error`. `connect.CodeOf(err)` gives the code
the API reference lists for that method: for example `CodeFailedPrecondition`
with the message `not leader; leader is <id>` when a write reaches a follower.
Retry such a write against the named leader.

The versioned operations `Range`, `Txn`, `Watch` and `Compact` are generated
into the same client. [Build an event log](event-log.md) shows them in use.
