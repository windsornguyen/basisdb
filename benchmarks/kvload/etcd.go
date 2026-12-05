//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

package main

import (
	"context"
	"errors"
	"fmt"
	"time"

	"go.etcd.io/etcd/api/v3/v3rpc/rpctypes"
	clientv3 "go.etcd.io/etcd/client/v3"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
)

// etcdStore drives etcd through its v3 Go client, whose requests every
// endpoint forwards to the leader. Its reads are linearizable by default.
type etcdStore struct {
	client    *clientv3.Client
	endpoints []string
}

func newEtcd(endpoints []string) store {
	client, err := clientv3.New(clientv3.Config{Endpoints: endpoints, DialTimeout: 5 * time.Second})
	if err != nil {
		fatalf("connect to etcd: %v", err)
	}
	return &etcdStore{client: client, endpoints: endpoints}
}

func (s *etcdStore) name() string { return "etcd" }

func span(end []byte) []clientv3.OpOption {
	if end == nil {
		return nil
	}
	return []clientv3.OpOption{clientv3.WithRange(string(end))}
}

func (s *etcdStore) read(ctx context.Context, key, end []byte) ([]entry, error) {
	r, err := s.client.Get(ctx, string(key), span(end)...)
	if err != nil {
		return nil, err
	}
	return etcdEntries(r), nil
}

func (s *etcdStore) apply(ctx context.Context, t txn) (bool, []entry, error) {
	compares := make([]clientv3.Cmp, len(t.guards))
	for i, g := range t.guards {
		compares[i] = clientv3.Compare(clientv3.ModRevision(string(g.key)), "=", g.mod)
	}
	puts := make([]clientv3.Op, len(t.puts))
	for i, p := range t.puts {
		puts[i] = clientv3.OpPut(string(p.key), string(p.value))
	}
	request := s.client.Txn(ctx).If(compares...).Then(puts...)
	if t.reread != nil {
		request = request.Else(clientv3.OpGet(string(t.reread), span(t.rereadEnd)...))
	}
	response, err := request.Commit()
	if err != nil {
		return false, nil, err
	}
	if response.Succeeded || t.reread == nil {
		return response.Succeeded, nil, nil
	}
	return false, etcdEntries((*clientv3.GetResponse)(response.Responses[0].GetResponseRange())), nil
}

func (s *etcdStore) count(ctx context.Context, key, end []byte) (uint64, error) {
	r, err := s.client.Get(ctx, string(key), clientv3.WithRange(string(end)), clientv3.WithCountOnly())
	if err != nil {
		return 0, err
	}
	return uint64(r.Count), nil
}

func (s *etcdStore) keys(ctx context.Context, key, end []byte, limit int64) ([][]byte, bool, error) {
	r, err := s.client.Get(ctx, string(key), clientv3.WithRange(string(end)), clientv3.WithKeysOnly(),
		clientv3.WithLimit(limit))
	if err != nil {
		return nil, false, err
	}
	keys := make([][]byte, len(r.Kvs))
	for i, kv := range r.Kvs {
		keys[i] = kv.Key
	}
	return keys, r.More, nil
}

// leader asks every endpoint for its member id and the leader's, and
// returns the number of the endpoint whose member leads.
func (s *etcdStore) leader(ctx context.Context) (uint64, error) {
	members := map[uint64]uint64{}
	var lead uint64
	for i, endpoint := range s.endpoints {
		st, err := s.client.Status(ctx, endpoint)
		if err != nil {
			continue
		}
		members[st.Header.MemberId] = uint64(i + 1)
		lead = st.Leader
	}
	if node, ok := members[lead]; ok {
		return node, nil
	}
	return 0, fmt.Errorf("no endpoint names its leader")
}

func (s *etcdStore) status(ctx context.Context) error {
	_, err := s.client.Status(ctx, s.endpoints[0])
	return err
}

func (s *etcdStore) refused(err error) bool {
	if errors.Is(err, rpctypes.ErrTooManyOps) || errors.Is(err, rpctypes.ErrRequestTooLarge) ||
		errors.Is(err, rpctypes.ErrNoSpace) {
		return true
	}
	switch status.Code(err) {
	case codes.InvalidArgument, codes.ResourceExhausted, codes.PermissionDenied, codes.Unauthenticated:
		return true
	default:
		return false
	}
}

func etcdEntries(r *clientv3.GetResponse) []entry {
	out := make([]entry, len(r.Kvs))
	for i, kv := range r.Kvs {
		out[i] = entry{key: kv.Key, value: kv.Value, mod: kv.ModRevision}
	}
	return out
}
