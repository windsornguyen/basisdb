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
// follower is sent again to the leader it names. RangeMismatch refreshes
// a unary call's cached descriptor before retrying.
//
// A write whose outcome is unknown, because the node stopped answering or
// leadership changed before it committed, returns an *OutcomeUnknownError
// and is never sent again by the client. A write in a session, or a
// transaction whose compares make it idempotent, is safe for the caller to
// retry in the same range.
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
type OutcomeUnknownError struct {
	Err error
}

func (e *OutcomeUnknownError) Error() string {
	return fmt.Sprintf("basisdb: write outcome unknown: %v", e.Err)
}

func (e *OutcomeUnknownError) Unwrap() error { return e.Err }

// span is the keys [start, end) one range holds. The last range has no end.
type span struct {
	id, generation uint64
	start, end     []byte
}

func (s span) sameRange(other span) bool {
	return s.id == other.id && bytes.Equal(s.start, other.start) && bytes.Equal(s.end, other.end)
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

type routeContextKey struct{}

func (b bearer) RoundTrip(r *http.Request) (*http.Response, error) {
	r = r.Clone(r.Context())
	r.Header.Set("Authorization", "Bearer "+b.token)
	if route, ok := r.Context().Value(routeContextKey{}).(span); ok && route.generation != 0 {
		r.Header.Set("Basisdb-Range", fmt.Sprintf("%d/%d", route.id, route.generation))
	}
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
func (c *Client) rangeOf(ctx context.Context, key []byte) (span, error) {
	c.mu.Lock()
	spans := c.spans
	c.mu.Unlock()
	if spans == nil {
		var err error
		if spans, err = c.loadSpans(ctx); err != nil {
			return span{}, err
		}
	}
	i := spanIndex(spans, key)
	if i < 0 {
		return span{}, fmt.Errorf("basisdb: no range holds key %q", key)
	}
	return spans[i], nil
}

func spanIndex(spans []span, key []byte) int {
	i := sort.Search(len(spans), func(i int) bool { return bytes.Compare(spans[i].start, key) > 0 })
	if i == 0 || !spans[i-1].contains(key) {
		return -1
	}
	return i - 1
}

func (c *Client) loadSpans(ctx context.Context) ([]span, error) {
	var err error
	for _, url := range c.nodes {
		var status *connect.Response[kvv1.StatusResponse]
		status, err = c.at(url).Status(ctx, connect.NewRequest(&kvv1.StatusRequest{}))
		if err != nil {
			continue
		}
		spans := statusSpans(status.Msg)
		c.mu.Lock()
		if c.spans == nil {
			c.installSpans(url, status.Msg, spans)
		}
		spans = c.spans
		c.mu.Unlock()
		return spans, nil
	}
	return nil, fmt.Errorf("basisdb: no node answered Status: %w", err)
}

func statusSpans(status *kvv1.StatusResponse) []span {
	spans := make([]span, 0, len(status.GetRanges()))
	for _, r := range status.GetRanges() {
		spans = append(spans, span{id: r.GetRangeId(), generation: r.GetGeneration(), start: r.GetStartKey(), end: r.GetEndKey()})
	}
	return spans
}

// installSpans publishes a new, immutable slice. The caller holds c.mu.
func (c *Client) installSpans(url string, status *kvv1.StatusResponse, spans []span) {
	for _, r := range status.GetRanges() {
		if r.GetMode() == "leader" {
			c.leaders[r.GetRangeId()] = url
		}
	}
	c.spans = spans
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
// Range-bound requests carry a session, revision, or explicit range ID.
func call[T any](ctx context.Context, c *Client, key []byte, write, rangeBound bool, fn func(context.Context, kvv1connect.KvServiceClient) (*connect.Response[T], error)) (*T, error) {
	var firstRoute span
	for range 2 * len(c.nodes) {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		route, err := c.rangeOf(ctx, key)
		if err != nil {
			return nil, err
		}
		if firstRoute.id == 0 {
			firstRoute = route
		} else if rangeBound && !firstRoute.sameRange(route) {
			return nil, errors.New("basisdb: the request is bound to a range whose ownership changed")
		}
		url := c.leader(route.id)
		response, err := fn(context.WithValue(ctx, routeContextKey{}, route), c.at(url))
		if err == nil {
			return response.Msg, nil
		}
		if current := rangeMismatch(err); current != nil {
			replacement := span{id: current.GetRangeId(), generation: current.GetGeneration(), start: current.GetStartKey(), end: current.GetEndKey()}
			if (rangeBound && !route.sameRange(replacement)) || !c.refreshRoute(ctx, key, route, replacement) {
				return nil, fmt.Errorf("basisdb: %w", err)
			}
			if replacement.sameRange(route) && replacement.generation < route.generation {
				c.follow(route.id, url, "")
			}
			continue
		}
		if to, refused := notLeader(err); refused {
			c.follow(route.id, url, to)
			continue
		}
		if !unreachable(err) {
			return nil, fmt.Errorf("basisdb: %w", err)
		}
		if write {
			return nil, &OutcomeUnknownError{Err: err}
		}
		c.follow(route.id, url, "")
	}
	return nil, fmt.Errorf("basisdb: no current range leader answered")
}

// refreshRoute uses a typed refusal to advance the cached descriptor. Changed
// bounds or ownership require Status to confirm the replacement directory.
func (c *Client) refreshRoute(ctx context.Context, key []byte, sent, current span) bool {
	if current.id == 0 || current.generation == 0 || !current.contains(key) {
		return false
	}
	if !sent.sameRange(current) {
		return c.refreshDirectory(ctx, key, sent, current)
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	i := spanIndex(c.spans, key)
	if i < 0 || !c.spans[i].sameRange(sent) {
		return false
	}
	if c.spans[i].generation < current.generation {
		spans := append([]span(nil), c.spans...)
		spans[i].generation = current.generation
		c.spans = spans
	}
	return true
}

func (c *Client) refreshDirectory(ctx context.Context, key []byte, sent, current span) bool {
	for _, url := range c.nodes {
		status, err := c.at(url).Status(ctx, connect.NewRequest(&kvv1.StatusRequest{}))
		if err != nil {
			continue
		}
		spans := statusSpans(status.Msg)
		if !completeDirectory(spans) {
			continue
		}
		i := spanIndex(spans, key)
		if i < 0 || !spans[i].sameRange(current) || spans[i].generation < current.generation {
			continue
		}
		c.mu.Lock()
		cached := spanIndex(c.spans, key)
		if cached >= 0 && c.spans[cached].sameRange(sent) && c.spans[cached].generation <= sent.generation {
			// Preserve newer generations learned independently for unchanged ranges.
			for i := range spans {
				old := spanIndex(c.spans, spans[i].start)
				if old >= 0 && spans[i].sameRange(c.spans[old]) {
					spans[i].generation = max(spans[i].generation, c.spans[old].generation)
				}
			}
			c.installSpans(url, status.Msg, spans)
		}
		cached = spanIndex(c.spans, key)
		confirmed := cached >= 0 && c.spans[cached].sameRange(current) && c.spans[cached].generation >= current.generation
		c.mu.Unlock()
		return confirmed
	}
	return false
}

func completeDirectory(spans []span) bool {
	start := []byte(nil)
	ids := make(map[uint64]struct{}, len(spans))
	for i, route := range spans {
		if route.id == 0 || route.generation == 0 || !bytes.Equal(route.start, start) {
			return false
		}
		if _, duplicate := ids[route.id]; duplicate {
			return false
		}
		ids[route.id] = struct{}{}
		if len(route.end) == 0 {
			return i == len(spans)-1
		}
		if bytes.Compare(route.start, route.end) >= 0 {
			return false
		}
		start = route.end
	}
	return false
}

func rangeMismatch(err error) *kvv1.RangeDescriptor {
	var refused *connect.Error
	if !errors.As(err, &refused) || refused.Code() != connect.CodeFailedPrecondition {
		return nil
	}
	for _, detail := range refused.Details() {
		value, err := detail.Value()
		if mismatch, ok := value.(*kvv1.RangeMismatch); err == nil && ok {
			return mismatch.GetCurrent()
		}
	}
	return nil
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

// storeKey is the key a namespace and key name, as the node stores them.
func storeKey(namespace, key string) []byte {
	return append(append([]byte(namespace), 0), key...)
}
