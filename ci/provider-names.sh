#!/bin/sh
# Fail when Drover's code names a cloud provider, which only an adapter outside this repo may know (#335).
set -eu

if [ "$#" -lt 2 ]; then
    echo "usage: $0 <folder> <provider name>..." >&2
    exit 2
fi
folder=$1
shift

if [ -z "$(find "$folder" -name '*.rs' -type f | head -n 1)" ]; then
    echo "$folder has no Rust files: is the folder right?" >&2
    exit 2
fi
found=0
for name in "$@"; do
    # Test files are left out: their fake machines may have any name. grep exits 1 for no match and 2 for an error.
    code=0
    grep -rIinF --exclude-dir=tests --exclude='*tests.rs' -e "$name" "$folder" || code=$?
    case $code in
    0) found=1 ;;
    1) ;;
    *)
        echo "$folder: could not read every file, so the names are unknown" >&2
        exit 2
        ;;
    esac
done
[ "$found" -eq 0 ] || exit 1
echo "$folder names no provider ($*)"
