#!/bin/sh
# Build the static bf2-storage binary for one target.
#
# `make build` calls this inside Docker (and CI will call it on a runner), so
# the two builds cannot drift apart.
#
# Statically linked against glibc, as bf2-tool is: the daemon opens files,
# does ioctls and (soon) talks to the RDMA stack -- no NSS lookups that would
# need dlopen. When rdma-core arrives it is linked statically too (Debian's
# libibverbs-dev ships libibverbs.a and libmlx5.a); if that ever stops being
# possible, assert-static.sh is the place that will say so.
set -eu

target="${1:-aarch64-unknown-linux-gnu}"

RUSTFLAGS="-C target-feature=+crt-static"
case "$target" in
    # Cross builds need the matching linker; the native build uses cc.
    aarch64-unknown-linux-gnu) RUSTFLAGS="$RUSTFLAGS -C linker=aarch64-linux-gnu-gcc" ;;
esac
export RUSTFLAGS

echo "==> building $target with RUSTFLAGS=$RUSTFLAGS"
cargo build --release --locked --target "$target"

bin="target/$target/release/bf2-storage"
command -v file >/dev/null 2>&1 && file "$bin"
echo "$bin"
