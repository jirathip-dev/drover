#!/bin/sh
# Run drover-laws Kani proofs at deep bounds (NAME=16, UPDATES=4, VERDICTS=8, STAGES=3).
# Derives per-loop CBMC unwind bounds from the compiled GOTO program so stage (<=3) and
# update (<=4) loops do not unwind to the verdict limit (9) and OOM CI runners.
# Unwinding assertions remain enabled: if any deep bound in proofs/mod.rs grows, CBMC fails loudly.
set -eu

if [ "$#" -lt 1 ]; then
    echo "usage: $0 <path-to-cargo-kani> [extra kani args...]" >&2
    exit 2
fi

kani=$1
shift
cbmc=$(dirname "$kani")/cbmc
target_dir=${CARGO_TARGET_DIR:-target}

"$kani" kani -p drover-laws --features deep --only-codegen

# Pick the newest compiled merge_head GOTO binary (portable across BSD/GNU without xargs -r).
# shellcheck disable=SC2012
out=$(ls -t "$target_dir"/kani/*/debug/build/drover-laws/*/out/*only_at_a_passed_head.out 2>/dev/null | head -n 1 || true)
if [ -z "$out" ] || [ ! -f "$out" ]; then
    echo "laws-deep: could not locate generated merge_head GOTO binary under $target_dir/kani" >&2
    exit 1
fi

# Map stage (<=3 -> 4) and update (<=4 -> 5) loops by demangled function name, independent of crate hash.
extra=$(
    "$cbmc" --show-loops "$out" | awk -v out="$out" '
        /^Loop / {
            id = $2
            sub(/:$/, "", id)
            next
        }
        id != "" && /function / {
            fn = $0
            sub(/^.*function /, "", fn)
            if (fn == "merge::reviewed_carried" || fn == "merge::reviewed_at_head" || fn == "proofs::merge_head::law") {
                printf ",%s:4", id
                found++
            } else if (fn == "merge::nearest_update" || fn == "proofs::merge_head::nearest") {
                printf ",%s:5", id
                found++
            }
            id = ""
        }
        END {
            if (found != 5) {
                printf "laws-deep: expected 5 stage/update loops in %s, found %d\n", out, found > "/dev/stderr"
                exit 1
            }
        }
    '
)

exec "$kani" kani -p drover-laws --features deep --solver minisat "$@" \
    -Z unstable-options --cbmc-args --unwindset "memcmp.0:17${extra}"
