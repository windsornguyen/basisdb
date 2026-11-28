#!/usr/bin/env bash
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
  printf 'error: install @commitlint/cli and @commitlint/config-conventional locally\n' >&2
  exit 127
fi

exec "$VALIDATOR" --config "$ROOT/commitlint.config.js" --strict "$@"
