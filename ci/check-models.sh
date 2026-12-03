#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Run TLC on every TLA+ protocol model in the repository with its paired .cfg
# file. CI runs it from the repository root, and contributors can run it from
# any working directory.
#
#   TLA2TOOLS_JAR     Path to tla2tools.jar, default ~/.local/share/tla/tla2tools.jar.
#                     Missing or unreadable files fail with exit status 127.
#   TLA2TOOLS_SHA256  Optional expected SHA-256 hex digest of TLA2TOOLS_JAR.
#                     A mismatch stops the run before invoking Java.
#   TLC_WORKERS       Worker count passed to TLC -workers, default auto.
#                     Must be "auto" or a positive integer.
set -euo pipefail

# Locate the repository root from this script so any working directory works.
REPO_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
readonly REPO_ROOT

# Raw location of the TLC jar and optional digest check.
readonly RAW_TLA2TOOLS_JAR="${TLA2TOOLS_JAR:-$HOME/.local/share/tla/tla2tools.jar}"
readonly TLA2TOOLS_SHA256="${TLA2TOOLS_SHA256:-}"

# Parallelism for TLC model checking.
readonly TLC_WORKERS="${TLC_WORKERS:-auto}"

# Shared TLC flags used for every model check. Deadlock checking stays enabled
# unless a model's .cfg sets CHECK_DEADLOCK FALSE.
readonly -a TLC_FLAGS=(-workers "$TLC_WORKERS" -cleanup)

# Temporary directory for TLC state files and logs, removed on exit.
METADIR=$(mktemp -d "${TMPDIR:-/tmp}/basisdb-tlc.XXXXXX")
readonly METADIR

# Every TLA+ model discovered under */tla/*.tla, populated below.
MODELS=()

# Remove only the temporary TLC metadata directory owned by this run.
cleanup() {
  rm -rf "$METADIR"
}
trap cleanup EXIT

# Print the canonical absolute path of the readable file in $1.
abs_path() {
  local path=$1 dir base
  dir=$(cd "$(dirname "$path")" && pwd)
  base=$(basename "$path")
  printf '%s/%s\n' "$dir" "$base"
}

# Print the lowercase SHA-256 hex digest of the file in $1.
sha256_of() {
  local path=$1
  if ! command -v shasum >/dev/null 2>&1; then
    printf 'error: install shasum to verify TLA2TOOLS_JAR\n' >&2
    exit 127
  fi
  shasum -a 256 -- "$path" | awk '{print $1}'
}

# Verify that file $1 matches expected SHA-256 digest $2.
verify_digest() {
  local path=$1 expected=$2 actual
  actual=$(sha256_of "$path")
  if [[ "$actual" != "$expected" ]]; then
    printf 'error: %s digest %s does not match expected %s\n' \
      "$path" "$actual" "$expected" >&2
    exit 1
  fi
}

# Check one TLA+ model file $1 against its paired .cfg file, failing if TLC
# reports any error or explores a vacuous state space.
check_model() {
  local model=$1 jar=$2 rel_path model_dir model_file model_name cfg_path
  local run_key run_metadir log_path
  rel_path=${model#"$REPO_ROOT"/}
  model_dir=$(dirname "$model")
  model_file=$(basename "$model")
  model_name=${model_file%.tla}
  cfg_path="$model_dir/$model_name.cfg"

  if [[ ! -r "$cfg_path" ]]; then
    printf 'error: missing config file %s for %s\n' "$cfg_path" "$model" >&2
    exit 1
  fi

  run_key=${rel_path%.tla}
  run_key=${run_key//\//_}
  run_metadir="$METADIR/$run_key"
  log_path="$run_metadir/tlc.log"
  mkdir -p "$run_metadir"
  printf 'Checking %s...\n' "$rel_path"
  (
    cd "$model_dir"
    java -XX:+UseParallelGC -cp "$jar" tlc2.TLC \
      "${TLC_FLAGS[@]}" \
      -metadir "$run_metadir" \
      -config "$model_name.cfg" \
      "$model_file" 2>&1 | tee "$log_path"
  )
  if ! grep -Eq '^Model checking completed\. No error has been found\.$' "$log_path" \
    || ! grep -Eq '^Finished computing initial states: [1-9][0-9]* distinct state' "$log_path" \
    || grep -Eq '^The depth of the complete state graph search is [01]\.$' "$log_path"; then
    printf 'error: TLC did not complete a non-vacuous check for %s\n' "$rel_path" >&2
    exit 1
  fi
}

# Verify that a working Java runtime and tla2tools.jar exist before running TLC.
if ! java -version >/dev/null 2>&1; then
  printf 'error: install Java 21 to run TLC\n' >&2
  exit 127
fi
if [[ ! -r "$RAW_TLA2TOOLS_JAR" ]]; then
  printf 'error: tla2tools.jar not found at %s (set TLA2TOOLS_JAR)\n' "$RAW_TLA2TOOLS_JAR" >&2
  exit 127
fi

# Canonicalize the jar path before check_model changes into each model directory.
TLA2TOOLS_JAR_ABS=$(abs_path "$RAW_TLA2TOOLS_JAR")
readonly TLA2TOOLS_JAR_ABS

# Verify the jar digest when the caller pinned one.
if [[ -n "$TLA2TOOLS_SHA256" ]]; then
  verify_digest "$TLA2TOOLS_JAR_ABS" "$TLA2TOOLS_SHA256"
fi

# Discover every TLA+ model under */tla/*.tla in deterministic order.
while IFS= read -r model; do
  MODELS+=("$model")
done < <(
  find "$REPO_ROOT" \
    \( -name .git -o -name target -o -name node_modules \) -prune -o \
    -path '*/tla/*.tla' -type f -print | sort
)

if (( ${#MODELS[@]} == 0 )); then
  printf 'error: no TLA+ models found under %s\n' "$REPO_ROOT" >&2
  exit 1
fi

# Run TLC on every discovered model so any invariant violation fails the build.
for model in "${MODELS[@]}"; do
  check_model "$model" "$TLA2TOOLS_JAR_ABS"
done
