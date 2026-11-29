//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

// Command go-client writes and reads one key through BasisDB's KvService,
// presenting the client token in BASISDB_TOKEN as its bearer credential. A
// node that is not the leader refuses with a NotLeader error detail, and the
// client follows it to the leader.
package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"log"
	"net/http"
	"os"

	"connectrpc.com/connect"

	kvv1 "github.com/dedalus-labs/basisdb/examples/go-client/gen/basisdb/kv/v1"
	"github.com/dedalus-labs/basisdb/examples/go-client/gen/basisdb/kv/v1/kvv1connect"
)

// maxHops bounds how many refusals one call follows, so a cluster without a
// leader fails the call instead of sending it around forever.
const maxHops = 3

func main() {
	endpoint := flag.String("endpoint", "http://127.0.0.1:19090", "BasisDB client endpoint")
	flag.Parse()
	token := os.Getenv("BASISDB_TOKEN")
	if token == "" {
		log.Fatal("set BASISDB_TOKEN to the node's client token")
	}
	ctx := context.Background()

	session, leader, err := onLeader(*endpoint, token, func(client kvv1connect.KvServiceClient) (*connect.Response[kvv1.RegisterSessionResponse], error) {
		return client.RegisterSession(ctx, connect.NewRequest(&kvv1.RegisterSessionRequest{}))
	})
	if err != nil {
		log.Fatalf("register session: %v", err)
	}
	put, leader, err := onLeader(leader, token, func(client kvv1connect.KvServiceClient) (*connect.Response[kvv1.PutResponse], error) {
		return client.Put(ctx, connect.NewRequest(&kvv1.PutRequest{
			ClientId:  session.Msg.ClientId,
			Sequence:  1,
			Namespace: "demo",
			Key:       "greeting",
			Body:      []byte("hello from Go"),
		}))
	})
	if err != nil {
		log.Fatalf("put: %v", err)
	}
	got, leader, err := onLeader(leader, token, func(client kvv1connect.KvServiceClient) (*connect.Response[kvv1.GetResponse], error) {
		return client.Get(ctx, connect.NewRequest(&kvv1.GetRequest{Namespace: "demo", Key: "greeting"}))
	})
	if err != nil {
		log.Fatalf("get: %v", err)
	}
	fmt.Printf("put etag %s, read %q from %s\n", put.Msg.Etag, got.Msg.Body, leader)
}

// onLeader runs call against the node at url, and again against the leader
// each not-leader refusal names. It returns the result and the URL that gave it.
func onLeader[T any](url, token string, call func(kvv1connect.KvServiceClient) (T, error)) (T, string, error) {
	for hop := 0; ; hop++ {
		client := kvv1connect.NewKvServiceClient(http.DefaultClient, url, connect.WithInterceptors(bearer(token)))
		result, err := call(client)
		next, refused := leaderURL(err)
		if !refused || hop == maxHops {
			return result, url, err
		}
		log.Printf("%s is not the leader; following the refusal to %s", url, next)
		url = next
	}
}

// leaderURL is the client URL in err's NotLeader detail, if err has one that names it.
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

// bearer sends token in the Authorization header of every call.
func bearer(token string) connect.UnaryInterceptorFunc {
	return func(next connect.UnaryFunc) connect.UnaryFunc {
		return func(ctx context.Context, request connect.AnyRequest) (connect.AnyResponse, error) {
			request.Header().Set("Authorization", "Bearer "+token)
			return next(ctx, request)
		}
	}
}
