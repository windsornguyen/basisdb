//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

package basisdb

import (
	"context"
	"errors"

	"connectrpc.com/connect"

	kvv1 "github.com/dedalus-labs/basisdb/go/gen/basisdb/kv/v1"
	"github.com/dedalus-labs/basisdb/go/gen/basisdb/kv/v1/kvv1connect"
)

// ErrNoKey refuses a transaction that names no key, which no range holds.
var ErrNoKey = errors.New("basisdb: the transaction names no key")

// RegisterSession allocates a session in the range holding key. Each range
// keeps its own sessions, so the session serves writes to that range alone.
func (c *Client) RegisterSession(ctx context.Context, key []byte) (uint64, error) {
	request := &kvv1.RegisterSessionRequest{Key: key}
	response, err := call(ctx, c, key, true, false, func(ctx context.Context, kv kvv1connect.KvServiceClient) (*connect.Response[kvv1.RegisterSessionResponse], error) {
		return kv.RegisterSession(ctx, connect.NewRequest(request))
	})
	if err != nil {
		return 0, err
	}
	return response.GetClientId(), nil
}

// Put writes one key of a namespace.
func (c *Client) Put(ctx context.Context, request *kvv1.PutRequest) (*kvv1.PutResponse, error) {
	return call(ctx, c, storeKey(request.GetNamespace(), request.GetKey()), true, request.GetClientId() != 0, func(ctx context.Context, kv kvv1connect.KvServiceClient) (*connect.Response[kvv1.PutResponse], error) {
		return kv.Put(ctx, connect.NewRequest(request))
	})
}

// Get reads one key of a namespace, linearizably.
func (c *Client) Get(ctx context.Context, request *kvv1.GetRequest) (*kvv1.GetResponse, error) {
	return call(ctx, c, storeKey(request.GetNamespace(), request.GetKey()), false, false, func(ctx context.Context, kv kvv1connect.KvServiceClient) (*connect.Response[kvv1.GetResponse], error) {
		return kv.Get(ctx, connect.NewRequest(request))
	})
}

// Delete removes one key of a namespace.
func (c *Client) Delete(ctx context.Context, request *kvv1.DeleteRequest) (*kvv1.DeleteResponse, error) {
	return call(ctx, c, storeKey(request.GetNamespace(), request.GetKey()), true, request.GetClientId() != 0, func(ctx context.Context, kv kvv1connect.KvServiceClient) (*connect.Response[kvv1.DeleteResponse], error) {
		return kv.Delete(ctx, connect.NewRequest(request))
	})
}

// Range reads the keys of request, which must lie in one range.
func (c *Client) Range(ctx context.Context, request *kvv1.RangeRequest) (*kvv1.RangeResponse, error) {
	return call(ctx, c, request.GetKey(), false, request.GetRevision() != 0, func(ctx context.Context, kv kvv1connect.KvServiceClient) (*connect.Response[kvv1.RangeResponse], error) {
		return kv.Range(ctx, connect.NewRequest(request))
	})
}

// Txn applies a transaction, whose keys must lie in one range.
func (c *Client) Txn(ctx context.Context, request *kvv1.TxnRequest) (*kvv1.TxnResponse, error) {
	key := txnKey(request)
	if key == nil {
		return nil, ErrNoKey
	}
	return call(ctx, c, key, true, request.GetClientId() != 0, func(ctx context.Context, kv kvv1connect.KvServiceClient) (*connect.Response[kvv1.TxnResponse], error) {
		return kv.Txn(ctx, connect.NewRequest(request))
	})
}

// Watch streams the changes to the keys of request, which must lie in one
// range, from its start revision on. The stream ends on a compaction past
// the watch, a disconnect or the node stopping. Resume from the last
// revision received.
func (c *Client) Watch(ctx context.Context, request *kvv1.WatchRequest) (*connect.ServerStreamForClient[kvv1.WatchResponse], error) {
	route, err := c.rangeOf(ctx, request.GetKey())
	if err != nil {
		return nil, err
	}
	return c.at(c.leader(route.id)).Watch(ctx, connect.NewRequest(request))
}

// Compact discards the history of range id below revision. Each range
// numbers its own revisions.
func (c *Client) Compact(ctx context.Context, id, revision uint64) (*kvv1.CompactResponse, error) {
	request := &kvv1.CompactRequest{RangeId: id, Revision: revision}
	key, err := c.startOf(ctx, id)
	if err != nil {
		return nil, err
	}
	return call(ctx, c, key, true, true, func(ctx context.Context, kv kvv1connect.KvServiceClient) (*connect.Response[kvv1.CompactResponse], error) {
		return kv.Compact(ctx, connect.NewRequest(request))
	})
}

func (c *Client) startOf(ctx context.Context, id uint64) ([]byte, error) {
	if _, err := c.rangeOf(ctx, nil); err != nil {
		return nil, err
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	for _, s := range c.spans {
		if s.id == id {
			return s.start, nil
		}
	}
	return nil, errors.New("basisdb: the cluster has no such range")
}

// txnKey is the first key a transaction compares, reads or writes.
func txnKey(request *kvv1.TxnRequest) []byte {
	for _, compare := range request.GetCompare() {
		return compare.GetKey()
	}
	for _, op := range append(append([]*kvv1.Op(nil), request.GetSuccess()...), request.GetFailure()...) {
		switch {
		case op.GetRequestPut() != nil:
			return op.GetRequestPut().GetKey()
		case op.GetRequestAtomic() != nil:
			return op.GetRequestAtomic().GetKey()
		case op.GetRequestDeleteRange() != nil:
			return op.GetRequestDeleteRange().GetKey()
		case op.GetRequestRange() != nil:
			return op.GetRequestRange().GetKey()
		}
	}
	return nil
}
