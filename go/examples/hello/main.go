//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

// Command hello writes one key to BasisDB and reads it back, presenting the
// client token in BASISDB_TOKEN. Pass every node's client URL as an argument.
package main

import (
	"context"
	"fmt"
	"log"
	"os"

	basisdb "github.com/dedalus-labs/basisdb/go"
	kvv1 "github.com/dedalus-labs/basisdb/go/gen/basisdb/kv/v1"
)

func main() {
	token := os.Getenv("BASISDB_TOKEN")
	if token == "" {
		log.Fatal("set BASISDB_TOKEN to the node's client token")
	}
	nodes := os.Args[1:]
	if len(nodes) == 0 {
		nodes = []string{"http://127.0.0.1:19090"}
	}
	client, err := basisdb.New(nodes, token)
	if err != nil {
		log.Fatal(err)
	}
	ctx := context.Background()
	put := &kvv1.PutOp{Key: []byte("greeting"), Value: []byte("hello from Go")}
	txn := &kvv1.TxnRequest{Success: []*kvv1.Op{{Request: &kvv1.Op_RequestPut{RequestPut: put}}}}
	if _, err := client.Txn(ctx, txn); err != nil {
		log.Fatalf("write: %v", err)
	}
	read, err := client.Range(ctx, &kvv1.RangeRequest{Key: []byte("greeting")})
	if err != nil {
		log.Fatalf("read: %v", err)
	}
	for _, kv := range read.GetKvs() {
		fmt.Printf("%s = %s at revision %d\n", kv.GetKey(), kv.GetValue(), kv.GetModRevision())
	}
}
