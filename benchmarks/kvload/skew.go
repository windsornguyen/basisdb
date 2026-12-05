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
	"time"
)

// W2: write skew. Two doctors are on call. Each round resets both to on
// call, then releases the attempts at once. Each attempt reads both rows
// and, if both doctors are on call, takes its own doctor off call with a
// transaction that compares both rows' mod revisions with the ones it read.
// The compares are evaluated against the latest state in the same log entry
// as the write, so at most one attempt per round can pass them. A round
// that ends with nobody on call is an anomaly.

var (
	doctors   = [][]byte{[]byte("d/1"), []byte("d/2")}
	doctorEnd = []byte("d/3")
)

func runSkew(args []string) {
	var c common
	flags := flag.NewFlagSet("skew", flag.ExitOnError)
	c.register(flags)
	attempts := flags.Int("attempts", 2, "attempts racing in each round; attempt i takes doctor i%2+1 off call")
	rounds := flags.Int("rounds", 10000, "rounds to run")
	maxTime := flags.Duration("max-time", 30*time.Second, "ends the run early if the rounds are not done")
	parse(flags, args)

	load := loadavg()
	s := c.store()
	ctx := context.Background()
	var conflicts, writes int
	began := time.Now()
	ran, anomalies := 0, 0
	for ran < *rounds && time.Since(began) < *maxTime {
		reset(ctx, s)
		var wg sync.WaitGroup
		release := make(chan struct{})
		lost := make([]int, *attempts)
		wrote := make([]bool, *attempts)
		for i := range *attempts {
			wg.Go(func() {
				<-release
				lost[i], wrote[i] = leave(ctx, s, doctors[i%2])
			})
		}
		close(release)
		wg.Wait()
		for i := range *attempts {
			conflicts += lost[i]
			if wrote[i] {
				writes++
			}
		}
		if onCall(ctx, s) == 0 {
			anomalies++
		}
		ran++
	}
	elapsed := time.Since(began).Seconds()
	per := func(n float64) float64 { return float64(anomalies) * n / float64(ran) }
	row := fmt.Sprintf("%s,%d,%d,%d,%d,%.2f,%.1f,%d,%d,%.1f,%.1f,%s,%s", s.name(), c.clusterSize, *attempts, ran,
		anomalies, per(1e4), per(1e6), conflicts, writes, elapsed, float64(ran)/elapsed, load, loadavg())
	appendCSV(c.out, "system,nodes,attempts,rounds,anomalies,anomalies_per_10k,anomalies_per_1m,conflicts,writes,"+
		"elapsed_s,rounds_per_s,load_before,load_after", row)
}

// reset puts both doctors back on call.
func reset(ctx context.Context, s store) {
	puts := []entry{{key: doctors[0], value: []byte("1")}, {key: doctors[1], value: []byte("1")}}
	if _, _, err := s.apply(ctx, txn{puts: puts}); err != nil {
		fatalf("reset the doctors: %v", err)
	}
}

// leave takes doctor off call if both doctors are on call. It returns how
// many compares it lost and whether it wrote.
func leave(ctx context.Context, s store, doctor []byte) (int, bool) {
	both, err := s.read(ctx, doctors[0], doctorEnd)
	if err != nil {
		fatalf("read the doctors: %v", err)
	}
	for lost := 0; ; lost++ {
		if number(both[0].value)+number(both[1].value) != 2 {
			return lost, false
		}
		ok, now, err := s.apply(ctx, txn{
			guards:    both,
			puts:      []entry{{key: doctor, value: []byte("0")}},
			reread:    doctors[0],
			rereadEnd: doctorEnd,
		})
		if err != nil {
			fatalf("take a doctor off call: %v", err)
		}
		if ok {
			return lost, true
		}
		both = now
	}
}

// onCall is how many doctors are on call.
func onCall(ctx context.Context, s store) int64 {
	both, err := s.read(ctx, doctors[0], doctorEnd)
	if err != nil {
		fatalf("read the doctors: %v", err)
	}
	return number(both[0].value) + number(both[1].value)
}
