//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

package basisdb

import (
	"context"
	"net/http"
	"net/http/httptest"
	"slices"
	"sync"
	"testing"
	"time"

	"connectrpc.com/connect"

	adminv1 "github.com/dedalus-labs/basisdb/go/gen/basisdb/admin/v1"
	"github.com/dedalus-labs/basisdb/go/gen/basisdb/admin/v1/adminv1connect"
	kvv1 "github.com/dedalus-labs/basisdb/go/gen/basisdb/kv/v1"
	"github.com/dedalus-labs/basisdb/go/gen/basisdb/kv/v1/kvv1connect"
)

func TestClientRetriesExplicitRangeMismatch(t *testing.T) {
	cluster := startCluster(t)
	client, err := New(cluster.urls, "")
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
	defer cancel()
	key := []byte("apple")
	cached, err := client.rangeOf(ctx, key)
	if err != nil || cached.id != 1 || cached.generation != 1 {
		t.Fatalf("initial route: %+v, %v", cached, err)
	}

	for _, url := range cluster.urls {
		admin := adminv1connect.NewAdminServiceClient(http.DefaultClient, url)
		var response *connect.Response[adminv1.BumpRangeGenerationResponse]
		response, err = admin.BumpRangeGeneration(ctx, connect.NewRequest(&adminv1.BumpRangeGenerationRequest{
			RangeId: 1, ExpectedGeneration: 1,
		}))
		if err == nil {
			if response.Msg.GetGeneration() != 2 {
				t.Fatalf("committed generation: %d", response.Msg.GetGeneration())
			}
			break
		}
		if _, refused := notLeader(err); !refused {
			t.Fatal(err)
		}
	}
	if err != nil {
		t.Fatalf("no metadata leader accepted the change: %v", err)
	}

	for ctx.Err() == nil {
		refreshed := 0
		for _, url := range cluster.urls {
			status, err := client.at(url).Status(ctx, connect.NewRequest(&kvv1.StatusRequest{}))
			if err == nil && len(status.Msg.GetRanges()) != 0 && status.Msg.GetRanges()[0].GetGeneration() == 2 {
				refreshed++
			}
		}
		if refreshed == len(cluster.urls) {
			break
		}
		time.Sleep(20 * time.Millisecond)
	}
	if ctx.Err() != nil {
		t.Fatal("nodes never installed the committed descriptor")
	}

	response, err := client.Txn(ctx, &kvv1.TxnRequest{Success: []*kvv1.Op{put("apple", "new")}})
	if err != nil || !response.GetSucceeded() {
		t.Fatalf("transaction did not retry on the current route: %v", err)
	}
	route, err := client.rangeOf(ctx, key)
	if err != nil || route.generation != 2 {
		t.Fatalf("route after the retry: %+v, %v", route, err)
	}
}

type routingServer struct {
	kvv1connect.UnimplementedKvServiceHandler

	mu           sync.Mutex
	statuses     int
	routes       []string
	newDirectory []*kvv1.RangeStatus
}

func (s *routingServer) Status(context.Context, *connect.Request[kvv1.StatusRequest]) (*connect.Response[kvv1.StatusResponse], error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.statuses++
	if s.statuses == 1 {
		return connect.NewResponse(&kvv1.StatusResponse{Ranges: []*kvv1.RangeStatus{{RangeId: 1, Generation: 1, Mode: "leader"}}}), nil
	}
	return connect.NewResponse(&kvv1.StatusResponse{Ranges: s.newDirectory}), nil
}

func (s *routingServer) Txn(_ context.Context, req *connect.Request[kvv1.TxnRequest]) (*connect.Response[kvv1.TxnResponse], error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	route := req.Header().Get("Basisdb-Range")
	s.routes = append(s.routes, route)
	if route == "3/2" {
		return connect.NewResponse(&kvv1.TxnResponse{Succeeded: true}), nil
	}
	refused := connect.NewError(connect.CodeFailedPrecondition, nil)
	detail, err := connect.NewErrorDetail(&kvv1.RangeMismatch{Current: &kvv1.RangeDescriptor{
		RangeId: 3, Generation: 2, StartKey: []byte("m"),
	}})
	if err != nil {
		return nil, err
	}
	refused.AddDetail(detail)
	return nil, refused
}

func TestClientRefreshesChangedRoute(t *testing.T) {
	directory := []*kvv1.RangeStatus{
		{RangeId: 1, Generation: 2, EndKey: []byte("m"), Mode: "leader"},
		{RangeId: 3, Generation: 2, StartKey: []byte("m"), Mode: "leader"},
	}
	for _, tc := range []struct {
		name      string
		directory []*kvv1.RangeStatus
		session   uint64
		retry     bool
		nextRoute uint64
		statuses  int
	}{
		{name: "sessionless transaction", directory: directory, retry: true, nextRoute: 3, statuses: 2},
		{name: "range-local session", directory: directory, session: 1, nextRoute: 1, statuses: 1},
		{name: "partial directory", directory: directory[1:], nextRoute: 1, statuses: 2},
		{name: "stale directory", directory: []*kvv1.RangeStatus{{RangeId: 1, Generation: 1}}, nextRoute: 1, statuses: 2},
	} {
		t.Run(tc.name, func(t *testing.T) {
			handler := &routingServer{newDirectory: tc.directory}
			_, service := kvv1connect.NewKvServiceHandler(handler)
			server := httptest.NewServer(service)
			defer server.Close()
			client, err := New([]string{server.URL}, "")
			if err != nil {
				t.Fatal(err)
			}
			response, err := client.Txn(t.Context(), &kvv1.TxnRequest{
				ClientId: tc.session, Sequence: 1, Success: []*kvv1.Op{put("z", "value")},
			})
			wantRoutes := []string{"1/1"}
			if tc.retry {
				wantRoutes = append(wantRoutes, "3/2")
				if err != nil || !response.GetSucceeded() {
					t.Fatalf("transaction did not retry: %v", err)
				}
			} else if current := rangeMismatch(err); current.GetRangeId() != 3 {
				t.Fatalf("expected typed refusal, got %v", err)
			}
			cached, err := client.rangeOf(t.Context(), []byte("z"))
			if err != nil || cached.id != tc.nextRoute {
				t.Fatalf("cached route: %+v, %v", cached, err)
			}
			handler.mu.Lock()
			defer handler.mu.Unlock()
			if handler.statuses != tc.statuses || !slices.Equal(handler.routes, wantRoutes) {
				t.Fatalf("got %d statuses and routes %v, want %d statuses and routes %v", handler.statuses, handler.routes, tc.statuses, wantRoutes)
			}
		})
	}
}
