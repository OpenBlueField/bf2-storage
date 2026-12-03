#!/bin/sh
# Fail unless the given binary is genuinely static.
#
# The point of this tool is a binary that links nothing at runtime, so a build
# that quietly produces a dynamic one should not ship.
#
# Uses readelf rather than ldd: ldd cannot inspect a foreign-architecture binary
# and reports "not a dynamic executable" for the aarch64 build whether or not it
# is static, which would make the check pass by accident.
set -eu

bin="${1:?usage: assert-static.sh <binary>}"

interp=$(readelf -lW "$bin" | grep -c INTERP || true)
needed=$(readelf -dW "$bin" 2>/dev/null | grep -c NEEDED || true)

if [ "$interp" != 0 ] || [ "$needed" != 0 ]; then
    echo "ERROR: $bin has runtime dependencies; it must be static" >&2
    echo "       (PT_INTERP=$interp DT_NEEDED=$needed)" >&2
    readelf -lWd "$bin" >&2
    exit 1
fi

echo "static: confirmed (no PT_INTERP, no DT_NEEDED)"
