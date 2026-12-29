#!/bin/sh
# Run every test with a temp folder of its own and fail when one leaves something of Drover's in it (#429).
# A failing test must clean up too, so what is left is listed whether or not the tests pass.
set -eu

if [ "$#" -lt 1 ]; then
    echo "usage: $0 <cargo-nextest> [test filter...]" >&2
    exit 2
fi
nextest=$1
shift

# The checks of a lane use /tmp instead when this path is longer than 32 characters.
tmp=$(mktemp -d /tmp/leftovers.XXXXXX)
trap 'chmod -R u+rwX "$tmp"; rm -rf "$tmp"' EXIT

passed=0
TMPDIR=$tmp "$nextest" nextest run --workspace --no-fail-fast "$@" || passed=$?

left=$(find "$tmp" -mindepth 1 -maxdepth 1 \( -name 'drover-*' -o -name 'drv-*' \))
if [ -n "$left" ]; then
    echo "the tests left $(echo "$left" | wc -l | tr -d ' ') entries in the temp folder:" >&2
    echo "$left" | sed 's|.*/||' | sort >&2
    exit 1
fi
echo "the tests left nothing in the temp folder"
exit "$passed"
