#!/bin/sh
# Rebuild .drover/arch-baseline.txt in the middle of a merge, as Drover's `resolve_cmd` for this repo (#508).
set -eu

list=.drover/arch-baseline.txt
cd "$(git rev-parse --show-toplevel)"

conflicts=$(git diff --name-only --diff-filter=U)
if [ "$conflicts" != "$list" ]; then
    echo "only a conflict in $list alone can be rebuilt, these files conflict:" >&2
    echo "${conflicts:-none}" >&2
    exit 1
fi

# The rebuild only lowers numbers, so it starts from the list of the branch that is merged in. A file that is
# longer than on that branch is then refused, also when the PR's own list has a higher number.
git show "MERGE_HEAD:$list" >"$list"
./.gatekeeper/run baseline core/arch
git add "$list"
