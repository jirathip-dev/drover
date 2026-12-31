# Commands

Every `drover` subcommand. Two global flags go before or after any of them:

- `--config <path>`: the config file (default `~/.config/drover/drover.toml`).
- `--json`: machine-readable output instead of text.

`drover --version` names the build's commit. `drover help <command>` prints each command's full options.

## Setup

| Command | What it does |
|---|---|
| `drover init` | Writes a default config file if there is none |
| `drover attach <name> --provider anvil\|github\|azure\|forgejo --slug <owner/repo>` | Attaches a repo, or updates it if `<name>` is already attached |
| `drover move <repo> --to anvil\|github\|azure\|forgejo --slug <slug> [--apply]` | One-time migration between hosts. It stops when the leak scan finds a secret or a private name, also in [who wrote something](architecture/multi-host.md#private-names-in-authors) (dry-run by default; preserves exact numbers/timestamps when moving to Anvil; other targets get issues but no PRs, and the report lists what was not moved; `--clone-url` also pushes branches and tags; safe to rerun) |
| `drover trust ls <repo>` | List trusted authors for stranger quarantine on a repo |
| `drover trust add <repo> <author>` | Add a trusted author for stranger quarantine |
| `drover trust rm <repo> <author>` | Remove a trusted author |
| `drover doctor` | Checks shed, signed-in accounts, Anvil health, Gatekeeper, the mirrors, the Litestream backup and worktrees; exits 1 on a failed row ([operations](operations.md#drover-doctor)) |

`attach` also takes `--api-url`, `--web-url`, `--clone-url`, `--token-file`, `--integration` (default `staging`),
`--check-cmd`, `--max-in-flight` (default 4), `--paused`, `--heavy`, `--agent` (default `claude`) and `--model`.
Every other per-repo setting lives in the config file ([configuration](configuration.md)).

```sh
drover attach demo --provider anvil --slug demo --api-url http://127.0.0.1:7781 \
  --integration staging --check-cmd "./.gatekeeper/run check"
```

## The queue and the work

| Command | What it does |
|---|---|
| `drover status` | Fleet status: in-flight counts, effective caps, live lanes, open asks and recent events |
| `drover queue ls [--repo r] [--all]` | Queued and in-flight issues; `--all` adds merged and failed ones |
| `drover queue add <repo> <issue> [--from-pr pr]` | Queues an issue (refuses a PR number or an issue the host doesn't have); with `--from-pr`, adopts an existing open same-repo PR targeting the integration branch (refuses `BASE_MISMATCH` and a head of `main`, `master`, `promote/*` or the integration branch) |
| `drover queue rm <repo> <issue>` | Takes an issue off the queue |
| `drover queue resume-conflict <repo> <issue> [--apply]` | Previews an interrupted integration merge. With `--apply`, restores its [fix request](operations.md#resuming-an-interrupted-merge) after verifying ownership and Git state |
| `drover queue reorder <repo> <issue>...` | Sets the repo's queue order, first issue first |
| `drover queue blockers <repo> <issue> <blocker>...` | Sets the issues that must merge before this one starts |
| `drover queue claim <repo> <issue> --by <actor> [--ttl <duration>] [--force]` | Claims an issue with a lease TTL (default `4h`) so Drover does not spawn an impl lane while an outside agent works on it; same actor renews the lease. `--force` overrides another claim, an active stage or an open PR, but does not stop a running lane, which works alongside the claimant and makes `queue add --from-pr` fail until it ends. To take over, claim first, then run `shed kill <lane>`: if the issue has no PR, the next drive returns it to `queued`, frees its slot and counts no failed attempt. After the lease ends, Drover holds the issue while a PR for it is open or merged, closes the entry if the issue is closed on the host, and otherwise returns it to `queued` |
| `drover queue unclaim <repo> <issue> [--by <actor>] [--force]` | Releases a claimed issue back to `queued`, or settles it as `closed` if the issue is closed on the host. Reads the host first, and fails without changing anything if that read fails. `--force` is needed when `--by` names another actor than the holder, and when the issue is still open but has a merged PR, or an open one Drover won't adopt by itself, since releasing it would start a second lane on the same work. Drover won't adopt a fork, most drafts, a PR another queued issue tracks, or any PR for a spike or before a due design or architect lane. After a failed impl lane it also passes over a PR linked only by `Closes #N`, and after the owner asked for a fresh PR, any PR not on the issue's own branch. Hand such a PR off with `queue add --from-pr` where that accepts it |
| `drover issues ls <repo> [--all]` | Issues on the repo's host; open ones unless `--all` |
| `drover issues new <repo> --title t [--body b] [--label l]... [--enqueue]` | Files an issue on the host, and queues it with `--enqueue` |
| `drover prs ls <repo> [--all]` | Pull requests on the host |
| `drover prs diff <repo> <number>` | A pull request's unified diff |
| `drover prs edit <repo> <number> [--title t] [--body b \| --body-file f]` | Replaces a pull request's body and/or title on the host. Before a check run, drive also pushes a lane-written body itself: a non-empty `pr-body.md` the lane writes in its worktree's `.drover/` directory, or a `target/gatekeeper/pr-body.md` with a `## For humans` part that differs from the live body. Each file is tried once: that `pr-body.md` file is removed once pushed, refused or found equal to the live body (a refused body is kept in `target/gatekeeper/pr-body.failed.md`), and drive's own copy in the gate file never counts, so a leftover file can't overwrite a later edit |
| `drover prs ready <repo> <number>` | Marks a draft pull request ready for review on the host |
| `drover lanes ls [--repo r]` | Live shed agent lanes |
| `drover lanes tail <name> [--lines n]` | The last lines (default 120) of the output of one of Drover's lanes, with `private_names` masked |
| `drover events [--repo r] [--limit n]` | Recent workflow events (default 40) |
| `drover drive [--repo r]` | Runs one drive tick now: spawn lanes, sync checks, harvest reviews, merge verified PRs |
| `drover needs-you` | Everything that needs you: open asks, stuck lanes, failing mirrors and a failing backup, and what could not be read ([what counts](api.md#what-needs-you)) |
| `drover waiting [--repo r]` | Why each queued or in-flight issue waits, who it waits on, and the command that moves it ([operations](operations.md#drover-waiting---repo-r)) |
| `drover workflow [--write page]` | Prints the [workflow diagram](workflow.md) as Mermaid; `--write` rewrites the generated block in a page |
| `drover held [id]` | What Drover kept off a tracker: the list, or with an id the whole text. For the owner only, a lane may not run it ([held texts](public-contracts.md#held-texts)) |
| `drover amend <repo> <issue> "<line>" [--replace]` | An owner note on a queued or in-flight issue: its body, every later prompt, and its live lane ([operations](operations.md#drover-amend-repo-issue-line---replace)) |
| `drover signal <repo> --source s --key k --text t [--issue] [--queue] [--severity crash\|error\|warn]` | Records an inbound signal (Beacon Signals Hub): dedupes open issues via `<!-- drover-signal: s/k -->` (a number instead of `s/k` when a name in it is masked), auto-queues crashes/`--queue` at the front when unpaused (`queued #N`), or opens a `signal` owner ask (`issue #N`). A signal with a secret is held off a public tracker and prints `held <ask>` ([held texts](public-contracts.md#held-texts)) |

## Owner asks

| Command | What it does |
|---|---|
| `drover asks ls [--repo r] [--all]` | Open asks; `--all` adds answered ones |
| `drover asks new <repo> --question q [--issue n] [--kind k] [--option o]...` | Opens an ask on an issue, or repo-wide without `--issue`; `--kind` defaults to `owner` |
| `drover asks answer <id> <choice>` | Answers an ask with one of its options or your own text |

## Landing and hygiene

| Command | What it does |
|---|---|
| `drover land pause [repo] [--reason r]` | Holds PR merges in a repo, or fleet-wide without one; lanes keep working |
| `drover land resume [repo]` | Releases the hold |
| `drover land status` | Lists the holds in place |
| `drover land override REPO ISSUE --pr N --head SHA --actor owner\|agent --reason TEXT [--apply]` | Preflight or apply a [single owner waiver](operations.md#one-time-owner-review-waiver) on Anvil staging |
| `drover clean [--repo r] [--yes] [--wip-days n]` | Prunes dead lanes, orphan worktrees and stale `drover/issue-*` / `wip/` branches; a dry run without `--yes` |
| `drover full-check --repo <repo> [--issue n] [--role r] -- <command> [args...]` | Runs a repo's full check once no other full check runs on this host, and ends with its exit code. Lanes use it. See [one full check at a time](configuration.md#one-full-check-at-a-time) |
| `drover heavy status` | Show heavy slot holders and queued commands with wait times, on which machine each command runs and why one fell back to this host, any shell that bypasses the wrappers, and where the config file and the running service disagree. See [command limits](configuration.md#command-limits-for-heavy-repos). |
| `drover heavy run --repo <repo> [--wait-secs <n>] -- <command> [args...]` | Reserve command capacity and execute a build on a participating host. |
| `drover housekeep` | Reclaims idle Cargo caches and verified debug libraries under [disk pressure](configuration.md#free-space-for-builds), prunes clean orphaned worktrees, [temporary directories of ended lanes](configuration.md#temporary-directories-of-agent-lanes) and stale Xcode `DerivedData`, enforces `worktree_budget_gb` (idle build output first, then idle worktrees and [scratch folders](configuration.md#scratch-folders-of-lanes)) and emits `disk-warning` above 85% disk usage |
| `drover triage close <repo> <issue> --why done\|duplicate\|superseded --evidence e` | Closes an issue citing `#N`, a URL, or (for `done`) a commit on the integration branch |
| `drover triage fold <repo> <issue> --spec <file>` | Folds the issue's `## Amendments` into a new current spec |
| `drover triage label <repo> <issue> <label>...` | Adds labels |
| `drover triage dedupe <repo> --line keep --dup drop` | Drops a duplicate follow-up digest line |
| `drover triage age <repo> [--days n]` | Drops follow-up digest lines older than `n` days |
| `drover triage promote <repo> --line l` | Files a bug-tagged digest line as its own issue and queues it |
| `drover triage gather <repo>` | Gathers stray `follow-up: …` issues into the follow-ups digest |
| `drover triage bundle <repo> <n> <n>... --title t --spec <file> [--keep-open]` | Files one issue for 2 to 6 small open ones, so they are built, checked, reviewed and merged once ([bundles](operations.md#bundles)) |
| `drover triage unbundle <repo> <bundle> [<n>...] [--why reason]` | Puts issues of a bundle back in the queue alone; with no issue, undoes the whole bundle |
| `drover lessons check [--root dir] [--run]` | Lints `.drover/rules.md` and `.drover/lessons/*.md`; `--run` also runs their check commands (trusted repos only) |

No `triage` verb touches an issue with a live lane, an open PR, an open ask or the `keep` label. Details:
[operations](operations.md).

## Jobs, mirrors and backup

| Command | What it does |
|---|---|
| `drover jobs ls [--repo r]` | Every job of one or all repos: the built-ins, then configured jobs ([jobs](jobs.md)) |
| `drover jobs run [--repo r] [--force]` | Runs the due jobs now; `--force` runs them all, even in paused repos |
| `drover ratchet ls <repo>` | Each ratchet job of a repo: its skip line, or each metric's held value ([ratchet](ratchet.md)) |
| `drover ratchet measure <repo> --job j [--metric m] [--dir d]` | Measures a job's metrics in a checkout (default: this directory); records nothing |
| `drover ratchet file <repo> <from> --kind idea --share s --title t --body-file f` | Files an idea from a ratchet job's issue, queued by its share of the goal (`40x`, `50%` or `all`) |
| `drover ratchet file <repo> <from> --kind removal --title t --body-file f` | Files an unqueued `proposal:` feature-removal issue and `[queue it] [keep it]` owner ask (`shrink` only) |
| `drover ratchet file <repo> <from> --kind counterexample --title t --body-file f` | Files a `bug`/`repro` issue at the front of the queue with no owner card (`bug-tests` and `invariants` only) |
| `drover ratchet bugs [--root dir] [--lang l] [--repo r] [--mutants]` | Counts bug-linked tests/seeds (`bug_<n>_*`, `bug-<n>.toml`) — filtered to merged bug/`repro` issues when `--repo` is given — or surviving mutants in `.gatekeeper/baseline/rust-mutants.txt` |
| `drover ratchet invariants [--root dir] [--kind laws\|kani\|proptest\|all] [--lang l]` | Counts `[law]` gates in `.gatekeeper/gates/*.toml`, Kani proof harnesses, or property tests |
| `drover ratchet invariants [--root dir] --evidence [REPORT]` | [Audit law and Kani execution](ratchet.md#execution-evidence) against a clean checkout. Use `--json` for the inventory and evidence together. |
| `drover ratchet setup [--repo r] [--scan] [--items] [--dir d]` | Shows stored setup gaps from the last `setup-scanned` event, or runs a live scan (`--scan` / `--items`) |
| `drover setup scan <repo> [--items] [--dir d]` | Scans a repo checkout for missing needs and `<tool> setup --json` gaps, recording `setup-scanned` |
| `drover setup ls [--repo r]` | Shows stored setup gaps from the last `setup-scanned` event (read-only) |
| `drover bench status [--ms] [--iters n]` | Measures mean milliseconds per `DroverService::status()` call over a deterministic in-memory fleet (used by `.drover/ratchet/speed-app.toml`) |
| `drover bench idle-pass [--peak-mb] [--passes n]` | Runs idle `drive_now` passes over a deterministic in-memory fleet and prints peak resident memory in MiB (Linux `VmHWM` / macOS `/usr/bin/time -l`) |
| `drover bench wall [--prep cmd] [--clean-rust-workspace] [--pm-install] [--pm-script s] [-- cmd...]` | Measures a build or test command's wall-clock duration in milliseconds for `speed-build` recipes |
| `drover mirror-check <repo> --head <sha> --base <main-sha> --pr-body <file>` | Runs the existing snapshot gate once in an independent detached clone for [outbound evidence](outbound-ci.md). Requires an enabled status route. No status or merge is granted by this command. |
| `drover mirror-sync [--repo r]` | Pushes the configured external mirrors after a leak check |
| `drover mirror-watch [--repo r]` | Reads GitHub Actions runs on mirrors, files a `nightly` bug for a red run, publishes releases, and raises [intake asks](configuration.md#issues-from-a-github-mirror) for new GitHub issues |
| `drover backup install` | Writes `~/.config/drover/backup/litestream.yml` |
| `drover backup stream` | Streams `drover.db` (and `extra_dbs`) to object storage with Litestream, [one stream at a time](configuration.md#the-backup-stream) |

## Serving

| Command | What it does |
|---|---|
| `drover serve [--bind addr] [--hooks-bind addr] [--drive-secs n] [--ui-dir dir]` | Runs `/api/v1`, the event stream `/api/v1/stream`, MCP over HTTP at `/mcp`, and the UI; `--hooks-bind` opens an isolated listener serving only `/api/v1/hooks/{repo}` and `/api/v1/health` |
| `drover mcp` | Runs the MCP server over stdio ([MCP](mcp.md)) |
| `drover key create <name> [--read-only] [--answers <kind,…>]` | Creates a Bearer agent key for `/mcp`; it is printed once and only its sha256 is stored. With `--read-only` it can [list and read only](mcp.md#read-only-keys), and with `--answers` also [answer asks of those kinds](mcp.md#keys-that-may-answer-some-asks) |
| `drover key ls` | Lists keys |
| `drover key revoke <name>` | Revokes a key at once |

`serve` binds `127.0.0.1:7780` unless `--bind` or `bind` in the config says otherwise. It ticks the drive every
`--drive-secs` (default 30, `0` turns the timer off) and also as soon as something happens
([configuration](configuration.md#event-driven-drive)). `--ui-dir` (or `ui_dir` in the config) serves a
[drover-ui](https://github.com/jirathip-dev/drover-ui) build; without one, a small embedded page is served. To open it
under a host name, list that name in [`allowed_hosts`](configuration.md#host-names-of-the-server).

## Services and self-update

| Command | What it does |
|---|---|
| `drover timer install [--force]` | Writes and loads drover's per-user jobs; idempotent |
| `drover timer status` | Each job's files (`same`, `differs`, `missing`) and whether it is loaded; exits 1 when one is not current |
| `drover self-update [--dry-run] [--channel main\|staging] [--exe path] [--no-restart]` | Installs the release build of the channel's head and restarts the service |

On macOS the jobs are LaunchAgent plists, on Linux `systemctl --user` units. `dev.drover.serve` runs
`drover serve`, kept alive and logging to `serve.log` beside the state DB. `dev.drover.backup` runs
`drover backup stream` when `[backup]` is set. A job file with other contents is kept unless you pass `--force`.

launchd lets a job hold only 256 files open. `drover serve` raises that to 10,240 when it starts, or to the most the host
allows, and its checks and lanes get the same limit. The job file does not set it, so `--force` does not lose it.

GitHub `ci` compares a staging push with the previous tip from the push event, including every
commit delivered together. A missing, unrelated or empty range runs the full regular checks, as
does every main push. Pull requests use their base, head and body. The Actions summary names the
tested commit and lists each gate's result. Scheduled checks keep their own workflow.

After `ci` passes on a push, `.github/workflows/release.yml` publishes `drover-aarch64-apple-darwin`,
`drover-x86_64-unknown-linux-gnu` and `SHA256SUMS`. A push to `main` publishes `build-<sha7>`; a push to
`staging` publishes the prerelease `build-staging-<sha7>`. A `v0.x.y` tag on a commit of `main` publishes the same
files as a [milestone release](../CONTRIBUTING.md#milestone-releases), which `self-update` ignores.

The macOS binary in `build-<sha7>` and `v0.x.y` releases is signed with the owner's Developer ID certificate (identifier
`drover`, hardened runtime) and notarized by Apple before `SHA256SUMS` is made, in a job that does not build or start it.
Both binaries must then start and name the release's commit. If any of this fails, nothing is published. Prereleases
from `staging` are not signed this way: they carry only the linker's ad-hoc signature.
[Contributing](../CONTRIBUTING.md#signing-the-macos-binary) lists the secrets and how to check a download.

`drover self-update`:

1. downloads the build to `drover.new`;
2. checks the file against `SHA256SUMS`, and that its `--version` names the expected commit;
3. keeps the old binary as `drover.old` and swaps the new one in with one rename;
4. restarts `dev.drover.serve`. If the service does not answer `/api/v1/health` with the new commit in time, the
   old binary is put back.

On macOS, launchd keeps the signature rule of the binary it first started. When a build is signed differently, such as
the first Developer ID build after an unsigned one, launchd refuses it with `OS_REASON_CODESIGNING`. Only for that
reason, `self-update` registers the job again from its own plist and checks health once more. If that fails too, the old
binary is put back and registered. If the plist is missing, the job is not unloaded.

To repair a refused service by hand, run these two commands. If the second one fails with an input/output error, the old
job is still stopping: wait a few seconds and run it again.

```sh
launchctl bootout gui/$(id -u)/dev.drover.serve
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/dev.drover.serve.plist
```

The installed version does the update, so a version without this repair puts the old binary back instead. To move such a
version to a signed build, run `drover self-update --no-restart` and then the two commands.

With `[self_update] auto = true` the server does this by itself, after the running checks are done
([automatic updates](configuration.md#automatic-updates)).

A build that is not published yet is reported as waiting, not as an error. The config for it is under
[`[self_update]`](configuration.md#self-update-and-the-ui).

### Hosted runner shortages

`drover mirror-watch` reports `capacity` when GitHub confirms that a hosted runner never acquired
a cancelled job and every other job either succeeded, was skipped or has the same evidence. The
`mirror-ci-capacity` event records the run URL, attempt and commit once per attempt. Drover leaves
the run red and skips opening a code issue. It does not retry the workflow or change existing issues.

A later attempt gets a fresh decision, even after an earlier attempt opened a code issue. A
`mirror-ci-red` event records its attempt; an older event without one covers only the first attempt.
A job failure, missing evidence or a response larger than
the inspection limit follows the normal bug workflow. Drover checks up to 100 jobs per attempt,
four cancelled jobs and 100 annotations per cancelled job.

### Trusted nightly runs

The `nightly` watch reads only `schedule` and `workflow_dispatch` runs, because a pull request from a fork can
reuse the names of the mirrored branch and the workflow file. The run's commit must also be on that branch in the
local bare clone. `drover mirror-watch` reports `untrusted` for the newest run whose commit is not, and uses the
newest run that passes. With
[`nightly_tested_branch`](configuration.md#nightlies-that-test-another-branch), only `schedule` runs count, and the
commit must be on the branch GitHub lists the run under. Issue titles name the configured
workflow file, never the name the run gives itself.

### Tested snapshots

`drover promote REPO` reads the local Anvil forge and GitHub Actions. It reports the latest fully
green first-parent staging commit ahead of main, the count of newer commits waiting, and check
states and run IDs for the requested SHA (default staging tip). A red tip leaves an older green
candidate available. Review failed run IDs with mirror-watch. No queue drain is needed. A `failed` check has a
`reason` when GitHub had no machine for one of its jobs and no other job failed. The run still does not count: rerun
its failed jobs on GitHub.

Install the matching Anvil protection hook first. The trusted operator opts in by placing
`promotion.json` inside the bare repo. This also enables the Anvil main guard. Example policy
`{"github":"org/demo","ci":["ci.yml"],"nightly":["nightly.yml"]}` requires a scanned staging
mirror and working gh authentication. Use an explicit empty nightly list for no-op suites.
Only list workflows that actually run all required tests on success, including manual dispatch.

- `drover promote REPO --request SHA` requires a full pending SHA. After green push CI it can create
  a GitHub branch promotion/SHA for an already mirrored staging commit and dispatch missing nightly
  workflows. It reuses pending runs and retries a first timeout or startup failure once. Recheck
  status after dispatch. An uncertain write leaves a promotion-request-* marker in the bare repo.
  Verify the run on GitHub before manually clearing a stale marker. Pins are retained for audit.
- `drover promote REPO --prepare SHA` rechecks evidence and writes the local promotion/SHA branch
  and a ten-minute promotion-ready.json receipt bound to main and policy. Open an Anvil PR from
  that branch into main for owner approval. Preparation never merges, approves or deploys.
