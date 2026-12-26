# ratchet-jobs: weekly goal jobs whose number may only improve (#3213)

## Summary

Decision: five weekly built-in jobs (speed-app, speed-build, shrink, bug-tests, invariants), each with a number drover measures itself, A/B in the PR's check, and keeps per fleet in the event log; a job PR that worsens a number never merges, and one that improves nothing merges only as a slice or spike of a filed idea issue it names. Every run aims at the whole goal (100x, half the code, every bug, every invariant): it must name an idea that would reach it alone, biggest ideas are queued first, and a checked PR-body line enforces it. A repo file `.drover/ratchet/<job>.toml` (else drover's built-in recipe for the repo's language) says how to measure; with neither the job skips quietly. Gaps: every feature declares what it needs in one collected folder; a daily `setup` job files each gap once and closes it when fixed; tools add their own gaps through `<tool> setup --json`.
Slices: S1 ratchet and recipe core, S2 gap registry and `setup` job, S3 Setup screen (design first), S4 speed-app, S5 speed-build, S6 shrink (absorbs prune), S7 bug-tests, S8 invariants, S9 speed-app's network leg (#3214: HAR capture in verify and explore, unsafe requests filed as repro bugs).
Open questions: none. The owner accepted (q6844) that src lines gate only shrink's own PRs; a slip is restored by the next run.

Read on staging `cc8581428`. No product code here.

| File | What |
|---|---|
| this page | the callers first, the design on one screen |
| [adr.md](adr.md) | question, options, decision, consequences, backlog map, slices, `arch.toml` lines |
| [shapes.md](shapes.md) | recipe, metric, gap, tool line, events, refusals, as types |
| [boundaries.md](boundaries.md) | which module calls which, the three statecharts |

## The callers, sketched first

### A repo opts into a speed metric: one file

```toml
# .drover/ratchet/speed-app.toml   (drover's own; S4)
[[metric]]
name = "idle-pass-mem"          # #3211's number: the first seed
unit = "MB"
better = "lower"
measure = "cargo run --release -q -p drover-bench -- idle-pass --peak-mb"   # last stdout line: one number
runs = 5
noise_pct = 3
guard = "run"                   # "pr": every PR's check; "run": the job's own PRs and its weekly run

[[metric]]
name = "status-ms"
unit = "ms"
better = "lower"
measure = "cargo run --release -q -p drover-bench -- status --ms"
runs = 7
noise_pct = 5
guard = "run"
```

No file and no built-in recipe for its language: `drover job drover` shows the job with one line and files nothing.

```
speed-app    7d   skip: no recipe for rust (add .drover/ratchet/speed-app.toml)
shrink       7d   last 2026-12-14  next 2026-12-21  src-lines-rust 96,412 (was 101,980)
setup        1d   last 2026-12-16  3 gaps open (#3301 #3302 #3305)
```

### `tick`: nothing new; the jobs step runs them

A ratchet job is an ordinary `roles/jobs/<job>.toml` entry with two new keys:

```toml
# roles/jobs/shrink.toml
every = "7d"
ratchet = true                  # its recipe resolves first; no recipe is a quiet skip
playbook = "refactor"           # #2340's key: perf | refactor
title = "shrink: {fleet} week of {monday}"
role = "shrink"
queue = "end"
empty = "no step this week"
body = """{ratchet}
..."""                          # {ratchet}: each metric's held value, today's head, any slip
```

`jobs::run` asks `ratchet::recipe::resolve` before the check; `Skip(why)` logs `job-skipped` once per reason.

### The lane: aims for the whole goal, files what it can't land

```sh
drover ratchet measure drover --metric idle-pass-mem          # its own before/after, any time
drover ratchet file drover 3320 --kind idea --share 40x --title "drive: projections in state.db" --body-file plan.md
drover ratchet file drover 3320 --kind idea --share 3x --title "status: one query" --body-file plan2.md
drover ratchet file drover 3320 --kind removal --title "remove the legacy phone page" --body-file why.md
drover ratchet file drover 3330 --kind counterexample --title "L2 broken by pure update" --body-file cex.md
```

`idea` queues an `--architect` issue by its share: one reaching the whole goal (≥ 10x, ≥ 50% of the code, `all`) goes before every other queued idea, the rest after, biggest first; `removal` files an unqueued proposal plus one owner card; `counterexample` queues a `--repro` bug on top at once.

### The check and the merge

The head's check gets a `ratchet` part (a heavy slot, `quiet-host`): it builds base and head, runs each metric interleaved, and records a row per metric. `drover merge` reads the rows:

```
REFUSED RATCHET_WORSE: idle-pass-mem 9.8 → 11.2 MB (+14%, band 3%)
REFUSED RATCHET_FLAT: shrink's PR moved no metric past its band (src-lines-rust 96,412 → 96,410)
  and names no idea: a slice or spike of a filed idea says `Idea: #N` under `## Biggest idea`
```

A PR that lands the first slice of a big idea, or a measured spike for it, names the idea issue and may be flat:

```markdown
## Biggest idea
Whole goal: #3321 (drive: projections in state.db, est. 40x on drive-pass-ms; with #3322 the 100x)
Idea: #3321. This PR: slice 1, the projection table.
```

Every ratchet job's PR carries the `Whole goal:` line: a filed idea that reaches the goal alone, or `not possible:` with a fenced command and its numbers. A small win (no `Idea:` link) needs that idea started first. `turn done` refuses otherwise:

```
REFUSED RATCHET_AIM: `Whole goal: #3322` is a 3x idea; speed-app's goal is 100x (whole goal at >= 10x)
```

Flat passes, worse is still `RATCHET_WORSE`. `#3321` must be an idea `drover ratchet file` filed for this job.

### speed-app's network leg (S9, #3214)

A web repo adds one table to its speed-app recipe; verify and explore save one scrubbed HAR per screen:

```toml
[network]
capture = "pnpm exec playwright test e2e/screens --reporter=line"   # writes $DROVER_HAR_DIR/<screen>.har
slow_ms = 800
allow_hosts = ["api.example.dev", "cdn.example.dev"]
runs = 3
noise_pct = 2
```

The check's `ratchet` part runs `capture` at base and head and drover counts, per screen and in total:
`net-requests`, `net-bytes`, `net-dupes`, `net-slow`. An unsafe request found in any HAR (a token in a URL, a
loose cookie, `*` CORS with credentials, mixed content, a host off the allowlist) is filed by drover as a
`--repro` bug on top with the redacted entry as proof.

### Gaps: one daily job

```toml
# roles/jobs/setup.toml
every = "1d"
check = "{drover} setup scan {fleet} --items"
title = "setup: {fleet} {item}"
role = "impl"
queue = "end"
close_gone = true
```

```rust
// crates/base/needs/verify.toml declares it; code reads the path only through the registry
let recipe = needs::path(Need::VerifyRecipe);
```

A tool reports its own gaps; drover runs it in the integration checkout:

```
$ gatekeeper setup --json
{"gap":"no [law] gate names a holds file","fix":"add holds = [...] to each [law]","scope":"repo"}
{"gap":"cargo-mutants recipe needs `mutants` in setup","fix":"release gatekeeper with it","scope":"tool"}
```

`scope = "tool"` files once on gatekeeper's own fleet, however many repos report it.
