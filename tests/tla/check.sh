#!/usr/bin/env bash
# Model-check the Raft membership spec in RaftReconfig.tla with TLC. Run it by
# hand from any directory on a host with Docker. TLC runs in a JDK container
# from a pinned tla2tools.jar, and the script's exit status is TLC's.
#
#   $1   The config to check, without .cfg: RaftReconfig or RaftReconfigSim
#        (the fix on, expected to pass) or RaftReconfigBug (the fix off,
#        expected to fail). Any other name stops the script before TLC runs.
#   $2   Extra TLC flags as one word-split string, default none, e.g.
#        "-simulate num=2000000 -depth 60" for random behaviors in place of
#        breadth-first search. A flag TLC does not know stops TLC at startup.
set -euo pipefail

# The directory that holds this script, the spec and its configs.
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
readonly HERE

readonly CONFIG=${1:?usage: check.sh CONFIG [TLC_FLAGS]}

# The extra TLC flags from $2, one word each.
read -ra TLC_FLAGS <<< "${2:-}"
readonly TLC_FLAGS

# Where the TLC jar is cached between runs.
readonly CACHE=$HOME/.cache/basisdb/tla

# The TLC release, and the SHA-256 of its jar, so a changed download fails.
readonly TLA_TOOLS_URL=https://github.com/tlaplus/tlaplus/releases/download/v1.7.4/tla2tools.jar
readonly TLA_TOOLS_SHA256=936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88
readonly TLA_TOOLS=$CACHE/tla2tools.jar

# The JDK image TLC runs in.
readonly JDK_IMAGE=eclipse-temurin:21.0.13_9-jdk-noble

# Stop unless the file at $1 has the pinned SHA-256 of the jar.
require_pinned_digest() {
  local digest
  read -r digest _ < <(sha256sum "$1")
  if [[ "$digest" != "$TLA_TOOLS_SHA256" ]]; then
    printf 'error: %s has SHA-256 %s, expected %s\n' "$1" "$digest" "$TLA_TOOLS_SHA256" >&2
    exit 1
  fi
}

# Stop before downloading anything when the config does not exist.
if [[ ! -f "$HERE/$CONFIG.cfg" ]]; then
  printf 'error: %s/%s.cfg does not exist\n' "$HERE" "$CONFIG" >&2
  exit 1
fi

# Fetch the jar once, and cache it only when its digest matches the pin.
if [[ ! -f "$TLA_TOOLS" ]]; then
  mkdir -p "$CACHE"
  curl -fsSL -o "$TLA_TOOLS.download" "$TLA_TOOLS_URL"
  require_pinned_digest "$TLA_TOOLS.download"
  mv "$TLA_TOOLS.download" "$TLA_TOOLS"
fi

# Check the cached jar too, so a jar changed on disk never runs.
require_pinned_digest "$TLA_TOOLS"

# Check the config. TLC keeps its state files under /tmp in the container, so
# --rm removes them with it, and it runs as the caller so it cannot leave
# root-owned files in the spec directory. -deadlock turns off deadlock
# checking: every state where the election, value and reconfiguration budgets
# run out has no successor, and that is a bound, not a bug.
docker run --rm \
  --user "$(id -u):$(id -g)" \
  -v "$HERE":/spec:ro -v "$CACHE":/tools:ro -w /spec \
  "$JDK_IMAGE" \
  java -XX:+UseParallelGC -cp /tools/tla2tools.jar tlc2.TLC \
  -workers auto -deadlock -metadir /tmp/states "${TLC_FLAGS[@]}" \
  -config "$CONFIG.cfg" RaftReconfig.tla \
  </dev/null
