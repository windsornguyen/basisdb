//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

package main

import (
	"context"
	"flag"
	"fmt"
	"math/rand/v2"
	"strconv"
	"sync"
)

// W1: a read-modify-write counter on a few hot keys. Each increment reads
// the counter linearizably, then sends a transaction that writes it one
// higher if its mod revision is still the one read. A lost compare is the
// abort; the transaction's failure branch reads the counter again in the
// same round trip, as docs/api.md does for appends, so a retry costs one
// call.

func counterKey(k int) []byte { return fmt.Appendf(nil, "c/%04d", k) }

var counterEnd = []byte("c0")

// populateBatch keeps each transaction that creates the counters under
// etcd's default limit of 128 operations.
const populateBatch = 100

func runCounter(args []string) {
	var c common
	flags := flag.NewFlagSet("counter", flag.ExitOnError)
	c.register(flags)
	clients := flags.Int("clients", 1, "concurrent clients")
	keys := flags.Int("keys", 1000, "counters to choose from; 1 is the single-hot-key case")
	theta := flags.Float64("theta", 0.99, "Zipfian skew of the key choice")
	parse(flags, args)

	load := loadavg()
	s := c.store()
	ctx := context.Background()
	populate(ctx, s, *keys)

	clock := newClock(c.warmup, c.duration)
	z := newZipf(*keys, *theta)
	var wg sync.WaitGroup
	results := make([]counterResult, *clients)
	for i := range results {
		wg.Go(func() { results[i] = countWorker(ctx, s, clock, z, uint64(i)) })
	}
	wg.Wait()

	var all []sample
	var unknown int
	for _, r := range results {
		all = append(all, r.samples...)
		unknown += r.unknown
	}
	sum := counterSum(ctx, s)
	check := "ok"
	if sum < int64(len(all)) || sum > int64(len(all)+unknown) {
		check = "LOST_UPDATES"
	}
	dist := "zipf" + strconv.FormatFloat(*theta, 'f', -1, 64)
	if *keys == 1 {
		dist = "hot"
	}
	row := fmt.Sprintf("%s,%d,%s,%d,%d,%s,%d,%d,%d,%s,%s,%s", s.name(), c.clusterSize, dist, *clients,
		int(c.duration.Seconds()), summarize(clock.measured(all), c.duration), unknown, len(all), sum,
		check, load, loadavg())
	appendCSV(c.out, "system,nodes,dist,clients,duration_s,"+summaryHeader+
		",unknown,committed_total,counter_sum,check,load_before,load_after", row)
	if check != "ok" {
		fatalf("the counters sum to %d after %d acknowledged and %d unknown increments", sum, len(all), unknown)
	}
}

// populate creates every counter at zero.
func populate(ctx context.Context, s store, keys int) {
	for first := 0; first < keys; first += populateBatch {
		var puts []entry
		for k := first; k < min(first+populateBatch, keys); k++ {
			puts = append(puts, entry{key: counterKey(k), value: []byte("0")})
		}
		if _, _, err := s.apply(ctx, txn{puts: puts}); err != nil {
			fatalf("create the counters: %v", err)
		}
	}
}

type counterResult struct {
	samples []sample
	// unknown counts increments whose commit the client could not confirm.
	unknown int
}

func countWorker(ctx context.Context, s store, clock *clock, z *zipf, seed uint64) counterResult {
	rng := rand.New(rand.NewPCG(seed, 0))
	var result counterResult
	for {
		started, ok := clock.next()
		if !ok {
			return result
		}
		retries, err := increment(ctx, s, counterKey(z.draw(rng)))
		switch {
		case err != nil && s.refused(err):
			fatalf("increment: %v", err)
		case err != nil:
			result.unknown++
		default:
			result.samples = append(result.samples, clock.sample(started, retries))
		}
	}
}

// increment adds one to the counter at key and returns how many compares
// it lost before one held.
func increment(ctx context.Context, s store, key []byte) (uint32, error) {
	current, err := s.read(ctx, key, nil)
	if err != nil {
		return 0, err
	}
	kv := current[0]
	for retries := uint32(0); ; retries++ {
		next := []byte(strconv.FormatInt(number(kv.value)+1, 10))
		ok, now, err := s.apply(ctx, txn{
			guards: []entry{kv},
			puts:   []entry{{key: key, value: next}},
			reread: key,
		})
		if err != nil || ok {
			return retries, err
		}
		kv = now[0]
	}
}

func counterSum(ctx context.Context, s store) int64 {
	all, err := s.read(ctx, counterKey(0), counterEnd)
	if err != nil {
		fatalf("read the counters: %v", err)
	}
	var sum int64
	for _, kv := range all {
		sum += number(kv.value)
	}
	return sum
}
