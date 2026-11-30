# BasisDB's bdb binary on a slim Debian base.
FROM rust:1.100-bookworm AS build
RUN apt-get update && apt-get install -y --no-install-recommends protobuf-compiler \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
# The toolchain rust-toolchain.toml pins, in its own layer so source edits reuse it.
COPY rust-toolchain.toml .
RUN rustup toolchain install
COPY . .
RUN cargo build --locked --release --bin bdb && cp target/release/bdb /usr/local/bin/bdb

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /usr/local/bin/bdb /usr/local/bin/bdb
VOLUME /data
EXPOSE 19090 19091
ENTRYPOINT ["bdb"]
CMD ["start", "--config", "/etc/basisdb/node.toml"]
