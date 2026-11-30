//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

// Records, latency samples, and the check that every acknowledged record is
// in the WAL file.

#include "w3.h"

#include <errno.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

void die(const char *fmt, ...) {
  va_list ap;
  va_start(ap, fmt);
  fputs("error: ", stderr);
  vfprintf(stderr, fmt, ap);
  fputc('\n', stderr);
  va_end(ap);
  exit(1);
}

uint64_t now_ns(void) {
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return (uint64_t)ts.tv_sec * 1000000000u + (uint64_t)ts.tv_nsec;
}

uint64_t parse_u64(const char *text, const char *what) {
  char *end;
  errno = 0;
  unsigned long long value = strtoull(text, &end, 10);
  if (errno != 0 || *text == '\0' || *end != '\0') {
    die("%s must be a decimal number, got %s", what, text);
  }
  return value;
}

static uint64_t splitmix64(uint64_t *state) {
  uint64_t z = (*state += 0x9e3779b97f4a7c15u);
  z = (z ^ (z >> 30)) * 0xbf58476d1ce4e5b9u;
  z = (z ^ (z >> 27)) * 0x94d049bb133111ebu;
  return z ^ (z >> 31);
}

// The rows are a pure function of (run, stream, counter), so the verifier
// rebuilds each record it reads. Keys are random, so inserts land all over
// the index the way independent clients' keys do.
void record_fill(uint8_t *rec, uint64_t run, uint32_t stream,
                 uint64_t counter) {
  struct record_header h = {RECORD_MAGIC, stream, counter, run};
  memcpy(rec, &h, sizeof h);
  uint64_t state = run ^ ((uint64_t)stream << 40) ^ counter * 0x2545f4914f6cdd1du;
  uint8_t *rows = rec + sizeof h;
  for (size_t i = 0; i < ROWS_PER_TXN * ROW_BYTES; i += sizeof state) {
    uint64_t word = splitmix64(&state);
    memcpy(rows + i, &word, sizeof word);
  }
}

void samples_add(struct samples *s, uint64_t ns) {
  if (s->len == s->cap) {
    s->cap = s->cap ? s->cap * 2 : 4096;
    s->ns = realloc(s->ns, s->cap * sizeof *s->ns);
    if (!s->ns) {
      die("out of memory for latency samples");
    }
  }
  s->ns[s->len++] = ns;
}

void samples_merge(struct samples *dst, const struct samples *src) {
  for (size_t i = 0; i < src->len; i++) {
    samples_add(dst, src->ns[i]);
  }
}

static int compare_u64(const void *a, const void *b) {
  uint64_t x = *(const uint64_t *)a;
  uint64_t y = *(const uint64_t *)b;
  return (x > y) - (x < y);
}

struct latency samples_latency(struct samples *s) {
  if (s->len == 0) {
    die("no transaction completed, so there is no latency to report");
  }
  qsort(s->ns, s->len, sizeof *s->ns, compare_u64);
  struct latency l = {
      s->ns[(size_t)(0.50 * (double)(s->len - 1))] / 1e3,
      s->ns[(size_t)(0.99 * (double)(s->len - 1))] / 1e3,
  };
  return l;
}

// The acks file holds the run nonce, the stream count, then one line per
// stream with the number of records the stream saw acknowledged.
void acks_write(const char *path, uint64_t run, const uint64_t *acked,
                uint32_t streams) {
  FILE *f = fopen(path, "w");
  if (!f) {
    die("open %s: %s", path, strerror(errno));
  }
  fprintf(f, "%llu %u\n", (unsigned long long)run, streams);
  for (uint32_t s = 0; s < streams; s++) {
    fprintf(f, "%llu\n", (unsigned long long)acked[s]);
  }
  if (fclose(f) != 0) {
    die("write %s: %s", path, strerror(errno));
  }
}

static uint64_t *acks_read(const char *path, uint64_t *run, uint32_t *streams) {
  FILE *f = fopen(path, "r");
  if (!f) {
    die("open %s: %s", path, strerror(errno));
  }
  unsigned long long r;
  if (fscanf(f, "%llu %u", &r, streams) != 2) {
    die("%s does not start with a run nonce and a stream count", path);
  }
  *run = r;
  uint64_t *acked = calloc(*streams, sizeof *acked);
  for (uint32_t s = 0; s < *streams; s++) {
    unsigned long long n;
    if (fscanf(f, "%llu", &n) != 1) {
      die("%s ends before stream %u", path, s);
    }
    acked[s] = n;
  }
  fclose(f);
  return acked;
}

// w3 verify WAL ACKS: read the WAL from the start until the first record of
// another run, rebuild every record and compare it byte for byte, require
// each stream's counters to run 1, 2, 3 without a gap, and fail unless each
// stream holds at least as many records as it saw acknowledged.
int verify_main(int argc, char **argv) {
  if (argc != 4) {
    die("usage: w3 verify WAL ACKS");
  }
  uint64_t run;
  uint32_t streams;
  uint64_t *acked = acks_read(argv[3], &run, &streams);
  uint64_t *held = calloc(streams, sizeof *held);
  uint8_t *got = malloc(RECORD_STRIDE);
  uint8_t *want = malloc(RECORD_BYTES);
  FILE *wal = fopen(argv[2], "r");
  if (!wal || !held || !got || !want) {
    die("open %s: %s", argv[2], strerror(errno));
  }
  setvbuf(wal, NULL, _IOFBF, 1 << 22);

  uint64_t records = 0;
  while (fread(got, RECORD_STRIDE, 1, wal) == 1) {
    struct record_header h;
    memcpy(&h, got, sizeof h);
    if (h.magic != RECORD_MAGIC || h.run != run) {
      break;
    }
    if (h.stream >= streams) {
      die("record %llu names stream %u of %u", (unsigned long long)records,
          h.stream, streams);
    }
    if (h.counter != held[h.stream] + 1) {
      die("record %llu: stream %u has counter %llu after %llu",
          (unsigned long long)records, h.stream,
          (unsigned long long)h.counter, (unsigned long long)held[h.stream]);
    }
    record_fill(want, run, h.stream, h.counter);
    if (memcmp(got, want, RECORD_BYTES) != 0) {
      die("record %llu: stream %u counter %llu differs from what was sent",
          (unsigned long long)records, h.stream, (unsigned long long)h.counter);
    }
    held[h.stream] = h.counter;
    records++;
  }

  uint64_t total = 0;
  for (uint32_t s = 0; s < streams; s++) {
    if (held[s] < acked[s]) {
      die("stream %u saw %llu records acknowledged, the WAL holds %llu", s,
          (unsigned long long)acked[s], (unsigned long long)held[s]);
    }
    total += acked[s];
  }
  printf("verify records=%llu acked=%llu ok\n", (unsigned long long)records,
         (unsigned long long)total);
  return 0;
}
