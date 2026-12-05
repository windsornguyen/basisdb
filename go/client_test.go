//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

// These tests run the client against three bdb processes on loopback whose
// keyspace is cut at "m" into two ranges, so calls cross nodes and ranges
// the way a real cluster's do. BASISDB_BIN names the bdb binary.

package basisdb

import (
	"context"
	"errors"
	"fmt"
	"net"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"connectrpc.com/connect"

	kvv1 "github.com/dedalus-labs/basisdb/go/gen/basisdb/kv/v1"
)

const nodeConfig = `[node]
id = %d
host = "127.0.0.1"
client_port = %d
raft_port = %d

[storage]
data_dir = %q

[durability]
disk = "stable"

[cluster]
raft_key = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"
split_keys = ["m"]
peers = [%s]

[auth]
mode = "none"
`

type cluster struct {
	urls  []string
	nodes []*exec.Cmd
}

// startCluster runs three nodes and waits for readiness and both range leaders.
func startCluster(t *testing.T) *cluster {
	t.Helper()
	bin := os.Getenv("BASISDB_BIN")
	if bin == "" {
		t.Fatal("set BASISDB_BIN to a bdb binary")
	}
	listeners := make([]net.Listener, 6)
	for i := range listeners {
		listener, err := net.Listen("tcp", "127.0.0.1:0")
		if err != nil {
			t.Fatal(err)
		}
		listeners[i] = listener
	}
	port := func(i int) int { return listeners[i].Addr().(*net.TCPAddr).Port }
	var peers []string
	for id := 1; id <= 3; id++ {
		peers = append(peers, fmt.Sprintf(`{ id = %d, host = "127.0.0.1", client_port = %d, raft_port = %d }`,
			id, port(2*id-2), port(2*id-1)))
	}
	for _, listener := range listeners {
		listener.Close()
	}
	c := &cluster{}
	dir := t.TempDir()
	for id := 1; id <= 3; id++ {
		config := filepath.Join(dir, fmt.Sprintf("node-%d.toml", id))
		data := filepath.Join(dir, fmt.Sprintf("data-%d", id))
		body := fmt.Sprintf(nodeConfig, id, port(2*id-2), port(2*id-1), data, strings.Join(peers, ", "))
		if err := os.WriteFile(config, []byte(body), 0o600); err != nil {
			t.Fatal(err)
		}
		node := exec.Command(bin, "start", "--config", config)
		node.Stdout, node.Stderr = os.Stderr, os.Stderr
		if err := node.Start(); err != nil {
			t.Fatal(err)
		}
		c.nodes = append(c.nodes, node)
		c.urls = append(c.urls, fmt.Sprintf("http://127.0.0.1:%d", port(2*id-2)))
	}
	t.Cleanup(func() {
		for _, node := range c.nodes {
			_ = node.Process.Kill()
			_ = node.Wait()
		}
	})
	c.waitForLeaders(t, c.urls)
	return c
}

// waitForLeaders returns once every node in urls is ready and each range has a leader.
func (c *cluster) waitForLeaders(t *testing.T, urls []string) {
	t.Helper()
	ctx := context.Background()
	probe := &http.Client{Timeout: time.Second}
	for range 500 {
		led := map[uint64]bool{}
		ready := 0
		for _, url := range urls {
			response, err := probe.Get(url + "/readyz")
			if err != nil {
				continue
			}
			response.Body.Close()
			if response.StatusCode != http.StatusOK {
				continue
			}
			ready++
			client, _ := New([]string{url}, "")
			status, err := client.at(url).Status(ctx, connect.NewRequest(&kvv1.StatusRequest{}))
			if err != nil {
				continue
			}
			for _, r := range status.Msg.GetRanges() {
				if r.GetMode() == "leader" {
					led[r.GetRangeId()] = true
				}
			}
		}
		if ready == len(urls) && led[1] && led[2] {
			return
		}
		time.Sleep(20 * time.Millisecond)
	}
	t.Fatal("the nodes and both range leaders never became ready")
}

func put(key, value string) *kvv1.Op {
	return &kvv1.Op{Request: &kvv1.Op_RequestPut{RequestPut: &kvv1.PutOp{Key: []byte(key), Value: []byte(value)}}}
}

// followerOf returns a node that follows range id and already knows its
// leader, so its NotLeader refusal names where to go.
func (c *cluster) followerOf(t *testing.T, id uint64) string {
	t.Helper()
	for range 500 {
		if url := c.informedFollower(id); url != "" {
			return url
		}
		time.Sleep(20 * time.Millisecond)
	}
	t.Fatalf("no node follows range %d with a known leader", id)
	return ""
}

func (c *cluster) informedFollower(id uint64) string {
	for _, url := range c.urls {
		client, _ := New([]string{url}, "")
		status, err := client.at(url).Status(context.Background(), connect.NewRequest(&kvv1.StatusRequest{}))
		if err != nil {
			continue
		}
		for _, r := range status.Msg.GetRanges() {
			if r.GetRangeId() == id && r.GetMode() != "leader" && r.GetLeaderSlot() != 0 {
				return url
			}
		}
	}
	return ""
}

// Witness: a client that knows only a follower of a range still writes and
// reads that range's key, by following the NotLeader refusal to the leader,
// an atomic add routes by its key alone, and a session registers in the
// range of the key it names.
func TestClientRoutesEachKeyToItsRangeLeader(t *testing.T) {
	c := startCluster(t)
	ctx := context.Background()
	for id, key := range map[uint64]string{1: "apple", 2: "zebra"} {
		client, err := New([]string{c.followerOf(t, id)}, "")
		if err != nil {
			t.Fatal(err)
		}
		committed, err := client.Txn(ctx, &kvv1.TxnRequest{Success: []*kvv1.Op{put(key, "ripe")}})
		if err != nil || !committed.GetSucceeded() {
			t.Fatalf("txn on %q: %v", key, err)
		}
		read, err := client.Range(ctx, &kvv1.RangeRequest{Key: []byte(key)})
		if err != nil || len(read.GetKvs()) != 1 || string(read.GetKvs()[0].GetValue()) != "ripe" {
			t.Fatalf("range on %q: %v %v", key, read, err)
		}
	}
	client, _ := New([]string{c.followerOf(t, 2)}, "")
	add := &kvv1.AtomicOp{Key: []byte("zebra/count"), Mutation: kvv1.AtomicOp_MUTATION_ADD, Param: []byte{1}}
	added, err := client.Txn(ctx, &kvv1.TxnRequest{Success: []*kvv1.Op{{Request: &kvv1.Op_RequestAtomic{RequestAtomic: add}}}})
	if err != nil || !added.GetSucceeded() {
		t.Fatalf("atomic add in range 2: %v", err)
	}
	session, err := client.RegisterSession(ctx, storeKey("zoo", "keeper"))
	if err != nil {
		t.Fatal(err)
	}
	_, err = client.Put(ctx, &kvv1.PutRequest{ClientId: session, Sequence: 1, Namespace: "zoo", Key: "keeper", Body: []byte("x")})
	if err != nil {
		t.Fatalf("put in the session's range: %v", err)
	}
}

// Witness: a transaction across the split key is refused whole with a
// CrossRange detail naming both ranges, and writes neither key.
func TestClientSurfacesCrossRangeRefusals(t *testing.T) {
	c := startCluster(t)
	client, _ := New(c.urls, "")
	ctx := context.Background()
	_, err := client.Txn(ctx, &kvv1.TxnRequest{Success: []*kvv1.Op{put("apple", "a"), put("zebra", "z")}})
	if connect.CodeOf(err) != connect.CodeInvalidArgument {
		t.Fatalf("want invalid_argument, got %v", err)
	}
	var connectErr *connect.Error
	if !errors.As(err, &connectErr) {
		t.Fatalf("not a Connect error: %v", err)
	}
	var ranges []uint64
	for _, detail := range connectErr.Details() {
		if value, err := detail.Value(); err == nil {
			if cross, ok := value.(*kvv1.CrossRange); ok {
				ranges = cross.GetRangeIds()
			}
		}
	}
	if fmt.Sprint(ranges) != "[1 2]" {
		t.Fatalf("want CrossRange [1 2], got %v", ranges)
	}
	for _, key := range []string{"apple", "zebra"} {
		read, err := client.Range(ctx, &kvv1.RangeRequest{Key: []byte(key)})
		if err != nil || len(read.GetKvs()) != 0 {
			t.Fatalf("%q after the refused txn: %v %v", key, read, err)
		}
	}
}

// Witness: after the node leading range 2 dies, the client finds the new
// leader on its own and reads what range 2 committed.
func TestClientFollowsALeaderThatDies(t *testing.T) {
	c := startCluster(t)
	client, _ := New(c.urls, "")
	ctx := context.Background()
	if _, err := client.Txn(ctx, &kvv1.TxnRequest{Success: []*kvv1.Op{put("zebra", "striped")}}); err != nil {
		t.Fatal(err)
	}
	dead := client.leader(2)
	for i, url := range c.urls {
		if url == dead {
			_ = c.nodes[i].Process.Kill()
			_ = c.nodes[i].Wait()
		}
	}
	var survivors []string
	for _, url := range c.urls {
		if url != dead {
			survivors = append(survivors, url)
		}
	}
	c.waitForLeaders(t, survivors)
	read, err := client.Range(ctx, &kvv1.RangeRequest{Key: []byte("zebra")})
	if err != nil || len(read.GetKvs()) != 1 {
		t.Fatalf("range 2 after its leader died: %v %v", read, err)
	}
	if client.leader(2) == dead {
		t.Fatal("the client still sends range 2 to the dead node")
	}
}

// Witness: ProposalStatus resolves a committed write as STATE_COMMITTED, a
// wrong term at that index as STATE_SUPERSEDED, and an uncommitted index in
// the current term as STATE_PENDING, routing each query to its range leader.
func TestClientResolvesProposalStatus(t *testing.T) {
	c := startCluster(t)
	client, err := New([]string{c.followerOf(t, 2)}, "")
	if err != nil {
		t.Fatal(err)
	}
	ctx := context.Background()
	committed, err := client.Txn(ctx, &kvv1.TxnRequest{Success: []*kvv1.Op{put("zebra", "striped")}})
	if err != nil || !committed.GetSucceeded() {
		t.Fatalf("txn in range 2: %v", err)
	}
	index := committed.GetRevision()
	// Find the term at index (term 1 on a fresh cluster, or probe up to 5 if an early election retried).
	var term uint64
	for candidate := uint64(1); candidate <= 5; candidate++ {
		state, err := client.ProposalStatus(ctx, 2, candidate, index)
		if err != nil {
			t.Fatalf("ProposalStatus(2, %d, %d): %v", candidate, index, err)
		}
		if state == kvv1.ProposalStatusResponse_STATE_COMMITTED {
			term = candidate
			break
		}
	}
	if term == 0 {
		t.Fatalf("no term in 1..5 reported STATE_COMMITTED for committed revision %d", index)
	}
	superseded, err := client.ProposalStatus(ctx, 2, term+1, index)
	if err != nil || superseded != kvv1.ProposalStatusResponse_STATE_SUPERSEDED {
		t.Fatalf("want STATE_SUPERSEDED for wrong term, got %v (%v)", superseded, err)
	}
	pending, err := client.ProposalStatus(ctx, 2, term, index+1000)
	if err != nil || pending != kvv1.ProposalStatusResponse_STATE_PENDING {
		t.Fatalf("want STATE_PENDING past commit, got %v (%v)", pending, err)
	}
}
