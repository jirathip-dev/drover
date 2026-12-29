# Jobs

Jobs run on a timer per repo (`interval_secs`, 86400 by default). A job is due once that long has passed since
its last completed run (its last `job-<name>` event that is not an error). Non-ratchet runs that errored are retried
on the next tick; ratchet jobs wait their full interval after an error so a failing benchmark never loops every 15
minutes (`--force` still retries). `drover jobs ls` lists them; `drover jobs run [--force]` runs the due ones, and
`drover serve` does so on its own. Paused repos skip jobs unless `--force` is given.

## HTTP API

- `GET /api/v1/jobs` (optional `?repo=<name>`) returns every built-in, configured, and ratchet job across repos from
  the read-only SQLite connection (never blocked behind `drive()`): schedule (`interval_secs`, `last_run_at`,
  `next_run_at`, `due`), current `status` (`running` | `ok` | `error` | `skipped` | `never`), `last_summary`,
  `skip_reason`, live `active_lane` (`drv-<repo>-job-<name>`), `open_issue` (if a ratchet job has an open issue in the
  queue), and ratchet `metrics` (`{ name, value, prev_value, unit, better, slipped }`). Fails with `500` if Shed
  cannot list lanes rather than falling back to an empty list, and reports unconfirmed agent spawns as `error`.
  With `local_nightly = false` and a mirror whose `nightly` runs are watched, the `nightly` job shows the latest
  [trusted run](commands.md#trusted-nightly-runs) the mirror watch has seen: `last_run_at` is when it finished,
  `status` is `ok` or `failed`, `last_summary` reads `<owner/repo> run <id>: <conclusion> on <branch>`, and `source`
  is `"mirror"`. The job stays `enabled: false` and is never due. A local nightly that is running, or that was started
  by hand after that run, is shown instead, without `source`. Before the first watch pass, and when nothing is
  watched, the status stays `never`.
- `POST /api/v1/jobs/{repo}/{job}/run` (optional JSON body `{ "force": true, "actor": "http" }`) validates the repo
  and job (`404`), rejects a job whose lane or in-process run is already active or an agent job when `max_job_lanes` is
  full (`409`), surfaces Shed lane-listing failures (`500`), runs only that `(repo, job)` on a background task, returns
  `202 Accepted` immediately with `{ "ok": true, "repo", "job", "started": true }`, and notifies `/api/v1/stream` on
  start and actual completion (when an in-process job finishes, a spawn fails, or a spawned agent lane is harvested on
  exit, failure, or stall).

## Where jobs run

Each job runs in its own worktree, `<work_dir>/<repo>/job-<name>`, detached at `origin/<integration>`. A clean
job worktree moves to the latest integration head on each run, and jobs never share a checkout — config validation
rejects job names that collide after worktree sanitization (for example `lint.fast` and `lint_fast`) as well as
internal event names (`skipped`, `ratchet`, `harvest-failed`). `drover housekeep` keeps job worktrees between runs
and removes them only to stay under `worktree_budget_gb`. It never removes a worktree that a live lane or active
in-process job is using, and synchronizes worktree preparation against in-flight evictions.

## Agent job lanes

A job with a `prompt` and no `cmd` spawns an agent lane (`drv-<repo>-job-<name>`). At most `max_job_lanes` of them
run at once per repo (default 1). A due job past the cap reports `deferred` and stays due, so a later tick starts
it once a lane ends. A job whose previous lane is still running is never spawned again over it. If shed can't
list lanes, no job lane spawns that tick.

```toml
[repo.drover]
max_job_lanes = 2
```

Drive ticks, `drover jobs run` and `drover housekeep` close finished job lanes and reap stalled ones. Live job lanes
are fingerprinted on every pass: a job lane that stays empty past `min(stall_timeout_secs, 300)` seconds, or whose
output does not change for `stall_timeout_secs` seconds, is closed (`kill` + `rm`) so it never blocks `max_job_lanes`
indefinitely (`stall_timeout_secs = 0` turns stall reaping off). Each closed lane logs a `lane-ended` event with its
`job` name, the end of its output (`tail`), and `"reason": "stalled"` when reaped for stalling.

Job lanes inherit the repo's `agent`, `model`, `effort`, and active account unless overridden on the job table
(`agent`, `model`, `effort`).

## Ratchet jobs

A ratchet job is a weekly goal with a number drover measures and that may only improve. `speed-app`, `speed-build`,
and `shrink` are reserved built-in weekly ratchet jobs enabled on every repo by default (existing `[repo.<r>.job.<name>]`
tables override them key by key; setting a custom `cmd` on them fails config validation — rename the custom job or move
its measurement into `.drover/ratchet/<job>.toml`); any other `[repo.<r>.job.<name>]` with `ratchet = true` runs the
same loop. Each run files one issue instead of spawning a job lane, and skips quietly when no recipe applies. Failed
ratchet runs back off starting at 1 hour (doubling on consecutive errors up to 1 day, capped at the job's interval)
so broken builds do not re-benchmark every 15-minute tick yet transient failures retry without waiting a week. In
`drover serve`, ratchet jobs run on a separate serialized background loop (and HTTP/MCP `jobs run` returns `queued`
for due ratchet jobs immediately; `drover mcp` over stdio waits briefly for a queued background pass before exiting)
so long benchmarks never delay `nightly`, `rethink`, `hotspots`, or `setup`. A cross-process advisory lock next to
`state_db` (`drover.ratchet.lock`) also keeps `drover jobs run` and `drover serve` from benchmarking concurrently
(daemon ticks skip while held; CLI prints finished non-ratchet jobs and a wait notice on stderr before waiting). See
[ratchet.md](ratchet.md).

## Built-in jobs

| Job | Default | What it does |
|---|---|---|
| `nightly` | off (`local_nightly = true` turns it on) | Runs the full check on the integration branch; files a `bug` issue when it fails. |
| `rethink` | on, daily | Turns a run of bugs in one subsystem into one architect issue (below). |
| `hotspots` | on, weekly | Bundles high-churn or conflict-prone source files into at most one weekly summary issue per repo (below). |
| `setup` | on, daily (`close_gone = true`) | Scans declared feature needs (`crates/base/needs/*.toml`) and `<tool> setup --json`, files each required gap once into the backlog (`setup: <fleet> <item>`, never auto-queued), and auto-closes resolved gaps (`gap fixed at <sha7>`). On another repo's tracker the scanned repo's `private_names` are masked, and the close comment names neither that repo nor its commit. |
| `speed-app` | on, weekly (`ratchet`) | Runtime speed and memory ratchet ([ratchet.md](ratchet.md)); runs when `.drover/ratchet/speed-app.toml` is present and skips quietly otherwise. |
| `speed-build` | on, weekly (`ratchet`) | Build and test wall-clock ratchet ([ratchet.md](ratchet.md)); resolves a repo-owned `.drover/ratchet/<job>.toml` or built-in Rust (`Cargo.toml`), TS (`package.json`), and Swift (`Package.swift`) recipes, and skips quietly otherwise. |
| `shrink` | on, weekly (`ratchet`) | Cuts non-test source lines per detected language (absorbs retired `prune`; resolves a repo-owned `.drover/ratchet/<job>.toml` or built-in Rust/TS/Swift/Python/Go recipes, and skips quietly otherwise; see [ratchet.md](ratchet.md)). |
| `bug-tests` | on, weekly (`ratchet`) | Grows bug-linked tests/seeds and shrinks surviving mutants ([ratchet.md](ratchet.md)); resolves a repo-owned `.drover/ratchet/<job>.toml` or built-in Rust/TS recipes, and skips quietly otherwise. |
| `invariants` | on, weekly (`ratchet`) | Grows `[law]` gates, Kani proofs, and property tests ([ratchet.md](ratchet.md)); resolves a repo-owned `.drover/ratchet/<job>.toml` or built-in `any`/Rust/TS recipes, and skips quietly otherwise. |

A built-in job is overridden key by key under `[repo.<r>.job.<name>]`. Keys left out keep their defaults, and
`enabled = false` switches the job off (`close_gone = false` keeps resolved `setup` issues open; `close_gone = true`
on a custom `cmd` job reconciles `{item, report, fleet?}` JSONL lines on stdout):

```toml
[repo.drover.job.rethink]
enabled = false
```

## `rethink`

Small bugs in one area tend to land as one patch each, while the real problem is one broken invariant under all
of them. `rethink` notices the run and asks an architect for that invariant instead of the next patch.

### What counts

Over the last 14 days of the repo, each of these is one item:

- a **bug issue**: an issue labelled `bug` or `repro`, opened in the window (open or closed);
- a **follow-up line**: an unticked list line (`- [ ] …` or `- …`) on the repo's open `follow-ups: <repo>`
  digest issue, first seen by drover in the window. Drover records when it first sees each line, so on the first
  run every existing line counts as new.

An item already listed in a `rethink:` issue, open or closed, never counts again, so a merged rethink is not refiled
from its own closed children.

### Subsystems

An item's subsystems come from the repo paths it names: file paths with a directory and an extension, in the
issue title and body or the digest line, with any `:line`, `:line:col` or `#L12` dropped. URLs and absolute
paths are not repo paths.

| Path | Subsystem |
|---|---|
| `crates/queue/src/drive.rs` | `queue::drive` |
| `crates/hosts/src/github.rs` | `hosts` |
| `crates/laws/src/merge/tests.rs` (or any file under a crate's `tests/`) | `laws::tests` |
| `roles/ratchet.md` | `roles/ratchet.md` |

So a file under a crate's `src/` maps to `<crate>::<module>`, its first path part under `src/` without the
extension. Test files (under `tests/`, or named `tests.rs` or `*_test(s).rs`) are their crate's own `tests`
subsystem, never the module they test. Any other path maps to its first two path parts. An item that names
several subsystems counts once in each.

### Threshold and the issue

The job needs the `architect` role in the repo's `roles` (the default is `["impl", "rev"]`). Without it a run
files nothing and reports `skipped`: the rethink issue would go straight to impl, and its merge would close the
children on a design that never ran. GitHub labels the issue with `gh issue create --label`; drover creates the
label first if the repo lacks it.

A subsystem with 3 or more items is due. For each due subsystem (most items first), the job files
`rethink: <repo> <subsystem>` with the repo's architect label (the first `role_labels.architect` entry, else
`architect`) and queues it. Its body lists every item (`#N title`, or the digest line with a link to the
digest). It asks for the one invariant they all break, the design that makes the class impossible, and which
items it fixes. Issues the design does not fix go under a `Not fixed` heading as `#N`: any heading level or a
bold line (`## Not fixed`, `### Not fixed:`, `**Not fixed**`), in any case.

No issue is filed while one with the same title is open. An item claimed by one due subsystem in a run is not
counted toward another in the same run.

### Children

Each listed issue that is open and has no live lane and no open PR is blocked on the rethink issue. It is queued
first if it is not in the queue, and a `rethink-blocked` event is logged. An open issue with a live lane or an
open PR is listed but left alone. Closed issues and digest lines are only listed.

Creating the issue logs a `rethink-created` event, and filing ends with a `rethink-filed` event. If a run fails
between the two (say, while blocking a child), the next run finds the open issue with the first event but not the
second, and finishes the job: it queues the issue and blocks the idle open issues its body lists. It never files a
second issue for the same items. An open `rethink:` issue without `rethink-created` (written by a person, or filed
before the state database was reset) is never queued or used to block anything.

If one subsystem's filing fails, the run still files the others, then reports the failure and is marked an error,
so the next tick retries it.

The job reads the repo's whole issue history (every page). Other listings (the drive loop, `drover issues ls`) read
one page.

### Closing

When the rethink issue's PR merges (drover's merge, or a merge drover notices), drover:

- closes each still-open issue blocked on it, with one comment linking the PR
  (`Closed as superseded by rethink #R: fixed by PR #P (<url>).`);
- unblocks, instead of closing, the children named under `Not fixed` in the architect stage notes or the PR
  body. The architect notes are read in full for this, before they are cut to the last 12,000 characters
  kept for the issue comment and impl prompt;
- ticks each listed digest line fixed on every open `follow-ups: <repo>` issue: `- [x] <line> (fixed in #P)`.
  A listed line that no open digest still has is reported in the drive output.

If the PR [does only part of the rethink issue](workflow.md#around-the-main-path), only the blocked issues its body names
after a closing word such as `Fixes` close. The others are unblocked, and no digest line is ticked.

Issues with a live lane or an open PR were never blocked, so they are never closed by this.

If a step fails (the PR can't be fetched, or a child can't be looked up or closed), the children it didn't finish
stay blocked and drover retries them on the next tick. A child's comment is posted only once across retries. A
digest line that is ticked or removed and later comes back counts as new.

## `hotspots`

When parallel lanes keep editing the same big file, their PRs conflict and land one at a time. `hotspots` bundles
qualifying source files into at most one weekly summary issue per repo for owner triage.

Each run reads the first-parent log of `origin/<integration>` for the last 14 days, in the job's worktree. Each
merge (or direct commit) on the branch is one touch for every file it changed. Merges that change more than 40
files are sweeps (formatting passes, renames) and are not counted. Files that no longer exist at the tip are left
out. Non-refactorable churn files are ignored by default: lockfiles (`Cargo.lock`, `package-lock.json`,
`pnpm-lock.yaml`, `yarn.lock`), manifests (`**/Cargo.toml`, `**/package.json`), docs (`README.md`, `CHANGELOG.md`,
`docs/**`), Gatekeeper baselines (`.gatekeeper/baseline/**`), and build output (`dist/**`).

A source file qualifies when at least 5 counted merges and at least 25% of counted merges touched it, or when it
recorded predicted overlaps (`conflict-predicted`), merge conflicts (`update-conflict`), or concurrent update merges
(`pure-update`) in the window. All qualifying files are listed in a single Markdown table (`file | merged PRs |
conflict-predicted | update rounds`) on `hotspots: <repo> week of YYYY-MM-DD`, labelled with the repo's architect
label (as `rethink` picks it). The summary issue is never auto-queued.

At most one open `hotspots: <repo>` summary issue exists at a time. Duplicate runs update the open summary's body
when the table changes, or skip when it is unchanged or when this week's summary was already closed.
