#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Measure how much of the SQLite sqllogictest corpus BasisDB's SQL passes, and
# write the result to CONFORMANCE.md next to this script. Run it by hand from
# any directory. The pass rate is a metric, so the script never fails on it.
set -euo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
readonly HERE
ROOT=$(cd "$HERE/../.." && pwd)
readonly ROOT

# The corpus is public domain and too large to vendor, so it is fetched at a
# pinned commit and checked against this digest.
readonly COMMIT=c93ac416f05635ff5cc490009add936d9753d01d
readonly SHA256=0b02c1f4ab85a6c3fc69ace07bb05d24a2b256b99503f78700b2832fb1296b80
readonly URL=https://codeload.github.com/gregrahn/sqllogictest/tar.gz/$COMMIT
readonly CACHE=$HOME/.cache/basisdb/slt
readonly ARCHIVE=$CACHE/sqllogictest-$COMMIT.tar.gz
readonly CORPUS=$CACHE/sqllogictest-$COMMIT/test

# The files measured, relative to the corpus's test directory.
readonly -a FILES=(select1.test select2.test select3.test select4.test select5.test evidence index/between/1)

mkdir -p "$CACHE"
if [[ ! -f $ARCHIVE ]]; then
  curl -fsSL -o "$ARCHIVE.part" "$URL"
  mv "$ARCHIVE.part" "$ARCHIVE"
fi
echo "$SHA256  $ARCHIVE" | sha256sum --check --quiet
tar -xzf "$ARCHIVE" -C "$CACHE" "${FILES[@]/#/sqllogictest-$COMMIT/test/}"

cargo build --release --locked -p basisdb-sqltest --bin bdb-sqlcheck --manifest-path "$ROOT/Cargo.toml"
TABLE=$(
  cd "$CORPUS"
  find "${FILES[@]}" -name '*.test' | sort \
    | xargs "$ROOT/target/release/bdb-sqlcheck" slt --target in-process
)
readonly TABLE

cat > "$HERE/CONFORMANCE.md" <<EOF
# SQL conformance

BasisDB's SQL measured against the SQLite sqllogictest corpus, run on the
in-process session as the \`postgresql\` engine by \`tests/sql/slt.sh\`.
A record is refused when BasisDB answers SQLSTATE 0A000, or when it reads a
table that an earlier refusal left uncreated.

- Date: $(date -u +%Y-%m-%d)
- Corpus: gregrahn/sqllogictest at \`$COMMIT\`

$TABLE
EOF
echo "Wrote $HERE/CONFORMANCE.md"
