#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Launch the cluster config on Antithesis under the bdb source. Run it after
# build.sh and `snouty validate tests/cluster/config` on the build host, from
# a machine where snouty is logged in and DOCKER_HOST reaches the images.
# The driver and Jepsen containers are kept out of faults; the replicas are
# not.
#
#   $1   Compute hours for the run. Setup comes out of the same budget, and
#        the standard tier refuses less than 12.
#   $2   The test name, e.g. bdb-jepsen-v1. Reports compare runs that share
#        a name.
#   $3   A one-line description shown on the run.
set -euo pipefail

readonly HOURS=$1
readonly NAME=$2
readonly DESCRIPTION=$3

# The Compose config Antithesis runs, and the commit it was built from.
CONFIG=$(cd "$(dirname "${BASH_SOURCE[0]}")/config" && pwd)
readonly CONFIG
COMMIT=$(git -C "$CONFIG" rev-parse --short HEAD)
readonly COMMIT

snouty launch --launcher basic_test --config "$CONFIG" \
  --test-name "$NAME" --description "$DESCRIPTION" --source bdb \
  --max-compute-hours "$HOURS" --fault-tolerance high_availability \
  --fault-exclusions '^(bdb-driver|bdb-jepsen)$' --no-vcs \
  --param attrs.project=bdb --param "attrs.source_commit=$COMMIT" \
  --param attrs.plugin_version=0.2.4 --param attrs.agent=claude-code \
  --param run.creator_name=windsor,claude --param run.team=bdb --json
