//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

package main

import (
	"bytes"
	"context"
	"fmt"
	"strconv"
	"sync"
	"syscall"
	"time"
)

// W5: SIGKILL the leader mid-run, then measure how long writes stop and
// whether any acknowledged write is gone.

// failoverPause spaces the reads that resolve an unknown outcome while no
// leader is elected, so 64 clients do not spin on the survivors' CPUs.
const failoverPause = time.Millisecond

// keysPage is how many keys one read-back request returns.
const keysPage = 50000

// readBackFor bounds how long the read-back retries reads that fail while
// the survivors settle after the kill, such as a read index that is not
// confirmed in time.
const readBackFor = time.Minute

type failover struct {
	store store
	pids  map[uint64]int

	mu sync.Mutex
	// killedAt is when the SIGKILL was sent; zero before.
	killedAt time.Time
	node     uint64
	// resumedAt is when the first write sent after the kill was acknowledged.
	resumedAt time.Time
}

// killLeader waits until after into the run, then SIGKILLs the leader.
func (f *failover) killLeader(clock *clock, after time.Duration) {
	time.Sleep(time.Until(clock.startedAt().Add(after)))
	node, err := f.store.leader(context.Background())
	if err != nil {
		fatalf("find the leader: %v", err)
	}
	pid, ok := f.pids[node]
	if !ok {
		fatalf("node %d leads but -pids names no process for it", node)
	}
	if err := syscall.Kill(pid, syscall.SIGKILL); err != nil {
		fatalf("kill node %d (pid %d): %v", node, pid, err)
	}
	f.mu.Lock()
	f.killedAt, f.node = time.Now(), node
	f.mu.Unlock()
}

// acknowledged records a write acknowledged after being sent at attempt. It
// does nothing outside a fault test.
func (f *failover) acknowledged(attempt time.Time) {
	if f == nil {
		return
	}
	now := time.Now()
	f.mu.Lock()
	defer f.mu.Unlock()
	if !f.killedAt.IsZero() && attempt.After(f.killedAt) && f.resumedAt.IsZero() {
		f.resumedAt = now
	}
}

// committed reports whether key exists, reading until a leader answers.
// The read is linearizable, so a write it misses after a failover can never
// commit: a Raft leader commits every entry it holds from an older term
// before it serves a linearizable read.
func committed(ctx context.Context, s store, key []byte) bool {
	for {
		found, err := s.read(ctx, key, nil)
		if err == nil {
			return len(found) == 1
		}
		time.Sleep(failoverPause)
	}
}

// report reads back every acknowledged and resolved batch and appends the
// W5 row.
func (f *failover) report(ctx context.Context, c *common, all insertResult, clients, batch int, next uint64,
	load string) {
	present := presentIDs(ctx, f.store, next)
	lost := 0
	for _, firsts := range [][]uint64{all.acked, all.resolved} {
		for _, first := range firsts {
			for id := first; id < first+uint64(batch); id++ {
				if !present[id] {
					lost++
				}
			}
		}
	}
	f.mu.Lock()
	resume := f.resumedAt.Sub(f.killedAt).Seconds()
	f.mu.Unlock()
	row := fmt.Sprintf("%s,%d,%d,%d,%d,%d,%d,%d,%d,%.3f,%s,%s", f.store.name(), c.clusterSize, clients,
		len(all.acked), len(all.acked)*batch, len(all.resolved), all.unknown, lost, f.node, resume, load, loadavg())
	appendCSV(c.out, "system,nodes,clients,acked_txns,acked_rows,resolved_txns,failed_writes,lost_rows,"+
		"killed_node,resume_s,load_before,load_after", row)
	if lost != 0 {
		fatalf("%d acknowledged rows are missing", lost)
	}
}

// presentIDs pages through every key the workload can have written and
// marks its id.
func presentIDs(ctx context.Context, s store, next uint64) []bool {
	present := make([]bool, next)
	start := insertKey(0)
	deadline := time.Now().Add(readBackFor)
	for {
		keys, more, err := s.keys(ctx, start, insertEnd, keysPage)
		if err != nil && !s.refused(err) && time.Now().Before(deadline) {
			time.Sleep(failoverPause)
			continue
		}
		if err != nil {
			fatalf("read back the rows: %v", err)
		}
		for _, key := range keys {
			id, err := strconv.ParseUint(string(bytes.TrimPrefix(key, []byte("t/"))), 10, 64)
			if err != nil || id >= next {
				fatalf("unexpected key %q", key)
			}
			present[id] = true
		}
		if !more {
			return present
		}
		start = append(bytes.Clone(keys[len(keys)-1]), 0)
	}
}
