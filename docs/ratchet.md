# Ratchet jobs

A ratchet job is a weekly job with a number drover measures and that may only improve: speed, src lines, bugs
covered, invariants checked. Slices S1, S2, and S4–S8 of [the ADR](architecture/ratchet-jobs/README.md) are live: the
recipe loader, measurements, held values, the `ratchet` check part, refusals, law-list approval, `drover ratchet`,
`drover bench`, the shared role prompt (`roles/ratchet.md`), the gap registry and daily `setup` job, all five
built-in weekly ratchet jobs (`speed-app`, `speed-build`, `shrink`, `bug-tests`, `invariants`) with their prompts and
recipes. The Setup UI screen (S3) remains. The network leg of `speed-app` (S9) was built and removed again, because no
repo used it (#472).

## Built-in and configured ratchet jobs

`speed-app`, `speed-build`, `shrink`, `bug-tests`, and `invariants` are built-in weekly (`604800s`) ratchet jobs
enabled on every repo by default and overridable key by key under `[repo.<r>.job.<name>]` (`enabled = false` switches
one off; setting a custom `cmd` on a built-in ratchet job name is refused). `shrink` absorbs the retired `prune` job
(`[repo.<r>.job.prune]` is a config load error naming `shrink`):

| Job | Playbook | Role prompt | Recipe resolution |
|---|---|---|---|
| `speed-app` | `perf` | `roles/speed-app.md` | Repo-owned `.drover/ratchet/speed-app.toml` only (skips quietly without one). Drover's own recipe measures `idle-pass-mem` and `status-ms` via `cargo run --release -q -p drover -- bench ...`. |
| `speed-build` | `perf` | `roles/speed-build.md` | Repo-owned `.drover/ratchet/<job>.toml` override, or built-in language recipes in `roles/ratchet/speed-build/{rust,ts,swift}.toml` (skips quietly when none apply). |
| `shrink` | `refactor` | `roles/shrink.md` | Repo-owned `.drover/ratchet/<job>.toml` override, or built-in language src-line recipes in `roles/ratchet/shrink/{rust,ts,swift,python,go}.toml` (`guard = "run"`, skips quietly when none apply). |
| `bug-tests` | none | `roles/bug-tests.md` | Repo-owned `.drover/ratchet/<job>.toml` override, or built-in recipes in `roles/ratchet/bug-tests/{rust,ts}.toml` (`bugs-covered-rust`/`ts` higher, `mutant-survivors-rust` lower, `guard = "pr"`). |
| `invariants` | none | `roles/invariants.md` | Repo-owned `.drover/ratchet/<job>.toml` override, or built-in recipes in `roles/ratchet/invariants/{any,rust,ts}.toml` (`laws`, `kani-proofs`, `property-tests-rust`/`ts`, `better = "higher"`, `guard = "pr"`). |

Any other configured job with `ratchet = true` runs the same weekly ratchet loop:

```toml
[repo.drover.job.shrink]
interval_secs = 604800
ratchet = true
playbook = "refactor"        # or "perf"; the mark on the issue it files
prompt = "Cut source lines in half while keeping behavior and tests intact."
```

Each run:

1. skips, reporting `its issue #N is open`, while the issue it filed last is still in the queue;
2. resolves the recipe in its job worktree at the integration head. With none it **skips quietly**: it logs one
   `job-skipped` event per changed reason and files nothing, and `drover ratchet ls` shows `skip: <why>`;
3. measures each metric at the head and records it against the held value: `ratchet-seeded` (first value, or
   another host), `ratchet-slipped` (worse past the band; restoring it is the issue's first task, and the issue
   names the PRs merged since), or nothing (held);
4. files `<job>: <repo> week of <monday>`, labelled `ratchet` (and `playbook:<x>` when set), queued at the end. Its
   body is `roles/ratchet.md`, the `Ratchet` table of held values, the job's whole goal, its built-in role prompt
   (e.g. `roles/bug-tests.md` or `roles/invariants.md`), and any repo `prompt`.

`ratchet_measure_max_minutes` on the repo (default 30) caps one measure run; a metric's `budget_secs` is capped by it.
`ratchet_check_max_minutes` (default 60) caps all of one PR check's measure runs together: a run gets what is left
when that is less than its budget, and past it the part fails naming the key. A measure's leftover children are
killed when it exits.

A measure command runs like the repo's check: in a login shell (`sh -lc`), with the check's `PATH` first and the
variables of `[repo.<name>.env]`. When it fails, the error has its exit status and the end of its stderr and stdout, at
most 45 lines and 3,500 characters of each. Private names and the values of those variables show as `***`. A value of
fewer than four characters, such as `1`, is masked only where it stands as `NAME=value`.

## Recipes

`.drover/ratchet/<job>.toml` in the repo is used whole. Without it, drover's built-ins for each detected language
(`Cargo.toml` rust, `package.json` ts, `Package.swift` swift, `pyproject.toml` python, `go.mod` go) plus the job's
`any` recipe apply. With neither, the job skips.

Built-in `shrink` recipes (`roles/ratchet/shrink/{rust,ts,swift,python,go}.toml`) count tracked non-test source lines
using `git ls-files` pathspec filters (`runs = 1`, `noise_pct = 0`, `guard = "run"`, `better = "lower"`). Because
`guard = "run"` (owner decision `q6844`), source-line counts gate only `shrink`'s own PRs (and PRs linked to a
`shrink` idea); any slip from feature PRs is recorded and restored by the next weekly `shrink` run.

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

Built-in `bug-tests` recipes count the tests and simulation seeds that are linked to a fixed bug, `bug_<n>_…` or
`bug-<n>.toml`. Bug `n` is fixed when Drover merged it as a `bug` or `repro` issue, or when the host listed it as closed
with one of these labels on Drover's first pass over the repo. That pass also comes for a repo that was set up before
this list existed. The list is saved once as a `bugs-imported` event and never read again, so nobody can add a number to
it later by closing or labelling an issue. When the host does not answer, nothing is lost: Drover records
`bugs-import-failed` and asks again after an hour.

A bad recipe fails at load, naming the file and metric: `runs < 5` with `noise_pct > 0`, `guard = "pr"` without
`paths`, a duplicate name, or a `{` placeholder other than `{drover}` (drover substitutes `{drover}` safely for its
shell quote context, whether written unquoted, single-quoted, or double-quoted).

## The `ratchet` check part

After a PR's check command passes, at the same head, drover runs the part when the PR is a ratchet job's issue,
names an idea (`Idea: #N`), is an idea's own issue, or touches a `guard = "pr"` metric's `paths`. It checks out the
PR's merge base beside the head (`<worktree>-ratchet-base`), reads each recipe **at the base** (a PR can't loosen
the recipe it is judged by), and runs each metric `runs` times interleaved, base then head. Each metric's medians
and band (`max(noise_pct, base IQR / median)`) are a `ratchet-row` event; a rerun at the same trees reuses it.

A measurement that fails makes the check red. The error names the side that failed and its short commit, such as
`bugs at base (1a2b3c4): …`.

If it fails at the base, Drover still does all its runs at the head. If they work, the change is not at fault: the PR
passes, the output of the check ends with `ratchet note, not a failure: …`, and a `ratchet-not-compared` event names the
metric. For a batch, the `notes` of its `batch-checks-pass` event say the same. There is no row, so nothing is credited
and no held value moves. A PR of that metric's job then gets no `NO_BASELINE`, and `RATCHET_FLAT` only for a wrong
`Idea:` link. If the head fails too, the check is red.

In a [batch](configuration.md#batches-of-reviewed-pull-requests), `guard = "pr"` metrics are measured for each PR at its
own head and again on the combined commit. A PR of a ratchet job, or one that names an idea, never joins a batch.

A refusal makes the check red, so it comes back as an ordinary fix round with the refusal in its findings:

| Refusal | When |
|---|---|
| `RATCHET_WORSE` | a metric is past its band in the wrong direction (any PR the part runs on). Only a [lower count](#lower-counts-the-owner-approves) can be approved |
| `RATCHET_FLAT` | a ratchet job's PR moved no metric of that job past its band and names no idea, or names one that isn't a filed idea of this repo |
| `RATCHET_AIM` | a ratchet job's PR has no valid `Whole goal:` line (below) |
| `RATCHET_LANE` | `drover ratchet file` called from a non-ratchet or closed issue, or with a kind that job may not file (`removal` is `shrink`-only; `counterexample` is `bug-tests`/`invariants`-only) |
| `NO_BASELINE` | a `playbook = "perf"` job's PR has no ratchet row at its head |
| `OWNER_APPROVE` | a PR adds or rewords `[law]` gate `about` lines without owner approval of the law-list digest, or the owner said no to its lower counts |

A PR naming `Idea: #N` may leave every metric flat. A worse row still blocks the PR. At merge, an improved row
moves its held value (`ratchet-moved`) only if it also meets or beats the target on the same host. A partial
recovery keeps the original target. If the remaining gap exceeds the noise band, Drover records a slip and
keeps the original list of contributing merges available to the weekly run. An `Idea: #N` link records a
`ratchet-slice` and marks the idea started.

### Law-list approval (`OWNER_APPROVE`)

When any PR adds or rewords a `[law]` gate's `about` line in `.gatekeeper/gates/*.toml`, drover computes the sha256
digest of the sorted `about` lines and opens one `law-list` owner ask (`[approve]` / `[reject]`) showing the diff.
Approval is keyed by digest: further commits keeping the same law list wait for the same card, rewording opens a
new card, and rejection marks the head failed so the lane comes back for a fix round. Deleting a `[law]` gate lowers the
`laws` count, see below.

If no check recorded a law-list change at the head, drover compares the list in the PR's commit with the merge base just
before it merges. The merge waits when either list cannot be read, and is tried again on the next pass.

### Lower counts the owner approves

A PR that removes code often removes its laws, proofs and tests too. No fix can make such a PR pass, so Drover asks the
owner when lower counts are the **only** thing it would refuse. This holds for counts of the `invariants` and `bug-tests`
jobs where more is better: one run, no noise band. Speed, memory, build time and size are never asked about.

- The other checks have passed by then. One `lower-counts` owner ask (`[approve]` / `[reject]`) names each count, both
  numbers, and all that goes, however long the list is. A phone notification cuts a long question off, the dashboard and
  `drover asks ls` show all of it. A recipe that is the repo's own command gives only the numbers.
- An approval counts for this PR only, down to the approved number, and for the names in the question. A later commit asks
  again if the count is lower still, or if something else goes. No new check is needed after an approval.
- Each name comes with its file. If the base has several with one name in one file, as with TypeScript tests, which are
  counted by file, the name also carries a short code of that file's new text. The approval then holds only while the
  file stays as it is. A name of a count or test with a private word in it is masked, so the
  approval for it holds for that commit only.
- A rejection comes back as a fix round, also when the host cannot take the red status at that moment. Drover posts it
  again on each pass until the host has it. It asks again only when less goes, or other counts.
- One question per PR is open at a time. If the numbers change in the meantime, the next question comes after the answer.
- The PR cannot merge before the answer, and it never joins a batch.
- At merge Drover drops the held value of that count (`ratchet-recount`) and does not calculate a new one. The next weekly
  run counts it afresh. Until then no merge sets it, and `drover ratchet ls` and the jobs page do not show it. Later, an
  improvement that started from a higher count than the held value may not have the drop yet: that also counts afresh.
- When a commit was checked for another issue or PR and lowered a count, a PR at the same commit needs its own finished
  check. Drover runs it even if the host shows that commit as green, and asks the owner for this PR.

Nothing in the PR text counts as an approval, only the answer to an ask that Drover opened. A lane may not answer it.
An agent outside a lane may, because the owner also answers through one. Drover gives no agent key to a lane.

Like every ratchet number, a count is measured against the commit the PR started from, and not again just before the
merge. Two PRs that were both approved can therefore land together, and the total is then lower than in either question.
Only what was named and approved is gone.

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
drover ratchet measure drover --job shrink                   # a lane's own before/after; records nothing
drover ratchet file drover 3320 --kind idea --share 50% --title "collapse duplicate host codecs" --body-file plan.md
drover ratchet file drover 3320 --kind removal --title "remove legacy phone view" --body-file why.md
drover ratchet file drover 3325 --kind counterexample --title "bug: panic on empty input" --body-file repro.md
drover ratchet bugs --root . --lang rust --repo drover       # count bug-linked tests/seeds for merged bug/repro issues (--mutants for survivors)
drover ratchet invariants --root . --kind laws               # count [law] gates (--kind kani|proptest|all)
```

`file` works only from an open issue a ratchet job filed (`RATCHET_LANE` otherwise):

- `--kind idea --share <x>`: files the idea with the repo's architect label, queues it, and records `ratchet-filed`.
  Ideas of 10x or more (half the code, or `all`) go ahead of every other queued idea, the rest after them; each
  group is ordered by share, biggest first. Other queue entries keep their places.
- `--kind removal` (`shrink` only): files an unqueued `proposal: <title>` issue and opens one owner ask
  (`[queue it] [keep it]`). Answering `queue it` enqueues the proposal; answering `keep it` closes it on the host.
- `--kind counterexample` (`bug-tests` and `invariants` only): files a `["bug", "repro"]` issue and queues it at the
  front of the queue with no owner card.

## Setup gaps and the daily `setup` job (S2)

Every repo convention path (`.drover/`, `.gatekeeper/`, `.agents/`) is declared once in `crates/base/needs/*.toml`
and mirrored in `crates/base/src/needs.rs` (`Need` enum and `needs::path(Need)`, parity-checked by unit test). A unit
test enforces that no non-test code in core, or in a crate split from it, names those paths literally outside
`needs.rs`.

`drover setup scan <repo>` (and the built-in daily `setup` job) evaluates each applicable need, checks built-in and
configured ratchet jobs' recipes, and runs `<tool> setup --json` on declared tools (`gatekeeper`, `shed`, plus any
tools in `.agents/tools.toml`). It records one `setup-scanned` event holding the full gap list.

- Required repo gaps file `setup: <repo> <id>` once into the backlog (deduped by open issue title/marker; never
  auto-queued).
- Required tool gaps (`scope = "tool"`) route to the tool's attached fleet (`setup: <tool-fleet> <tool>:<id>`), so
  multiple callers keep a single issue. Unattached tools are listed on `/api/v1/setup` and `drover setup ls` only. In
  such an issue the scanned repo's `private_names` are masked, also in the tool's name, and secrets left out. Two gaps
  whose ids look the same when masked get a number behind the second one (#199).
- With `close_gone = true` (the `setup` default), a gap that disappears on a later scan comments `gap fixed at <sha7>`,
  closes the issue, and logs a `gap-closed` event. The comment on a tool's issue names neither the scanned repo nor its
  commit, only the event does (#199).
- `GET /api/v1/setup`, `drover setup ls`, `drover ratchet setup`, and `drover doctor` read the latest stored
  `setup-scanned` events without touching git or spawning subprocesses.

```sh
drover setup scan drover --items                             # scan checkout and print fileable JSONL items
drover setup ls --repo drover                                # read-only view from last setup-scanned event
drover ratchet setup --repo drover                           # same read-only view (or pass --scan / --items)
```

## Not yet landed

The Setup UI screen (S3).

## Execution evidence

`drover ratchet invariants` and the weekly metrics count declarations. Add `--evidence` to check
what ran. By default the command reads `target/gatekeeper/report.json` under `--root`. A supplied
report path is relative to that root or absolute. `--json` keeps the inventory and adds `evidence`.
The audit is advisory. It cannot approve laws, change held metrics or grant a merge.

Use the repo's focused PR gate for routine feedback. For a checkout with local Kani gates, these commands
exercise the regular and nightly sets separately. Read or save the report before another check replaces it.

```sh
./.gatekeeper/run check --pack local --all --no-cache
drover ratchet invariants --evidence
./.gatekeeper/run check --pack local --all --nightly --no-cache
drover ratchet invariants --evidence --json
```

`--all` prevents path filtering from skipping the entire set. `--nightly` selects only nightly gates.
A deep run can verify the same harnesses without executing the regular law gates. The weekly issue reads
the last report from the local nightly job's checkout when enabled, otherwise the invariants checkout.
The audit never starts a build. A repo without a retained current report will show a gap.

A schema-1 report must name the same clean Git commit as the inventory. A missing, legacy, unreadable,
unbound, stale or malformed report gives no credit. Cached, skipped, disabled, failed, empty and incomplete
runs give no credit either. The audit requires all shards and an unambiguous match between a law and its
`local/<name>` gate. Kani emits qualified names while the scanner records function names. Only a unique
function name with one matching qualified name is counted. Property tests remain inventory-only. The
report is local diagnostic data and makes no claim about the trustworthiness of the gate command.
