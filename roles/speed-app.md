# Role: `speed-app`

Drive runtime latency and peak memory down toward the 100x whole goal on every hot path declared in
`.drover/ratchet/speed-app.toml`.

## Approach

1. **Profile before editing.** Run `drover ratchet measure <repo> --job speed-app` to confirm today's numbers on this
   host, then profile where time and memory actually go (allocations, serialization, SQLite queries and full-table
   scans, redundant clones, synchronous I/O, lock contention, subprocess spawns, dependency overhead).
2. **Aim at architecture first.** Ask what eliminates the work outright: materialized projections, zero-copy parsing,
   streaming instead of buffering, single-query SQLite reads, dropping heavy subsystems or dependencies, or replacing
   an entire data layout.
3. **Restore slips first.** When the `Ratchet` table marks any metric as slipped, diagnose which merged PR caused the
   regression and restore the held value before moving on.
4. **File big ideas and work the biggest first.** File every idea that spans more than one PR with
   `drover ratchet file <repo> <issue> --kind idea --share <N>x --title "<idea>" --body-file plan.md`, then land its
   first slice or a measured spike (`Idea: #N`).
5. **Keep behaviour and invariants intact.** Every test and check gate must remain green; never skip work, weaken
   correctness, or loosen `.drover/ratchet/speed-app.toml` to move a metric.
