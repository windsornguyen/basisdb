#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Run one benchmark cell, bounded in time, and log the host's load before
# and after it. Every workload script runs its cells through this one.
#
#   $1   The longest the cell may take, in seconds. A cell past it is
#        stopped with SIGTERM, which runs its helpers' cleanup traps.
#   $2   The cell's name, for the log.
#   $3   The log to append the load lines to.
#   $@   The command, from $4 on.
#   BENCH_IDLE  Seconds to leave the disk idle after the cell.
set -euo pipefail

: "${BENCH_IDLE:?set BENCH_IDLE by sourcing env.sh}"

readonly LIMIT=$1
readonly NAME=$2
readonly LOG=$3
shift 3

# Log the host's load around the cell, then let the disk settle.
printf '%s start %s | %s\n' "$(date -u +%T)" "$NAME" "$(uptime)" >> "$LOG"
timeout "$LIMIT" "$@"
printf '%s end   %s | %s\n' "$(date -u +%T)" "$NAME" "$(uptime)" >> "$LOG"
sleep "$BENCH_IDLE"
