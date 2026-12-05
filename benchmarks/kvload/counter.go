//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

package main

import (
	"context"
	"encoding/binary"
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
//
// With -atomic, BasisDB adds to the counter with an atomic mutation instead:
// the applier computes the sum when the entry applies, so no increment
// reads first or loses a compare. Atomic counters hold 8-byte little-endian
// integers, as the mutation reads them.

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
	atomic := flags.Bool("atomic", false, "add with BasisDB's atomic mutation instead of reading and comparing")
	parse(flags, args)

	load := loadavg()
	s := c.store()
	name := s.name()
	var increment func(context.Context, []byte) (uint32, error) = func(ctx context.Context, key []byte) (uint32, error) {
		return compareAndAdd(ctx, s, key)
	}
	codec := decimal
	if *atomic {
		a, ok := s.(adder)
		if !ok {
			fatalf("%s has no atomic add", name)
		}
		increment = func(ctx context.Context, key []byte) (uint32, error) { return 0, a.add(ctx, key, 1) }
		codec, name = littleEndian, name+"-atomic"
	}
	ctx := context.Background()
	populate(ctx, s, *keys, codec)

	clock := newClock(c.warmup, c.duration)
	z := newZipf(*keys, *theta)
	var wg sync.WaitGroup
	results := make([]counterResult, *clients)
	for i := range results {
		wg.Go(func() { results[i] = countWorker(ctx, s, increment, clock, z, uint64(i)) })
	}
	wg.Wait()

	var all []sample
	var unknown int
	for _, r := range results {
		all = append(all, r.samples...)
		unknown += r.unknown
	}
	sum := counterSum(ctx, s, codec)
	check := "ok"
	if sum < int64(len(all)) || sum > int64(len(all)+unknown) {
		check = "LOST_UPDATES"
	}
	dist := "zipf" + strconv.FormatFloat(*theta, 'f', -1, 64)
	if *keys == 1 {
		dist = "hot"
	}
	row := fmt.Sprintf("%s,%d,%s,%d,%d,%s,%d,%d,%d,%s,%s,%s", name, c.clusterSize, dist, *clients,
		int(c.duration.Seconds()), summarize(clock.measured(all), c.duration), unknown, len(all), sum,
		check, load, loadavg())
	appendCSV(c.out, "system,nodes,dist,clients,duration_s,"+summaryHeader+
		",unknown,committed_total,counter_sum,check,load_before,load_after", row)
	if check != "ok" {
		fatalf("the counters sum to %d after %d acknowledged and %d unknown increments", sum, len(all), unknown)
	}
}

// populate creates every counter at zero.
func populate(ctx context.Context, s store, keys int, codec counterCodec) {
	for first := 0; first < keys; first += populateBatch {
		var puts []entry
		for k := first; k < min(first+populateBatch, keys); k++ {
			puts = append(puts, entry{key: counterKey(k), value: codec.encode(0)})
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

func countWorker(ctx context.Context, s store, increment func(context.Context, []byte) (uint32, error), clock *clock,
	z *zipf, seed uint64) counterResult {
	rng := rand.New(rand.NewPCG(seed, 0))
	var result counterResult
	for {
		started, ok := clock.next()
		if !ok {
			return result
		}
		retries, err := increment(ctx, counterKey(z.draw(rng)))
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

// compareAndAdd adds one to the counter at key and returns how many
// compares it lost before one held.
func compareAndAdd(ctx context.Context, s store, key []byte) (uint32, error) {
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

func counterSum(ctx context.Context, s store, codec counterCodec) int64 {
	all, err := s.read(ctx, counterKey(0), counterEnd)
	if err != nil {
		fatalf("read the counters: %v", err)
	}
	var sum int64
	for _, kv := range all {
		sum += codec.decode(kv.value)
	}
	return sum
}

// counterCodec is how a counter's value is stored.
type counterCodec struct {
	encode func(int64) []byte
	decode func([]byte) int64
}

var (
	decimal = counterCodec{
		encode: func(n int64) []byte { return []byte(strconv.FormatInt(n, 10)) },
		decode: number,
	}
	littleEndian = counterCodec{
		encode: func(n int64) []byte { return binary.LittleEndian.AppendUint64(nil, uint64(n)) },
		decode: func(b []byte) int64 { return int64(binary.LittleEndian.Uint64(b)) },
	}
)
