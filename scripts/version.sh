#!/bin/sh
# Print the package version from Cargo.toml.
#
# This is the single source of truth: it is what `bf2-storage --version` reports
# (via CARGO_PKG_VERSION) and what a release tag must agree with. scripts/
# release.sh and the release job both read it from here so there is one
# definition of "the version".
#
# It reads the `version` key inside [package] specifically -- a naive grep also
# matches `libc = { version = "0.2", ... }` in [dependencies].
set -eu

cd "$(dirname "$0")/.."

version=$(awk -F'"' '
    /^\[/                                             { section = $0 }
    section == "[package]" && /^version[[:space:]]*=/ { print $2; exit }
' Cargo.toml)

if [ -z "$version" ]; then
    echo "ERROR: no version found in [package] of Cargo.toml" >&2
    exit 1
fi

echo "$version"
