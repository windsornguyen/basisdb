#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Fail when a spec lists a property as checked but no test names it. Each
# spec's Properties table has the columns Invariant, Property, Where and
# Status. A row whose status is `checked` must have its exact property name in
# a test, so a spec sentence nobody tests turns the build red. Rows with any
# other status name the issue that will add the test and are only listed.
# Run it from the repository root.
set -euo pipefail

# Tests live in the cluster driver and in Rust sources. The specs and docs
# are excluded, since they name every property themselves.
readonly -a TESTS=(tests ':(glob)**/*.rs')

missing=()
pending=()
for spec in spec/*.md; do
  in_table=false
  while IFS= read -r line; do
    if [[ $line == '## Properties' ]]; then
      in_table=true
      continue
    fi
    if [[ $in_table == true && $line == '## '* ]]; then
      break
    fi
    if [[ $in_table != true || $line != '| '* ]]; then
      continue
    fi
    IFS='|' read -r _ _ property _ status _ <<< "$line"
    property=${property## }
    property=${property%% }
    status=${status## }
    status=${status%% }
    case $status in
      Status | ---) ;;
      checked)
        if ! git grep -qF -- "$property" -- "${TESTS[@]}"; then
          missing+=("$spec: $property")
        fi
        ;;
      *) pending+=("$spec: $property ($status)") ;;
    esac
  done < "$spec"
done

if (( ${#pending[@]} > 0 )); then
  printf 'Properties waiting on their tests:\n' >&2
  printf '  %s\n' "${pending[@]}" >&2
fi
if (( ${#missing[@]} > 0 )); then
  printf 'error: these properties are marked checked but no test names them:\n' >&2
  printf '  %s\n' "${missing[@]}" >&2
  exit 1
fi
