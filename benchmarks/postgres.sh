#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Create, start, crash and stop a scratch Postgres server. run-sql.sh and
# kill-sql.sh call it; it prints nothing but the connection string.
#
#   $1   init, start, crash or stop.
#   $2   The server's directory: its data, its log and its Unix socket.
#   BENCH_WORK       The work directory; Postgres is in tools/postgres.
#   BENCH_SUT_CORES  The cores the server and its backends run on.
set -euo pipefail

: "${BENCH_WORK:?set BENCH_WORK to the work directory setup.sh prepared}"
: "${BENCH_SUT_CORES:?set BENCH_SUT_CORES by sourcing env.sh}"

readonly ACTION=$1
readonly DIR=$2
readonly PG=$BENCH_WORK/tools/postgres/bin
readonly PGDATA=$DIR/pgdata
readonly PORT=5432

# Durability as the other systems run it: every commit waits for its WAL
# fsync. The memory and WAL sizes keep checkpoints out of a 30 s cell, as a
# server sized for this host would be configured; the rest is the default.
readonly -a SETTINGS=(
  "fsync = on"
  "synchronous_commit = on"
  "full_page_writes = on"
  "wal_sync_method = fdatasync"
  "max_connections = 400"
  "shared_buffers = 8GB"
  "max_wal_size = 32GB"
  "listen_addresses = ''"
  "unix_socket_directories = '$DIR'"
  "port = $PORT"
)

# Create the cluster and write its settings.
init() {
  "$PG/initdb" -D "$PGDATA" -U bench --auth=trust -E UTF8 --no-instructions > /dev/null
  printf '%s\n' "${SETTINGS[@]}" >> "$PGDATA/postgresql.conf"
}

# Start the server on the system's cores and wait until it accepts
# connections, then print how to reach it.
start() {
  taskset -c "$BENCH_SUT_CORES" "$PG/pg_ctl" -D "$PGDATA" -l "$DIR/server.log" -w -s start
  printf 'host=%s port=%d user=bench dbname=postgres\n' "$DIR" "$PORT"
}

# SIGKILL the postmaster and every backend, as a crash would end them. The
# postmaster is stopped first so it cannot start a backend in between.
crash() {
  local postmaster
  postmaster=$(head -n 1 "$PGDATA/postmaster.pid")
  kill -STOP "$postmaster"
  pkill -9 -P "$postmaster" || true
  kill -9 "$postmaster"
}

stop() {
  "$PG/pg_ctl" -D "$PGDATA" -m immediate -s stop || true
}

case $ACTION in
  init | start | crash | stop) "$ACTION" ;;
  *)
    printf 'error: unknown action %s; use init, start, crash or stop\n' "$ACTION" >&2
    exit 1
    ;;
esac
