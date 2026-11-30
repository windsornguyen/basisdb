//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

// An ordered in-memory index (a B+tree) and the mem mode, which inserts W3
// transactions into one index per thread with no durability.

#include "w3.h"

#include <errno.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

enum {
  // Keys per node. A full node splits in two.
  FAN = 64,
  // Past this many rows the index starts over empty. That bounds memory on a
  // long run and keeps the tree deep enough that inserts miss the cache.
  MAX_ROWS = 1 << 22,
  CHUNK_BYTES = 64 << 20,
};

// A B+tree node. A leaf's keys point at its rows; an inner node's keys point
// at the first row of a child to their right. pre holds each key's first
// eight bytes in big-endian order, so most comparisons read no row.
struct node {
  int n;
  bool leaf;
  uint64_t pre[FAN];
  uint8_t *key[FAN];
  struct node *child[FAN + 1];
};

// Nodes and rows come from 64 MiB chunks that a restart rewinds rather than
// frees, so a run pays page faults only while it fills the index once.
struct index {
  struct node *root;
  size_t rows;
  uint8_t **chunks;
  size_t nchunks, chunk, used;
};

struct split {
  struct node *right;
  uint64_t pre;
  uint8_t *key;
};

static void *index_alloc(struct index *ix, size_t bytes) {
  if (ix->used + bytes > CHUNK_BYTES) {
    ix->chunk++;
    ix->used = 0;
  }
  if (ix->chunk == ix->nchunks) {
    ix->chunks = realloc(ix->chunks, (ix->nchunks + 1) * sizeof *ix->chunks);
    if (!ix->chunks || !(ix->chunks[ix->nchunks] = malloc(CHUNK_BYTES))) {
      die("out of memory for the index");
    }
    ix->nchunks++;
  }
  void *p = ix->chunks[ix->chunk] + ix->used;
  ix->used += bytes;
  return p;
}

static struct node *node_new(struct index *ix, bool leaf) {
  struct node *n = index_alloc(ix, sizeof *n);
  n->n = 0;
  n->leaf = leaf;
  return n;
}

static void index_reset(struct index *ix) {
  ix->chunk = 0;
  ix->used = 0;
  ix->rows = 0;
  ix->root = node_new(ix, true);
}

struct index *index_new(void) {
  struct index *ix = calloc(1, sizeof *ix);
  if (!ix) {
    die("out of memory for the index");
  }
  index_reset(ix);
  return ix;
}

static uint64_t key_prefix(const uint8_t *key) {
  uint64_t pre;
  memcpy(&pre, key, sizeof pre);
  return __builtin_bswap64(pre);
}

static bool key_less(uint64_t pre_a, const uint8_t *a, uint64_t pre_b,
                     const uint8_t *b) {
  if (pre_a != pre_b) {
    return pre_a < pre_b;
  }
  return memcmp(a, b, KEY_BYTES) < 0;
}

// The first position whose key is not below the given key.
static int lower_bound(const struct node *n, uint64_t pre, const uint8_t *key) {
  int lo = 0, hi = n->n;
  while (lo < hi) {
    int mid = (lo + hi) / 2;
    if (key_less(n->pre[mid], n->key[mid], pre, key)) {
      lo = mid + 1;
    } else {
      hi = mid;
    }
  }
  return lo;
}

// The first position whose key is above the given key: the child to descend.
static int upper_bound(const struct node *n, uint64_t pre, const uint8_t *key) {
  int lo = 0, hi = n->n;
  while (lo < hi) {
    int mid = (lo + hi) / 2;
    if (key_less(pre, key, n->pre[mid], n->key[mid])) {
      hi = mid;
    } else {
      lo = mid + 1;
    }
  }
  return lo;
}

static void node_insert_at(struct node *n, int i, uint64_t pre, uint8_t *key,
                           struct node *right) {
  memmove(&n->pre[i + 1], &n->pre[i], (size_t)(n->n - i) * sizeof n->pre[0]);
  memmove(&n->key[i + 1], &n->key[i], (size_t)(n->n - i) * sizeof n->key[0]);
  if (!n->leaf) {
    memmove(&n->child[i + 2], &n->child[i + 1],
            (size_t)(n->n - i) * sizeof n->child[0]);
    n->child[i + 1] = right;
  }
  n->pre[i] = pre;
  n->key[i] = key;
  n->n++;
}

// Move the upper half of a full node to a new right node. A leaf's split key
// stays in the right leaf; an inner node's middle key moves up.
static struct split node_split(struct index *ix, struct node *n) {
  struct node *r = node_new(ix, n->leaf);
  int mid = FAN / 2;
  int from = n->leaf ? mid : mid + 1;
  r->n = FAN - from;
  memcpy(r->pre, &n->pre[from], (size_t)r->n * sizeof r->pre[0]);
  memcpy(r->key, &n->key[from], (size_t)r->n * sizeof r->key[0]);
  if (!n->leaf) {
    memcpy(r->child, &n->child[from], (size_t)(r->n + 1) * sizeof r->child[0]);
  }
  struct split s = {r, n->pre[mid], n->key[mid]};
  n->n = mid;
  return s;
}

// Insert or overwrite the row under n. Returns true, with *s filled, when n
// split and its parent must take the new right node.
static bool node_put(struct index *ix, struct node *n, uint64_t pre,
                     const uint8_t *row, struct split *s) {
  if (n->leaf) {
    int i = lower_bound(n, pre, row);
    if (i < n->n && n->pre[i] == pre && memcmp(n->key[i], row, KEY_BYTES) == 0) {
      memcpy(n->key[i] + KEY_BYTES, row + KEY_BYTES, VALUE_BYTES);
      return false;
    }
    uint8_t *copy = index_alloc(ix, ROW_BYTES);
    memcpy(copy, row, ROW_BYTES);
    node_insert_at(n, i, pre, copy, NULL);
    ix->rows++;
  } else {
    int i = upper_bound(n, pre, row);
    struct split child;
    if (!node_put(ix, n->child[i], pre, row, &child)) {
      return false;
    }
    node_insert_at(n, i, child.pre, child.key, child.right);
  }
  if (n->n < FAN) {
    return false;
  }
  *s = node_split(ix, n);
  return true;
}

static void index_put(struct index *ix, const uint8_t *row) {
  struct split s;
  if (!node_put(ix, ix->root, key_prefix(row), row, &s)) {
    return;
  }
  struct node *root = node_new(ix, false);
  root->n = 1;
  root->pre[0] = s.pre;
  root->key[0] = s.key;
  root->child[0] = ix->root;
  root->child[1] = s.right;
  ix->root = root;
}

void index_apply(struct index *ix, const uint8_t *rec) {
  if (ix->rows + ROWS_PER_TXN > MAX_ROWS) {
    index_reset(ix);
  }
  const uint8_t *rows = rec + sizeof(struct record_header);
  for (int i = 0; i < ROWS_PER_TXN; i++) {
    index_put(ix, rows + i * ROW_BYTES);
  }
}

struct mem_worker {
  pthread_t thread;
  uint32_t stream;
  uint64_t deadline;
  uint64_t txns;
};

// Generate each transaction's rows, then insert them. Generating costs a
// few percent of inserting, and a server pays a similar cost to parse them.
static void *mem_run(void *arg) {
  struct mem_worker *m = arg;
  struct index *ix = index_new();
  uint8_t *rec = malloc(RECORD_BYTES);
  if (!rec) {
    die("out of memory for a record");
  }
  while (now_ns() < m->deadline) {
    record_fill(rec, 1, m->stream, m->txns + 1);
    index_apply(ix, rec);
    m->txns++;
  }
  free(rec);
  return NULL;
}

// w3 mem THREADS SECONDS: each thread owns one index, a partition.
int mem_main(int argc, char **argv) {
  if (argc != 4) {
    die("usage: w3 mem THREADS SECONDS");
  }
  uint32_t threads = (uint32_t)parse_u64(argv[2], "THREADS");
  uint64_t seconds = parse_u64(argv[3], "SECONDS");
  struct mem_worker *workers = calloc(threads, sizeof *workers);
  if (!workers) {
    die("out of memory for %u workers", threads);
  }

  uint64_t start = now_ns();
  for (uint32_t i = 0; i < threads; i++) {
    workers[i].stream = i;
    workers[i].deadline = start + seconds * 1000000000u;
    if ((errno = pthread_create(&workers[i].thread, NULL, mem_run,
                                &workers[i]))) {
      die("start worker %u: %s", i, strerror(errno));
    }
  }
  uint64_t txns = 0;
  for (uint32_t i = 0; i < threads; i++) {
    pthread_join(workers[i].thread, NULL);
    txns += workers[i].txns;
  }
  double elapsed = (double)(now_ns() - start) / 1e9;

  printf("mem threads=%u txn_per_s=%.0f per_thread=%.0f\n", threads,
         (double)txns / elapsed, (double)txns / elapsed / threads);
  return 0;
}
