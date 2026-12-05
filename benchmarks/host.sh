#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Record the host and the versions the benchmarks measure: instance type,
# CPU, kernel, disk, every system's version, and the disk's fsync latency,
# which bounds every durable commit. Run it on the benchmark host after
# build.sh.
#
#   $1   The file to write.
#   $2   The BasisDB commit bdb was built from; the host's copy of the tree
#        may have no .git to ask.
#   BENCH_WORK  The work directory setup.sh prepared.
set -euo pipefail

: "${BENCH_WORK:?set BENCH_WORK to the work directory setup.sh prepared}"

readonly OUT=$1
readonly BASISDB_COMMIT=$2
readonly BIN=$BENCH_WORK/bin
# Seconds fio spends timing 4 KiB writes that each end in fdatasync.
readonly FSYNC_SECONDS=10
# The instance metadata service, which names the instance type and region.
readonly IMDS=http://169.254.169.254/latest

mkdir -p "$BENCH_WORK/data"
FIO_DIR=$(mktemp -d "$BENCH_WORK/data/fio.XXXXXX")
readonly FIO_DIR

cleanup() {
  rm -rf "$FIO_DIR"
}
trap cleanup EXIT

# Print one instance metadata field, $1.
metadata() {
  local token
  token=$(curl -fsS -X PUT "$IMDS/api/token" -H 'X-aws-ec2-metadata-token-ttl-seconds: 60')
  curl -fsS -H "X-aws-ec2-metadata-token: $token" "$IMDS/meta-data/$1"
}

device=$(df --output=source "$FIO_DIR" | tail -n 1)

{
  printf '== date\n%s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  printf '== instance\n%s in %s, %s\n' "$(metadata instance-type)" "$(metadata placement/region)" \
    "$(metadata ami-id)"
  printf '== kernel\n%s\n' "$(uname -srvm)"
  printf '== os\n%s\n' "$(sed -n 's/^PRETTY_NAME="\(.*\)"$/\1/p' /etc/os-release)"
  printf '== lscpu\n'
  lscpu
  printf '== memory\n'
  free -g
  printf '== disk\n'
  lsblk -dno NAME,MODEL,SIZE "$device"
  df -hT "$FIO_DIR"
  printf '== versions\n'
  printf 'basisdb %s (%s)\n' "$("$BIN/bdb" --version)" "$BASISDB_COMMIT"
  printf 'turso %s\n' "$(git -C "$BENCH_WORK/turso" rev-parse HEAD)"
  printf 'sqlite %s, bundled by rusqlite 0.37.0\n' "$("$BIN/sqlbench" versions | cut -d' ' -f2)"
  printf 'postgres %s\n' "$("$BENCH_WORK/tools/postgres/bin/postgres" --version)"
  printf 'etcd %s\n' "$("$BIN/etcd" --version | head -n 1)"
  printf 'go %s\n' "$("$BENCH_WORK/tools/go/bin/go" version)"
  printf '== fio: 4 KiB sequential writes, each followed by fdatasync, queue depth 1\n'
  fio --name=fsync --directory="$FIO_DIR" --rw=write --bs=4k --size=64m --fdatasync=1 \
    --runtime="$FSYNC_SECONDS" --time_based --ioengine=sync --output-format=normal
} > "$OUT"
