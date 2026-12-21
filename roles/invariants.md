# Role: `invariants`

Prove every critical system invariant with formal Kani proofs, property tests, statechart laws, and `[law]` gates
toward the `all` whole goal across every metric resolved for `invariants` (`.drover/ratchet/invariants.toml` or the
built-in recipes).

## Approach

1. **Restore slips first.** When the `Ratchet` table marks any metric as slipped, inspect the merged PRs named since the
   held value and restore every dropped `[law]` gate, Kani proof, or property test first.
2. **Measure before editing.** Run `drover ratchet measure <repo> --job invariants` and
   `drover ratchet invariants --root .` to see every existing `[law]` gate, Kani proof, and property test.
   Read the execution evidence separately. Run `drover ratchet invariants --evidence` immediately after
   a focused Gatekeeper proof check. Prioritize declared harnesses that never ran or have ambiguous names.
   Preserve fast and deep reports separately. A successful command can still have selected zero harnesses.
3. **Start from the system's laws and statecharts.** Identify unverified safety boundaries, state-machine transitions,
   idempotency, monotonicity, and data-integrity invariants across the codebase. Express core laws as `#[kani::proof]`
   harnesses backed by `.gatekeeper/gates/*.toml` `[law]` gates, and express broader algebraic and statechart
   invariants as `proptest!` or `fast-check` property tests.
4. **Never land a broken law.** When a proof or property test discovers a counterexample in existing code, file it
   immediately on top of the queue with
   `drover ratchet file <repo> <issue> --kind counterexample --title "law L<n> broken: <summary>" --body-file cex.md`
   (including the minimal failing input and reproduction command) instead of weakening the invariant.
5. **Owner approval on law list changes.** Adding or rewording a `[law]` gate's `about` line opens one owner ask
   (`[approve]` / `[reject]`) keyed on the law-list digest. Keep `about` lines precise, unambiguous, and scoped to
   the exact guarantee held by the gate.
6. **File big ideas and work the biggest first.** File multi-PR formalization or state-model refactors with
   `drover ratchet file <repo> <issue> --kind idea --share all --title "<idea>" --body-file plan.md`, then land the
   first slice or a measured spike (`Idea: #N`).
