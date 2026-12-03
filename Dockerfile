# syntax=docker/dockerfile:1
#
# Build and test bf2-storage with no Rust toolchain on the host -- the same
# setup as bf2-tool. `make check` runs the gates CI will run.
#
# Pinned to $BUILDPLATFORM: cross-compilation to the DPU's aarch64 is handled
# explicitly below, so this must never run under emulation.

FROM --platform=$BUILDPLATFORM rust:slim AS base

ENV DEBIAN_FRONTEND=noninteractive \
    CARGO_HOME=/cargo \
    CARGO_TERM_COLOR=never

# binutils for readelf (the static assertion), file for the build's own report,
# and the aarch64 cross toolchain. libc6-dev-arm64-cross is named explicitly:
# it carries the aarch64 libc.a, without which the static link fails under
# --no-install-recommends.
#
# libibverbs-dev, for both architectures, carries rdma-core as static libraries
# (libibverbs.a, libmlx5.a) plus libnl's; build.rs links them into the binary,
# so the DPU needs no rdma-core installed.
RUN dpkg --add-architecture arm64 && \
    apt-get update && \
    apt-get install -y --no-install-recommends \
        binutils file gcc-aarch64-linux-gnu libc6-dev-arm64-cross \
        libibverbs-dev libibverbs-dev:arm64 && \
    rm -rf /var/lib/apt/lists/*

RUN rustup target add aarch64-unknown-linux-gnu

WORKDIR /src
# Cargo.lock pins every dependency; --locked makes a build fail rather than
# quietly resolve something newer than what was reviewed and tested.
COPY Cargo.toml Cargo.lock build.rs ./
COPY scripts/ ./scripts/
COPY examples/ ./examples/
COPY src/ ./src/

# The cargo registry and target dir live in build caches, so an incremental
# rebuild after a one-line edit takes seconds.
FROM base AS build
ARG TARGET=aarch64-unknown-linux-gnu
RUN --mount=type=cache,id=bf2-storage-cargo,target=/cargo \
    --mount=type=cache,id=bf2-storage-target,target=/src/target \
    set -eu; \
    ./scripts/build.sh "$TARGET"; \
    ./scripts/assert-static.sh "target/$TARGET/release/bf2-storage"; \
    install -D -m 0755 "target/$TARGET/release/bf2-storage" /out/bf2-storage

# Tests run natively, never cross-compiled, so they can actually execute.
FROM base AS test
RUN --mount=type=cache,id=bf2-storage-cargo,target=/cargo \
    --mount=type=cache,id=bf2-storage-target,target=/src/target \
    cargo test --release --locked

FROM scratch AS artifact
COPY --from=build /out/bf2-storage /bf2-storage
