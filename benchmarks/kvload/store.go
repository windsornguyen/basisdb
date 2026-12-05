//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

package main

import (
	"context"
	"encoding/binary"
	"fmt"
	"net/http"
	"os"

	"connectrpc.com/connect"

	basisdb "github.com/dedalus-labs/basisdb/go"
	kvv1 "github.com/dedalus-labs/basisdb/go/gen/basisdb/kv/v1"
	"github.com/dedalus-labs/basisdb/go/gen/basisdb/kv/v1/kvv1connect"
)

// entry is one key's latest version.
type entry struct {
	key   []byte
	value []byte
	mod   int64
}

// txn is a conditional write: puts apply if every guard's key still has the
// guard's mod revision. When a guard fails, the store returns the current
// entries of [reread, rereadEnd) from the same transaction.
type txn struct {
	guards    []entry
	puts      []entry
	reread    []byte
	rereadEnd []byte
}

// store is the etcd-shaped KV API both BasisDB and etcd serve. Every read
// is linearizable.
type store interface {
	name() string
	// read returns the entries of [key, end), or of key alone when end is nil.
	read(ctx context.Context, key, end []byte) ([]entry, error)
	// apply runs t and reports whether its guards held.
	apply(ctx context.Context, t txn) (bool, []entry, error)
	count(ctx context.Context, key, end []byte) (uint64, error)
	// keys returns up to limit keys of [key, end) and whether more follow.
	keys(ctx context.Context, key, end []byte, limit int64) ([][]byte, bool, error)
	// leader returns the number, from 1, of the node that leads the keys.
	leader(ctx context.Context) (uint64, error)
	// status asks the first node for its status, a call no node orders
	// against any other.
	status(ctx context.Context) error
	// refused reports whether err is a refusal the same request would get
	// again, such as a full store, rather than a fault a failover cures.
	refused(err error) bool
}

// adder is a store that adds to a counter as the write applies, without
// reading it first.
type adder interface {
	add(ctx context.Context, key []byte, delta uint64) error
}

// basisdbStore drives BasisDB through its Go client.
type basisdbStore struct {
	client *basisdb.Client
	urls   []string
	token  string
	// kv calls Status on the first node, which the Go client does not expose.
	kv kvv1connect.KvServiceClient
}

// newBasisDB returns a store for the nodes at urls. The default transport
// keeps two idle connections per host, so with more clients than that every
// request past the second would dial a new connection; each client keeps its
// own instead, as a connection pool sized to the clients would.
func newBasisDB(urls []string) store {
	transport := http.DefaultTransport.(*http.Transport)
	transport.MaxIdleConns = 0
	transport.MaxIdleConnsPerHost = 4096
	token := os.Getenv("BASISDB_TOKEN")
	client, err := basisdb.New(urls, token)
	if err != nil {
		fatalf("%v", err)
	}
	status := &http.Client{Transport: bearer{token: token}}
	return &basisdbStore{client: client, urls: urls, token: token, kv: kvv1connect.NewKvServiceClient(status, urls[0])}
}

func (s *basisdbStore) name() string { return "basisdb" }

func (s *basisdbStore) read(ctx context.Context, key, end []byte) ([]entry, error) {
	r, err := s.client.Range(ctx, &kvv1.RangeRequest{Key: key, RangeEnd: end})
	if err != nil {
		return nil, err
	}
	return entries(r.GetKvs()), nil
}

func (s *basisdbStore) apply(ctx context.Context, t txn) (bool, []entry, error) {
	request := &kvv1.TxnRequest{}
	for _, g := range t.guards {
		request.Compare = append(request.Compare, &kvv1.Compare{
			Target:      kvv1.Compare_TARGET_MOD,
			Key:         g.key,
			TargetUnion: &kvv1.Compare_ModRevision{ModRevision: uint64(g.mod)},
		})
	}
	for _, p := range t.puts {
		request.Success = append(request.Success,
			&kvv1.Op{Request: &kvv1.Op_RequestPut{RequestPut: &kvv1.PutOp{Key: p.key, Value: p.value}}})
	}
	if t.reread != nil {
		request.Failure = []*kvv1.Op{{Request: &kvv1.Op_RequestRange{
			RequestRange: &kvv1.RangeRequest{Key: t.reread, RangeEnd: t.rereadEnd}}}}
	}
	response, err := s.client.Txn(ctx, request)
	if err != nil {
		return false, nil, err
	}
	if response.GetSucceeded() || t.reread == nil {
		return response.GetSucceeded(), nil, nil
	}
	return false, entries(response.GetResponses()[0].GetResponseRange().GetKvs()), nil
}

// add sends one atomic add with no session. kvload never resends a write
// whose outcome is unknown, so it cannot add twice; it counts the write
// unknown instead.
func (s *basisdbStore) add(ctx context.Context, key []byte, delta uint64) error {
	op := &kvv1.AtomicOp{Key: key, Mutation: kvv1.AtomicOp_MUTATION_ADD,
		Param: binary.LittleEndian.AppendUint64(nil, delta)}
	_, err := s.client.Txn(ctx, &kvv1.TxnRequest{Success: []*kvv1.Op{{Request: &kvv1.Op_RequestAtomic{RequestAtomic: op}}}})
	return err
}

func (s *basisdbStore) count(ctx context.Context, key, end []byte) (uint64, error) {
	r, err := s.client.Range(ctx, &kvv1.RangeRequest{Key: key, RangeEnd: end, CountOnly: true})
	if err != nil {
		return 0, err
	}
	return r.GetCount(), nil
}

func (s *basisdbStore) keys(ctx context.Context, key, end []byte, limit int64) ([][]byte, bool, error) {
	r, err := s.client.Range(ctx, &kvv1.RangeRequest{Key: key, RangeEnd: end, Limit: uint64(limit), KeysOnly: true})
	if err != nil {
		return nil, false, err
	}
	keys := make([][]byte, len(r.GetKvs()))
	for i, kv := range r.GetKvs() {
		keys[i] = kv.GetKey()
	}
	return keys, r.GetMore(), nil
}

// leader asks each node's Status, which the Go client does not expose, for
// the leader of range 1.
func (s *basisdbStore) leader(ctx context.Context) (uint64, error) {
	status := &http.Client{Transport: bearer{token: s.token}}
	for _, url := range s.urls {
		response, err := kvv1connect.NewKvServiceClient(status, url).Status(ctx,
			connect.NewRequest(&kvv1.StatusRequest{}))
		if err != nil {
			continue
		}
		for _, r := range response.Msg.GetRanges() {
			if r.GetRangeId() == 1 && r.GetLeaderSlot() != 0 {
				return r.GetLeaderSlot(), nil
			}
		}
	}
	return 0, fmt.Errorf("no node names a leader of range 1")
}

func (s *basisdbStore) status(ctx context.Context) error {
	_, err := s.kv.Status(ctx, connect.NewRequest(&kvv1.StatusRequest{}))
	return err
}

func (s *basisdbStore) refused(err error) bool {
	switch connect.CodeOf(err) {
	case connect.CodeInvalidArgument, connect.CodeResourceExhausted, connect.CodePermissionDenied,
		connect.CodeUnauthenticated:
		return true
	default:
		return false
	}
}

func entries(kvs []*kvv1.KeyValue) []entry {
	out := make([]entry, len(kvs))
	for i, kv := range kvs {
		out[i] = entry{key: kv.GetKey(), value: kv.GetValue(), mod: int64(kv.GetModRevision())}
	}
	return out
}

// bearer sets the client token on Status calls.
type bearer struct {
	token string
}

func (b bearer) RoundTrip(r *http.Request) (*http.Response, error) {
	r = r.Clone(r.Context())
	r.Header.Set("Authorization", "Bearer "+b.token)
	return http.DefaultTransport.RoundTrip(r)
}
