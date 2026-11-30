//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

// A group-commit WAL, the sync mode that times one fdatasync per append, and
// the wal mode that drives the WAL from producer threads.

#include "w3.h"

#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

// Producers copy records into the queue. The writer swaps the queue with the
// batch, writes the batch with one pwrite, calls fdatasync once, publishes
// the last sequence number it covered, and wakes every waiter.
struct wal {
  int fd;
  uint64_t size, offset;
  pthread_mutex_t mu;
  pthread_cond_t queued, synced;
  uint8_t *queue, *batch;
  size_t queue_len, cap;
  uint64_t appended;
  _Atomic uint64_t durable;
  bool closing;
  void (*on_sync)(void *);
  void *arg;
  struct wal_stats stats;
  pthread_t writer;
};

void pwrite_all(int fd, const void *buf, size_t len, uint64_t offset) {
  for (size_t done = 0; done < len;) {
    ssize_t n = pwrite(fd, (const uint8_t *)buf + done, len - done,
                       (off_t)(offset + done));
    if (n < 0) {
      die("write at offset %llu: %s", (unsigned long long)(offset + done),
          strerror(errno));
    }
    done += (size_t)n;
  }
}

static void wal_flush(struct wal *w, size_t len) {
  if (w->offset + len > w->size) {
    die("the WAL file is full after %llu bytes; preallocate a larger one",
        (unsigned long long)w->offset);
  }
  pwrite_all(w->fd, w->batch, len, w->offset);
  if (fdatasync(w->fd) != 0) {
    die("fdatasync the WAL: %s", strerror(errno));
  }
  w->offset += len;
}

static void *wal_writer(void *arg) {
  struct wal *w = arg;
  pthread_mutex_lock(&w->mu);
  for (;;) {
    while (w->queue_len == 0 && !w->closing) {
      pthread_cond_wait(&w->queued, &w->mu);
    }
    if (w->queue_len == 0) {
      break;
    }
    uint8_t *full = w->queue;
    w->queue = w->batch;
    w->batch = full;
    size_t len = w->queue_len;
    w->queue_len = 0;
    uint64_t last = w->appended;
    pthread_mutex_unlock(&w->mu);

    wal_flush(w, len);
    w->stats.syncs++;
    w->stats.records += len / RECORD_STRIDE;
    atomic_store(&w->durable, last);
    if (w->on_sync) {
      w->on_sync(w->arg);
    }

    pthread_mutex_lock(&w->mu);
    pthread_cond_broadcast(&w->synced);
  }
  pthread_mutex_unlock(&w->mu);
  return NULL;
}

// The file must exist at its full size. max_queued bounds the records that
// wait for one fdatasync: in a closed loop, one per producer.
struct wal *wal_open(const char *path, size_t max_queued,
                     void (*on_sync)(void *), void *arg) {
  struct wal *w = calloc(1, sizeof *w);
  if (!w) {
    die("out of memory for the WAL");
  }
  w->fd = open(path, O_RDWR);
  struct stat st;
  if (w->fd < 0 || fstat(w->fd, &st) != 0) {
    die("open %s: %s", path, strerror(errno));
  }
  w->size = (uint64_t)st.st_size;
  // Records land at stride offsets in both buffers, so their padding stays
  // the zeros calloc wrote.
  w->cap = max_queued * RECORD_STRIDE;
  w->queue = calloc(1, w->cap);
  w->batch = calloc(1, w->cap);
  if (!w->queue || !w->batch) {
    die("out of memory for %zu queued records", max_queued);
  }
  pthread_mutex_init(&w->mu, NULL);
  pthread_cond_init(&w->queued, NULL);
  pthread_cond_init(&w->synced, NULL);
  w->on_sync = on_sync;
  w->arg = arg;
  if ((errno = pthread_create(&w->writer, NULL, wal_writer, w))) {
    die("start the WAL writer: %s", strerror(errno));
  }
  return w;
}

uint64_t wal_append(struct wal *w, const uint8_t *rec) {
  pthread_mutex_lock(&w->mu);
  if (w->queue_len + RECORD_STRIDE > w->cap) {
    die("more than %zu records wait for one fdatasync",
        w->cap / RECORD_STRIDE);
  }
  memcpy(w->queue + w->queue_len, rec, RECORD_BYTES);
  w->queue_len += RECORD_STRIDE;
  uint64_t seq = ++w->appended;
  pthread_cond_signal(&w->queued);
  pthread_mutex_unlock(&w->mu);
  return seq;
}

void wal_wait(struct wal *w, uint64_t seq) {
  pthread_mutex_lock(&w->mu);
  while (atomic_load(&w->durable) < seq) {
    pthread_cond_wait(&w->synced, &w->mu);
  }
  pthread_mutex_unlock(&w->mu);
}

uint64_t wal_durable(struct wal *w) { return atomic_load(&w->durable); }

// Sync what is queued, stop the writer, and return its counters.
struct wal_stats wal_close(struct wal *w) {
  pthread_mutex_lock(&w->mu);
  w->closing = true;
  pthread_cond_signal(&w->queued);
  pthread_mutex_unlock(&w->mu);
  pthread_join(w->writer, NULL);
  struct wal_stats stats = w->stats;
  close(w->fd);
  free(w->queue);
  free(w->batch);
  free(w);
  return stats;
}

// w3 sync FILE COUNT BYTES: append BYTES at a time to a preallocated FILE
// and time each append with its fdatasync.
int sync_main(int argc, char **argv) {
  if (argc != 5) {
    die("usage: w3 sync FILE COUNT BYTES");
  }
  uint64_t count = parse_u64(argv[3], "COUNT");
  size_t bytes = (size_t)parse_u64(argv[4], "BYTES");
  int fd = open(argv[2], O_RDWR);
  struct stat st;
  if (fd < 0 || fstat(fd, &st) != 0) {
    die("open %s: %s", argv[2], strerror(errno));
  }
  if (count * bytes > (uint64_t)st.st_size) {
    die("%s holds %lld bytes, the appends need %llu", argv[2],
        (long long)st.st_size, (unsigned long long)(count * bytes));
  }
  uint8_t *buf = malloc(bytes);
  if (!buf) {
    die("out of memory for a %zu-byte append", bytes);
  }
  memset(buf, 0xa5, bytes);

  struct samples lat = {0};
  for (uint64_t i = 0; i < count; i++) {
    uint64_t start = now_ns();
    pwrite_all(fd, buf, bytes, i * bytes);
    if (fdatasync(fd) != 0) {
      die("fdatasync %s: %s", argv[2], strerror(errno));
    }
    samples_add(&lat, now_ns() - start);
  }
  struct latency l = samples_latency(&lat);
  printf("sync bytes=%zu count=%llu p50_us=%.1f p99_us=%.1f\n", bytes,
         (unsigned long long)count, l.p50_us, l.p99_us);
  close(fd);
  return 0;
}

struct producer {
  pthread_t thread;
  struct wal *wal;
  uint32_t stream;
  uint64_t run, deadline, acked;
  struct samples lat;
};

// Latency runs from the append to the wakeup after the covering fdatasync.
static void *produce(void *arg) {
  struct producer *p = arg;
  uint8_t *rec = malloc(RECORD_BYTES);
  if (!rec) {
    die("out of memory for a record");
  }
  while (now_ns() < p->deadline) {
    record_fill(rec, p->run, p->stream, p->acked + 1);
    uint64_t start = now_ns();
    wal_wait(p->wal, wal_append(p->wal, rec));
    samples_add(&p->lat, now_ns() - start);
    p->acked++;
  }
  free(rec);
  return NULL;
}

// w3 wal FILE PRODUCERS SECONDS ACKS: each producer appends one record,
// waits until it is durable, and repeats. ACKS receives what each producer
// saw acknowledged, for w3 verify.
int wal_main(int argc, char **argv) {
  if (argc != 6) {
    die("usage: w3 wal FILE PRODUCERS SECONDS ACKS");
  }
  uint32_t n = (uint32_t)parse_u64(argv[3], "PRODUCERS");
  uint64_t seconds = parse_u64(argv[4], "SECONDS");
  struct producer *producers = calloc(n, sizeof *producers);
  uint64_t *acked = calloc(n, sizeof *acked);
  if (!producers || !acked) {
    die("out of memory for %u producers", n);
  }
  struct wal *wal = wal_open(argv[2], n, NULL, NULL);

  uint64_t run = now_ns();
  uint64_t start = now_ns();
  for (uint32_t i = 0; i < n; i++) {
    producers[i] = (struct producer){
        .wal = wal,
        .stream = i,
        .run = run,
        .deadline = start + seconds * 1000000000u,
    };
    if ((errno = pthread_create(&producers[i].thread, NULL, produce,
                                &producers[i]))) {
      die("start producer %u: %s", i, strerror(errno));
    }
  }
  struct samples lat = {0};
  uint64_t txns = 0;
  for (uint32_t i = 0; i < n; i++) {
    pthread_join(producers[i].thread, NULL);
    samples_merge(&lat, &producers[i].lat);
    acked[i] = producers[i].acked;
    txns += acked[i];
  }
  double elapsed = (double)(now_ns() - start) / 1e9;
  struct wal_stats stats = wal_close(wal);

  struct latency l = samples_latency(&lat);
  printf("wal producers=%u txn_per_s=%.0f syncs_per_s=%.0f batch=%.1f "
         "p50_us=%.0f p99_us=%.0f\n",
         n, (double)txns / elapsed, (double)stats.syncs / elapsed,
         (double)stats.records / (double)stats.syncs, l.p50_us, l.p99_us);
  acks_write(argv[5], run, acked, n);
  return 0;
}
