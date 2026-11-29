#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Validate commit messages against the repository's commitlint rules. The
# commit skill runs it on one message or on a range of commits.
#
#   $@      Passed to commitlint unchanged, e.g. --from origin/main --to HEAD.
#   stdin   The message to check, when $@ names no range.
set -euo pipefail

# The repository root, and the commitlint installed under it.
ROOT=$(git rev-parse --show-toplevel)
readonly ROOT
readonly VALIDATOR=$ROOT/node_modules/.bin/commitlint

# Stop and name the missing validator rather than look for another one.
if [[ ! -x "$VALIDATOR" ]]; then
  printf 'error: run npm ci at the repository root to install commitlint\n' >&2
  exit 127
fi

exec "$VALIDATOR" --config "$ROOT/commitlint.config.js" --strict "$@"
