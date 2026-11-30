//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

package main

import (
	"context"
	"flag"
	"fmt"
	"os"
	"slices"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	basisdb "github.com/dedalus-labs/basisdb/go"
	kvv1 "github.com/dedalus-labs/basisdb/go/gen/basisdb/kv/v1"
)

// W3, W4 and W5: Turso's throughput workload. Every transaction is one Txn
// of batch puts with no compares, on ids no other transaction uses, so
// transactions contend only for the write path. Keys and values have the
// shape of Turso's rows: an id and the text run1_<id>.

func insertKey(id uint64) []byte { return fmt.Appendf(nil, "t/%016d", id) }

var insertEnd = []byte("t0")

type insertResult struct {
	samples []sample
	// acked holds the first id of every batch whose Txn returned success.
	acked []uint64
	// resolved holds the first id of every batch whose outcome was unknown
	// until a read found it committed.
	resolved []uint64
	// unknown counts writes whose outcome was unknown, resolved or not.
	unknown int
}

func runInsert(args []string) {
	var c common
	flags := flag.NewFlagSet("insert", flag.ExitOnError)
	c.register(flags)
	clients := flags.Int("clients", 64, "concurrent clients")
	batch := flags.Int("batch", 100, "puts per transaction")
	timeline := flags.String("timeline", "", "writes one row per second: commits, latency percentiles, RSS")
	killAfter := flags.Duration("kill-after", 0, "SIGKILL the leader this long after the start (W5)")
	parse(flags, args)

	load := loadavg()
	client := c.client()
	ctx := context.Background()
	pids := parsePids(c.pids)
	clock := newClock(c.warmup, c.duration)
	var kill *failover
	if *killAfter > 0 {
		kill = &failover{urls: c.urls(), pids: pids}
		go kill.killLeader(clock, *killAfter)
	}
	stop := make(chan struct{})
	rss := make(chan [][]uint64)
	go func() { rss <- sampleRSS(pids, stop) }()

	var next atomic.Uint64
	next.Store(1)
	var wg sync.WaitGroup
	results := make([]insertResult, *clients)
	for i := range results {
		wg.Go(func() { results[i] = insertWorker(ctx, client, clock, &next, *batch, kill) })
	}
	wg.Wait()
	close(stop)
	perSecondRSS := <-rss

	var all insertResult
	for _, r := range results {
		all.samples = append(all.samples, r.samples...)
		all.acked = append(all.acked, r.acked...)
		all.resolved = append(all.resolved, r.resolved...)
		all.unknown += r.unknown
	}
	if *timeline != "" {
		writeTimeline(*timeline, all.samples, perSecondRSS)
	}
	if kill != nil {
		kill.report(ctx, client, &c, all, c.clusterSize, *clients, *batch, next.Load(), load)
		return
	}
	rows := countRows(ctx, client)
	check := "ok"
	if rows != uint64(len(all.samples)**batch) {
		check = "MISSING_ROWS"
	}
	row := fmt.Sprintf("basisdb,%d,%d,%d,%d,%s,%d,%d,%s,%d,0,%d,%d,%s,%s", c.clusterSize, *clients, *batch,
		int(c.duration.Seconds()), summarize(clock.measured(all.samples), c.duration), len(all.samples), rows,
		check, maxRSS(perSecondRSS), all.unknown, len(all.resolved), load, loadavg())
	appendCSV(c.out, "system,nodes,clients,batch,duration_s,"+summaryHeader+
		",committed_total,rows,check,max_rss_kib,sample_buffer_kib,failed_writes,resolved_txns,load_before,load_after", row)
	if check != "ok" {
		fatalf("the store holds %d rows after %d transactions of %d", rows, len(all.samples), *batch)
	}
}

func insertWorker(ctx context.Context, client *basisdb.Client, clock *clock, next *atomic.Uint64, batch int,
	kill *failover) insertResult {
	var result insertResult
	for {
		started, ok := clock.next()
		if !ok {
			return result
		}
		first := next.Add(uint64(batch)) - uint64(batch)
		retries, resolved := commitBatch(ctx, client, first, batch, kill)
		result.unknown += int(retries)
		if resolved {
			result.resolved = append(result.resolved, first)
		} else {
			result.acked = append(result.acked, first)
		}
		result.samples = append(result.samples, clock.sample(started, retries))
	}
}

// commitBatch writes ids first..first+batch. A write whose outcome is
// unknown, because the leader died or lost leadership, is resolved with a
// linearizable read of its first key: present means it committed, absent
// means it never will, so it is written again. A refusal the same request
// would get again ends the run. It returns how many writes failed and
// whether a read, not the Txn's own response, confirmed the batch.
func commitBatch(ctx context.Context, client *basisdb.Client, first uint64, batch int, kill *failover) (uint32, bool) {
	ops := make([]*kvv1.Op, batch)
	for i := range ops {
		id := first + uint64(i)
		ops[i] = put(insertKey(id), "run1_"+strconv.FormatUint(id, 10))
	}
	for failed := uint32(0); ; failed++ {
		attempt := time.Now()
		_, err := client.Txn(ctx, &kvv1.TxnRequest{Success: ops})
		if err == nil {
			kill.acknowledged(attempt)
			return failed, false
		}
		if refused(err) {
			fatalf("insert: %v", err)
		}
		if committed(ctx, client, insertKey(first)) {
			return failed + 1, true
		}
	}
}

func countRows(ctx context.Context, client *basisdb.Client) uint64 {
	count, err := client.Range(ctx, &kvv1.RangeRequest{Key: insertKey(0), RangeEnd: insertEnd, CountOnly: true})
	if err != nil {
		fatalf("count the rows: %v", err)
	}
	return count.GetCount()
}

// parsePids reads "1=PID,2=PID" into node id to pid.
func parsePids(list string) map[uint64]int {
	pids := map[uint64]int{}
	for pair := range strings.SplitSeq(list, ",") {
		if pair == "" {
			continue
		}
		id, pid, ok := strings.Cut(pair, "=")
		slot, err1 := strconv.ParseUint(id, 10, 64)
		n, err2 := strconv.Atoi(pid)
		if !ok || err1 != nil || err2 != nil {
			fatalf("-pids takes id=pid pairs, not %q", pair)
		}
		pids[slot] = n
	}
	return pids
}

// sampleRSS reads every node's RSS once a second until stop, in node id
// order.
func sampleRSS(pids map[uint64]int, stop <-chan struct{}) [][]uint64 {
	slots := slices.Sorted(func(yield func(uint64) bool) {
		for slot := range pids {
			if !yield(slot) {
				return
			}
		}
	})
	var seconds [][]uint64
	ticker := time.NewTicker(time.Second)
	defer ticker.Stop()
	for {
		select {
		case <-stop:
			return seconds
		case <-ticker.C:
			row := make([]uint64, len(slots))
			for i, slot := range slots {
				row[i] = rssKiB(pids[slot])
			}
			seconds = append(seconds, row)
		}
	}
}

func maxRSS(seconds [][]uint64) uint64 {
	var top uint64
	for _, row := range seconds {
		top = max(top, slices.Max(append(row, 0)))
	}
	return top
}

// writeTimeline writes one row per second of the run, warmup included:
// commits started in that second, their latency percentiles, and each
// node's RSS sampled at its end.
func writeTimeline(path string, samples []sample, rss [][]uint64) {
	var bySecond [][]sample
	for _, s := range samples {
		second := int(s.atMs / 1000)
		for len(bySecond) <= second {
			bySecond = append(bySecond, nil)
		}
		bySecond[second] = append(bySecond[second], s)
	}
	var b strings.Builder
	fmt.Fprintf(&b, "second,%s,rss_kib_per_node\n", summaryHeader)
	for second, bucket := range bySecond {
		var nodes []string
		if second < len(rss) {
			for _, kib := range rss[second] {
				nodes = append(nodes, strconv.FormatUint(kib, 10))
			}
		}
		fmt.Fprintf(&b, "%d,%s,%s\n", second, summarize(bucket, time.Second), strings.Join(nodes, "/"))
	}
	if err := os.WriteFile(path, []byte(b.String()), 0o644); err != nil {
		fatalf("write %s: %v", path, err)
	}
}
