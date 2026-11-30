//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

// Command basisdb-load is the BasisDB side of the comparison with Turso and
// SQLite in bench/turso. It drives a running cluster through the Go client
// over loopback HTTP, one goroutine per client, and writes the same CSV
// columns as the Rust harness that runs Turso and SQLite in process.
//
//	basisdb-load counter -nodes URLS -clients N -keys 1000 -theta 0.99 -out w1.csv
//	basisdb-load skew    -nodes URLS -rounds N -out w2.csv
//	basisdb-load insert  -nodes URLS -clients 64 -out w3.csv [-timeline t.csv] [-pids 1=PID,...] [-kill-after 10s]
//
// BASISDB_TOKEN holds the client token.
package main

import (
	"flag"
	"net/http"
	"os"
	"strconv"
	"strings"
	"time"

	basisdb "github.com/dedalus-labs/basisdb/go"
	kvv1 "github.com/dedalus-labs/basisdb/go/gen/basisdb/kv/v1"
)

// common holds the flags every workload takes.
type common struct {
	nodes       string
	out         string
	duration    time.Duration
	warmup      time.Duration
	clusterSize int
	pids        string
}

func (c *common) register(flags *flag.FlagSet) {
	flags.StringVar(&c.nodes, "nodes", "", "comma-separated client URLs of every node")
	flags.StringVar(&c.out, "out", "", "the CSV this run appends its row to")
	flags.DurationVar(&c.duration, "duration", 30*time.Second, "measured time")
	flags.DurationVar(&c.warmup, "warmup", 3*time.Second, "time run before measuring starts")
	flags.IntVar(&c.clusterSize, "cluster-size", 1, "nodes in the cluster, for the CSV")
	flags.StringVar(&c.pids, "pids", "", "node id=pid pairs, comma-separated, for RSS and the kill test")
}

func (c *common) urls() []string {
	return strings.Split(c.nodes, ",")
}

// client returns a client for every node. The default transport keeps two
// idle connections per host, so with more clients than that every request
// past the second would dial a new connection; each client keeps its own
// instead, as a connection pool sized to the clients would.
func (c *common) client() *basisdb.Client {
	if c.nodes == "" || c.out == "" {
		fatalf("-nodes and -out are required")
	}
	transport := http.DefaultTransport.(*http.Transport)
	transport.MaxIdleConns = 0
	transport.MaxIdleConnsPerHost = 4096
	client, err := basisdb.New(c.urls(), os.Getenv("BASISDB_TOKEN"))
	if err != nil {
		fatalf("%v", err)
	}
	return client
}

func main() {
	if len(os.Args) < 2 {
		fatalf("name a workload: counter, skew or insert")
	}
	workloads := map[string]func([]string){
		"counter": runCounter,
		"skew":    runSkew,
		"insert":  runInsert,
	}
	run, ok := workloads[os.Args[1]]
	if !ok {
		fatalf("unknown workload %q", os.Args[1])
	}
	run(os.Args[2:])
}

func parse(flags *flag.FlagSet, args []string) {
	if err := flags.Parse(args); err != nil {
		os.Exit(2)
	}
}

func put(key []byte, value string) *kvv1.Op {
	return &kvv1.Op{Request: &kvv1.Op_RequestPut{RequestPut: &kvv1.PutOp{Key: key, Value: []byte(value)}}}
}

// read is a transaction op that reads [key, end), or key alone when end is nil.
func read(key, end []byte) *kvv1.Op {
	return &kvv1.Op{Request: &kvv1.Op_RequestRange{RequestRange: &kvv1.RangeRequest{Key: key, RangeEnd: end}}}
}

// unchanged holds while key's last write is still the one at revision.
func unchanged(key []byte, revision uint64) *kvv1.Compare {
	return &kvv1.Compare{
		Target:      kvv1.Compare_TARGET_MOD,
		Key:         key,
		TargetUnion: &kvv1.Compare_ModRevision{ModRevision: revision},
	}
}

func number(value []byte) int64 {
	n, err := strconv.ParseInt(string(value), 10, 64)
	if err != nil {
		fatalf("value %q is not a number", value)
	}
	return n
}
