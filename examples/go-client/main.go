//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

// Command go-client writes and reads one key through BasisDB's KvService,
// presenting the client token in BASISDB_TOKEN as its bearer credential.
package main

import (
	"context"
	"flag"
	"fmt"
	"log"
	"net/http"
	"os"

	"connectrpc.com/connect"

	kvv1 "github.com/dedalus-labs/basisdb/examples/go-client/gen/basisdb/kv/v1"
	"github.com/dedalus-labs/basisdb/examples/go-client/gen/basisdb/kv/v1/kvv1connect"
)

func main() {
	endpoint := flag.String("endpoint", "http://127.0.0.1:19090", "BasisDB client endpoint")
	flag.Parse()
	token := os.Getenv("BASISDB_TOKEN")
	if token == "" {
		log.Fatal("set BASISDB_TOKEN to the node's client token")
	}
	ctx := context.Background()
	client := kvv1connect.NewKvServiceClient(
		http.DefaultClient,
		*endpoint,
		connect.WithInterceptors(bearer(token)),
	)

	session, err := client.RegisterSession(ctx, connect.NewRequest(&kvv1.RegisterSessionRequest{}))
	if err != nil {
		log.Fatalf("register session: %v", err)
	}
	put, err := client.Put(ctx, connect.NewRequest(&kvv1.PutRequest{
		ClientId:  session.Msg.ClientId,
		Sequence:  1,
		Namespace: "demo",
		Key:       "greeting",
		Body:      []byte("hello from Go"),
	}))
	if err != nil {
		log.Fatalf("put: %v", err)
	}
	got, err := client.Get(ctx, connect.NewRequest(&kvv1.GetRequest{Namespace: "demo", Key: "greeting"}))
	if err != nil {
		log.Fatalf("get: %v", err)
	}
	fmt.Printf("put etag %s, read %q\n", put.Msg.Etag, got.Msg.Body)
}

// bearer sends token in the Authorization header of every call.
func bearer(token string) connect.UnaryInterceptorFunc {
	return func(next connect.UnaryFunc) connect.UnaryFunc {
		return func(ctx context.Context, request connect.AnyRequest) (connect.AnyResponse, error) {
			request.Header().Set("Authorization", "Bearer "+token)
			return next(ctx, request)
		}
	}
}
