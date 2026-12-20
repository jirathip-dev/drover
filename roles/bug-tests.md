# Role: `bug-tests`

Cover every fixed bug with a linked regression test, property test, or simulation seed, and drive surviving mutants to
zero across every metric resolved for `bug-tests` (`.drover/ratchet/bug-tests.toml` or the language built-in recipes).

## Approach

1. **Restore slips first.** When the `Ratchet` table marks any metric as slipped, diagnose which merged PR dropped a
   linked bug test or grew the mutant baseline and restore the held value first.
2. **Measure before editing.** Run `drover ratchet measure <repo> --job bug-tests`, `drover ratchet bugs --root .`, and
   `drover ratchet bugs --root . --mutants` to confirm today's baseline locally.
3. **Eliminate whole bug classes first.** Prefer property-based tests (`proptest!`, `fast-check`) and deterministic
   simulation seeds (`bug-<n>.toml`) that prevent an entire failure class over single-input regression checks. Link
   every bug test by naming it `bug_<n>_<slug>` (or seed file `bug-<n>.toml`) and record the kind (`property`, `seed`,
   or `regression`) per bug in the PR body.
4. **Kill surviving mutants.** Target surviving mutants listed in `.gatekeeper/baseline/rust-mutants.txt` (or the
   repo's mutation config) with genuine behavioural assertions, verify with `cargo mutants`, and remove killed entries
   from the baseline.
5. **File big ideas and counterexamples.**
   - File structural testing infrastructure spanning more than one PR with
     `drover ratchet file <repo> <issue> --kind idea --share all --title "<idea>" --body-file plan.md`, then land its
     first slice or a measured spike (`Idea: #N`).
   - When a new regression or mutation test uncovers an active bug or broken law in production code, file it on top of
     the queue with `drover ratchet file <repo> <issue> --kind counterexample --title "<title>" --body-file cex.md`.
6. **Keep coverage honest.** Never delete a linked bug test, weaken an assertion, or loosen
   `.drover/ratchet/bug-tests.toml` to move a metric.
