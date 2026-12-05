#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Fail when the Verus proof crate contains a trusted assumption, an
# axiomatized or uninterpreted item, unsafe Rust, or a verifier::rlimit
# attribute without a reason comment on the line above, and run cargo verus
# verify when Verus is installed. Contributors run it from any directory
# before committing proof changes. CI does not run it because the hosted
# runners do not install Verus.
#
#   $1     Path to the Verus crate directory, default spec/verus. A path
#          without Cargo.toml and src/*.rs fails so a mistyped target never
#          passes silently.
set -euo pipefail

# The repository root, located from this script so any working directory works.
ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
readonly ROOT

# The Verus crate directory to audit and verify.
readonly VERUS_DIR=${1:-$ROOT/spec/verus}

# The Cargo manifest and Rust source tree inside the Verus crate.
readonly MANIFEST=$VERUS_DIR/Cargo.toml
readonly SRC_DIR=$VERUS_DIR/src

# Extended regex matching tokens that bypass or weaken mechanical verification.
readonly FORBIDDEN_RE='(^|[^[:alnum:]_])(assume|admit|external_body|axiom|uninterp|unsafe)([^[:alnum:]_]|$)'

# Extended regex matching a Verus solver resource-limit attribute.
readonly RLIMIT_RE='(^|[^[:alnum:]_])verifier::rlimit([^[:alnum:]_]|$)'

# Print every Rust source file under $VERUS_DIR outside target/ and .git/.
rust_sources() {
  find "$VERUS_DIR" \
    \( -path "$VERUS_DIR/target" -o -path "$VERUS_DIR/.git" \) -prune \
    -o -type f -name '*.rs' -print \
    | LC_ALL=C sort
}

# Whether the line $1 is a Rust line or doc comment.
is_comment_line() {
  [[ $1 =~ ^[[:space:]]*// ]]
}

# Whether the line $1 is a non-doc // comment that states a reason in words.
is_reason_comment() {
  [[ $1 =~ ^[[:space:]]*// && ! $1 =~ ^[[:space:]]*/// && ! $1 =~ ^[[:space:]]*//! && $1 =~ [[:alnum:]] ]]
}

# Print "path:line: token" for each forbidden escape in the Rust file $1.
scan_forbidden_tokens() {
  local lineno line code display=${1#"$ROOT"/}
  while IFS=: read -r lineno line; do
    if is_comment_line "$line"; then
      continue
    fi
    code=${line%%//*}
    if [[ $code =~ $FORBIDDEN_RE ]]; then
      printf '%s:%s: %s\n' "$display" "$lineno" "${BASH_REMATCH[2]}"
    fi
  done < <(grep -nE "$FORBIDDEN_RE" -- "$1" || true)
}

# Print "path:line: verifier::rlimit" when an rlimit in $1 lacks a // reason above it.
scan_uncommented_rlimits() {
  if ! grep -qE "$RLIMIT_RE" -- "$1"; then
    return 0
  fi
  local lineno=0 line prev_line='' code display=${1#"$ROOT"/}
  while IFS= read -r line || [[ -n $line ]]; do
    lineno=$((lineno + 1))
    if ! is_comment_line "$line"; then
      code=${line%%//*}
      if [[ $code =~ $RLIMIT_RE ]] && ! is_reason_comment "$prev_line"; then
        printf '%s:%d: verifier::rlimit\n' "$display" "$lineno"
      fi
    fi
    prev_line=$line
  done < "$1"
}

# Whether both cargo and cargo-verus are available on PATH without running a build.
has_cargo_verus() {
  command -v cargo >/dev/null 2>&1 && command -v cargo-verus >/dev/null 2>&1
}

# Run cargo verus verify from inside the Verus crate directory.
verify_crate() {
  (
    cd "$VERUS_DIR"
    cargo verus verify
  )
}

# Refuse a missing manifest or source directory so a wrong target path fails loud.
if [[ ! -f "$MANIFEST" || ! -d "$SRC_DIR" ]]; then
  printf 'error: expected a Verus crate with Cargo.toml and src/ at %s\n' "$VERUS_DIR" >&2
  exit 1
fi

# Collect the crate's Rust sources and fail if the tree is empty.
SOURCES=()
while IFS= read -r src; do
  SOURCES+=("$src")
done < <(rust_sources)
readonly -a SOURCES

if (( ${#SOURCES[@]} == 0 )); then
  printf 'error: found no Rust source files under %s\n' "$SRC_DIR" >&2
  exit 1
fi

# Scan every Rust source file for forbidden escapes and uncommented rlimit overrides.
FORBIDDEN_HITS=()
RLIMIT_HITS=()
for src in "${SOURCES[@]}"; do
  while IFS= read -r hit; do
    FORBIDDEN_HITS+=("$hit")
  done < <(scan_forbidden_tokens "$src")
  while IFS= read -r hit; do
    RLIMIT_HITS+=("$hit")
  done < <(scan_uncommented_rlimits "$src")
done

# Fail naming every trusted assumption, axiom, uninterp or unsafe token found.
if (( ${#FORBIDDEN_HITS[@]} > 0 )); then
  printf 'error: forbidden proof escapes found in %s:\n' "${VERUS_DIR#"$ROOT"/}" >&2
  printf '  %s\n' "${FORBIDDEN_HITS[@]}" >&2
  exit 1
fi

# Fail naming every verifier::rlimit attribute that lacks a reason comment above it.
if (( ${#RLIMIT_HITS[@]} > 0 )); then
  printf 'error: verifier::rlimit attributes lack a // reason comment on the line above:\n' >&2
  printf '  %s\n' "${RLIMIT_HITS[@]}" >&2
  exit 1
fi

# Run mechanical verification when cargo-verus is installed, or report the skip.
if has_cargo_verus; then
  verify_crate
else
  printf 'Proof source audit passed (%d files). Skipping cargo verus verify because cargo-verus is not installed.\n' \
    "${#SOURCES[@]}" >&2
fi
