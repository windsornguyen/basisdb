#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# The settings every workload script shares. w1.sh to w5.sh source this file
# and export it to the helpers they run.
#
#   BENCH_WORK  The work directory setup.sh prepared on the instance's NVMe.
#               bin/ holds the binaries, data/ every database while it runs.

: "${BENCH_WORK:?set BENCH_WORK to the work directory setup.sh prepared}"

export BENCH_BIN=$BENCH_WORK/bin
export BENCH_DATA=$BENCH_WORK/data

# An i4i.4xlarge has 8 physical cores, and vCPUs n and n+8 share one. The
# system under test gets 4 cores with both their threads, the load generator
# the other 4. The three nodes of a replicated cluster share the system's 4,
# so every system gets the same CPU whether it runs one node or three.
export BENCH_SUT_CORES=0-3,8-11
export BENCH_LOAD_CORES=4-7,12-15

# Every cell runs three times, and the tables report the median and spread.
export BENCH_RUNS="1 2 3"

# Seconds the disk is left idle between cells, so one cell's writeback does
# not land in the next.
export BENCH_IDLE=3
