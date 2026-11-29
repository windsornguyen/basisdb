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
# put etag "c9-1", read "hello from Go" from http://127.0.0.1:19090
```

## Errors

A failed call returns a `*connect.Error`. `connect.CodeOf(err)` gives the code
the API reference lists for that method. A follower refuses with
`CodeFailedPrecondition` and a `*kvv1.NotLeader` error detail whose
`ClientUrl` is the leader's client API. The example follows it:

```go
func leaderURL(err error) (string, bool) {
	var connectErr *connect.Error
	if !errors.As(err, &connectErr) {
		return "", false
	}
	for _, detail := range connectErr.Details() {
		value, err := detail.Value()
		if err != nil {
			continue
		}
		if notLeader, ok := value.(*kvv1.NotLeader); ok && notLeader.GetClientUrl() != "" {
			return notLeader.GetClientUrl(), true
		}
	}
	return "", false
}

func onLeader[T any](url, token string, call func(kvv1connect.KvServiceClient) (T, error)) (T, string, error) {
	for hop := 0; ; hop++ {
		client := kvv1connect.NewKvServiceClient(http.DefaultClient, url, connect.WithInterceptors(bearer(token)))
		result, err := call(client)
		next, refused := leaderURL(err)
		if !refused || hop == maxHops {
			return result, url, err
		}
		url = next
	}
}
```

Against [`examples/three-node`](../../examples/three-node) with node 1
leading, a client pointed at node 3 is sent on once:

```sh
go run ./examples/go-client -endpoint http://127.0.0.1:19094
# http://127.0.0.1:19094 is not the leader; following the refusal to http://127.0.0.1:19090
# put etag "c9-3", read "hello from Go" from http://127.0.0.1:19090
```

`maxHops` bounds the hops, so a cluster without a leader fails the call.

The versioned operations `Range`, `Txn`, `Watch` and `Compact` are generated
into the same client. [Build an event log](event-log.md) shows them in use.
