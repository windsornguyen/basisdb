#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Record the host and the versions a run measured: CPU, kernel, disk,
# filesystem, memory, every system's version, and the disk's fsync latency,
# which bounds every durable commit here. run-all.sh calls it first.
#
#   $1   The file to write.
#   BENCH_TURSO           Turso's work directory from build.sh.
#   BENCH_BASISDB         BasisDB's work directory from build.sh.
#   BENCH_BASISDB_COMMIT  The BasisDB commit bdb was built from. The host's
#                         copy of the tree may have no .git to ask.
set -euo pipefail

: "${BENCH_TURSO:?set BENCH_TURSO to the Turso work directory from build.sh}"
: "${BENCH_BASISDB:?set BENCH_BASISDB to the BasisDB work directory from build.sh}"
: "${BENCH_BASISDB_COMMIT:?set BENCH_BASISDB_COMMIT to the commit bdb was built from}"

readonly OUT=$1
# Seconds fio spends timing 4 KiB writes that each end in fdatasync.
readonly FSYNC_SECONDS=10

mkdir -p "$BENCH_TURSO/data"
FIO_DIR=$(mktemp -d "$BENCH_TURSO/data/fio.XXXXXX")
readonly FIO_DIR

cleanup() {
  rm -rf "$FIO_DIR"
}
trap cleanup EXIT

if ! command -v fio > /dev/null; then
  printf 'error: fio is not installed\n' >&2
  exit 127
fi

# Name the device and filesystem that hold the databases.
device=$(df --output=source "$FIO_DIR" | tail -n 1)
parent=$(lsblk -no PKNAME "$device" | head -n 1)

{
  printf '== date\n%s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  printf '== uptime\n%s\n' "$(uptime)"
  printf '== kernel\n%s\n' "$(uname -srvm)"
  printf '== lscpu\n'
  lscpu
  printf '== memory\n'
  free -g
  printf '== disk\n'
  lsblk -dno NAME,MODEL,SIZE "/dev/$parent"
  df -hT "$FIO_DIR"
  printf '== versions\n'
  printf 'basisdb %s (%s)\n' "$("$BENCH_BASISDB/bin/bdb" --version)" "$BENCH_BASISDB_COMMIT"
  printf 'turso %s\n' "$(git -C "$BENCH_TURSO/turso" rev-parse HEAD)"
  printf 'bundled %s (rusqlite 0.37.0, used by both Turso harnesses)\n' "$("$BENCH_TURSO/bin/sqlbench" versions)"
  printf 'system libsqlite3 %s\n' "$(readlink -f /usr/lib/x86_64-linux-gnu/libsqlite3.so.0)"
  printf '== fio: 4 KiB sequential writes, each followed by fdatasync, queue depth 1\n'
  fio --name=fsync --directory="$FIO_DIR" --rw=write --bs=4k --size=64m --fdatasync=1 \
    --runtime="$FSYNC_SECONDS" --time_based --ioengine=sync --output-format=normal
} > "$OUT"
