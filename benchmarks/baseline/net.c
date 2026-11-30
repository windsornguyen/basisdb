//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

// The net mode: a loopback server that applies each request to an in-memory
// index and the group-commit WAL, and acknowledges it after the fdatasync
// that covers it, driven by a closed-loop client in a forked process.

#include "w3.h"

#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

// A request is a 4-byte little-endian length, then one record. An ack is the
// record's 8-byte counter.
enum {
  FRAME_BYTES = 4 + RECORD_BYTES,
  MAX_EVENTS = 64,
  CLIENT_THREADS = 4,
};

struct conn {
  int fd;
  size_t have;
  uint8_t frame[FRAME_BYTES];
};

struct pending {
  struct conn *conn;
  uint64_t seq, counter;
};

// An I/O thread owns its connections, its partition of the index, and the
// requests it appended that wait for an fdatasync, in sequence order.
struct io_thread {
  pthread_t thread;
  int epoll, wake;
  struct index *index;
  struct pending *pending;
  size_t head, len, cap;
  struct server *server;
};

struct server {
  struct wal *wal;
  struct io_thread *io;
  uint32_t nio, conns;
  _Atomic uint32_t closed;
};

static void write_all(int fd, const void *buf, size_t len) {
  for (size_t done = 0; done < len;) {
    ssize_t n = write(fd, (const uint8_t *)buf + done, len - done);
    if (n < 0) {
      die("write to a socket: %s", strerror(errno));
    }
    done += (size_t)n;
  }
}

static void read_all(int fd, void *buf, size_t len) {
  for (size_t done = 0; done < len;) {
    ssize_t n = read(fd, (uint8_t *)buf + done, len - done);
    if (n <= 0) {
      die("read from a socket: %s", n == 0 ? "closed early" : strerror(errno));
    }
    done += (size_t)n;
  }
}

static void set_nodelay(int fd) {
  int on = 1;
  if (setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &on, sizeof on) != 0) {
    die("set TCP_NODELAY: %s", strerror(errno));
  }
}

static void epoll_add(int epoll, int fd, void *ptr) {
  struct epoll_event ev = {.events = EPOLLIN, .data.ptr = ptr};
  if (epoll_ctl(epoll, EPOLL_CTL_ADD, fd, &ev) != 0) {
    die("add a descriptor to epoll: %s", strerror(errno));
  }
}

// Runs on the WAL writer after each fdatasync.
static void wake_all(void *arg) {
  struct server *s = arg;
  uint64_t one = 1;
  for (uint32_t i = 0; i < s->nio; i++) {
    write_all(s->io[i].wake, &one, sizeof one);
  }
}

// Acknowledge, oldest first, every pending request the WAL holds durably.
static void ack_durable(struct io_thread *io) {
  uint64_t durable = wal_durable(io->server->wal);
  while (io->len > 0 && io->pending[io->head].seq <= durable) {
    struct pending *p = &io->pending[io->head];
    write_all(p->conn->fd, &p->counter, sizeof p->counter);
    io->head = (io->head + 1) % io->cap;
    io->len--;
  }
}

static void conn_close(struct io_thread *io, struct conn *c) {
  epoll_ctl(io->epoll, EPOLL_CTL_DEL, c->fd, NULL);
  close(c->fd);
  free(c);
  struct server *s = io->server;
  if (atomic_fetch_add(&s->closed, 1) + 1 == s->conns) {
    wake_all(s);
  }
}

static void conn_read(struct io_thread *io, struct conn *c) {
  ssize_t n = read(c->fd, c->frame + c->have, FRAME_BYTES - c->have);
  if (n == 0) {
    conn_close(io, c);
    return;
  }
  if (n < 0) {
    if (errno == EAGAIN) {
      return;
    }
    die("read a request: %s", strerror(errno));
  }
  c->have += (size_t)n;
  if (c->have < FRAME_BYTES) {
    return;
  }
  c->have = 0;

  uint32_t len;
  memcpy(&len, c->frame, sizeof len);
  if (len != RECORD_BYTES) {
    die("a request of %u bytes arrived, W3 sends %zu", len, RECORD_BYTES);
  }
  const uint8_t *rec = c->frame + sizeof len;
  struct record_header h;
  memcpy(&h, rec, sizeof h);
  index_apply(io->index, rec);
  uint64_t seq = wal_append(io->server->wal, rec);
  if (io->len == io->cap) {
    die("more than %zu requests wait on one I/O thread", io->cap);
  }
  io->pending[(io->head + io->len) % io->cap] = (struct pending){c, seq, h.counter};
  io->len++;
}

static void *io_run(void *arg) {
  struct io_thread *io = arg;
  struct epoll_event events[MAX_EVENTS];
  while (atomic_load(&io->server->closed) < io->server->conns) {
    int n = epoll_wait(io->epoll, events, MAX_EVENTS, -1);
    if (n < 0 && errno != EINTR) {
      die("epoll_wait: %s", strerror(errno));
    }
    for (int i = 0; i < n; i++) {
      if (events[i].data.ptr == NULL) {
        uint64_t count;
        read_all(io->wake, &count, sizeof count);
        ack_durable(io);
      } else {
        conn_read(io, events[i].data.ptr);
      }
    }
  }
  return NULL;
}

// Accept every connection, spread them over the I/O threads, and return once
// the client has closed them all.
static void serve(int listener, const char *wal_path, uint32_t nio,
                  uint32_t conns) {
  struct server s = {.nio = nio, .conns = conns};
  s.io = calloc(nio, sizeof *s.io);
  if (!s.io) {
    die("out of memory for %u I/O threads", nio);
  }
  s.wal = wal_open(wal_path, conns, wake_all, &s);
  for (uint32_t i = 0; i < nio; i++) {
    struct io_thread *io = &s.io[i];
    io->server = &s;
    io->epoll = epoll_create1(0);
    io->wake = eventfd(0, 0);
    if (io->epoll < 0 || io->wake < 0) {
      die("create an I/O thread's descriptors: %s", strerror(errno));
    }
    epoll_add(io->epoll, io->wake, NULL);
    io->index = index_new();
    io->cap = conns;
    io->pending = calloc(conns, sizeof *io->pending);
    if (!io->pending || (errno = pthread_create(&io->thread, NULL, io_run, io))) {
      die("start I/O thread %u: %s", i, strerror(errno));
    }
  }

  uint64_t start = 0;
  for (uint32_t i = 0; i < conns; i++) {
    int fd = accept(listener, NULL, NULL);
    if (fd < 0 || fcntl(fd, F_SETFL, O_NONBLOCK) != 0) {
      die("accept connection %u: %s", i, strerror(errno));
    }
    set_nodelay(fd);
    struct conn *c = calloc(1, sizeof *c);
    if (!c) {
      die("out of memory for connection %u", i);
    }
    c->fd = fd;
    if (i == 0) {
      start = now_ns();
    }
    epoll_add(s.io[i % nio].epoll, fd, c);
  }
  for (uint32_t i = 0; i < nio; i++) {
    pthread_join(s.io[i].thread, NULL);
  }
  double elapsed = (double)(now_ns() - start) / 1e9;
  struct wal_stats stats = wal_close(s.wal);
  printf("server io_threads=%u syncs_per_s=%.0f batch=%.1f\n", nio,
         (double)stats.syncs / elapsed,
         (double)stats.records / (double)stats.syncs);
}

struct client_conn {
  int fd;
  uint32_t stream;
  uint64_t acked, sent_at;
};

// A client thread drives every CLIENT_THREADS-th connection.
struct client_thread {
  pthread_t thread;
  struct client_conn *conns;
  uint32_t first, total;
  uint64_t run, deadline;
  uint8_t frame[FRAME_BYTES];
  struct samples lat;
};

// Latency runs from the write of a request to the read of its ack.
static void client_send(struct client_thread *t, struct client_conn *c) {
  uint32_t len = RECORD_BYTES;
  memcpy(t->frame, &len, sizeof len);
  record_fill(t->frame + sizeof len, t->run, c->stream, c->acked + 1);
  c->sent_at = now_ns();
  write_all(c->fd, t->frame, FRAME_BYTES);
}

static void *client_run(void *arg) {
  struct client_thread *t = arg;
  int epoll = epoll_create1(0);
  if (epoll < 0) {
    die("epoll_create1: %s", strerror(errno));
  }
  uint32_t live = 0;
  for (uint32_t i = t->first; i < t->total; i += CLIENT_THREADS) {
    epoll_add(epoll, t->conns[i].fd, &t->conns[i]);
    client_send(t, &t->conns[i]);
    live++;
  }
  struct epoll_event events[MAX_EVENTS];
  while (live > 0) {
    int n = epoll_wait(epoll, events, MAX_EVENTS, -1);
    if (n < 0 && errno != EINTR) {
      die("epoll_wait: %s", strerror(errno));
    }
    for (int i = 0; i < n; i++) {
      struct client_conn *c = events[i].data.ptr;
      uint64_t ack;
      read_all(c->fd, &ack, sizeof ack);
      if (ack != c->acked + 1) {
        die("connection %u got ack %llu for request %llu", c->stream,
            (unsigned long long)ack, (unsigned long long)(c->acked + 1));
      }
      samples_add(&t->lat, now_ns() - c->sent_at);
      c->acked++;
      if (now_ns() < t->deadline) {
        client_send(t, c);
      } else {
        live--;
      }
    }
  }
  close(epoll);
  return NULL;
}

// Open every connection, run the closed loop until the deadline, wait for
// the last acks, then report and record what each connection saw acked.
static void drive(uint16_t port, uint32_t conns, uint64_t seconds,
                  const char *acks_path) {
  struct client_conn *all = calloc(conns, sizeof *all);
  uint64_t *acked = calloc(conns, sizeof *acked);
  struct client_thread *threads = calloc(CLIENT_THREADS, sizeof *threads);
  if (!all || !acked || !threads) {
    die("out of memory for %u connections", conns);
  }
  struct sockaddr_in addr = {
      .sin_family = AF_INET,
      .sin_port = htons(port),
      .sin_addr.s_addr = htonl(INADDR_LOOPBACK),
  };
  for (uint32_t i = 0; i < conns; i++) {
    all[i].fd = socket(AF_INET, SOCK_STREAM, 0);
    if (all[i].fd < 0 ||
        connect(all[i].fd, (struct sockaddr *)&addr, sizeof addr) != 0) {
      die("connect %u: %s", i, strerror(errno));
    }
    set_nodelay(all[i].fd);
    all[i].stream = i;
  }

  uint64_t run = now_ns();
  uint64_t start = now_ns();
  uint32_t nthreads = conns < CLIENT_THREADS ? conns : CLIENT_THREADS;
  for (uint32_t i = 0; i < nthreads; i++) {
    threads[i].conns = all;
    threads[i].first = i;
    threads[i].total = conns;
    threads[i].run = run;
    threads[i].deadline = start + seconds * 1000000000u;
    if ((errno = pthread_create(&threads[i].thread, NULL, client_run,
                                &threads[i]))) {
      die("start client thread %u: %s", i, strerror(errno));
    }
  }
  struct samples lat = {0};
  for (uint32_t i = 0; i < nthreads; i++) {
    pthread_join(threads[i].thread, NULL);
    samples_merge(&lat, &threads[i].lat);
  }
  double elapsed = (double)(now_ns() - start) / 1e9;

  uint64_t txns = 0;
  for (uint32_t i = 0; i < conns; i++) {
    acked[i] = all[i].acked;
    txns += acked[i];
    close(all[i].fd);
  }
  struct latency l = samples_latency(&lat);
  printf("client conns=%u txn_per_s=%.0f p50_us=%.0f p99_us=%.0f\n", conns,
         (double)txns / elapsed, l.p50_us, l.p99_us);
  acks_write(acks_path, run, acked, conns);
}

// w3 net WAL IO_THREADS CONNS SECONDS ACKS: the server listens before the
// fork, so the client's connects never race its startup.
int net_main(int argc, char **argv) {
  if (argc != 7) {
    die("usage: w3 net WAL IO_THREADS CONNS SECONDS ACKS");
  }
  uint32_t nio = (uint32_t)parse_u64(argv[3], "IO_THREADS");
  uint32_t conns = (uint32_t)parse_u64(argv[4], "CONNS");
  uint64_t seconds = parse_u64(argv[5], "SECONDS");

  int listener = socket(AF_INET, SOCK_STREAM, 0);
  struct sockaddr_in addr = {
      .sin_family = AF_INET,
      .sin_addr.s_addr = htonl(INADDR_LOOPBACK),
  };
  socklen_t addr_len = sizeof addr;
  if (listener < 0 ||
      bind(listener, (struct sockaddr *)&addr, sizeof addr) != 0 ||
      listen(listener, 1024) != 0 ||
      getsockname(listener, (struct sockaddr *)&addr, &addr_len) != 0) {
    die("listen on loopback: %s", strerror(errno));
  }

  fflush(stdout);
  pid_t client = fork();
  if (client < 0) {
    die("fork the client: %s", strerror(errno));
  }
  if (client == 0) {
    close(listener);
    drive(ntohs(addr.sin_port), conns, seconds, argv[6]);
    exit(0);
  }
  serve(listener, argv[2], nio, conns);
  int status;
  if (waitpid(client, &status, 0) < 0 || !WIFEXITED(status) ||
      WEXITSTATUS(status) != 0) {
    die("the client failed");
  }
  return 0;
}
