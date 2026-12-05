//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

package main

import (
	"context"
	"flag"
	"fmt"
	"sync"
)

// The client-server floor: the latency of calls that write nothing, from
// one client over the same connection the workloads use. An embedded engine
// pays none of it. status is a round trip that no node orders against
// anything; read is one key's linearizable read; check is a transaction
// whose only part is a compare that holds, the closest to an empty
// transaction the clients accept, since a transaction must name a key.

var floorKey = []byte("f/0")

func runPing(args []string) {
	var c common
	flags := flag.NewFlagSet("ping", flag.ExitOnError)
	c.register(flags)
	op := flags.String("op", "status", "status, read or check")
	clients := flags.Int("clients", 1, "concurrent clients")
	parse(flags, args)

	load := loadavg()
	s := c.store()
	ctx := context.Background()
	calls := map[string]func() error{
		"status": func() error { return s.status(ctx) },
		"read": func() error {
			_, err := s.read(ctx, floorKey, nil)
			return err
		},
		"check": func() error {
			_, _, err := s.apply(ctx, txn{guards: []entry{{key: floorKey, mod: 0}}})
			return err
		},
	}
	call, ok := calls[*op]
	if !ok {
		fatalf("unknown op %q; use status, read or check", *op)
	}
	clock := newClock(c.warmup, c.duration)
	var wg sync.WaitGroup
	results := make([][]sample, *clients)
	for i := range results {
		wg.Go(func() {
			for {
				started, ok := clock.next()
				if !ok {
					return
				}
				if err := call(); err != nil {
					fatalf("%s: %v", *op, err)
				}
				results[i] = append(results[i], clock.sample(started, 0))
			}
		})
	}
	wg.Wait()
	var all []sample
	for _, r := range results {
		all = append(all, r...)
	}
	row := fmt.Sprintf("%s,%d,%s,%d,%s,%s,%s", s.name(), c.clusterSize, *op, *clients,
		summarize(clock.measured(all), c.duration), load, loadavg())
	appendCSV(c.out, "system,nodes,op,clients,"+summaryHeader+",load_before,load_after", row)
}
