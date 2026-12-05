#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Measure blind merge writes against read-modify-write on a disk-backed LSM
# tree, with the data in memory and at ten times a 2 GiB memory cap. Run it by
# hand on the benchmark host after building the blind-deltas binary. README.md
# has the method. Every run appends one JSON line to $4, and the script prints the
# summary tables at the end.
#
#   $1   The blind-deltas binary.
#   $2   A scratch directory on the device under test. The script creates
#        pristine/ and run/ in it and removes both when it exits.
#   $3   The block device that holds $2, as /proc/diskstats names it, such
#        as nvme1n1. A wrong name fails the first run.
#   $4   The results file. Runs append to it, so a second invocation adds
#        runs to the same cells.
#   BLIND_SIZES    The sizes to run, "fits 10x" by default.
#   BLIND_RUNS     Runs per cell, 3 by default.
#   BLIND_WARMUP   Seconds of load before the measured window, 30 by default.
#   BLIND_MEASURE  Seconds in the measured window, 120 by default.
#   BLIND_LOCK     The lock every benchmark on the host takes around a
#                  measured run, /data/bench.lock by default.
set -euo pipefail

if (( $# != 4 )); then
  printf 'usage: run.sh <binary> <scratch-dir> <device> <results.jsonl>\n' >&2
  exit 1
fi
BINARY=$(realpath "$1")
readonly BINARY
readonly WORK=$2 DEVICE=$3 RESULTS=$4
read -r -a SIZES <<< "${BLIND_SIZES:-fits 10x}"
readonly SIZES
readonly RUNS=${BLIND_RUNS:-3}
readonly WARMUP=${BLIND_WARMUP:-30}
readonly MEASURE=${BLIND_MEASURE:-120}
readonly LOCK=${BLIND_LOCK:-/data/bench.lock}

# The loaded databases, one per dataset and size, and the per-run copy.
readonly PRISTINE=$WORK/pristine
readonly RUN_DIR=$WORK/run

# The key counts that make each dataset about 2 GB, or about 20 GB, live.
# A counter takes about 25 bytes on disk and a posting list about 530.
declare -rA KEY_COUNT=(
  [counters-fits]=96000000
  [counters-10x]=960000000
  [postings-fits]=4000000
  [postings-10x]=40000000
)

# SST files per load, about 64 MB each.
declare -rA FILES=(
  [counters-fits]=32
  [counters-10x]=320
  [postings-fits]=32
  [postings-10x]=320
)

# The cgroup memory cap each size runs under, page cache included. The
# in-memory size also reads the whole database once before its warmup.
declare -rA MEMORY_MAX=([fits]=infinity [10x]=2G)
declare -rA PREWARM=([fits]=true [10x]=false)

# Each workload is a dataset and a key distribution.
readonly -a WORKLOADS=(counters:uniform counters:zipf postings:zipf)
readonly -a DATASETS=(counters postings)
readonly -a DURABILITIES=(sync batch no-wal)
readonly -a MODES=(rmw blind)

cleanup() {
  rm -rf "$PRISTINE" "$RUN_DIR"
}
trap cleanup EXIT

# The lock is held through the cache drop and the run, so another
# benchmark's I/O never lands inside the measured window.
exec 9>> "$LOCK"

drop_caches() {
  sync
  echo 3 | sudo tee /proc/sys/vm/drop_caches > /dev/null
}

# Load dataset $1 at size $2 into the pristine directory.
load() {
  local dataset=$1 size=$2
  flock 9
  "$BINARY" load --dir "$PRISTINE/$dataset-$size" --dataset "$dataset" \
    --key-count "${KEY_COUNT[$dataset-$size]}" --files "${FILES[$dataset-$size]}"
  flock -u 9
}

# Run one cell once: workload $1 at size $2 with durability $3, mode $4,
# run index $5. The binary runs in its own cgroup scope under the size's
# memory cap, as the calling user.
measure() {
  local workload=$1 size=$2 durability=$3 mode=$4 run=$5
  local dataset=${workload%%:*} keys=${workload#*:}
  rm -rf "$RUN_DIR"
  flock 9
  drop_caches
  sudo systemd-run --scope --quiet --uid="$(id -u)" --gid="$(id -g)" \
    -p MemoryMax="${MEMORY_MAX[$size]}" \
    "$BINARY" run --pristine "$PRISTINE/$dataset-$size" --dir "$RUN_DIR" \
    --device "$DEVICE" --prewarm "${PREWARM[$size]}" \
    --warmup-seconds "$WARMUP" --measure-seconds "$MEASURE" \
    --size "$size" --dataset "$dataset" --keys "$keys" \
    --key-count "${KEY_COUNT[$dataset-$size]}" \
    --durability "$durability" --mode "$mode" --run "$run" | tee -a "$RESULTS"
  flock -u 9
  rm -rf "$RUN_DIR"
}

# Each size loads its datasets, then runs every cell once per round, rmw and
# blind back to back, so drift on the host falls on both modes alike.
for size in "${SIZES[@]}"; do
  for dataset in "${DATASETS[@]}"; do
    load "$dataset" "$size"
  done
  for run in $(seq 1 "$RUNS"); do
    for workload in "${WORKLOADS[@]}"; do
      for durability in "${DURABILITIES[@]}"; do
        for mode in "${MODES[@]}"; do
          printf '%s %s %s %s run %s\n' "$workload" "$size" "$durability" "$mode" "$run" >&2
          measure "$workload" "$size" "$durability" "$mode" "$run"
        done
      done
    done
  done
  rm -rf "$PRISTINE"
done

"$BINARY" summarize "$RESULTS"
