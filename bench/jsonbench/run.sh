#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Benchmark bdb-columnar against ClickHouse on JSONBench's Bluesky events.
#
#   run.sh start            start a scratch ClickHouse server
#   run.sh load <files>     load the first <files> files into all three tables
#   run.sh query <files>    time each query cold, then in three interleaved
#                           hot rounds
#   run.sh check <files>    diff the three systems' results
#   run.sh load-parallel <files>
#                           time ClickHouse inserting every file at once, the
#                           like-for-like with BasisDB's parallel load
#   run.sh stop             stop the scratch server
#
# ClickHouse runs twice: JSONBench's DDL, with typed path hints and an ORDER
# BY, and a table with no hints. BasisDB declares nothing. JSONBench is CC
# BY-NC-SA 4.0, so its DDL and queries are not in this repository; they are
# fetched at a pinned commit and checked against their sha256.
#
# Run from the repository root after `cargo build --release -p
# basisdb-columnar`. Data files are file_0001.json.gz onward from
# https://clickhouse-public-datasets.s3.amazonaws.com/bluesky/.
set -euo pipefail

readonly JSONBENCH_COMMIT=e63711f32fe8f15f47125c0aca755c40e3dd9c52
readonly DDL_SHA256=fe77b96dc6d63845ef5e80a619e21ca7c86101197e004f7829d92410cf6e5467
readonly QUERIES_SHA256=86c590b7900fd7e7cceffcea7c1e44c24d996021e9ec1708f2435a863aef5c36
readonly QUERIES=5
readonly ROUNDS=3
# Both systems run on the same dedicated cores of a shared host, so the
# comparison holds even when other work loads the rest of the machine.
readonly CORES=${BASISDB_BENCH_CORES:-64-95}

readonly CACHE=${BASISDB_BENCH_CACHE:-$HOME/.cache/basisdb/bench}
readonly DATA=${BASISDB_BENCH_DATA:-$HOME/data/bluesky}
readonly WORK=${BASISDB_BENCH_WORK:-$HOME/scratch/basisdb-columnar-bench}
readonly BDB=${BDB:-target/release/bdb-columnar}
readonly CLICKHOUSE=$CACHE/clickhouse/clickhouse
readonly JSONBENCH=$CACHE/jsonbench-$JSONBENCH_COMMIT
# Ports away from ClickHouse's defaults, which other servers on a shared host
# may hold.
readonly TCP_PORT=29000

fail() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}

# ClickHouse sizes max_threads from the host's 64 physical cores, not the
# pinned set, so it is capped to the pinned core count. bdb-columnar's rayon
# pool already sizes itself from the affinity mask.
client() {
  taskset -c "$CORES" "$CLICKHOUSE" client --port "$TCP_PORT" --max_threads "$(cores)" "$@"
}

cores() {
  taskset -c "$CORES" nproc
}

now_ns() {
  date +%s%N
}

seconds_since() {
  awk -v start="$1" -v end="$(now_ns)" 'BEGIN { printf "%.3f", (end - start) / 1e9 }'
}

fetch_jsonbench() {
  mkdir -p "$JSONBENCH"
  local base=https://raw.githubusercontent.com/ClickHouse/JSONBench/$JSONBENCH_COMMIT/clickhouse
  [[ -f $JSONBENCH/ddl.sql ]] || curl -sSfL -o "$JSONBENCH/ddl.sql" "$base/ddl.sql"
  [[ -f $JSONBENCH/queries.sql ]] || curl -sSfL -o "$JSONBENCH/queries.sql" "$base/queries.sql"
  sha256sum --quiet -c - <<EOF || fail "JSONBench files in $JSONBENCH do not match their pinned sha256"
$DDL_SHA256  $JSONBENCH/ddl.sql
$QUERIES_SHA256  $JSONBENCH/queries.sql
EOF
}

# The no-hints table rejects the published text: a JSON path is Dynamic,
# which ClickHouse refuses as a GROUP BY or ORDER BY key and as the argument
# of IN, fromUnixTimestamp64Micro and min. The variant casts time_us to Int64,
# as PostgreSQL's ::BIGINT does, casts the collection to String for Q3's IN,
# and allows Dynamic keys; nothing else changes.
readonly NOHINTS_SETTINGS=(--allow_suspicious_types_in_group_by 1 --allow_suspicious_types_in_order_by 1)

# Line $2 of file $3, as table variant $1 runs it.
line_for() {
  local variant=$1 index=$2 file=$3
  case $variant in
    nohints)
      sed -n "${index}{s/data\.time_us/data.time_us::Int64/g;s/data\.commit\.collection in \[/data.commit.collection::String in [/;p}" "$file"
      ;;
    hinted) sed -n "${index}p" "$file" ;;
  esac
}

query_text() {
  line_for "$1" "$2" "$JSONBENCH/queries.sql"
}

# The ClickHouse client for table variant $1 at size $2.
table_client() {
  local variant=$1 count=$2
  local settings=()
  [[ $variant == nohints ]] && settings=("${NOHINTS_SETTINGS[@]}")
  client --database "$(database "$count" "$variant")" "${settings[@]}" "${@:3}"
}

# The published queries with every output column as a tie-break, ascending
# with NULLs first, as BasisDB orders ties. Q4 returns microseconds, and Q5
# returns whole milliseconds of the microsecond span, as the BasisDB plans do.
write_check_queries() {
  sed \
    -e '1s/ORDER BY count DESC;$/ORDER BY count DESC, event ASC NULLS FIRST;/' \
    -e '2s/ORDER BY count DESC;$/ORDER BY count DESC, event ASC NULLS FIRST, users ASC;/' \
    -e '3s/ORDER BY hour_of_day, event;$/ORDER BY hour_of_day, event ASC NULLS FIRST, count;/' \
    -e '4s/min(fromUnixTimestamp64Micro(data.time_us)) as first_post_ts/toUnixTimestamp64Micro(min(fromUnixTimestamp64Micro(data.time_us))) as first_post_ts/' \
    -e '4s/ORDER BY first_post_ts ASC LIMIT 3;$/ORDER BY first_post_ts ASC, user_id ASC LIMIT 3;/' \
    -e "5s/date_diff( 'milliseconds', min(fromUnixTimestamp64Micro(data.time_us)), max(fromUnixTimestamp64Micro(data.time_us)))/intDiv(toUnixTimestamp64Micro(max(fromUnixTimestamp64Micro(data.time_us))) - toUnixTimestamp64Micro(min(fromUnixTimestamp64Micro(data.time_us))), 1000)/" \
    -e '5s/ORDER BY activity_span DESC LIMIT 3;$/ORDER BY activity_span DESC, user_id ASC LIMIT 3;/' \
    "$JSONBENCH/queries.sql" > "$WORK/check.sql"
  local changed
  # diff exits 1 when the files differ, which they must.
  changed=$({ diff --unchanged-line-format= --old-line-format= --new-line-format=x \
    "$JSONBENCH/queries.sql" "$WORK/check.sql" || true; } | wc -c)
  (( changed == QUERIES )) || fail "only $changed of $QUERIES check queries were rewritten"
}

drop_caches() {
  sync
  echo 3 | sudo tee /proc/sys/vm/drop_caches > /dev/null
  client -q 'SYSTEM DROP FILESYSTEM CACHE'
}

start() {
  [[ -x $CLICKHOUSE ]] || fail "no ClickHouse binary at $CLICKHOUSE"
  mkdir -p "$WORK/ch"
  cd "$WORK/ch"
  # The server opens a file per part column; the default soft limit is too low.
  ulimit -n "$(ulimit -Hn)"
  # UTC, so toHour matches the plans' UTC hour on a host in another zone.
  TZ=UTC nohup taskset -c "$CORES" "$CLICKHOUSE" server -- --tcp_port="$TCP_PORT" --http_port=28123 \
    --interserver_http_port=29009 --listen_host=127.0.0.1 > server.log 2>&1 &
  echo $! > server.pid
  timeout 120 grep -q -m1 'Ready for connections' < <(tail -F server.log) ||
    fail "ClickHouse did not start; see $WORK/ch/server.log"
  client -q "SELECT version(), timezone(), getSetting('max_threads')"
}

stop() {
  kill "$(cat "$WORK/ch/server.pid")"
}

files() {
  local count=$1
  for index in $(seq 1 "$count"); do
    printf '%s/file_%04d.json.gz\n' "$DATA" "$index"
  done
}

database() {
  printf 'bluesky_%sm_%s' "$1" "$2"
}

create_table() {
  local db=$1 variant=$2
  client -q "DROP DATABASE IF EXISTS $db"
  client -q "CREATE DATABASE $db"
  case $variant in
    hinted) client --database "$db" --multiquery < "$JSONBENCH/ddl.sql" ;;
    nohints) client --database "$db" -q 'CREATE TABLE bluesky (data JSON) ORDER BY tuple()' ;;
  esac
}

# JSONBench's load: gunzip each file, insert it, and on failure insert again
# allowing parse errors.
load_clickhouse() {
  local db=$1 count=$2 temp
  temp=$(mktemp -d "$WORK/load.XXXXXX")
  local insert='INSERT INTO bluesky SETTINGS min_insert_block_size_rows = 1_000_000, min_insert_block_size_bytes = 0'
  local file
  while read -r file; do
    taskset -c "$CORES" gunzip -c "$file" > "$temp/data.json"
    client --database "$db" -q "$insert FORMAT JSONAsObject" < "$temp/data.json" 2> /dev/null ||
      client --database "$db" \
        -q "$insert, input_format_allow_errors_num = 1_000_000_000, input_format_allow_errors_ratio = 1 FORMAT JSONAsObject" \
        < "$temp/data.json"
  done < <(files "$count")
  rm -rf "$temp"
}

load() {
  local count=$1 start_ns db variant
  fetch_jsonbench
  mkdir -p "$WORK/results"
  local out=$WORK/results/load-${count}m.tsv
  printf 'system\tseconds\tbytes\trows\tparts\n' > "$out"
  for variant in nohints hinted; do
    db=$(database "$count" "$variant")
    create_table "$db" "$variant"
    start_ns=$(now_ns)
    load_clickhouse "$db" "$count"
    local seconds
    seconds=$(seconds_since "$start_ns")
    client -q "SELECT 'clickhouse-$variant', $seconds, sum(bytes_on_disk), sum(rows), count()
      FROM system.parts WHERE database = '$db' AND table = 'bluesky' AND active" >> "$out"
  done
  local dir=$WORK/bdb/${count}m
  rm -rf "$dir"
  mapfile -t inputs < <(files "$count")
  start_ns=$(now_ns)
  taskset -c "$CORES" "$BDB" load --skip-invalid "$dir" "${inputs[@]}" > "$WORK/results/bdb-load-${count}m.txt"
  local seconds rows segments
  seconds=$(seconds_since "$start_ns")
  rows=$(awk '$1 == "rows" { print $2 }' "$WORK/results/bdb-load-${count}m.txt")
  segments=$(awk '$1 == "segments" { print $2 }' "$WORK/results/bdb-load-${count}m.txt")
  printf 'basisdb\t%s\t%s\t%s\t%s\n' "$seconds" "$(du -sb "$dir" | cut -f1)" "$rows" "$segments" >> "$out"
  column -t "$out"
}

# Every file inserts at once, as BasisDB loads every file at once, into a
# scratch no-hints table that is dropped afterwards.
load_parallel() {
  local count=$1 start_ns file
  local db
  db="$(database "$count" nohints)_parallel"
  create_table "$db" nohints
  local insert='INSERT INTO bluesky SETTINGS min_insert_block_size_rows = 1_000_000, min_insert_block_size_bytes = 0, input_format_allow_errors_num = 1_000_000_000, input_format_allow_errors_ratio = 1 FORMAT JSONAsObject'
  start_ns=$(now_ns)
  local pids=()
  while read -r file; do
    taskset -c "$CORES" gunzip -c "$file" | client --database "$db" -q "$insert" &
    pids+=($!)
  done < <(files "$count")
  local pid
  for pid in "${pids[@]}"; do
    wait "$pid"
  done
  local seconds
  seconds=$(seconds_since "$start_ns")
  client -q "SELECT 'clickhouse-nohints-parallel', $seconds, sum(bytes_on_disk), sum(rows), count()
    FROM system.parts WHERE database = '$db' AND table = 'bluesky' AND active"
  client -q "DROP DATABASE $db SYNC"
}

time_basisdb() {
  local dir=$1 index=$2 start_ns
  start_ns=$(now_ns)
  taskset -c "$CORES" "$BDB" query "$dir" "q$index" > /dev/null
  seconds_since "$start_ns"
}

time_clickhouse() {
  local variant=$1 count=$2 index=$3
  # --time prints the elapsed seconds on stderr.
  { table_client "$variant" "$count" --time --format=Null --progress 0 \
    -q "$(query_text "$variant" "$index")" > /dev/null; } 2>&1
}

time_one() {
  local count=$1 system=$2 index=$3
  case $system in
    basisdb) time_basisdb "$WORK/bdb/${count}m" "$index" ;;
    *) time_clickhouse "$system" "$count" "$index" ;;
  esac
}

# Every system runs each query once cold, after dropping the caches, then
# once per round, interleaved, so load from other work on the host falls on
# all three alike.
query() {
  local count=$1 index round system
  fetch_jsonbench
  local out=$WORK/results/query-${count}m.tsv
  local load=$WORK/results/load-average-${count}m.txt
  printf 'system\tquery\trun\tseconds\n' > "$out"
  : > "$load"
  for index in $(seq 1 "$QUERIES"); do
    for system in basisdb nohints hinted; do
      drop_caches
      printf '%s\tq%s\tcold\t%s\n' "$system" "$index" "$(time_one "$count" "$system" "$index")" >> "$out"
    done
  done
  for round in $(seq 1 "$ROUNDS"); do
    printf 'round %s before: %s\n' "$round" "$(uptime)" >> "$load"
    for index in $(seq 1 "$QUERIES"); do
      for system in basisdb nohints hinted; do
        printf '%s\tq%s\t%s\t%s\n' "$system" "$index" "$round" \
          "$(time_one "$count" "$system" "$index")" >> "$out"
      done
    done
    printf 'round %s after: %s\n' "$round" "$(uptime)" >> "$load"
  done
  cat "$load"
  summarize "$out"
}

# Cold is the run after dropping caches; hot is the best of the rounds.
summarize() {
  awk -F'\t' 'NR > 1 {
      key = $2 "\t" $1
      if ($3 == "cold") cold[key] = $4
      else if (!(key in hot) || $4 < hot[key]) hot[key] = $4
    }
    END { for (key in cold) printf "%s\tcold %s\thot %s\n", key, cold[key], hot[key] }' "$1" | sort
}

# A typed path in the hinted table reads a missing collection as '', the
# type's default, where JSON reads NULL; Q1 to Q3 group by it.
hinted_nulls() {
  local index=$1
  if (( index <= 3 )); then
    awk -F'\t' 'BEGIN { OFS = "\t" } NR > 1 && $1 == "" { $1 = "\\N" } { print }'
  else
    cat
  fi
}

check() {
  local count=$1 index failed=0
  fetch_jsonbench
  write_check_queries
  local out=$WORK/results/check-${count}m
  mkdir -p "$out"
  for index in $(seq 1 "$QUERIES"); do
    "$BDB" query "$WORK/bdb/${count}m" "q$index" | tail -n +2 > "$out/q$index.basisdb.tsv"
    table_client nohints "$count" --format TabSeparatedWithNames \
      -q "$(line_for nohints "$index" "$WORK/check.sql")" > "$out/q$index.nohints.tsv"
    table_client hinted "$count" --format TabSeparatedWithNames \
      -q "$(line_for hinted "$index" "$WORK/check.sql")" | hinted_nulls "$index" > "$out/q$index.hinted.tsv"
    local variant
    for variant in nohints hinted; do
      if diff -q "$out/q$index.basisdb.tsv" "$out/q$index.$variant.tsv" > /dev/null; then
        printf 'q%s %s matches basisdb (%s rows)\n' "$index" "$variant" \
          "$(($(wc -l < "$out/q$index.basisdb.tsv") - 1))"
      else
        printf 'q%s %s DIFFERS from basisdb\n' "$index" "$variant"
        failed=1
      fi
    done
  done
  table_client hinted "$count" --format TabSeparatedWithNames \
    -q "$(query_text hinted 5)" > "$out/q5.published.tsv"
  printf 'published q5 (date_diff) on the hinted table:\n'
  cat "$out/q5.published.tsv"
  return "$failed"
}

main() {
  local command=${1:-}
  case $command in
    start | stop) "$command" ;;
    load | query | check | load-parallel)
      [[ ${2:-} =~ ^[0-9]+$ ]] || fail "usage: run.sh $command <files>"
      "${command//-/_}" "$2"
      ;;
    *) fail 'usage: run.sh start | load <files> | query <files> | check <files> | load-parallel <files> | stop' ;;
  esac
}

main "$@"
