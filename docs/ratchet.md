# Ratchet jobs

A ratchet job is a weekly job with a number drover measures and that may only improve: speed, src lines, bugs
covered, invariants checked. This is slice S1 of [the ADR](architecture/ratchet-jobs/README.md): the recipe
loader, the measurements, the held values, the `ratchet` check part, its refusals, `drover ratchet` and the shared
role prompt. The jobs themselves (`speed-app`, `speed-build`, `shrink`, `bug-tests`, `invariants`) and their
built-in recipes come in S4–S8.

## Turning one on

A ratchet job is a configured job with `ratchet = true`, named after one of the five jobs:

```toml
[repo.drover.job.speed-app]
interval_secs = 604800
ratchet = true
playbook = "perf"            # or "refactor"; the mark on the issue it files
prompt = "Make the drive pass, status and serve 100x faster."
```

Each run:

1. skips, reporting `its issue #N is open`, while the issue it filed last is still in the queue;
2. resolves the recipe in its job worktree at the integration head. With none it **skips quietly**: it logs one
   `job-skipped` event per changed reason and files nothing, and `drover ratchet ls` shows `skip: <why>`;
3. measures each metric at the head and records it against the held value: `ratchet-seeded` (first value, or
   another host), `ratchet-slipped` (worse past the band; restoring it is the issue's first task, and the issue
   names the PRs merged since), or nothing (held);
4. files `<job>: <repo> week of <monday>`, labelled `ratchet` and `playbook:<x>`, queued at the end. Its body is
   `roles/ratchet.md`, the `Ratchet` table of held values, the job's whole goal and its `prompt`.

`ratchet_measure_max_minutes` on the repo (default 30) caps one measure run; a metric's `budget_secs` is capped by it.
`ratchet_check_max_minutes` (default 60) caps all of one PR check's measure runs together: a run gets what is left
when that is less than its budget, and past it the part fails naming the key. A measure's leftover children are
killed when it exits.

## Recipes

`.drover/ratchet/<job>.toml` in the repo is used whole. Without it, drover's built-ins for each detected language
(`Cargo.toml` rust, `package.json` ts, `Package.swift` swift, `pyproject.toml` python, `go.mod` go) plus the job's
`any` recipe apply. With neither, the job skips.

```toml
[[metric]]
name = "status-ms"           # [a-z0-9-], unique in the job
unit = "ms"
better = "lower"             # or "higher"
measure = "{drover} bench status --ms"   # sh in the checkout; its last stdout line is one number
runs = 7                     # 1 for a count; at least 5 for a timing
noise_pct = 5                # 0 for a count
guard = "run"                # "pr": checked on every PR touching `paths`
paths = []
budget_secs = 300
```

A bad recipe fails at load, naming the file and metric: `runs < 5` with `noise_pct > 0`, `guard = "pr"` without
`paths`, a duplicate name, or a `{` placeholder other than `{drover}`.

## The `ratchet` check part

After a PR's check command passes, at the same head, drover runs the part when the PR is a ratchet job's issue,
names an idea (`Idea: #N`), is an idea's own issue, or touches a `guard = "pr"` metric's `paths`. It checks out the
PR's merge base beside the head (`<worktree>-ratchet-base`), reads each recipe **at the base** (a PR can't loosen
the recipe it is judged by), and runs each metric `runs` times interleaved, base then head. Each metric's medians
and band (`max(noise_pct, base IQR / median)`) are a `ratchet-row` event; a rerun at the same trees reuses it.

A refusal makes the check red, so it comes back as an ordinary fix round with the refusal in its findings:

| Refusal | When |
|---|---|
| `RATCHET_WORSE` | a metric is past its band in the wrong direction (any PR the part runs on) |
| `RATCHET_FLAT` | a ratchet job's PR moved no metric past its band and names no idea, or names one that isn't a filed idea of this repo |
| `RATCHET_AIM` | a ratchet job's PR has no valid `Whole goal:` line (below) |
| `NO_BASELINE` | a `playbook = "perf"` job's PR has no ratchet row at its head |

A PR naming `Idea: #N` may leave every metric flat; it is still never allowed worse. When a PR merges, each metric
whose row was better moves its held value (`ratchet-moved`), and an `Idea: #N` link records a `ratchet-slice`, which
marks the idea started.

## The PR body

A ratchet job's PR carries:

```markdown
## Biggest idea
Whole goal: #3321 (drive: projections in state.db; with #3322 the 100x)
Idea: #3321. This PR: slice 1, the projection table.
```

`Whole goal:` names an idea filed for this job whose share reaches the whole goal: 100x for speed (alone, or times
the companion ideas named on the line), 50% of the code for shrink, `all` for bug-tests and invariants. It must be
started (a lane ran for it, or a slice merged) unless this PR is its slice. Or it says `Whole goal: not possible:`
followed by a fenced command and its fenced output.

## `drover ratchet`

```sh
drover ratchet ls drover                                     # each ratchet job: its skip line or held values
drover ratchet measure drover --job speed-app --metric status-ms   # a lane's own before/after; records nothing
drover ratchet file drover 3320 --kind idea --share 40x --title "drive: projections in state.db" --body-file plan.md
```

`file` works only from an issue a ratchet job filed. It files the idea with the repo's architect label, queues it,
and records `ratchet-filed`. Ideas of 10x or more (half the code, or `all`) go ahead of every other queued idea, the
rest after them; each group is ordered by share, biggest first. Other queue entries keep their places.

## Setup gaps and the daily `setup` job (S2)

Every repo convention path (`.drover/`, `.gatekeeper/`, `.agents/`) is declared once in `crates/core/needs/*.toml`
and collected by `crates/core/build.rs` into the `Need` enum and `needs::path(Need)`. A unit test enforces that no
non-test code in `crates/core/src/` names those paths literally outside `needs.rs`.

`drover setup scan <repo>` (and the built-in daily `setup` job) evaluates each applicable need, checks configured
ratchet jobs' recipes, and runs `<tool> setup --json` on declared tools (`gatekeeper`, `shed`, plus any tools in
`.agents/tools.toml`). It records one `setup-scanned` event holding the full gap list.

- Required repo gaps file `setup: <repo> <id>` once (deduped by open issue title/marker, queued at end).
- Required tool gaps (`scope = "tool"`) route to the tool's attached fleet (`setup: <tool-fleet> <tool>:<id>`), so
  multiple callers keep a single issue. Unattached tools are listed on `/api/v1/setup` and `drover setup ls` only.
- With `close_gone = true` (the `setup` default), a gap that disappears on a later scan comments `gap fixed at <sha7>`,
  closes the issue, and logs a `gap-closed` event.
- `GET /api/v1/setup`, `drover setup ls`, `drover ratchet setup`, and `drover doctor` read the latest stored
  `setup-scanned` events without touching git or spawning subprocesses.

```sh
drover setup scan drover --items                             # scan checkout and print fileable JSONL items
drover setup ls --repo drover                                # read-only view from last setup-scanned event
drover ratchet setup --repo drover                           # same read-only view (or pass --scan / --items)
```

## Not yet in S1–S2

The Setup UI screen (S3), each job's file, prompt and built-in recipe (S4–S8), `--kind removal` and
`--kind counterexample`, `RATCHET_LANE`, and the network leg (S9).
