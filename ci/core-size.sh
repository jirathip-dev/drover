#!/bin/sh
# Fail when the Rust lines of a crate, tests included, pass its limit (#336).
set -eu

if [ "$#" -ne 2 ]; then
    echo "usage: $0 <crate folder> <most lines>" >&2
    exit 2
fi

# awk counts a last line that has no newline, and find fails when it or awk cannot read something.
if ! counts=$(find "$1" -name '*.rs' -type f -exec awk 'END { print NR }' {} +); then
    echo "$1: could not read every Rust file, so the size is unknown" >&2
    exit 2
fi
lines=0
for count in $counts; do
    lines=$((lines + count))
done
if [ "$lines" -eq 0 ]; then
    echo "$1 has no Rust lines: is the folder right?" >&2
    exit 2
fi
echo "$1: $lines lines of Rust, limit $2"
[ "$lines" -le "$2" ]
