//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

// Command go-client writes and reads one key through BasisDB's KvService.
package main

import (
	"context"
	"flag"
	"fmt"
	"log"
	"net/http"

	"connectrpc.com/connect"

	kvv1 "github.com/dedalus-labs/basisdb/examples/go-client/gen/basisdb/kv/v1"
	"github.com/dedalus-labs/basisdb/examples/go-client/gen/basisdb/kv/v1/kvv1connect"
)

func main() {
	endpoint := flag.String("endpoint", "http://127.0.0.1:19090", "BasisDB client endpoint")
	flag.Parse()
	ctx := context.Background()
	client := kvv1connect.NewKvServiceClient(http.DefaultClient, *endpoint)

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
