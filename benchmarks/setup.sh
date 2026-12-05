#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Prepare a fresh Ubuntu 24.04 i4i instance for the benchmarks: format and
# mount its local NVMe, install the build tools, and fetch every pinned
# download, each checked against its sha256. Run it once as the login user,
# who needs sudo, before build.sh.
#
#   $1   The work directory, on the NVMe once mounted, such as /mnt/bench.
set -euo pipefail

readonly WORK=$1
readonly DOWNLOADS=$WORK/downloads
readonly TOOLS=$WORK/tools

# The instance-store NVMe, named by its model, which every i4i reports.
readonly NVME_MODEL="Amazon EC2 NVMe Instance Storage"

# Every download, pinned by version and sha256.
readonly RUSTUP_VERSION=1.29.3
readonly RUSTUP_SHA256=b1c8cb14e30889e7e2999e6b69e62d9e9b9ffc0f4df8180564d306d9680e6c55
readonly GO_VERSION=1.26.11
readonly GO_SHA256=9849f4e04ee35303714e34fbc3ac8ab44ea3e448a95aa182f91e3b9b79c710ec
readonly PROTOC_VERSION=36.2
readonly PROTOC_SHA256=121f6c7afe1d4d0e3ea6aab9432038599250134cbf4474cb1167d2c7decd4278
readonly ETCD_VERSION=3.6.17
readonly ETCD_SHA256=5c6365e03d0c81f605458f3f9a115f6daaebca08d1fb42d3ab0f1a38fd30909c
readonly POSTGRES_VERSION=18.7
readonly POSTGRES_SHA256=441dfae4280cae3e0425e5f876f80559fb0731c140f1aae22b3e5a54d0411bfd

# The Ubuntu packages the builds and the runs need.
readonly -a PACKAGES=(build-essential pkg-config git curl unzip fio sysstat bison flex zlib1g-dev libssl-dev)

# Download $1 to $DOWNLOADS/$2 unless it is there, and fail unless its
# sha256 is $3.
fetch() {
  local url=$1 file=$DOWNLOADS/$2 sha256=$3
  if [[ ! -f "$file" ]]; then
    curl -fsSL -o "$file.partial" "$url"
    mv "$file.partial" "$file"
  fi
  if ! sha256sum --check --quiet <<< "$sha256  $file"; then
    printf 'error: %s does not match its pinned sha256 %s\n' "$file" "$sha256" >&2
    exit 1
  fi
}

# Print the instance-store device.
nvme_device() {
  lsblk -dno NAME,MODEL | awk -v model="$NVME_MODEL" '$0 ~ model { print "/dev/" $1; exit }'
}

# Install the build tools.
sudo apt-get update -qq
sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq "${PACKAGES[@]}" > /dev/null

# Format the NVMe as ext4 and mount it at the work directory, the first time.
if ! mountpoint -q "$WORK"; then
  device=$(nvme_device)
  if [[ -z "$device" ]]; then
    printf 'error: no %s device; run on an instance with local NVMe\n' "$NVME_MODEL" >&2
    exit 1
  fi
  sudo mkfs.ext4 -q -F "$device"
  sudo mkdir -p "$WORK"
  sudo mount -o noatime "$device" "$WORK"
  sudo chown "$(id -u):$(id -g)" "$WORK"
fi
mkdir -p "$DOWNLOADS" "$TOOLS" "$WORK/bin"

# Fetch every pinned download.
fetch "https://static.rust-lang.org/rustup/archive/$RUSTUP_VERSION/x86_64-unknown-linux-gnu/rustup-init" \
  "rustup-init-$RUSTUP_VERSION" "$RUSTUP_SHA256"
fetch "https://go.dev/dl/go$GO_VERSION.linux-amd64.tar.gz" "go$GO_VERSION.tar.gz" "$GO_SHA256"
fetch "https://github.com/protocolbuffers/protobuf/releases/download/v$PROTOC_VERSION/protoc-$PROTOC_VERSION-linux-x86_64.zip" \
  "protoc-$PROTOC_VERSION.zip" "$PROTOC_SHA256"
fetch "https://github.com/etcd-io/etcd/releases/download/v$ETCD_VERSION/etcd-v$ETCD_VERSION-linux-amd64.tar.gz" \
  "etcd-$ETCD_VERSION.tar.gz" "$ETCD_SHA256"
fetch "https://ftp.postgresql.org/pub/source/v$POSTGRES_VERSION/postgresql-$POSTGRES_VERSION.tar.bz2" \
  "postgresql-$POSTGRES_VERSION.tar.bz2" "$POSTGRES_SHA256"

# Install rustup with no default toolchain. Each build names its own in
# rust-toolchain.toml.
chmod +x "$DOWNLOADS/rustup-init-$RUSTUP_VERSION"
"$DOWNLOADS/rustup-init-$RUSTUP_VERSION" -y -q --no-modify-path --default-toolchain none

# Unpack Go, protoc and etcd.
rm -rf "$TOOLS/go" "$TOOLS/protoc"
tar -C "$TOOLS" -xzf "$DOWNLOADS/go$GO_VERSION.tar.gz"
unzip -q -o "$DOWNLOADS/protoc-$PROTOC_VERSION.zip" -d "$TOOLS/protoc"
tar -C "$WORK/bin" --strip-components=1 -xzf "$DOWNLOADS/etcd-$ETCD_VERSION.tar.gz" \
  "etcd-v$ETCD_VERSION-linux-amd64/etcd" "etcd-v$ETCD_VERSION-linux-amd64/etcdctl"

# Build Postgres from its release tarball into $TOOLS/postgres, without the
# optional libraries no workload uses.
rm -rf "$TOOLS/postgres-src" "$TOOLS/postgres"
mkdir -p "$TOOLS/postgres-src"
tar -C "$TOOLS/postgres-src" --strip-components=1 -xjf "$DOWNLOADS/postgresql-$POSTGRES_VERSION.tar.bz2"
(cd "$TOOLS/postgres-src" \
  && ./configure --quiet --prefix="$TOOLS/postgres" --without-icu --without-readline \
  && make -s -j"$(nproc)" install > /dev/null)
rm -rf "$TOOLS/postgres-src"
