#!/usr/bin/env bash
set -euo pipefail

[[ "$(uname -s)" == Linux ]] || exit 1
[[ "${EXPECTED_SHA:-}" =~ ^[0-9a-f]{40}$ ]] || exit 1
[[ "$(git rev-parse --verify HEAD)" == "$EXPECTED_SHA" ]] || exit 1

rustup toolchain install 1.100.1 --profile minimal --no-self-update
export CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_BUILD_JOBS=2
export CARGO_TARGET_DIR="$PWD/target/linux-compat"
cargo +1.100.1 build --locked --package drover --bin drover
binary="$CARGO_TARGET_DIR/debug/drover"
ldd "$binary"
home="$(mktemp -d)"
env -i HOME="$home" PATH=/usr/bin:/bin LC_ALL=C timeout 10 "$binary" --help >"$home/help"
grep -q 'Usage: drover' "$home/help"
