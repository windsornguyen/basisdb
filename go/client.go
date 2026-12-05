//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

// Package basisdb is a client for BasisDB's KV API.
//
// A cluster cuts its keyspace into ranges, and each range has its own
// leader. The client sends every call to the leader of the range holding
// its keys. It learns the ranges from Status and each leader from the
// NotLeader detail a follower refuses with, so a call that lands on a
// follower is sent again to the leader it names.
//
// A write whose outcome is unknown, because the node stopped answering or
// leadership changed after the proposal entered the log, returns an
// *OutcomeUnknownError and is never sent again by the client. When
// OutcomeUnknownError.Pending is non-nil, the proposal reached a leader's Raft
// log at that (RangeId, Term, Index), and Client.ProposalStatus resolves
// whether it committed or was superseded. A server-returned unavailable error
// without ProposalPending happens only for real unavailability where the write
// never reached a log. A write in a session, or a transaction whose compares
// make it idempotent, is also safe for the caller to retry.
package basisdb

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"net/http"
	"sort"
	"sync"

	"connectrpc.com/connect"

	kvv1 "github.com/dedalus-labs/basisdb/go/gen/basisdb/kv/v1"
	"github.com/dedalus-labs/basisdb/go/gen/basisdb/kv/v1/kvv1connect"
)

// ErrNoNodes refuses a client configured without a node.
var ErrNoNodes = errors.New("basisdb: no node URLs configured")

// OutcomeUnknownError is a write that may or may not have committed.
// When Pending is non-nil, the leader appended the proposal at that log
// position before failing to finish applying it, so Client.ProposalStatus
// resolves whether it committed or was superseded.
type OutcomeUnknownError struct {
	Pending *kvv1.ProposalPending
	Err     error
}

func (e *OutcomeUnknownError) Error() string {
	return fmt.Sprintf("basisdb: write outcome unknown: %v", e.Err)
}

func (e *OutcomeUnknownError) Unwrap() error { return e.Err }

// span is the keys [start, end) one range holds. The last range has no end.
type span struct {
	id         uint64
	start, end []byte
}

func (s span) contains(key []byte) bool {
	return bytes.Compare(key, s.start) >= 0 && (len(s.end) == 0 || bytes.Compare(key, s.end) < 0)
}

// Client sends KV calls to the leader of each call's range. It is safe for
// concurrent use.
type Client struct {
	nodes []string
	http  *http.Client

	mu sync.Mutex
	// spans are the cluster's ranges in key order, read from Status on first use.
	spans []span
	// leaders maps a range id to the client URL its calls go to first.
	leaders map[uint64]string
	// next is the index in nodes tried when a range's leader stops answering.
	next int
	// kv caches one generated client per URL.
	kv map[string]kvv1connect.KvServiceClient
}

// New returns a client for the nodes at the given client URLs, such as
// http://10.0.0.1:19090, presenting token as its bearer credential.
func New(nodes []string, token string) (*Client, error) {
	return NewWithHTTPClient(nodes, token, &http.Client{})
}

// NewWithHTTPClient uses a copy of httpClient, including its TLS identity and
// trust roots, while adding bearer authentication to every RPC and watch.
func NewWithHTTPClient(nodes []string, token string, httpClient *http.Client) (*Client, error) {
	if len(nodes) == 0 {
		return nil, ErrNoNodes
	}
	if httpClient == nil {
		return nil, errors.New("HTTP client is required")
	}
	configured := *httpClient
	next := configured.Transport
	if next == nil {
		next = http.DefaultTransport
	}
	configured.Transport = bearer{token: token, next: next}
	return &Client{
		nodes:   append([]string(nil), nodes...),
		http:    &configured,
		leaders: map[uint64]string{},
		kv:      map[string]kvv1connect.KvServiceClient{},
	}, nil
}

// bearer sets the token on every request. A Connect interceptor would miss
// Watch, which is a stream.
type bearer struct {
	token string
	next  http.RoundTripper
}

func (b bearer) RoundTrip(r *http.Request) (*http.Response, error) {
	r = r.Clone(r.Context())
	r.Header.Set("Authorization", "Bearer "+b.token)
	return b.next.RoundTrip(r)
}

func (c *Client) at(url string) kvv1connect.KvServiceClient {
	c.mu.Lock()
	defer c.mu.Unlock()
	kv, ok := c.kv[url]
	if !ok {
		kv = kvv1connect.NewKvServiceClient(c.http, url)
		c.kv[url] = kv
	}
	return kv
}

// rangeOf returns the id of the range holding key, reading the ranges from
// any node that answers Status the first time.
func (c *Client) rangeOf(ctx context.Context, key []byte) (uint64, error) {
	c.mu.Lock()
	spans := c.spans
	c.mu.Unlock()
	if spans == nil {
		var err error
		if spans, err = c.loadSpans(ctx); err != nil {
			return 0, err
		}
	}
	i := sort.Search(len(spans), func(i int) bool { return bytes.Compare(spans[i].start, key) > 0 })
	if i == 0 || !spans[i-1].contains(key) {
		return 0, fmt.Errorf("basisdb: no range holds key %q", key)
	}
	return spans[i-1].id, nil
}

func (c *Client) loadSpans(ctx context.Context) ([]span, error) {
	var err error
	for _, url := range c.nodes {
		var status *connect.Response[kvv1.StatusResponse]
		status, err = c.at(url).Status(ctx, connect.NewRequest(&kvv1.StatusRequest{}))
		if err != nil {
			continue
		}
		spans := make([]span, 0, len(status.Msg.GetRanges()))
		c.mu.Lock()
		for _, r := range status.Msg.GetRanges() {
			spans = append(spans, span{id: r.GetRangeId(), start: r.GetStartKey(), end: r.GetEndKey()})
			// The node that answered leads these ranges, so their calls start there.
			if r.GetMode() == "leader" {
				c.leaders[r.GetRangeId()] = url
			}
		}
		c.spans = spans
		c.mu.Unlock()
		return spans, nil
	}
	return nil, fmt.Errorf("basisdb: no node answered Status: %w", err)
}

// leader returns the URL calls for range id go to first.
func (c *Client) leader(id uint64) string {
	c.mu.Lock()
	defer c.mu.Unlock()
	url, ok := c.leaders[id]
	if !ok {
		url = c.nodes[c.next%len(c.nodes)]
		c.leaders[id] = url
	}
	return url
}

// follow moves range id's calls from failed to url. An empty url means the
// node named nothing useful, so the next configured node is tried instead.
func (c *Client) follow(id uint64, failed, url string) {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.leaders[id] != failed {
		return // Another call already moved on.
	}
	if url == "" {
		c.next++
		url = c.nodes[c.next%len(c.nodes)]
	}
	c.leaders[id] = url
}

// call runs fn against the leader of the range holding key. A NotLeader
// refusal applied nothing, so the call follows it. A read that finds a node
// unreachable tries the next one, and a write returns OutcomeUnknownError.
func call[T any](ctx context.Context, c *Client, key []byte, write bool, fn func(kvv1connect.KvServiceClient) (*connect.Response[T], error)) (*T, error) {
	id, err := c.rangeOf(ctx, key)
	if err != nil {
		return nil, err
	}
	for range 2 * len(c.nodes) {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		url := c.leader(id)
		response, err := fn(c.at(url))
		if err == nil {
			return response.Msg, nil
		}
		if to, refused := notLeader(err); refused {
			c.follow(id, url, to)
			continue
		}
		if !unreachable(err) {
			return nil, fmt.Errorf("basisdb: %w", err)
		}
		if write {
			pending := ProposalPending(err)
			if pending != nil {
				c.follow(id, url, "")
			}
			return nil, &OutcomeUnknownError{Pending: pending, Err: err}
		}
		c.follow(id, url, "")
	}
	return nil, fmt.Errorf("basisdb: no leader of range %d answered", id)
}

// unreachable reports whether err left the node's state unknown: it did not
// answer, or it could not commit or confirm in time.
func unreachable(err error) bool {
	switch connect.CodeOf(err) {
	case connect.CodeUnavailable, connect.CodeDeadlineExceeded, connect.CodeUnknown:
		return true
	default:
		return false
	}
}

// notLeader reports whether err is a NotLeader refusal, and the leader it
// names, which is empty while an election runs.
func notLeader(err error) (string, bool) {
	var connectErr *connect.Error
	if !errors.As(err, &connectErr) || connectErr.Code() != connect.CodeFailedPrecondition {
		return "", false
	}
	for _, detail := range connectErr.Details() {
		value, err := detail.Value()
		if err != nil {
			continue
		}
		if refusal, ok := value.(*kvv1.NotLeader); ok {
			return refusal.GetClientUrl(), true
		}
	}
	return "", false
}

// ProposalPending returns the typed ProposalPending detail carried by an
// unavailable write error, or nil when the error carries none.
func ProposalPending(err error) *kvv1.ProposalPending {
	var connectErr *connect.Error
	if !errors.As(err, &connectErr) || connectErr.Code() != connect.CodeUnavailable {
		return nil
	}
	for _, detail := range connectErr.Details() {
		value, err := detail.Value()
		if err != nil {
			continue
		}
		if pending, ok := value.(*kvv1.ProposalPending); ok {
			return pending
		}
	}
	return nil
}

// Compacted returns the typed Compacted detail carried by a ProposalStatus
// out_of_range error, or nil when the error carries none.
func Compacted(err error) *kvv1.Compacted {
	var connectErr *connect.Error
	if !errors.As(err, &connectErr) || connectErr.Code() != connect.CodeOutOfRange {
		return nil
	}
	for _, detail := range connectErr.Details() {
		value, err := detail.Value()
		if err != nil {
			continue
		}
		if compacted, ok := value.(*kvv1.Compacted); ok {
			return compacted
		}
	}
	return nil
}

// storeKey is the key a namespace and key name, as the node stores them.
func storeKey(namespace, key string) []byte {
	return append(append([]byte(namespace), 0), key...)
}
