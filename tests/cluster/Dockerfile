FROM --platform=$BUILDPLATFORM rust:1.100-bookworm AS build
ARG BUILDARCH
RUN set -eu; \
    set -- protobuf-compiler; \
    if [ "$BUILDARCH" != amd64 ]; then set -- "$@" g++-x86-64-linux-gnu; fi; \
    apt-get update && apt-get install -y --no-install-recommends "$@" \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
# The toolchain rust-toolchain.toml pins, in its own layer so source edits reuse it.
COPY rust-toolchain.toml .
RUN rustup toolchain install && rustup target add x86_64-unknown-linux-gnu
COPY . .
# No target cache mount: cargo trusts file mtimes, and trees synced from different
# worktrees share mtimes, so a shared target served one tree's build to another.
RUN --mount=type=cache,id=basisdb-cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    set -eu; \
    linker=cc; strip_binary=strip; \
    if [ "$BUILDARCH" != amd64 ]; then \
        linker=x86_64-linux-gnu-gcc; strip_binary=x86_64-linux-gnu-strip; \
    fi; \
    target=x86_64-unknown-linux-gnu; \
    cargo build --locked --release --bin bdb --features antithesis \
        --target "$target" --config 'profile.release.debug = true' \
        --config "target.$target.linker = \"$linker\"" \
        --config "target.$target.rustflags = [\
          \"-Ccodegen-units=1\", \"-Cpasses=sancov-module\", \
          \"-Cllvm-args=-sanitizer-coverage-level=3\", \
          \"-Cllvm-args=-sanitizer-coverage-trace-pc-guard\", \
          \"-Cllvm-args=-sanitizer-coverage-pc-table\", \"-Clink-args=-Wl,--build-id\"]" \
    && mkdir /symbols \
    && cp "target/$target/release/bdb" /symbols/bdb \
    && nm /symbols/bdb | grep ' T antithesis_load_libvoidstar$' \
    && readelf -WS /symbols/bdb | grep __sancov_guards \
    && readelf -WS /symbols/bdb | grep __sancov_pcs \
    && readelf -WS /symbols/bdb | grep '\.debug_info' \
    && "$strip_binary" -o /usr/local/bin/bdb /symbols/bdb

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl jq \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /symbols /symbols
COPY --from=build /usr/local/bin/bdb /usr/local/bin/
COPY --chmod=755 tests/cluster/start-node.sh /usr/local/bin/start-node
ENTRYPOINT ["bdb", "start", "--config", "/etc/basisdb.toml"]
