#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Fail when a spec lists a property as checked but no test names it, so a
# spec sentence nobody tests turns the build red. CI runs it from the
# repository root, and so can a person. Each spec's Properties table has the
# columns Invariant, Property, Where and Status. A row whose status is
# `checked` must have its whole property name in a test, as a quoted string
# or a `Property: <name>.` doc line. Any other status is only listed.
set -euo pipefail

# The specs whose Properties tables the script reads.
readonly -a SPECS=(spec/*.md)

# Where tests live: the cluster driver's Python and shell, and every Rust
# source. Documentation, the specs and tests/README.md included, names every
# property itself, so it never counts as a test.
readonly -a TEST_PATHS=(':(glob)tests/**/*.py' ':(glob)tests/**/*.sh' ':(glob)**/*.rs')

# The heading that opens a spec's table, and the status that requires a test.
readonly TABLE_HEADING='## Properties'
readonly CHECKED=checked

# The properties marked checked that no test names, and those still waiting
# on their tests, each as "spec: property".
MISSING=()
PENDING=()

# Print each row of the Properties table in the spec $1 as a property and its
# status, separated by a tab, skipping the header and separator rows.
property_rows() {
  local line property status in_table=false
  while IFS= read -r line; do
    if [[ $line == "$TABLE_HEADING" ]]; then
      in_table=true
      continue
    fi
    if [[ $in_table == true && $line == '## '* ]]; then
      return 0
    fi
    if [[ $in_table != true || $line != '| '* ]]; then
      continue
    fi
    IFS='|' read -r _ _ property _ status _ <<< "$line"
    property=${property## }
    property=${property%% }
    status=${status## }
    status=${status%% }
    if [[ $status != Status && $status != --- ]]; then
      printf '%s\t%s\n' "$property" "$status"
    fi
  done < "$1"
}

# Whether some test names the whole property $1: as a quoted string, as the
# driver reports it, or as a Rust test's `Property:` doc line. A longer name
# that starts with $1 is a different property and does not count.
is_tested() {
  git grep -qF -e "\"$1\"" -e "Property: $1." -- "${TEST_PATHS[@]}"
}

# Sort every listed property: a checked one with no test is missing, and any
# other status is pending.
for spec in "${SPECS[@]}"; do
  while IFS=$'\t' read -r property status; do
    if [[ $status != "$CHECKED" ]]; then
      PENDING+=("$spec: $property ($status)")
    elif ! is_tested "$property"; then
      MISSING+=("$spec: $property")
    fi
  done < <(property_rows "$spec")
done

# List the properties still waiting on their tests, so the gap stays visible.
if (( ${#PENDING[@]} > 0 )); then
  printf 'Properties waiting on their tests:\n' >&2
  printf '  %s\n' "${PENDING[@]}" >&2
fi

# Fail naming every property marked checked that no test names.
if (( ${#MISSING[@]} > 0 )); then
  printf 'error: these properties are marked checked but no test names them:\n' >&2
  printf '  %s\n' "${MISSING[@]}" >&2
  exit 1
fi
