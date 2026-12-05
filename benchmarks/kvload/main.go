//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

// Command kvload is the KV side of the comparison in benchmarks/. It drives
// a running BasisDB or etcd cluster over loopback, one goroutine per client,
// through each system's Go client, and writes the same CSV columns as
// sqlbench, which runs Turso, SQLite and Postgres.
//
//	kvload counter -system basisdb -nodes URLS -clients N -keys 1000 -theta 0.99 -out w1.csv
//	kvload skew    -system etcd -nodes URLS -rounds N -out w2.csv
//	kvload insert  -system basisdb -nodes URLS -clients 64 -out w3.csv [-rate 200] [-timeline t.csv] [-kill-after 10s]
//	kvload ping    -system basisdb -nodes URLS -op status -out floor.csv
//
// BASISDB_TOKEN holds BasisDB's client token.
package main

import (
	"flag"
	"fmt"
	"os"
	"strconv"
	"strings"
	"time"
)

// common holds the flags every workload takes.
type common struct {
	system      string
	nodes       string
	out         string
	duration    time.Duration
	warmup      time.Duration
	clusterSize int
	pids        string
}

func (c *common) register(flags *flag.FlagSet) {
	flags.StringVar(&c.system, "system", "basisdb", "basisdb or etcd")
	flags.StringVar(&c.nodes, "nodes", "", "comma-separated client URLs of every node, node 1 first")
	flags.StringVar(&c.out, "out", "", "the CSV this run appends its row to")
	flags.DurationVar(&c.duration, "duration", 30*time.Second, "measured time")
	flags.DurationVar(&c.warmup, "warmup", 3*time.Second, "time run before measuring starts")
	flags.IntVar(&c.clusterSize, "cluster-size", 1, "nodes in the cluster, for the CSV")
	flags.StringVar(&c.pids, "pids", "", "node number=pid pairs, comma-separated, for RSS and the kill test")
}

// store connects to the cluster the flags name.
func (c *common) store() store {
	if c.nodes == "" || c.out == "" {
		fatalf("-nodes and -out are required")
	}
	systems := map[string]func([]string) store{"basisdb": newBasisDB, "etcd": newEtcd}
	connect, ok := systems[c.system]
	if !ok {
		fatalf("unknown system %q; use basisdb or etcd", c.system)
	}
	return connect(strings.Split(c.nodes, ","))
}

func main() {
	if len(os.Args) < 2 {
		fatalf("name a workload: counter, skew, insert or ping")
	}
	workloads := map[string]func([]string){
		"counter": runCounter,
		"skew":    runSkew,
		"insert":  runInsert,
		"ping":    runPing,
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

func number(value []byte) int64 {
	n, err := strconv.ParseInt(string(value), 10, 64)
	if err != nil {
		fatalf("value %q is not a number", value)
	}
	return n
}

func fatalf(format string, args ...any) {
	fmt.Fprintf(os.Stderr, "error: "+format+"\n", args...)
	os.Exit(1)
}
