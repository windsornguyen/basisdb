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

# Location of the TLC jar and optional digest check.
readonly TLA2TOOLS_JAR="${TLA2TOOLS_JAR:-$HOME/.local/share/tla/tla2tools.jar}"
readonly TLA2TOOLS_SHA256="${TLA2TOOLS_SHA256:-}"

# Parallelism for TLC model checking.
readonly TLC_WORKERS="${TLC_WORKERS:-auto}"

# Shared TLC flags used for every model check.
readonly -a TLC_FLAGS=(-workers "$TLC_WORKERS" -deadlock -cleanup)

# Temporary directory for TLC state files, removed on exit.
METADIR=$(mktemp -d "${TMPDIR:-/tmp}/basisdb-tlc.XXXXXX")
readonly METADIR

# Every TLA+ model discovered under */tla/*.tla, populated below.
MODELS=()

# Remove only the temporary TLC metadata directory owned by this run.
cleanup() {
  rm -rf "$METADIR"
}
trap cleanup EXIT

# Print the lowercase SHA-256 hex digest of the file in $1.
sha256_of() {
  local path=$1
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum -- "$path" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 -- "$path" | awk '{print $1}'
  else
    printf 'error: install sha256sum or shasum to verify TLA2TOOLS_JAR\n' >&2
    exit 127
  fi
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

# Check one TLA+ model file $1 against its paired .cfg file.
check_model() {
  local model=$1 model_dir model_file model_name cfg_path run_metadir
  model_dir=$(dirname "$model")
  model_file=$(basename "$model")
  model_name=${model_file%.tla}
  cfg_path="$model_dir/$model_name.cfg"

  if [[ ! -r "$cfg_path" ]]; then
    printf 'error: missing config file %s for %s\n' "$cfg_path" "$model" >&2
    exit 1
  fi

  run_metadir="$METADIR/$model_name"
  mkdir -p "$run_metadir"
  printf 'Checking %s...\n' "${model#"$REPO_ROOT"/}"
  (
    cd "$model_dir"
    java -XX:+UseParallelGC -cp "$TLA2TOOLS_JAR" tlc2.TLC \
      "${TLC_FLAGS[@]}" \
      -metadir "$run_metadir" \
      -config "$model_name.cfg" \
      "$model_file"
  )
}

# Verify that Java and tla2tools.jar are present before running any model.
if ! command -v java >/dev/null 2>&1; then
  printf 'error: install Java 21 to run TLC\n' >&2
  exit 127
fi
if [[ ! -r "$TLA2TOOLS_JAR" ]]; then
  printf 'error: tla2tools.jar not found at %s (set TLA2TOOLS_JAR)\n' "$TLA2TOOLS_JAR" >&2
  exit 127
fi

# Verify the jar digest when the caller pinned one.
if [[ -n "$TLA2TOOLS_SHA256" ]]; then
  verify_digest "$TLA2TOOLS_JAR" "$TLA2TOOLS_SHA256"
fi

# Discover every TLA+ model under */tla/*.tla in deterministic order.
while IFS= read -r model; do
  MODELS+=("$model")
done < <(find "$REPO_ROOT" -maxdepth 3 -path '*/tla/*.tla' -type f | sort)

if (( ${#MODELS[@]} == 0 )); then
  printf 'error: no TLA+ models found under %s\n' "$REPO_ROOT" >&2
  exit 1
fi

# Run TLC on every discovered model so any invariant violation fails the build.
for model in "${MODELS[@]}"; do
  check_model "$model"
done
