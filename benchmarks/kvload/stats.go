//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

package main

import (
	"fmt"
	"math"
	"os"
	"slices"
	"strconv"
	"strings"
	"sync"
	"time"
)

// sample is one logical operation, retries included. sqlbench records the
// same fields.
type sample struct {
	// atMs is when it started, in milliseconds from the start of the run.
	atMs uint32
	// latencyUs runs from its start to its acknowledged commit, through
	// every retry.
	latencyUs uint32
	retries   uint32
}

// clock is the run's clock, shared by every client. It starts when the
// first client asks for work, so setup does not count. Operations that
// start in the warmup are run but left out of the summary.
type clock struct {
	once   sync.Once
	start  time.Time
	warmup time.Duration
	stopAt time.Duration
}

func newClock(warmup, duration time.Duration) *clock {
	return &clock{warmup: warmup, stopAt: warmup + duration}
}

func (c *clock) startedAt() time.Time {
	c.once.Do(func() { c.start = time.Now() })
	return c.start
}

// next returns the start of the next operation, or false once the run is over.
func (c *clock) next() (time.Time, bool) {
	now := time.Now()
	return now, now.Sub(c.startedAt()) < c.stopAt
}

// runsAt reports whether an operation that starts at at falls inside the run.
func (c *clock) runsAt(at time.Time) bool {
	return at.Sub(c.startedAt()) < c.stopAt
}

func (c *clock) sample(started time.Time, retries uint32) sample {
	return sample{
		atMs:      uint32(started.Sub(c.startedAt()).Milliseconds()),
		latencyUs: uint32(time.Since(started).Microseconds()),
		retries:   retries,
	}
}

func (c *clock) measured(samples []sample) []sample {
	var kept []sample
	for _, s := range samples {
		if time.Duration(s.atMs)*time.Millisecond >= c.warmup {
			kept = append(kept, s)
		}
	}
	return kept
}

const summaryHeader = "ops,ops_per_s,retries,retries_per_op,p50_us,p99_us,p999_us"

// summarize renders what samples boil down to over window, as the columns
// of summaryHeader.
func summarize(samples []sample, window time.Duration) string {
	latencies := make([]uint32, len(samples))
	var retries uint64
	for i, s := range samples {
		latencies[i] = s.latencyUs
		retries += uint64(s.retries)
	}
	slices.Sort(latencies)
	ops := len(samples)
	perOp := 0.0
	if ops > 0 {
		perOp = float64(retries) / float64(ops)
	}
	return fmt.Sprintf("%d,%.1f,%d,%.4f,%d,%d,%d", ops, float64(ops)/window.Seconds(), retries, perOp,
		percentile(latencies, 0.50), percentile(latencies, 0.99), percentile(latencies, 0.999))
}

// percentile is the nearest-rank percentile of sorted, or 0 for no samples.
func percentile(sorted []uint32, q float64) uint32 {
	if len(sorted) == 0 {
		return 0
	}
	rank := int(math.Ceil(q * float64(len(sorted))))
	return sorted[min(max(rank, 1), len(sorted))-1]
}

// loadavg is the host's 1, 5 and 15 minute load averages as a/b/c. The
// host is shared, so every row says how loaded it was.
func loadavg() string {
	text, err := os.ReadFile("/proc/loadavg")
	if err != nil {
		fatalf("read /proc/loadavg: %v", err)
	}
	return strings.Join(strings.Fields(string(text))[:3], "/")
}

// rssKiB is the resident set size of process pid in KiB.
func rssKiB(pid int) uint64 {
	status, err := os.ReadFile(fmt.Sprintf("/proc/%d/status", pid))
	if err != nil {
		return 0
	}
	for line := range strings.Lines(string(status)) {
		if rest, ok := strings.CutPrefix(line, "VmRSS:"); ok {
			kib, _ := strconv.ParseUint(strings.Fields(rest)[0], 10, 64)
			return kib
		}
	}
	return 0
}

// appendCSV appends row to the CSV at path, writing header first when the
// file is new.
func appendCSV(path, header, row string) {
	_, err := os.Stat(path)
	fresh := os.IsNotExist(err)
	file, err := os.OpenFile(path, os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0o644)
	if err != nil {
		fatalf("open %s: %v", path, err)
	}
	defer file.Close()
	if fresh {
		fmt.Fprintln(file, header)
	}
	fmt.Fprintln(file, row)
	fmt.Fprintln(os.Stderr, row)
}
