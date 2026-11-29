#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Build the cluster images, then drop BasisDB's cargo cache mounts so repeated
# builds don't accumulate registry and target directories on the build host.
# Run it by hand or from smoke.sh, from any directory.
set -euo pipefail

# The Compose file that defines the three replicas and the driver.
CONFIG=$(cd "$(dirname "${BASH_SOURCE[0]}")/config" && pwd)
readonly CONFIG
readonly COMPOSE_FILE=$CONFIG/docker-compose.yaml

# The images a run needs: the replicas, the Hegel driver and Jepsen.
# node-2 and node-3 share node-1's image.
readonly -a IMAGES=(node-1 driver jepsen)

docker compose -f "$COMPOSE_FILE" build "${IMAGES[@]}"

# The build host is shared, so remove only the cache mounts the Dockerfile
# names basisdb-cargo-*.
docker buildx prune --force \
  --filter type=exec.cachemount --filter 'description~=basisdb-cargo-'
