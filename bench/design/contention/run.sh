#!/usr/bin/env bash
# Runs every cell at each thread count, pinned to as many CPUs, into one CSV.
set -euo pipefail
cd "$(dirname "$0")"
out=${1:-results/sweep.csv}
millis=${MILLIS:-1500}
cargo build --release
bin=target/release/design-contention
mkdir -p "$(dirname "$out")"
"$bin" --header > "$out"
for threads in 1 8 32 128; do
  taskset -c "0-$((threads - 1))" "$bin" "$threads" "$millis" >> "$out"
done
