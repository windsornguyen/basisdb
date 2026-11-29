#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Fail when a tracked source file lacks the repository's license header.
# mockServiceWorker.js is vendored from msw and keeps its own notice.
set -euo pipefail

readonly MARKER='SPDX-License-Identifier: MIT'
readonly COPYRIGHT='Copyright (c) 2026 Dedalus Labs, Inc. and its contributors'

missing=()
while IFS= read -r path; do
  # The header sits in the first lines, after an optional shebang.
  header=$(head -n 7 -- "$path")
  if [[ "$header" != *"$MARKER"* || "$header" != *"$COPYRIGHT"* ]]; then
    missing+=("$path")
  fi
done < <(git ls-files -- '*.rs' '*.ts' '*.tsx' '*.js' '*.proto' '*.sh' '*.py' '*.clj' '*.css' \
  ':!console/public/mockServiceWorker.js')

if ((${#missing[@]} > 0)); then
  printf 'error: %d files lack the license header:\n' "${#missing[@]}" >&2
  printf '  %s\n' "${missing[@]}" >&2
  exit 1
fi
