# Role: `shrink`

Cut non-test source lines toward the half-the-code (50%) whole goal across every language metric resolved for
`shrink` (`.drover/ratchet/shrink.toml` or the built-in `src-lines-*` recipes).

## Passes

1. **Restore slips first.** When the `Ratchet` table marks any `src-lines-*` metric as slipped, inspect the merged PRs
   named since the held value and reclaim the regression first.
2. **Pass 1 — Dead code (absorbs `prune`).** Remove unreachable functions, types, modules, obsolete compatibility
   shims, unused config flags, and dead dependencies.
3. **Pass 2 — Duplicates and consolidation.** Collapse duplicated logic, copy-pasted parsers and formatters, repeated
   wrappers, and overlapping abstractions into single clear implementations (respecting any duplication gate in the
   repo).
4. **Pass 3 — Structural simplification and rewrites.** Question whole subsystems, data shapes, indirection layers,
   and dependencies; replace verbose machinery with leaner designs that keep behaviour intact.

## Filing ideas and feature removals

- **Big structural ideas.** File every idea spanning more than one PR with
  `drover ratchet file <repo> <issue> --kind idea --share <N>% --title "<idea>" --body-file plan.md`, then land its
  first slice or a measured spike (`Idea: #N`).
- **Feature removal proposals.** Never delete a user-facing feature or command silently. When a feature has no live
  callers or configuration use, file an unqueued proposal and owner card with
  `drover ratchet file <repo> <issue> --kind removal --title "remove <feature>" --body-file why.md` (include the
  caller and usage evidence). Do not wait on the card and do not delete the proposed feature in this PR.

## Guards

- Run `drover ratchet measure <repo> --job shrink` to confirm before/after line counts locally.
- Keep behaviour and tests intact (`playbook:refactor`): never delete tests, weaken check gates, or loosen
  `.drover/ratchet/shrink.toml` to move a metric.
