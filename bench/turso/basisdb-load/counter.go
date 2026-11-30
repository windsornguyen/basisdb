//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"math/rand/v2"
	"strconv"
	"sync"

	basisdb "github.com/dedalus-labs/basisdb/go"
	kvv1 "github.com/dedalus-labs/basisdb/go/gen/basisdb/kv/v1"
)

// W1: a read-modify-write counter on a few hot keys. Each increment reads
// the counter with a linearizable Range, then sends a Txn that writes it
// one higher if its mod revision is still the one read. A lost compare is
// BasisDB's abort; its failure branch reads the counter again in the same
// round trip, as docs/api.md does for appends, so a retry costs one call.

func counterKey(k int) []byte { return fmt.Appendf(nil, "c/%04d", k) }

var counterEnd = []byte("c0")

func runCounter(args []string) {
	var c common
	flags := flag.NewFlagSet("counter", flag.ExitOnError)
	c.register(flags)
	clients := flags.Int("clients", 1, "concurrent clients")
	keys := flags.Int("keys", 1000, "counters to choose from; 1 is the single-hot-key case")
	theta := flags.Float64("theta", 0.99, "Zipfian skew of the key choice")
	parse(flags, args)

	load := loadavg()
	client := c.client()
	ctx := context.Background()
	populate(ctx, client, *keys)

	clock := newClock(c.warmup, c.duration)
	z := newZipf(*keys, *theta)
	var wg sync.WaitGroup
	results := make([]counterResult, *clients)
	for i := range results {
		wg.Go(func() { results[i] = countWorker(ctx, client, clock, z, uint64(i)) })
	}
	wg.Wait()

	var all []sample
	var unknown int
	for _, r := range results {
		all = append(all, r.samples...)
		unknown += r.unknown
	}
	sum := counterSum(ctx, client)
	check := "ok"
	if sum < int64(len(all)) || sum > int64(len(all)+unknown) {
		check = "LOST_UPDATES"
	}
	dist := "zipf" + strconv.FormatFloat(*theta, 'f', -1, 64)
	if *keys == 1 {
		dist = "hot"
	}
	row := fmt.Sprintf("basisdb,%d,%s,%d,%d,%s,%d,%d,%d,%s,%s,%s", c.clusterSize, dist, *clients,
		int(c.duration.Seconds()), summarize(clock.measured(all), c.duration), unknown, len(all), sum,
		check, load, loadavg())
	appendCSV(c.out, "system,nodes,dist,clients,duration_s,"+summaryHeader+
		",unknown,committed_total,counter_sum,check,load_before,load_after", row)
	if check != "ok" {
		fatalf("the counters sum to %d after %d acknowledged and %d unknown increments", sum, len(all), unknown)
	}
}

// populate creates every counter at zero in one transaction.
func populate(ctx context.Context, client *basisdb.Client, keys int) {
	ops := make([]*kvv1.Op, keys)
	for k := range ops {
		ops[k] = put(counterKey(k), "0")
	}
	if _, err := client.Txn(ctx, &kvv1.TxnRequest{Success: ops}); err != nil {
		fatalf("create the counters: %v", err)
	}
}

type counterResult struct {
	samples []sample
	// unknown counts increments whose commit the client could not confirm.
	unknown int
}

func countWorker(ctx context.Context, client *basisdb.Client, clock *clock, z *zipf, seed uint64) counterResult {
	rng := rand.New(rand.NewPCG(seed, 0))
	var result counterResult
	for {
		started, ok := clock.next()
		if !ok {
			return result
		}
		retries, err := increment(ctx, client, counterKey(z.draw(rng)))
		var unknown *basisdb.OutcomeUnknownError
		switch {
		case errors.As(err, &unknown):
			result.unknown++
		case err != nil:
			fatalf("increment: %v", err)
		default:
			result.samples = append(result.samples, clock.sample(started, retries))
		}
	}
}

// increment adds one to the counter at key and returns how many compares
// it lost before one held.
func increment(ctx context.Context, client *basisdb.Client, key []byte) (uint32, error) {
	current, err := client.Range(ctx, &kvv1.RangeRequest{Key: key})
	if err != nil {
		return 0, err
	}
	kv := current.GetKvs()[0]
	for retries := uint32(0); ; retries++ {
		txn, err := client.Txn(ctx, &kvv1.TxnRequest{
			Compare: []*kvv1.Compare{unchanged(key, kv.GetModRevision())},
			Success: []*kvv1.Op{put(key, strconv.FormatInt(number(kv.GetValue())+1, 10))},
			Failure: []*kvv1.Op{read(key, nil)},
		})
		if err != nil {
			return retries, err
		}
		if txn.GetSucceeded() {
			return retries, nil
		}
		kv = txn.GetResponses()[0].GetResponseRange().GetKvs()[0]
	}
}

func counterSum(ctx context.Context, client *basisdb.Client) int64 {
	all, err := client.Range(ctx, &kvv1.RangeRequest{Key: counterKey(0), RangeEnd: counterEnd})
	if err != nil {
		fatalf("read the counters: %v", err)
	}
	var sum int64
	for _, kv := range all.GetKvs() {
		sum += number(kv.GetValue())
	}
	return sum
}
