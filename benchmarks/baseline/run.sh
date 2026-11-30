#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Measure the hardware ceiling for W3 on this host: fdatasync latency, the
# in-memory index, the group-commit WAL and the loopback server, one line per
# cell. Run it by hand on a Linux host after make, one instance per disk.
# After each WAL and server cell, w3 verify fails the run unless every
# acknowledged record is in the WAL file.
#
#   $1            The w3 binary that make builds.
#   $2            A directory on the disk under test. The script writes its
#                 files there and deletes them on exit.
#   CELL_SECONDS  Seconds per cell, default 15.
#   WAL_GIB       Size of the preallocated WAL file, default 32. A cell that
#                 fills it fails.
#   IO_THREADS    The loopback server's I/O threads, default 4.
set -euo pipefail

readonly W3=${1:?pass the w3 binary as the first argument}
readonly DIR=${2:?pass a directory on the disk under test as the second argument}
readonly CELL_SECONDS=${CELL_SECONDS:-15}
readonly WAL_GIB=${WAL_GIB:-32}
readonly IO_THREADS=${IO_THREADS:-4}

# The WAL file that every WAL and server cell appends to from offset zero.
readonly WAL=$DIR/w3.wal

# A file that fallocate reserves and nothing writes, so each append to it
# converts an unwritten extent.
readonly FRESH=$DIR/w3.fresh

# What the last cell's producers or connections saw acknowledged.
readonly ACKS=$DIR/w3.acks

# The bytes one W3 record takes in the WAL, RECORD_STRIDE in w3.h.
readonly RECORD_STRIDE=12288

# Appends per fdatasync cell.
readonly SYNCS=10000

# Producers for the WAL cells and connections for the server cells.
readonly -a CONCURRENCY=(1 16 64 256)

CORES=$(nproc)
readonly CORES
DEVICE=$(findmnt -no SOURCE --target "$DIR")
readonly DEVICE

cleanup() {
  rm -f "$WAL" "$FRESH" "$ACKS"
}
trap cleanup EXIT

# Name the hardware, so each result traces to a CPU, a kernel and a disk.
lscpu | grep -E '^(Model name|CPU\(s\)|Thread|Core|Socket)'
uname -r
lsblk -sno NAME,MODEL,SIZE "$DEVICE"

# Reserve the WAL with fallocate, then write zeros through it once. Appends
# then overwrite written blocks, so fdatasync flushes data and never has to
# journal an extent conversion.
fallocate -l "${WAL_GIB}G" "$WAL"
dd if=/dev/zero of="$WAL" bs=1M count=$((WAL_GIB * 1024)) \
  conv=notrunc,fsync status=none
fallocate -l 1G "$FRESH"

# Time one fdatasync per append: 4 KiB and one record into written blocks,
# then 4 KiB into blocks that fallocate left unwritten.
"$W3" sync "$WAL" "$SYNCS" 4096
"$W3" sync "$WAL" "$SYNCS" "$RECORD_STRIDE"
"$W3" sync "$FRESH" "$SYNCS" 4096

# Insert into the in-memory index on one thread, then on every hardware
# thread with a partition each.
"$W3" mem 1 "$CELL_SECONDS"
"$W3" mem "$CORES" "$CELL_SECONDS"

# Drive the group-commit WAL from producer threads, then the loopback server
# from closed-loop connections, and check the WAL after each cell.
for n in "${CONCURRENCY[@]}"; do
  "$W3" wal "$WAL" "$n" "$CELL_SECONDS" "$ACKS"
  "$W3" verify "$WAL" "$ACKS"
done
for n in "${CONCURRENCY[@]}"; do
  "$W3" net "$WAL" "$IO_THREADS" "$n" "$CELL_SECONDS" "$ACKS"
  "$W3" verify "$WAL" "$ACKS"
done
