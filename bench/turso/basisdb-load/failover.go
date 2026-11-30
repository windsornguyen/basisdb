//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

package main

import (
	"bytes"
	"context"
	"fmt"
	"net/http"
	"os"
	"strconv"
	"sync"
	"syscall"
	"time"

	"connectrpc.com/connect"

	basisdb "github.com/dedalus-labs/basisdb/go"
	kvv1 "github.com/dedalus-labs/basisdb/go/gen/basisdb/kv/v1"
	"github.com/dedalus-labs/basisdb/go/gen/basisdb/kv/v1/kvv1connect"
)

// W5: SIGKILL the leader of range 1 mid-run, then measure how long writes
// stop and whether any acknowledged write is gone.

// failoverPause spaces the reads that resolve an unknown outcome while no
// leader is elected, so 64 clients do not spin on the survivors' CPUs.
const failoverPause = time.Millisecond

type failover struct {
	urls []string
	pids map[uint64]int

	mu sync.Mutex
	// killedAt is when the SIGKILL was sent; zero before.
	killedAt time.Time
	slot     uint64
	// resumedAt is when the first Txn sent after the kill was acknowledged.
	resumedAt time.Time
}

// killLeader waits until after into the run, then SIGKILLs the node that
// leads range 1.
func (f *failover) killLeader(clock *clock, after time.Duration) {
	time.Sleep(time.Until(clock.startedAt().Add(after)))
	slot := f.leaderSlot()
	pid, ok := f.pids[slot]
	if !ok {
		fatalf("node %d leads range 1 but -pids names no process for it", slot)
	}
	if err := syscall.Kill(pid, syscall.SIGKILL); err != nil {
		fatalf("kill node %d (pid %d): %v", slot, pid, err)
	}
	f.mu.Lock()
	f.killedAt, f.slot = time.Now(), slot
	f.mu.Unlock()
}

// leaderSlot asks each node's Status for the leader of range 1.
func (f *failover) leaderSlot() uint64 {
	statusClient := &http.Client{Transport: bearer{token: os.Getenv("BASISDB_TOKEN")}}
	for _, url := range f.urls {
		status, err := kvv1connect.NewKvServiceClient(statusClient, url).Status(context.Background(),
			connect.NewRequest(&kvv1.StatusRequest{}))
		if err != nil {
			continue
		}
		for _, r := range status.Msg.GetRanges() {
			if r.GetRangeId() == 1 && r.GetLeaderSlot() != 0 {
				return r.GetLeaderSlot()
			}
		}
	}
	fatalf("no node names a leader of range 1")
	return 0
}

// acknowledged records a Txn acknowledged after being sent at attempt. It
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

// refused reports whether err is a refusal that the same request would get
// again, such as a full store, rather than a fault a failover cures.
func refused(err error) bool {
	switch connect.CodeOf(err) {
	case connect.CodeInvalidArgument, connect.CodeResourceExhausted, connect.CodePermissionDenied,
		connect.CodeUnauthenticated:
		return true
	default:
		return false
	}
}

// committed reports whether key exists, reading until a leader answers.
// The read is linearizable, so a write it misses after a failover can never
// commit: a new leader commits every entry it holds from the old term
// before it serves a read index.
func committed(ctx context.Context, client *basisdb.Client, key []byte) bool {
	for {
		read, err := client.Range(ctx, &kvv1.RangeRequest{Key: key, KeysOnly: true})
		if err == nil {
			return len(read.GetKvs()) == 1
		}
		time.Sleep(failoverPause)
	}
}

// report reads back every acknowledged and resolved batch and appends the
// W5 row.
func (f *failover) report(ctx context.Context, client *basisdb.Client, c *common, all insertResult,
	nodes, clients, batch int, next uint64, load string) {
	present := presentIDs(ctx, client, next)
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
	row := fmt.Sprintf("basisdb,%d,%d,%d,%d,%d,%d,%d,%d,%.3f,%s,%s", nodes, clients, len(all.acked),
		len(all.acked)*batch, len(all.resolved), all.unknown, lost, f.slot, resume, load, loadavg())
	appendCSV(c.out, "system,nodes,clients,acked_txns,acked_rows,resolved_txns,failed_writes,lost_rows,"+
		"killed_node,resume_s,load_before,load_after", row)
	if lost != 0 {
		fatalf("%d acknowledged rows are missing", lost)
	}
}

// presentIDs pages through every key the workload can have written and
// marks its id.
func presentIDs(ctx context.Context, client *basisdb.Client, next uint64) []bool {
	present := make([]bool, next)
	start := insertKey(0)
	for {
		page, err := client.Range(ctx, &kvv1.RangeRequest{Key: start, RangeEnd: insertEnd, Limit: 50000, KeysOnly: true})
		if err != nil {
			fatalf("read back the rows: %v", err)
		}
		for _, kv := range page.GetKvs() {
			id, err := strconv.ParseUint(string(bytes.TrimPrefix(kv.GetKey(), []byte("t/"))), 10, 64)
			if err != nil || id >= next {
				fatalf("unexpected key %q", kv.GetKey())
			}
			present[id] = true
		}
		if !page.GetMore() {
			return present
		}
		last := page.GetKvs()[len(page.GetKvs())-1].GetKey()
		start = append(bytes.Clone(last), 0)
	}
}

// bearer sets the client token on Status calls, which the Go client does
// not expose.
type bearer struct {
	token string
}

func (b bearer) RoundTrip(r *http.Request) (*http.Response, error) {
	r = r.Clone(r.Context())
	r.Header.Set("Authorization", "Bearer "+b.token)
	return http.DefaultTransport.RoundTrip(r)
}
