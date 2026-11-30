//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

// The hardware ceiling for BasisDB's W3 workload, one layer per mode: an
// in-memory index, a group-commit WAL, and a loopback server in front of
// both. Every mode shares the record format and the helpers declared here.

#ifndef W3_H
#define W3_H

#include <stddef.h>
#include <stdint.h>

// One W3 transaction is 100 rows of a 24-byte key and a 96-byte value.
enum {
  ROWS_PER_TXN = 100,
  KEY_BYTES = 24,
  VALUE_BYTES = 96,
  ROW_BYTES = KEY_BYTES + VALUE_BYTES,
};

// A WAL record, and the body of a request, is this header and then the rows.
// The run nonce ends a run's records in a WAL file that earlier runs used.
struct record_header {
  uint32_t magic;
  uint32_t stream;
  uint64_t counter;
  uint64_t run;
};

#define RECORD_MAGIC 0x57334c47u
#define RECORD_BYTES (sizeof(struct record_header) + ROWS_PER_TXN * ROW_BYTES)

// The WAL stores each record in whole 4 KiB pages, zero-padded. A write that
// ends inside an uncached page makes the kernel read that page from disk
// first, which puts a disk read in front of the next fdatasync.
#define PAGE_BYTES 4096
#define RECORD_STRIDE \
  ((RECORD_BYTES + PAGE_BYTES - 1) / PAGE_BYTES * PAGE_BYTES)

_Noreturn void die(const char *fmt, ...);
uint64_t now_ns(void);
uint64_t parse_u64(const char *text, const char *what);
void record_fill(uint8_t *rec, uint64_t run, uint32_t stream, uint64_t counter);

struct samples {
  uint64_t *ns;
  size_t len, cap;
};
struct latency {
  double p50_us, p99_us;
};
void samples_add(struct samples *s, uint64_t ns);
void samples_merge(struct samples *dst, const struct samples *src);
struct latency samples_latency(struct samples *s);

void acks_write(const char *path, uint64_t run, const uint64_t *acked,
                uint32_t streams);

struct index;
struct index *index_new(void);
void index_apply(struct index *ix, const uint8_t *rec);

struct wal_stats {
  uint64_t syncs, records;
};
struct wal;
struct wal *wal_open(const char *path, size_t max_queued,
                     void (*on_sync)(void *), void *arg);
uint64_t wal_append(struct wal *w, const uint8_t *rec);
void wal_wait(struct wal *w, uint64_t seq);
uint64_t wal_durable(struct wal *w);
struct wal_stats wal_close(struct wal *w);
void pwrite_all(int fd, const void *buf, size_t len, uint64_t offset);

int sync_main(int argc, char **argv);
int mem_main(int argc, char **argv);
int wal_main(int argc, char **argv);
int net_main(int argc, char **argv);
int verify_main(int argc, char **argv);

#endif
