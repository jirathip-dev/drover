# ADR: ratchet jobs, recipes and the gap registry (#3213)

## Summary

Decision: five weekly built-in jobs (speed-app, speed-build, shrink, bug-tests, invariants), each with a number drover measures itself, A/B in the PR's check, and keeps per fleet in the event log; a job PR that worsens a number never merges, and one that improves nothing merges only as a slice or spike of a filed idea issue it names. Every run aims at the whole goal (100x, half the code, every bug, every invariant): it must name an idea that would reach it alone, biggest ideas are queued first, and a checked PR-body line enforces it. A repo file `.drover/ratchet/<job>.toml` (else drover's built-in recipe for the repo's language) says how to measure; with neither the job skips quietly. Gaps: every feature declares what it needs in one collected folder; a daily `setup` job files each gap once and closes it when fixed; tools add their own gaps through `<tool> setup --json`.
Slices: S1 ratchet and recipe core, S2 gap registry and `setup` job, S3 Setup screen (design first), S4 speed-app, S5 speed-build, S6 shrink (absorbs prune), S7 bug-tests, S8 invariants, S9 speed-app's network leg (#3214: HAR capture in verify and explore, unsafe requests filed as repro bugs). S9 was built and removed again, because no repo used it (#472).
Open questions: none. The owner accepted (q6844) that src lines gate only shrink's own PRs; a slip is restored by the next run.

## Question

How do weekly goal jobs keep a number that may only improve: where it lives, how base and head are read, how
noise is handled, and how a worse PR is refused? How does a job find its repo's tooling? How does every missing
repo file, key, secret or tool setup become one filed, deduped issue the owner sees on one screen?

## 1. Where the number lives

| Option | For | Against |
|---|---|---|
| A. committed in the repo (`.drover/ratchet/<job>.toml` holds the value) | reviewed in the PR; git gives base and head | a lane writes its own number; a timing is host-bound, so a committed ms is meaningless off its host; every job PR edits the file |
| B. gatekeeper baseline files (`.gatekeeper/baseline/`) | gatekeeper already ratchets survivors and complexity this way | counts only; no A/B timing, no per-fleet history, and the job mechanism is drover's |
| **C. drover's event log, measured by drover** | the number is a measurement, never a claim; serve reads it without git; history comes free | needs a check part that measures |

**Decided: C.** The recipe (how to measure) is in the repo; the value is in drover's state, per fleet, job and
metric, written only by drover: `ratchet-seeded` (first measure), `ratchet-moved` (a merge that improved it),
`ratchet-slipped` (a run found the integration head worse). The projection `Held { value, sha, host, at }` is the
latest of these. It follows the perf playbook's "measured by a command" rule: a lane never types the number.

## 2. Base, head and noise

- **In a PR's check:** the `ratchet` part builds the base (integration merge-base) and the head in one scratch
  checkout each, then runs each metric `runs` times **interleaved** (base, head, base, head…) on one host in one
  heavy slot with `needs = ["quiet-host"]`. It records `RatchetRow { metric, base: median, head: median, band }`
  as a check part result, so a rerun at the same trees is answered from its row (as `forge run` does).
- **Band:** `max(noise_pct, observed)`, where `observed` is the base runs' interquartile range over their median,
  in percent. A deterministic metric (lines, counts) has `runs = 1`, `noise_pct = 0`, so band 0.
- **Verdict per metric:** `worse` if head is past base by more than the band in the wrong direction, `better` if
  past it in the right one, else `flat`.
- **Weekly run:** before filing, the job measures the integration head once (`runs` times) and compares it to
  `Held`. Worse past the band logs `ratchet-slipped` and the issue's first task is to restore it, naming the PRs
  merged since `Held.sha`. No held value logs `ratchet-seeded`. A different host than `Held.host` re-seeds
  (`ratchet-seeded` with `why: "host"`) rather than compare across machines.
- **Perf playbook reuse:** the `ratchet` row *is* the baseline and the before/after. A speed job issue is queued
  `playbook = perf`, and `NO_BASELINE` is satisfied by a ratchet row at the head instead of a `baseline:` commit
  and a hand-written `Perf:` block. Shrink is `playbook = refactor` (`TESTS_CHANGED` applies).

## 3. How a worse PR is refused

| PR | Metrics checked | Refusal at `drover merge` |
|---|---|---|
| a ratchet job's own PR | every metric of its job | `RATCHET_WORSE` if any is worse; `RATCHET_FLAT` if none is better and it names no idea |
| any PR naming `Idea: #N` (a slice or measured spike of a filed idea), and the idea issue's own PR | every metric of the idea's job | `RATCHET_WORSE` if any is worse; flat passes |
| any PR touching a `guard = "pr"` metric's `paths` | those metrics | `RATCHET_WORSE` |
| any other PR | none | none; the next weekly run catches a slip (`ratchet-slipped`) |

A refusal is a red check part, so it comes back as a normal fix round, never a card. Defaults: bug-tests and
invariants are `guard = "pr"` (cheap counts: deleting a regression test or a law gate is refused on every PR);
speed and shrink are `guard = "run"` (speed is costly per PR and the nightly `local/perf` budgets still stand;
lines grow with features). The owner accepted this (q6844): "may only improve" holds strictly for the job's own
PRs and the counts, and for src lines and speed only from run to run.

**Idea link (q6844).** An idea too big for one PR must not be shrunk to win a `Better` this week, so a flat PR is
fine when it builds toward a filed idea. The link is one line in the PR body, `Idea: #N` under `## Biggest idea`,
read by `ratchet::link` at merge. It counts only when `#N` has a `ratchet-filed { kind: idea, job }` event on this
fleet (open, or merged for a late slice); its `job` picks the metrics. The idea issue's own PR is linked by
construction. A bad link (no such idea, another fleet) is `RATCHET_FLAT` naming why. A linked PR is never allowed
worse: the band still applies, so a spike that costs speed is a fix round like any other.

## 4. Recipe contract

Resolution, in `ratchet::recipe::resolve(checkout, job)`, at the integration head:

1. `.drover/ratchet/<job>.toml` in the repo: used whole; built-ins are ignored.
2. Else every built-in `roles/ratchet/<job>/<lang>.toml` for each detected language, plus `<job>/any.toml`.
3. Else `Skip("no recipe for <langs>")`.

Language detection is by marker files at the root: `Cargo.toml` rust, `package.json` ts, `Package.swift` swift,
`pyproject.toml` python, `go.mod` go. A repo with two languages gets one metric per language (shrink:
`src-lines-rust`, `src-lines-ts`).

Built-ins drover ships (S1 the loader, each job's slice its file):

| Job | Built-in | Measures |
|---|---|---|
| speed-app | none | needs the repo's own bench; drover's is `.drover/ratchet/speed-app.toml` |
| speed-build | `any.toml` | the slowest gates' and tests' wall time from gatekeeper's run timings, the cold and warm build |
| shrink | `rust.toml`, `ts.toml` | non-test src lines (`git ls-files` filters, no new tool) |
| bug-tests | `rust.toml`, `ts.toml` | fixed bugs with a linked test: `{drover} ratchet bugs --root .` |
| invariants | `any.toml` | `[law]` gates gatekeeper lists at the head |

The quiet skip: no issue, no lane, no card; `job-skipped` once per changed reason; `drover job` shows the line.
The missing recipe also shows on the Setup screen as an *optional* gap, never auto-filed (§6).

## 5. The five jobs

| Job | Number | Folds (none built twice) | Owner card |
|---|---|---|---|
| speed-app | each hot path: drive pass, idle-pass memory, status, serve p95; a web repo's network leg (requests, bytes, duplicate and slow calls, from HARs; removed with #472) | #2344, #2345 (bench recipe), #3211's number seeds it; #3214 (network job) is its network leg, S9 | none (unsafe requests: `--repro` bugs, no card) |
| speed-build | build, gate and test wall time | #2343 | none |
| shrink | src lines per language | `prune` job and `roles/prune.md` (pass 1, dead code), #2341 dupes + #2342 consolidate (pass 2, duplicates), simpler rewrites (pass 3) | feature removal proposal |
| bug-tests | fixed bugs covered (kind: property, regression, seed) | `--repro` playbook (every new fix is already covered), #3011's proptest laws | none |
| invariants | `[law]` gates checked | #2357's laws (today the `[law]` gates in `.gatekeeper/gates/`, no `.drover/laws.md` on staging), #2473's Kani laws, #3012 mutants as a finder | the law list, once per PR |

Wave #2745 is replaced by S1 (its #2340 playbook key) and S4–S6; the orchestrator closes it as superseded when
the slices are filed.

**speed-app's network leg (#3214, S9; removed with #472).** No separate network job: network cost is app speed, so its numbers are
speed-app metrics and its prompt is speed-app's (the aim-high list's "network" is this pass).
- *Capture:* verify and explore save one HAR per screen they drive into the recipe's HAR folder (`.drover/verify.md`
  names it for verify; the `## Explore` block for explore). The ratchet's A/B does not depend on a lane: the
  speed-app recipe's `[network] capture` command drives the screens headless into `$DROVER_HAR_DIR`, at base and head,
  `runs` times interleaved like any metric.
- *Scrub first:* `har::scrub` runs on every HAR the moment it is written, before it is kept, attached or read for a
  number: `Authorization`, `Cookie`, `Set-Cookie` values, query values whose name or value matches the secret
  patterns, and matching body fields become `<redacted>`. The raw file is deleted. Every filed text still goes
  through the `PUBLIC_LEAK` check.
- *Numbers:* per screen (`net-bytes:<screen>`) and in total: request count, bytes transferred, duplicates (same
  method, URL and body within one screen load; two identical calls count as one duplicate), slow calls (over
  `slow_ms`). Each is a speed-app metric, `better = lower`, `guard = "run"`; the PR's before/after is the row.
- *Unsafe requests:* `har::findings` (pure) reports a token, key or session id in a URL or query, a cookie lacking
  `Secure`/`HttpOnly`/`SameSite`, `Access-Control-Allow-Origin: *` with credentials, mixed content, and a host off
  `allow_hosts`. drover files each itself, not the lane, through `security::file` (class `secret-leak`,
  `missing-guard` or `other`; `--repro`, on top; its dedupe on an open `security: <class> in <host><path>`), the
  redacted entry and the capture command as its `Proof: run`. The value never reaches the issue: the finding
  carries the parameter's name, never its value. On a public tracker `security::file`'s `PUBLIC_FINDING` holds:
  nothing is filed and one `drover signal` (key: the finding) tells the repo's desk thread.

**bug-tests' link:** a test is linked to bug #N by its name (`bug_<n>_…` for a test or a proptest, a sim seed
file `bug-<n>.toml`); the kind comes from where it was found. Fixed bugs are the fleet's merged issues that were
queued `--repro` or labelled `bug`, read from drover's own log. A bug that does not generalise counts once its
pinned regression test or seed exists; the PR body says which kind per bug.

**Aim for the moon (role prompts, q6849):** every ratchet role's prompt is `roles/ratchet.md` (shared head) plus
`roles/<job>.md`. The head says, in this order:

1. The target every run is the whole goal: 100x faster, half the code, every fixed bug covered, every invariant
   proven. A run never sets itself a smaller one.
2. Start from the goal, not the code: question architecture, data shapes, whole subsystems and dependencies before
   any tuning. Rewrites, dropping a subsystem or a dependency, a new data model are in scope (behaviour kept).
3. Name at least one idea that would reach the whole goal on its own if it worked. "Not possible" is allowed only
   with a measured reason: the command and its numbers.
4. Rank ideas by their share of the goal, never by size or safety. File each one bigger than one PR with
   `drover ratchet file --kind idea --share <x>`; work the biggest first: this run lands its first slice or a
   measured spike (`Idea: #N`, flat allowed, §3). Small wins only after it is filed and started.
5. Never shrink an idea to fit a diff cap. No hedging words ("small", "modest", "incremental") without the biggest
   idea beside them.

**Structure, not just words.** The rules that can be checked are checked:

- `--share` is the idea's estimated share of the goal (`40x`, `50%`, `all`). `ratchet::file` queues an idea whose
  share reaches the whole goal (≥ 10x for speed, ≥ 50% of src lines for shrink, `all` for bug-tests and
  invariants) before every other queued idea of any ratchet job; the rest go after the last whole-goal idea, in
  share order. Several ideas per run are fine.
- A ratchet job's PR body carries `## Biggest idea` with a `Whole goal:` line: `#N` (a filed idea whose share
  reaches the goal) or `not possible:` plus a fenced command and its output. A PR that is not itself a slice of
  that idea needs it started (a lane, or a merged slice) in drover's log. Missing or bad: `RATCHET_AIM` at
  `turn done` (the PR_BODY path), never a review finding.
- The prompts: a suite test fails when `roles/ratchet.md` or a `roles/<ratchet job>.md` holds a hedging word
  outside a line that names the biggest idea, or a smaller target than the goal.

Guards unchanged: the number is drover's measurement, behaviour is kept, a PR is never worse; an idea slice may be
flat. Ambition is in what a lane tries, never in what it claims.

## 6. Gap registry

| Option | Against |
|---|---|
| a Rust `const` list in one file | a central list: every feature PR edits it (a hot file) |
| each feature's code checks its own needs | the Setup screen, doctor and the filer can't see them all; forgettable |
| **one TOML file per feature in `crates/base/needs/`, collected by `build.rs` into a `Need` enum** | none that matter |

**Decided:** `crates/base/needs/<feature>.toml` declares when the feature is on (`always`, a role, a job, a
config key) and its needs (`file`, `key`, `secret`, `tool`, `recipe`), each with `fix` and `required`. `build.rs`
collects them as it collects `roles/jobs`, generating `Need` and `needs::path(Need)`. **Can't be forgotten:** a
suite test fails when a `.drover/`, `.gatekeeper/` or `.agents/` path literal or a `secret:` name in
`crates/core/src` is not declared in a needs file, and code reads those paths only through `needs::path`.

**Scanner:** `drover setup scan <fleet>` (in the job checkout) evaluates each needs file against the fleet's
config and the checkout, then runs `<tool> setup --json` for each tool a needs file or `.agents/tools.toml`
names. It logs `setup-scanned { gaps }` (the whole list, replacing the last), and with `--items` prints one
`{item, report, fleet?}` line per *required* gap for the job mechanism.

**Filer:** the built-in `setup` job (1d, queue end, role impl). The job mechanism already files one issue per
`{item}` and none while that title's issue is open (dedupe). Two new job keys: `close_gone = true` closes an open
item issue whose item the check no longer printed ("gap fixed at <sha7>", `gap-closed`); an item's `fleet` files
it on another fleet (scope tool). First scan: all of them land at the end of the queue, as `queue = "end"` does.

**Readers:** the Setup screen (S3, `/api/v1/setup` from the last `setup-scanned` per fleet, no git on the request
path), `drover doctor` (the same events, one row per open gap) and the filer. All three read the same record.

## 7. Tool checkers

`<tool> setup --json` prints one JSON object per line: `{"gap", "fix", "scope": "repo" | "tool"}` plus an
optional `"id"` (a stable dedupe key; else the gap text). Exit 0 with no lines is no gap. `scope = "repo"` files on
the scanned fleet. `scope = "tool"` files once on the fleet whose `repo` is the tool's own (`setup --json` names it
in `"repo"`; the scanner also knows it for gatekeeper, shed and blocks), deduped by title there across every
caller; a tool with no fleet shows on the Setup screen only. A tool with no `setup --json` (unknown subcommand) is
itself one `scope = "tool"` gap: "has no setup --json". That files the work on gatekeeper, shed and blocks by
itself, so no cross-repo issue is hand-filed.

## 8. Owner cards

- **Feature removal (shrink):** `drover ratchet file … --kind removal` files an unqueued `proposal: remove <x>`
  issue (the evidence: no caller, no use in a live fleet.toml, its usage counts) and one owner ask:
  `[queue it] [keep it]`. It reuses `curator::propose`'s unqueued-proposal path. It is put to the owner, never
  decided by a desk (`OWNER_ASK`: deletion is an owner topic). The lane does not wait; its PR removes nothing the
  proposal names.
- **Law list (invariants):** a PR that adds or rewords a `[law]` gate's `about` gets one owner ask
  `[approve] [reject]` with the law list's diff, keyed on the law list digest (sha256 of the sorted `about`
  lines), not on the head. A later head with the same digest keeps the approval, so it is one card per PR unless
  the laws change. It extends `OWNER_APPROVE`'s per-head owner file to a per-digest owner list; merge refuses
  `OWNER_APPROVE` till then.
- **Counterexample:** no card. `--kind counterexample` files `law L<n> broken: <title>` queued `--repro` on top
  (`security file`'s path, without the security class). The invariants PR does not add a law that is broken.
- **Unsafe request (speed-app's network leg):** no card; drover files it as a `--repro` bug on top at once (§5).
- **Idea:** no card. It is queued `--architect` at the end; its architect lane asks the owner as usual.

`drover ratchet file` is refused `RATCHET_LANE` from any lane but a ratchet role on its own open job issue
(`idea` from every ratchet role; `removal` from shrink; `counterexample` from invariants and bug-tests).

## Consequences

- One mechanism: ratchet jobs are jobs with two keys; the setup filer is a job with two keys. No new scheduler.
- Five new weekly lanes per fleet by default. Skips keep a repo without recipes free; `every = "off"` turns one off.
- The `ratchet` part is the costliest new check part (A/B release builds); it runs only for a job PR or a
  `guard = "pr"` metric's paths, and the guarded counts are cheap.
- Host changes re-seed speed numbers rather than compare across hosts.
- `prune` (job, role, `roles/usage/37-prune.md`) goes in S6: the shrink role's pass 1. `drover job <fleet> prune`
  becomes unknown; `[fleet.x.job.prune]` in a fleet.toml is a load error naming `shrink`.
- Verify and explore gain a HAR folder and the scrub; a HAR is never kept unscrubbed (removed with #472). `network` is not a job name.
- New refusals: `RATCHET_WORSE`, `RATCHET_FLAT`, `RATCHET_LANE`. New events: `ratchet-seeded`, `ratchet-moved`,
  `ratchet-slipped`, `ratchet-filed`, `har-finding`, `job-skipped`, `setup-scanned`, `gap-closed`. New `[limits]` key:
  `ratchet_measure_max_minutes` (no Duration in code).

## Slices, in order

| # | Slice | Builds | Blocked on |
|---|---|---|---|
| S1 | ratchet and recipe core | job keys `ratchet`, `playbook`; `ratchet::{recipe, measure, store, verdict, link}`; the `ratchet` check part; `RATCHET_WORSE`/`FLAT`/`AIM`; `drover ratchet ls|measure|file --kind idea --share`; `roles/ratchet.md` (the moon head) and its hedging test; `job-skipped`; `NO_BASELINE` reads a row | none |
| S2 | gap registry and `setup` job | `crates/base/needs/`, `Need`, the path test, `drover setup scan`, tool `setup --json`, job keys `close_gone` and item `fleet`, doctor rows | S1 (job keys land together) |
| S3 | Setup screen | queued `--design`; `/api/v1/setup`, the screen | S2 |
| S4 | speed-app | `roles/jobs/speed-app.toml`, `roles/speed-app.md`, `drover-bench`, drover's `.drover/ratchet/speed-app.toml` (idle-pass memory first) | S1, #3211 |
| S5 | speed-build | job, prompt, `roles/ratchet/speed-build/any.toml` | S1 |
| S6 | shrink | job, prompt (passes 1–3), built-in rust/ts recipes, `--kind removal` card, `prune` retired, #2341's dupes check | S1 |
| S7 | bug-tests | job, prompt, `drover ratchet bugs`, built-ins, `--kind counterexample` | S1 |
| S8 | invariants | job, prompt, built-in recipe, the law-list digest card | S1, S7 (counterexample kind) |
| S9 | speed-app's network leg (#3214), removed with #472 | `har.rs` (parse, scrub, numbers, findings), the `[network]` recipe table, HAR folders in verify and explore, findings filed through `security::file`; #3214's four AC tests and its usage-doc lines | S4 |

After S1, S4–S7 touch different files and run in parallel with no `--serial` group; S8 waits only for S7, S9
only for S4. #3214 is folded into S9 (the orchestrator retitles it or closes it as superseded by S9's issue).

## `.drover/arch.toml` lines

No existing file is converted: the two new lists are born as folders. S1 adds:

```toml
[[collect]]
dir = "roles/ratchet"
glob = "**/*.toml"
```

S2 adds:

```toml
[[collect]]
dir = "crates/base/needs"
glob = "*.toml"
```

S6 deletes `roles/jobs/prune.toml`, `roles/prune.md` and `roles/usage/37-prune.md` (collected folders and a role
file; nothing to freeze).
