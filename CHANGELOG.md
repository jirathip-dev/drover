# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Every lane on this host gets one folder for extra checkouts and build output outside its worktree, named by
  `DROVER_SCRATCH`, and its prompt says to use it and to reuse one target folder. The folder counts towards
  `worktree_budget_gb`. Drover clears idle build output in it when space runs low, and removes it after the issue has
  merged or closed. A checkout with uncommitted or unpublished work stays and is reported, also one inside build output.
  A Codex lane can write to the folder from its sandbox. When space stays low, the
  `housekeep` event names the largest entries in `largest_scratch`. See
  [scratch folders](docs/configuration.md#scratch-folders-of-lanes) (#428).
- `premerge_cmd` under `[repo.<name>]` is a quick check of the tree a merge would create, run right before Drover merges a
  PR or a batch. If it fails, the PR is not merged and gets a fix round with the output. If the integration branch moves
  meanwhile, it runs again. `premerge_timeout_secs` is its time limit. Off by default; an older Drover ignores both keys.
  See [configuration](docs/configuration.md#a-quick-check-right-before-a-merge) (#352).
- A PR that is refused only because it lowers the number of laws, proofs or bug tests now asks the owner once, with both
  numbers and the names of what goes. An approval counts for that PR only, and only down to that number. Before, such a PR
  could not pass even with the owner's yes. See [lower counts](docs/ratchet.md#lower-counts-the-owner-approves) (#569).
- Full checks on this host now run one at a time, across all repos and with the official checks included. A lane is told to
  start its full check with the new `drover full-check`, which waits for its turn. `[check_runner.local] max_running` sets
  how many may run at once. `light_fix_checks` stays off by default. See
  [one full check at a time](docs/configuration.md#one-full-check-at-a-time) (#527).
- `whole_suite_gates` under `[repo.<name>]` lists the gates that run the whole test suite. When one fails and
  `light_fix_checks` is on, the fix lane is told to run only the tests that failed, by name, and not the gate. A check on
  another machine sends these names back. With `light_fix_checks` and no Gatekeeper report, the lane is told not to rerun
  the full check, even if that is the command that failed. Empty by default. See
  [light checks](docs/configuration.md#light-checks-in-fix-lanes) (#531).
- `heavy_remote` under `[repo.<name>]` lets lanes send long commands, such as `nextest`, to a build machine of the
  `runners` tool through the existing wrappers. Such a command takes no build slot of this host. If no machine takes it, it
  waits for a slot and runs here, and `drover heavy status` says why. Only a copy of the files is sent, after a scan for
  private names and secrets, and not the history. Off by default. See
  [long commands on a build machine](docs/configuration.md#long-commands-on-a-build-machine) (#301).
- `[[repo.<name>.auto_answer]]` lets Drover give a routine answer itself, up to a limit per PR: retry a stuck merge, or
  give one more fix round after a round that made progress. Nothing else can be answered by a rule. Each answer records an
  `ask-auto-answered` event with its evidence. Off by default. See
  [answers Drover may give itself](docs/configuration.md#answers-drover-may-give-itself) (#349).
- A webhook delivery that fails is tried up to three more times, and each failed try records a `webhook-failed` event.
  See [outgoing webhooks](docs/configuration.md#outgoing-webhooks) (#349).
- `drover key create <name> --answers <kind,…>` makes a key that can read, and answer only asks of those kinds. See
  [keys that may answer some asks](docs/mcp.md#keys-that-may-answer-some-asks) (#349).
- `resolve_files` under `[repo.<name>]` names the files `resolve_cmd` rebuilds. Two PRs that conflict only in these files
  no longer wait for each other's review. An older Drover ignores that key. See
  [configuration](docs/configuration.md#conflicts-in-generated-files) (#508).
- Before Drover closes a cloud lane whose last turn did not end by itself, it looks at the lane. A `cloud-lane-seen` event
  keeps what it saw: the end of the last turn, the exit code, Shed's states, and the kinds of the last steps. It holds no
  text of the agent and no command (#509).
- When space runs low while a pull request is checked on another machine, Drover removes the debug build output of its
  checkout, largest first, until there is enough. The checkout must be clean and published, with no lane or process in it.
  See [build output while a check runs elsewhere](docs/configuration.md#build-output-while-a-check-runs-elsewhere) (#463).
- `private_names_files` under `[repo.<name>]` reads private names from files on the host, so that they need not stand in
  `drover.toml`. Drover does nothing in a repo while one of its files cannot be used. See
  [private names from a file](docs/configuration.md#private-names-from-a-file) (#538).
- `fix_repos` under `[cloud]` lets the fix lanes of a repo run on a cloud VM after a failed review or check, in a folder of
  their own. Drover adds the commits to the PR only while the PR is still at the head the lane started from and Shed
  0.7.0 or later reports which commit was the VM's last. Otherwise it keeps them on this host, and the next fix runs here.
  After a cloud fix with an unknown, incomplete or empty result, all later fixes of the PR do. Do not go back to an older
  Drover while a cloud fix is out. Off by default. See
  [fix lanes on a cloud VM](docs/configuration.md#fix-lanes-on-a-cloud-vm) (#489).
- Before a lane or a local check starts, Drover removes old copies of programs and libraries from its build folder. Only
  what Cargo cannot use again goes, and a folder in use is left alone. The freed space is recorded as a `disk-reclaimed`
  event.
  See [old copies in a lane's build folder](docs/configuration.md#old-copies-in-a-lanes-build-folder) (#462).
- `[check_runner.<name>]` adds a check runner of your own. `bin` is an adapter program that runs one check on a machine
  elsewhere. The runner has its own switch, repos, slots and time limit, and its adapter says before a check starts if it
  belongs there. A runner that cannot finish a check falls back to this host without a fix round. Edits apply without a
  restart. Off by default. `github` and `azure` are no longer reserved names. See
  [check runners](docs/configuration.md#check-runners) (#335).
- The status says on which machine each lane and check runs, since when the check runs, and how many check slots each
  machine has, uses and has pull requests waiting for. `label` under `[check_runner.<name>]` and `[cloud]` names the
  machine; an older Drover refuses that key. See [where lanes and checks run](docs/api.md#where-lanes-and-checks-run)
  (#476).
- `blockers_only_from_round` under `[repo.<name>]` sets the review of a PR from which only P0 and P1 findings fail it.
  The default is 5, which is now the fifth review and was the one after the fifth fix round. See
  [review rounds](docs/configuration.md#review-rounds) (#454).
- `drover needs-you` lists a database whose backup keeps failing (`backup`), and `max_lag_secs` under `[backup]` sets how
  long that takes. See [the backup stream](docs/configuration.md#the-backup-stream) (#433).
- Drover clears the build output of a merged issue within minutes, not only when disk space runs low. The folder must be
  idle, clean and published, and reports, logs and unknown files stay. This covers every target triple, and each cleared
  folder gets a `disk-reclaimed` event with the bytes freed. See
  [build output of merged issues](docs/configuration.md#build-output-of-merged-issues) (#425).
- `drover serve` can keep itself on the newest build of its channel, with `auto = true` under `[self_update]`. It starts no
  new checks, lets the running ones finish and count, and then restarts, with the same health check and rollback as
  `drover self-update`. It never goes back to an older build and tries each build once. The status names the build and the
  checks it waits for. Off by default. See [automatic updates](docs/configuration.md#automatic-updates) (#390).
- Cloud lanes take no heavy build slot of this host, so they start while all slots are full. `max_in_flight` and Shed's
  number of VMs limit them. A lane that falls back to this host waits for a slot first. After a failed start, a repo
  tries no more VMs in that drive, and a full VM limit does not use up an issue's try. A VM that comes up after Drover
  stopped waiting for it is closed. See
  [cloud lanes](docs/configuration.md#cloud-lanes) (#331).
- Impl lanes of listed repos can run on a throwaway cloud VM through Shed 0.4.0, with `[cloud]` in `drover.toml`. Drover
  scans the prompt and the commits for private names first, falls back to this host when a VM does not start, and pushes
  and opens the PR itself. Off by default. See [cloud lanes](docs/configuration.md#cloud-lanes) (#327).
- Lanes now carry `model_name` beside `model`: the model's name on the agent's own menu, such as `Opus 5.6` for `opus`.
  It works the same for every provider and is left out when Shed gives no name. See
  [the API](docs/api.md#the-model-of-a-lane) (#375).
- Webhooks can send `needs_you.opened` and `needs_you.cleared`, once each per item and not again after a restart. A
  webhook without an `events` filter gets them too. See
  [watch what needs you](docs/configuration.md#watch-what-needs-you) (#368).
- `drover key create <name> --read-only` makes an agent key that can list and read over MCP. Tools that change something
  are left out of its `tools/list` and refused, and private names are masked in the lane output it reads. See
  [read-only keys](docs/mcp.md#read-only-keys) (#368).
- `drover needs-you`, `GET /api/v1/needs-you` and the MCP tool `drover_needs_you` give one answer to what needs the
  owner: open asks, lanes without progress for 8 hours (`stuck_lane_secs`) and mirrors that keep failing. A source that
  cannot be read is named and is never reported as fine. `mirror-failed` events now include the cause of a failed
  request. See [the API](docs/api.md#what-needs-you) (#367).
- A spike's promote-or-drop ask now shows the short answer, the recommendation and a link to the full note, with the PNG
  mockups the lane saved in `docs/design/spike-<N>/`. Drover keeps copies until the ask is settled, so they stay visible
  after the worktree is cleaned up. See [spikes](docs/operations.md#drover-queue-add-repo-issue---spike---spike-timebox-2h)
  (#366).
- Drover keeps the pets the apps show for each agent, and which agent uses which. `/api/v1/pets` lists them, chooses one
  for an agent, adds one from a link or a zip, and removes one. Horse, Sheepdog, Drop and Bunny are built in. Added pets
  are checked and only their picture is ever served. See [the API](docs/api.md#pets) (#369).
- `drover triage bundle` files one issue for 2 to 6 small, related ones, so they are built, checked, reviewed and merged
  once. With `--keep-open` the originals close when the bundle's PR merges. `drover triage unbundle` undoes it or takes
  one issue out. `auto_bundle` under `[repo.<name>]` lets the scheduled triage job do this; it is off by default. See
  [bundles](docs/operations.md#bundles) and [configuration](docs/configuration.md#bundles-of-small-issues) (#355).
- `url_file` and `secret_file` under `[[webhook]]` keep a webhook's address and secret out of `drover.toml`. If a file
  cannot be used, nothing is sent and a `webhook-skipped` event says why. See
  [outgoing webhooks](docs/configuration.md#outgoing-webhooks) (#351).
- Each repo picks its host with `provider` = `anvil`, `github`, `azure` or `forgejo`. On GitHub and Azure, Drover scans
  every commit of a branch for secrets and private names before it pushes, and counts a merge only when the host confirms
  it. `drover move` copies a repo's history to another host once. See
  [host-agnostic repos](docs/architecture/multi-host.md) (#337).
- `queue_items[].batch` and `queue_items[].checks_alone` in the status show which batch a PR is in, or why it is checked
  alone. A new `batch-left-out` event records each PR left out of a batch, with the reason (see
  [the API](docs/api.md#batches-in-the-status), #340).
- `resolve_cmd` under `[repo.<name>]` rebuilds conflicting generated files when Drover merges the integration branch into
  a PR, so those conflicts need no fix lane. Drover checks the result and falls back to the fix lane. Off by default (see
  [configuration](docs/configuration.md#conflicts-in-generated-files), #310).
- `light_fix_checks` under `[repo.<name>]` lets fix lanes of a Gatekeeper repo rerun only the failed gates, the core
  gates and related tests, and leaves the full check to the official run. After two failed fix rounds in a row the
  lane runs the full check once. Off by default. `checks-fail` events now list `failed_gates`. See
  [light checks](docs/configuration.md#light-checks-in-fix-lanes) (#300).
- The macOS binary of `build-<sha7>` and `v0.x.y` releases is signed with a Developer ID certificate (identifier
  `drover`, hardened runtime) and notarized before `SHA256SUMS` is made. A failure publishes nothing. `staging`
  prereleases stay unsigned (see [contributing](CONTRIBUTING.md#signing-the-macos-binary), #302).
- Outbound CI can show a passing PR check on the squash merge that landed it, when both commits have the same Git
  tree. The status says that the same files were checked before the merge. It is for display only and old merges are
  not backfilled. See [squash merges with the same files](docs/outbound-ci.md#squash-merges-with-the-same-files) (#298).
- A [workflow page](docs/workflow.md) shows how an issue becomes a merge and what each check is for. `drover workflow`
  prints its main diagram, which a test keeps in step with the code (#296).
- Set `issue_intake = true` on a GitHub mirror to get one owner ask per new GitHub issue. Approved issues are copied
  to the repo's own host as quoted text, unqueued, and get one comment when the fix is on the mirror (#278).
- `batch_max` under `[repo.<name>]` checks and lands several reviewed PRs together, with one check on their combined
  tree. A failed batch is split to find the PR that broke it, and only that PR gets a fix round. Off by default (see
  [configuration](docs/configuration.md#batches-of-reviewed-pull-requests), #294).
- Mirrors can set `nightly_tested_branch` when GitHub's default branch differs from the branch the scheduled
  nightly checks out. Mirror watch then reports and files those runs against the tested branch (#277).
- A repo's PR check can run on another machine through the `runners` tool, with an ordered fallback, by setting
  `check_runners`. Remote checks have their own slots, so they do not hold the local worker. Remote runners are off
  until the owner enables one and names the repos it may see. See
  [check runners](docs/configuration.md#check-runners) (#295).
- A `v0.x.y` tag on a commit of `main` publishes a milestone release with the same files as `build-<sha7>` and notes
  from this changelog. The newest milestone is GitHub's Latest release. `drover self-update` keeps following
  `build-<sha7>` (#281).
- `GET /api/v1/jobs` shows the latest nightly run seen on a watched GitHub mirror when `local_nightly` is off, with
  `source` set to `mirror` (#275).
- Each agent lane gets a private `TMPDIR` that Drover removes when the lane ends. Housekeeping prunes directories
  whose lane is gone. Set `TMPDIR` in `[repo.<name>.env]` to opt out (#269).

- Send iOS alerts and Live Activity pushes through a shared loopback relay with the opt-in `[push.apns]`
  settings. Payloads hold only fixed text, an ask id and counters. The token endpoints and the relay contract
  are in the [HTTP API](docs/api.md) (#274).

- Add an opt-in [outbound CI pilot](docs/outbound-ci.md) for verified commit statuses and a separate,
  bounded Linux job on GitHub or Azure. Existing mirrors and gates keep their defaults (#221).

- Limit heavy commands across participating repos independently of open agent sessions with the
  opt-in `heavy_commands` setting and inspect wait times using `drover heavy status` (#219).

- `drover-laws` now holds the stage statechart, overlap wait order, HAR public-tracker isolation and ratchet idea
  placement, each proven with Kani on every PR (24 proofs in `local/kani-invariants`, alongside the three
  separate law gates). Core calls these laws directly (#169).

- Drive checks available space before starting heavy builds and checks. It can reclaim old, ignored Cargo
  incremental caches and defer new work until the configurable disk reserve recovers (#189).
  If those caches run out, it can reclaim verified idle debug libraries from both Cargo layouts, `deps` and
  `build/<package>/<hash>/out`, in up to three batches per pass. Hourly cleanup
  retries a busy drive lock and records when work is skipped or held (#237).

- Heavy repos can opt into `finish_prs_first` to advance ready merges and reviews and share building
  slots between repairs and eligible new work. Existing scheduling stays the default (#208).

- Audit Gatekeeper law and Kani execution against current declarations in the CLI and weekly invariants job (#207).
- Inspect, request and prepare tested Anvil staging snapshots with `drover promote` (#171).

- Drive recovers issue worktrees with missing or invalid Git metadata when no live lane uses them. The
  `worktree-repaired` event identifies the saved checkout for recovering local files (#154).
- A README, logo, `CONTRIBUTING.md`, `SECURITY.md`, this changelog and focused docs for the commands, the config
  file and the MCP tools (#32).
- `drover prs edit` and a host PR edit for Anvil, Forgejo and GitHub. Before a check run, drive pushes a PR body the
  lane wrote to `.drover/pr-body.md` (or a `target/gatekeeper/pr-body.md` with a `## For humans` part), so the
  `core/pr-body` gate reads it. Each file is tried once (a file equal to the live body counts as tried, and a
  refused body is kept in `target/gatekeeper/pr-body.failed.md`), so a leftover file never overwrites a later edit.
  A lane rewrite of the gate file counts even when its text matches drive's last copy (#50).

### Fixed

- A failed check that also changed a file in its checkout, such as a failing case that a property test saves, is no longer
  thrown away. It goes to a fix lane that gets the failure and the names of the files. A passed check that left an edit
  still does not count, also in a manual `drover drive`, but a lane or the owner now hears of it. Before, the PR waited and
  nobody was asked. See [checks that change files](docs/operations.md#checks-that-change-files) (#589).
- `drover serve` stops driving as soon as it is told to end. No new drive, timer job, check or lane starts, and a running
  drive stops before its next repo, issue or lane, without a `drive-error`. `GET /api/v1/stream` ends at once and other
  open connections get three seconds, so an open dashboard no longer keeps the old server alive. See
  [when the server ends](docs/operations.md#when-the-server-ends) (#513).
- A changed PR text now ends its running check after about a minute, like a new commit does. Before, the check ran to its end and
  its result was thrown away. The `checks-stale` event says why in `reason`, the issue no longer shows `checks running`
  after it, and Drover does not repeat a failed check whose result can no longer count (#512).
- A review that cannot reach `sccache` in its sandbox no longer makes the next check fail. Cargo saved the failed answer
  of the compiler in the build folder and used it again, so a good PR went through a fix round with nothing to fix.
  Checks, ratchet measures and lanes now run with `CARGO_CACHE_RUSTC_INFO=0`; a value in the repo's `env` wins. See
  [the notes on `sccache`](docs/configuration.md#free-space-for-builds) (#568).
- A restart or crash of Drover no longer throws away a running check. The check of a pull request on this host goes on
  alone and keeps its result on disk. The next Drover takes it back if the pull request is unchanged, and otherwise ends it
  with `TERM` before the new check starts. See
  [a restart during a check](docs/operations.md#a-restart-during-a-check) (#430).
- Private names no longer leave this host in texts that people type, in asks and in issues Drover files. On a public
  tracker an issue, `drover amend`, `triage bundle`, `triage fold`, `triage unbundle --why` or `ratchet file` with one of
  the repo's `private_names` is refused with the line to change. What Drover writes there itself shows `***`. Webhooks with
  `full_data` and pushes to a browser or phone show `***` for the names of every repo and say so. `drover move` to GitHub
  stops when the old slug holds such a name. See [private names in what Drover
  sends](docs/configuration.md#private-names-in-what-drover-sends) (#555).
- A check that ends because this host is out of disk space or open files no longer counts as a failed check. Drover
  records `checks-error`, blames no commit and starts no fix lane. It checks again after 1 minute and waits longer each
  time. After five such errors in a row at one commit it asks you, and the ask names the problem. A gate or a ratchet
  measurement that really failed still fails the check. `drover serve` now raises its own open-file limit, because
  launchd starts it with 256. See [a check that the host breaks](docs/operations.md#a-check-that-the-host-breaks) (#288).
- The ask after the last fix round counts the rounds you granted. It said 20 after 29 fix lanes. Rounds granted before
  this version are not counted (#288).
- An issue whose lane or checkout cannot be started no longer stops its whole repo. Before, the error ended the pass, so
  the issues behind it got no update, check, review or merge until it cleared. Now the pass goes on. One `drive-error`
  event names the issue for each row of failures, and the next try waits 30 seconds, then up to 5 minutes. A checkout
  that a live lane still uses is a normal wait in `drover waiting`. See
  [a lane or check that cannot start](docs/operations.md#a-lane-or-check-that-cannot-start) (#360).
- An impl lane that rightly stops without a PR is no longer started again up to `max_rounds` times. It ends with a line such
  as `NO PR: blocked - <reason>`, and Drover asks the owner once, with that reason. After a crash the next lane is still
  started, and it is told what the last one said. See
  [an impl lane that ends without a PR](docs/operations.md#an-impl-lane-that-ends-without-a-pr) (#438).
- A new lane, also of a scheduled job, no longer starts on an account that is at its limit. Drover takes the next account
  with headroom first. If there is none, no lane starts and `drover waiting` shows when the first limit ends, instead of a
  `drive-error` at every drive. See
  [account rotation](docs/configuration.md#stalled-lanes-and-account-rotation) (#485).
- A lane whose turn has ended no longer counts as working when Shed still shows a step of the agent that was never closed. A
  review with a hanging command kept its place, and its verdict waited, for up to `stuck_lane_secs`. Now the verdict counts
  at once, and what an impl or fix lane left running gets the usual hour (#506).
- On a busy Linux machine, Drover no longer waits up to 30 seconds after a command that it stopped has already ended. Any
  other process that ended during the look at `/proc` made that look count for nothing (#549).
- `drover triage gather` no longer closes the follow-ups digest of a renamed repo or a task titled `Follow-up #12: …`. It
  gathers only issues titled `follow-up: …`, and leaves one with a body over 2 KiB. While the only open digest has another
  repo name, `gather`, `age`, `dedupe` and `promote` stop and name it, and no second digest is made. See
  [`drover triage`](docs/operations.md#drover-triage-verb) (#235).
- Drover's own conflict tests follow the `.gitattributes` of a repo, as the real merge does. Before, a file set to
  `merge=union` still counted as a conflict there. This needs Git 2.41 or newer; an older Git tests as before. This repo
  now sets it for `CHANGELOG.md`, so two PRs that each add an entry no longer cost a fix round (#486).
- A claimed issue no longer takes a place under `max_in_flight` while no lane and no check of it runs, and it no longer
  counts as a repeated failure for `auto_recovery`. Before, PRs that somebody else worked on could keep every new lane
  from starting. When `auto_recovery` holds an issue, `drover waiting` and the status now name it with the issues that
  keep failing (`recovery_issues`), and it is no longer blamed when only `max_in_flight` is full. An issue whose PR was
  closed waits for a free place when the repo is over `max_in_flight` (#541).
- A PR that says it does only part of its issue no longer closes it. With `Refs #N` or `Part of #N` in the body, and no
  `Fixes #N` or `Closes #N`, the issue stays open with a comment that the rest is still to do, and is not queued again by
  itself. This also holds for batches, owner merges and rethinks. See
  [the workflow](docs/workflow.md#around-the-main-path) (#444).
- Drover ends what a command left running more reliably. One `KILL` could miss a process that was just being started, and
  the run then counted as `Unsettled`. Drover now sends it again until it sees nothing of the group at work, and only
  before it collects the first process, as the number of the group can go to somebody else after that (#530).
- A claim or a pause while a check runs no longer throws its result away. Drover saves the result and goes on from it when
  the claim or the pause ends. If the text of the PR or `check_cmd` changed by then, the check runs again. A new `checks-unsaved` event
  says why a result could not be saved. See [local checks](docs/operations.md#local-checks-during-a-daemon-drive)
  (#529, #512).
- A Forgejo token no longer shows up in the process list, and Git sends it only to the server of its repo. Before, it was
  part of every Git command line, and Git sent it to any server it talked to, such as that of a submodule or a redirect.
  Git no longer follows a redirect for such a repo: if your `clone_url` or `api_url` redirects, for example from
  `http://` to `https://` or from the old name of a repo, set the final address. The error says so, and Drover then moves
  the clone it already has to that address. This needs Git 2.31 or newer. See
  [host logins](docs/configuration.md#host-logins) (#141).
- On Anvil, a check with a state Drover does not know, such as `cancelled`, `timed_out` or `skipped`, or with no state,
  now counts as failed and starts a fix round. Before, the PR waited for it without end. `queued` and `in_progress` count
  as running. The states that Drover and Anvil write themselves mean what they did (#204).
- A failed ratchet measurement says why: the end of its command's stderr and stdout follows the exit status, at most 45
  lines and 3,500 characters each. `drover bench wall` shows the output of the failed build or test the same way. Private
  names and the values under `[repo.<name>.env]` are masked before anything is cut off (#150).
- Ratchet measurements run in the shell of the repo's check: a login shell with the check's `PATH` and the variables of
  `[repo.<name>.env]`. Before, a repo could pass its check and fail its measurement for want of a tool (#150).
- The PR of a ratchet job needs a better value of that job. A better value of another job no longer hides a flat PR from
  `RATCHET_FLAT` (#150).
- A ratchet job that skips again for the same reason after a run shows its skip line again (#150).
- A new commit on a PR whose law-list question is still open waits for that question, and does not go on as if nobody was
  asked (#150).
- A failed ratchet measurement of a PR check says which side failed, `base` or `head`, with the short commit. If it
  fails only at the base and works with the PR, the PR passes and the output of its check ends with a note. See
  [the ratchet check part](docs/ratchet.md#the-ratchet-check-part) (#210).
- Tests linked to bugs that were fixed before the repo came to Drover count in `bug-tests`. On its next pass over a repo,
  Drover saves once which issues with the label `bug` or `repro` are closed on the host. The list never changes after
  that, and an outage of the host does not lower the count. See [recipes](docs/ratchet.md#recipes) (#273).
- A mirror that keeps failing now asks the owner once, with the branch, the host, the time of the first failure and the
  reason. The ask opens after three failed pushes over at least an hour, or at once when the leak scan refuses a push,
  and closes by itself after a successful push. For a refused push it names the commit and the `anvil mirror` command
  that shows the rule and the file. The service no longer tries a refused commit again until the branch changes;
  `drover mirror-sync` still does. `drover doctor` lists each mirror whose last push failed. Only pushes of the mirror
  pass count, not those right after a merge (#524). See [outbound
  mirrors](docs/configuration.md#outbound-mirrors-and-checks) (#317).
- A mirror push that takes longer than 15 seconds is no longer recorded as failed when it lands, and is not pushed again
  in every pass. The mirror pass waits up to two minutes, then reads the branch on the mirror to see if the commit is
  there. While a push without an answer may still be running, the pass starts no second one for that branch. A push
  counts as done only for the commit Drover read before it, also without `batch_mirrors`. See [outbound
  mirrors](docs/configuration.md#outbound-mirrors-and-checks) (#316).
- Mirror events, asks, `drover doctor`, `drover needs-you` and `drover mirror-sync` no longer show text from Git, SSH or
  Anvil, which could hold logins. A failed push has one `reason` from a fixed list instead of `error`, and the mirror's
  address is shown without login and query. Older events are shown the same way, and the stored rows do not change
  (#316, #317).
- The leak scan now also reads who wrote each commit. A name or email of an author or committer that holds one of the
  repo's `private_names` stops a push by Drover, and `drover move` also checks the authors of tags, issues, pull requests
  and comments. The report counts them and never shows them. Commits that are already on the integration branch are not
  scanned again, so they stop no push. If a Git identity you use is in `private_names`, change one of the two before you
  update. See [private names in authors](docs/architecture/multi-host.md#private-names-in-authors) (#357).
- The daily setup scan no longer names a private repo on the tracker of a tool. Closing a tool's gap says only that no caller
  reports it any more, and the event keeps the repo and the commit. The scanned repo's `private_names` are masked, and
  secrets left out, in every gap that is filed in another repo, also in the name of the tool. An open gap with a private name in its title is closed
  once and filed again with the name masked; its old text stays on the tracker until you edit it (#199).
- `drover signal` masks the repo's `private_names` and looks for secrets before it files a signal. On a public tracker a
  signal with a secret is not filed: the owner gets an ask, `drover held <id>` prints the signal, and the command prints
  `held <ask>`. A private tracker gets the signal without the secret. In `--json`, `issue` and `issue_url` are missing
  when a new signal is held. A signal with a masked source or key has a number after its key and in its marker, so two
  signals that look the same stay two issues. See [held texts](docs/public-contracts.md#held-texts) (#198).
- Promoting a spike no longer shows a private repo on the tracker of another repo. The private names of both repos are
  masked, a public tracker gets no spike repo, issue number, branch or commit, and a proposal that names the private repo,
  looks like it holds a secret, or is about security on a public tracker is filed in the spike's own repo instead. The
  Promote ask now lists every other repo that would get an issue. If a repo is attached, detached, moved or changes its
  host after that, Drover files nothing there and asks again. So does an ask from before this update that would file in
  another repo. Private names are also masked in Drover's own comments on a private tracker. See
  [the spike lane](docs/architecture/spike-lane.md#5-promote) (#385).
- What a lane wrote is checked before Drover puts it on an issue. Review findings, design notes and spike findings with
  something that looks like a secret stay off a public tracker, and so do findings about security. A private tracker gets
  the rest of the text. Drover keeps the whole text, tells the owner in an ask, and the new `drover held [id]` prints it.
  Fix lanes still get all findings. The whole text is checked as the lane wrote it, before names are masked or a part is
  cut off. Spike findings on a public tracker do not name a private repo that a proposal is for. See
  [held texts](docs/public-contracts.md#held-texts) (#197).
- `drover key create` fails when the system gives no random bytes. Before, it made a key from the time, the process number
  and the name, which could be guessed. Keys you already have keep working (#143).
- `drover serve` no longer follows a symlink out of `ui_dir`, and the image of an ask is no longer read through a folder that
  became a symlink after the ask was opened. Both could show other files of the machine. Links that stay inside `ui_dir`
  still work (#142).
- The output of a lane can be read only for Drover's own lanes, and `private_names` are masked in it for everyone. Before,
  `GET /api/v1/lanes/{name}/tail`, `drover_lane_read` and `drover lanes tail` also showed any other Shed session of the
  machine, such as a shell of the owner, and only a read-only key got the names masked. Agents can still read every lane
  of the fleet (#139).
- The page that `drover serve` shows without `ui_dir` no longer runs script that is hidden in the text of an ask, a lane or
  a repo name, and it links only to `http` and `https` addresses. The browser now also refuses any script but the page's
  own, and other sites cannot show the page in a frame (#138).
- Errors of Shed and of the code host no longer count as "nothing there" (#148):
  - While Shed cannot list the lanes, no heavy build slot and no `serial` lock counts as free.
  - When the host cannot say how a PR's checks stand, the PR waits for the next drive. Before, Drover ran the checks
    again, or passed them in a repo without a check command.
  - A lane whose first prompt fails is closed. Before, it kept its name in Shed and blocked its repo. If Shed cannot
    close it either, it stays tracked and a later drive closes it (`lane-unclosed` event), also when its issue was
    dequeued meanwhile. Until then it holds its build slot, its `serial` locks and a place in `max_in_flight`, and the
    captures of a verify lane are cleared once more after it is gone. The drive that closes it can use the slot again.
  - A `drive-error` event no longer holds the `private_names` of its repo.
  - Merged and closed issues no longer count toward the lowered limit of `auto_recovery`.
  - A lane that Drover closes gives its heavy build slot back in the same drive, and a fix lane that is respawned after
    a stall or on another account goes on with its fix round and uses up no other. It also goes on with local edits or an
    unfinished merge, and keeps its round while host CI is pending and no slot is free.
  - A lane that Shed could not close stays tracked and keeps its slot, and Drover tries again at each drive. It keeps why
    it closes the lane, so a lane that Shed killed but could not remove is not taken for one that finished.
  - A fix lane that is stopped more than once in a round still finds the merge conflict that began it, and goes on when
    its checkout has become clean. A claim ends such a round for good, also while Drover starts the next lane.
  - A lane that rebases after a failed merge can go on with its local edits too.
  - A PR that Drover finds during a drive counts once toward `max_in_flight` before any new issue starts, also when its check
    is put off until after the new builds.
  - A lane is not closed for a stall or an account change if the issue was claimed or changed at that moment. The next
    drive decides again.
  - A failed PR or checks lookup no longer turns a check that has to run again into a fix round.
- `drover promote` gives the `reason` when a run failed only because GitHub had no machine for a job. Such a run still
  does not count. See [tested snapshots](docs/commands.md#tested-snapshots) (#487).
- `drover mirror-watch` always asks github.com, also when `GH_HOST` names another server. Before, it could read the runs
  of another repository there and file a false bug (#487).
- A fetch in one lane no longer deletes `origin/<integration>` for every worktree of the repo when the host's Git config
  has `fetch.prune=true` or `remote.origin.prune=true`. Drover turns both off and sets a fetch refspec in its own clone,
  also in clones it already has, so `git fetch origin staging` in a lane now updates `origin/staging`. A clone that can't
  save these settings, or that is no valid bare clone, is an error and no other repo is changed. A check, its ratchet
  part, a batch check, the choice of PRs for a batch or an early `core/pr-body` gate that finds the ref missing fetches it
  once, within the time limit of the check. If that fails or takes too long, it is a host error: no failed check, no
  skipped runner, no PR left out of its batch and no fix round (#439).
- A check that passes its time limit gets 30 seconds to clean up, on this host as well, and then its whole process group
  is ended. A new `drover serve` ends the checks that a crashed or killed one left running, before others start in their
  folders. If it can not make sure of that, the checks of that repo wait until it can, and a check that leaves something
  running that can not be ended does not count. A command that waits for a
  machine can say so with the file in `DROVER_CHECK_WAITING`, and the time limit stands still meanwhile. See [check
  runners](docs/configuration.md#check-runners) (#473).
- A PR whose work already reached the integration branch another way is no longer updated, checked, reviewed, fixed or
  merged. Drover asks the owner once, names the commit that brought the work if it finds one, and offers to close the PR
  and the issue, to close only the PR and queue the issue again, or to keep it. Before, Drover spent lanes and checks on
  it and then said that it "did not merge". See
  [the runbook](docs/operations.md#a-pr-whose-work-is-already-on-staging) (#361).
- Every failed review of a PR now counts as a review round, also when an outside agent claims the issue, repairs the PR
  and gives it back. Before, such a PR stayed at the same round and never reached the reviews that only P0 and P1
  findings fail. The second review (`verify`) now follows the same limit on what fails a PR. `max_rounds` still counts
  only Drover's own rounds, so these repairs do not bring its question closer (#454).
- A review that ends just as its lane is stopped, its issue is parked, its PR gets a new head or another PR replaces it
  is dropped whole. Before, Drover could still post a comment that promised a fix round or another review. Drover now
  asks the host for the PR before it uses a review, so a push it has not seen yet counts too. The old findings are not
  posted and add no round, and the new head or PR gets its own review. While the host does not answer, the finished
  review is kept (#454).
- HAR captures of a second review are scrubbed as soon as its lane has ended, also while the host is down. Before, raw
  tokens stayed on disk until the host answered. Findings from the captures are filed only after the result is saved, so
  a result that is dropped files no issues (#454).
- A PR no longer repeats its full check each time another PR merges first. After one repeat it has a place in line, and
  later merges in that repo wait until it lands or fails, for at most `merge_turn_secs` under `[repo.<name>]` (default 4
  hours, `0` turns it off). See [merge turns](docs/configuration.md#merge-turns) (#381).
- A running check ends within about a minute when its PR gets a new commit, is closed or is merged. Before, the old check
  ran to its end first. The new commit is checked next, no fix round is used, and `checks-stale` names both commits. A
  waiting self-update no longer waits for such a check. See
  [local checks](docs/operations.md#local-checks-during-a-daemon-drive) (#443).
- A finished check no longer gets a verdict when its checkout was edited, or its PR got a new commit, while the result
  waited for another drive to end. Drover looks at the checkout again after such a wait and reads the PR from the host
  instead of its cache (#443).
- A check command that Drover stops now has 10 seconds to clean up even when a shell started it. Before, its cleanup was
  cut off as soon as that shell ended (#443).
- A check no longer waits for a built-in ratchet scan (bug tests, invariants) once it is stopped or the scan's time budget
  is over. Before, a scan that had started ignored both (#443).
- A long review no longer loses its first, most serious findings. Drover takes the reviewer's whole final message,
  without the progress text before it, and posts all of it on the issue, in parts where the host limits a comment. The
  fix lane gets every finding. Those too long for its prompt are in `target/gatekeeper/findings.md` in the worktree, and
  the prompt names that file. The short text in the `review-verdict` event starts with the review's opening and first
  finding, and any text that is cut says so. Findings spread over several messages stay together with the text between
  them, also when the last message only sums them up. The latest verdict counts. `VERDICT: PASS` counts only alone on
  its line and not in code, in a quote or struck out, also when the code or the quote goes on over several lines, and a
  later fail such as `Final verdict: FAIL (blocking)`, `__Verdict__: FAIL` or `Correction: FAIL` takes an earlier pass
  back and keeps the findings before it. When the host refuses a comment, a `review-comment-failed` event and the drive
  report say so. A review whose turn ended with an error, such as a provider's safety filter, a login failure or a lane
  killed while it worked or waited for an approval, is never a pass, also when the lane has hibernated or finished
  another turn since. Drover keeps its text on the issue, runs the review again, and asks the owner after a second
  error. A review without a message from the reviewer counts as such an error too: Drover no longer reads a verdict or
  findings from the screen, which also shows the prompt. See [the workflow](docs/workflow.md#around-the-main-path)
  (#434).
- `drover backup stream` ends its Litestream and waits for it when it is stopped, and a start first ends one that a killed
  stream left behind, also before each automatic restart. A second stream with the same settings is refused, and so are
  two databases with the same file name or bucket folder, one database under two names, and a database or key file in the
  place of a file that the stream writes. A copy is found by the settings file itself, also through a link or a relative
  path, and a Litestream whose settings cannot be told stops the start. A symlink without an end in the
  configuration is an error, and so is a database path with a `..` that Litestream would read as another file. The status
  file is never written through a link.
  `drover backup install` is refused while a stream runs. `drover doctor` fails when two Litestreams use the settings, or
  when the newest upload is too old. Before, two copies could run on the same databases, lock them and break the backup.
  Run `drover timer install --force` once: the old `dev.drover.backup` job tells launchd to leave child processes
  running (#433).
- On Linux, Drover no longer keeps every merged folder because of the user's own `systemd` or a process that has just
  ended. Neither can be read, and Drover took that for a process that may use the folder (#432).
- On Linux, a running `sudo` of the user no longer makes Drover keep every merged folder. It acts as root and cannot be
  read, and Drover took it for a process of the user that may use the folder (#448).
- A batch no longer splits while its merge is still running. When Anvil says the PR is busy, or Drover restarts before
  the answer, the batch waits, looks at every tick whether its PR merged, and asks again after 10 minutes. Until then
  no member is checked alone and no other batch is planned. It gives up after 30 minutes and says why. Members count as
  merged only when the host shows that the batch PR merged the checked head into the branch the batch was built for, also
  after an accepted merge or a changed `integration`. A refused merge is not sent again after a failed lookup.
  The batch PR is looked up once more right before each merge request, so one moved to another branch is not merged. A
  change of a member, the batch PR or the integration branch during the wait stops further requests for good, also when
  another lookup fails in that tick or the host had just accepted the merge.
  A wait message no longer makes a member that changed meanwhile ready to merge, and each busy answer starts a full
  pause. A PR that lands alone now also waits on a busy Anvil instead of being updated. See
  [batches](docs/configuration.md#batches-of-reviewed-pull-requests) (#354).
- On Forgejo, a merged or closed PR keeps its branch name after the branch is deleted, instead of `refs/pull/<n>/head`
  (#354).
- A PR whose head is `main`, `master`, `promote/*` or the integration branch can no longer be adopted by hand or through
  an ask, and one already tracked is dropped. Drover never deletes these branches, also not after a merge on GitHub,
  Forgejo or Azure DevOps (#203).
- A repo on Anvil or Forgejo without a configured `check_cmd` no longer merges on a green status from someone else.
  `drover/checks` must pass at the exact commit there too, so a gate the repo brings itself always runs. The `[law]` gate
  list is now read from the PR's commit just before a merge, also when the issue has no worktree, and the merge waits when
  the list cannot be read. See [law-list approval](docs/ratchet.md#law-list-approval-owner_approve) (#202).
- A `github` or `azure` repo with its own `api_url` and no `token_file` no longer gets the owner's github.com or Azure
  cloud login. The environment variables and `az` are used only for `api.github.com` and `dev.azure.com`. Another GitHub
  server gets only the login `gh` holds for that server, and another Azure DevOps server needs a `token_file`. Without
  one, Drover stops before it sends anything. It also refuses to send these tokens over `http://` to another machine, or
  to a next page on another address. See [host logins](docs/configuration.md#host-logins) (#356).
- A link committed to a branch can no longer lead Drover to a file outside the worktree when it reads or writes the PR body
  or a lane's Claude settings (#327).
- A pause or resume over stdio MCP now reaches the running server, and fails with a clear message if the server does not
  confirm it. Any pause changes only that repo's `paused` value in `drover.toml`, so it no longer undoes newer edits.
  Stdio tools such as `drover_drive` follow a pause made after their process started. Restart `drover serve` and open
  agent sessions once after this update. See [stdio and a running server](docs/mcp.md#stdio-and-a-running-server) (#377).
- A finished spike's findings are no longer lost. Drover reads the lane's messages whole, so a note is found when the lane
  wrote something before it, a note split by a tool call is joined again, and a long note keeps its end. A note over GitHub's
  comment limit is posted in parts. A note whose start is missing is posted as "cut off", never as "No answer reached".
  Promote now files every proposed issue, not only the first 5, and files one that names another
  attached repo (`- drover: ...`) in that repo. Proposals grouped under subheadings are all filed, each naming its group,
  and details indented under a proposal stay in its issue. A later note with its own conclusion replaces the first.
  See [spikes](docs/operations.md#drover-queue-add-repo-issue---spike---spike-timebox-2h) (#365).
- Every new ask sends one `ask.opened` webhook with its id and kind, including asks a drive or a held HAR finding
  raises. The webhook address no longer shows in the process list, and config errors no longer quote the faulty line,
  which could hold a secret (#351).
- A PR body that fails Gatekeeper's `core/pr-body` no longer costs a full check. The impl prompt states the body rules
  and gives a template, Drover runs that one gate when an impl or fix lane ends its turn and again before the full check,
  and a failure goes back to the same lane or to a small lane that corrects only the body. A body update that fails with a
  temporary host error is tried again, and no check starts against the old body meanwhile. Repos without the gate are
  unchanged. See [the PR body gate](docs/configuration.md#the-pr-body-gate) (#344).
- PRs that change code can join a batch. The `guard = "pr"` ratchet metrics used to send nearly every one of them alone,
  without a trace. They are now measured on the check worker, for each PR and for the combined commit. A PR left out for
  a conflict is considered again once the integration branch moves. See
  [batches](docs/configuration.md#batches-of-reviewed-pull-requests) (#340).
- A finished impl or fix lane is no longer held for an hour by the git file watcher that Claude Code keeps running.
  Drover now reads the lane's process tree, so a command that runs beside the watcher or an MCP server still holds the
  lane (#328).
- A merge that Anvil refuses or never confirms is no longer retried every minute. A refusal with HTTP 409 updates the PR
  first, and a conflict goes to a fix lane. After an unconfirmed merge, Drover waits and looks whether the PR merged
  before it sends another. After three tries the owner gets one ask. See
  [reviewed merges](docs/operations.md#anvil-reviewed-merges) (#314).
- `drover self-update` no longer fails on the first build with a new code signature. When launchd refuses the restart
  with `OS_REASON_CODESIGNING`, the job is registered again from its own plist and checked once more. The two commands
  for a [manual repair](docs/commands.md#services-and-self-update) are documented (#323).
- An interrupted integration merge with edits outside the recorded conflict returns to a fix lane that is told which
  files they are. If that merge or its history cannot be verified, or the PR head moved since it started, the owner is
  now asked, and asked again if finished work is still not pushed after the answer. The owner is also asked, with the
  file names, when that fix lane ends and leaves edits uncommitted. A merge left by an in-place recovery lane still
  waits for someone to finish it. An unchanged update failure is recorded once instead of on every drive
  (#305).
- With `heavy_commands`, login and non-login zsh, bash and sh started from a lane now find the build wrappers after your
  own profile has run. Drover checks each shell first. If one bypasses the wrappers, lane limits stay in effect and
  the reason is reported once. `heavy_shells` sets which shells to check. `drover heavy status` shows when the config file
  and the running service disagree (#284).
- An impl or fix lane that ends its turn while its own background task runs stays open for up to an hour. If a lane
  still ends with clean, unpushed commits on top of the PR head, drive starts up to three fix lanes to verify and
  push them. Lane prompts now ask for foreground checks and a push before the turn ends (#290).

- Housekeeping reaches `worktree_budget_gb` on a busy host. It moves idle checkouts aside in batches under short
  drive lock holds, deletes them after releasing the lock and waits afresh for each batch. Over budget it first
  empties idle Cargo profiles, including those of open PRs with local work. The `housekeep` event gains `stop`,
  `held_why`, `in_use` and `removed_build_output` (#285).

- Give scheduled cleanup a turn when automatic dispatch runs back to back. Drive stays available
  throughout the directory scan. File eligibility and wait limits are unchanged (#267).

- Hourly housekeeping now remembers the last pass across daemon restarts and retries a busy dispatcher or
  unavailable inventory after five minutes (#259).

- `drover promote` recognizes a scanned wildcard mirror for staging. It still requires the release
  policy's GitHub repository and refuses unscanned mirrors (#183).
- Mirror watch records a confirmed GitHub hosted runner shortage without starting an implementation
  lane. A failure on another job or a later rerun still follows the usual bug workflow, and an earlier
  code failure no longer hides a shortage on a later attempt of the same run (#242).
- Keep the compiler cache usable after a check finishes and shorten macOS check paths for test sockets (#236).
- Preserve a stalled lane's retry count when a conflict delays its replacement until a later drive tick (#246).
- Pin Anvil merges to the approved commit and defer unconfirmed merges without opening a fix lane (#201).
- GitHub CI checks the entire staging push and shows the result of each gate in the run summary (#223).
- Housekeeping protects dirty, unpushed and in-use checkouts, including ratchet bases, and skips worktree
  removal when lane inventory is unavailable. Checks and tests release their own scratch directories (#189).
- Interrupted integration merges return to the normal fix queue after Drover verifies the PR head,
  merge and lane history. `drover queue resume-conflict` previews recovery for a single issue (#193).
- A PR that only partly recovers a regressed metric keeps the earlier target and its history of contributing merges (#247).
- Fleet drives share heavy build slots and serial locks across repos. With overflow checks enabled, ready
  lanes start before synchronous heavy checks. Scheduled jobs and mirror passes rotate their starting repo (#187).
- Pausing a repo now closes finished Shed lanes and keeps completed review results. Drive and housekeeping
  also collect lanes that finish during the pause, leaving active turns alone (#153).
- Check commands run with drover's own `PATH` first, even after a login profile reorders it (macOS `path_helper`
  put the system `python3` ahead of Homebrew's) (#50).
- Pre-PR `impl` crash retries now track attempts separately from post-PR fix rounds, apply short exponential backoff
  (`30s -> 1m -> 2m -> 5m`) on quick exits without a PR, reset on `"Retry impl lane"`, and reset `round` to `0` when
  an open PR is first observed so pre-PR crash loops never exhaust post-PR fix rounds (#104).
- `DashboardStats.rate_limited` now matches explicit rate-limit states and phrases instead of bare `"rate"` /
  `"limit"` substrings, eliminating false positives on overlap-hold paths like `crates/` (#104).

### Changed

- **A lane's temporary directory now stays for 24 hours after its run.** Before, it went at once, even under a script that
  was still running. Housekeeping removes it, and only if no visible process names it or has a file open in it. While free
  disk space is below the limit, it may go after 1 hour, biggest first. The events `lane-closed`, `lane-stopped` and
  `lane-killed` say until when it stays and name what still runs. See
  [temporary directories](docs/configuration.md#temporary-directories-of-agent-lanes) (#488).
- **A PR with passed checks no longer waits behind an earlier one that is in a fix lane.** The one behind
  it gets its review and can land first; a `passed-over` event names both. Queue positions stay, and `blocked_by` stays
  strict. The PR in repair can meet more merges. See
  [overlapping pull requests](docs/configuration.md#overlapping-pull-requests) (#507).
- **Two repos whose lanes would have the same names are refused.** Drover puts `-` in place of every character of a repo name
  that is not a letter from a to z or a digit, so `a.b` and `a-b` shared their lanes' names. **A config that was accepted
  before can now be refused**, when Drover starts, when it reads the file again, and in `drover attach`. What to do: give one
  of the two another name; the error names both. `drover attach` also no longer writes a config that Drover could not load.
  See [repo names](docs/configuration.md#repo-names) (#528).
- **In a repo of `[cloud] repos`, no running lane gets a message with a secret or a private name**, wherever the lane runs.
  `drover amend` then says that the lane did not get the note; the note stays with the issue, for later impl and fix lanes. See
  [`drover amend`](docs/operations.md) (#528).
- **`github` and `azure` repos need `required_checks` to merge.** Without it, one green check of any kind released a
  merge, even when the tests had not been reported yet. Drover now holds such a PR. What to do: list the CI checks that
  must pass as `required_checks` under `[repo.<name>]`. The PR's waiting reason names the setting and the checks at that
  head, a `pr-held` event records it, and `drover doctor` lists the repos without it. A required check that the host
  skipped no longer counts as passed; `allow_skipped_checks = true` allows it again. An older Drover ignores that key. See
  [required checks](docs/configuration.md#required-checks-on-github-and-azure) (#358).
- **A branch named `drover/issue-<N>` no longer lets a stranger's PR in.** On GitHub, Azure and Forgejo, Drover took over
  any PR on that branch, whoever opened it. Now the author must be trusted, or be the login Drover's own token belongs
  to. Forgejo no longer trusts every author when `trusted_authors` is empty; only Anvil does. Otherwise no lane starts on
  the issue, and its waiting reason names the PR, the author and what to do. PRs that
  are already in the queue stay. If your lanes open PRs with another login than Drover's, add that login with
  `drover trust add <repo> <author>`. See [stranger quarantine](docs/architecture/multi-host.md) (#359).
- **A `token_file` that other users of the machine can read is refused.** Drover now stops such a repo with an error that
  names the file and the fix, and works on in the other repos. What to do before you update: run `chmod 600` on every
  `token_file`, and make sure it belongs to the user Drover runs as. `drover doctor` has a `token_file` row for each repo
  that sets one. See [host logins](docs/configuration.md#host-logins) (#200).
- **If you reach Drover under a host name, set `allowed_hosts` before you update.** `drover serve` now answers only to
  `localhost`, IP addresses and the names in that list, for example `allowed_hosts = ["drover.example.com"]`. Without it,
  a web UI or phone app behind a reverse proxy or a private-network name gets `403`, and the answer names the setting. An
  older Drover ignores the key, so you can add it first. The CLI, webhooks and `/mcp` need nothing. A web page you visit
  could point its own name at your machine and read and change everything, or change things from another site; both are
  now refused. See [host names](docs/configuration.md#host-names-of-the-server) (#140).
- The release signs the macOS binary in a job of its own, which compiles nothing, installs no toolchain and never starts
  the binary, so no build step shares a machine with the Apple secrets. A job after it starts both finished binaries and
  checks that they name the commit, before anything is published (#309).
  now refused. The `--hooks-bind` listener follows the same rules, so a health probe that reaches it under a host name
  needs that name in the list. See [host names](docs/configuration.md#host-names-of-the-server) (#140).
- Shed 0.5.0 is now the oldest supported version, so update Shed before Drover. A message sent into a running turn with
  `shed send --steer`, or a question of the agent, no longer makes Drover fail to read the lane's transcript, and a
  prompt that Shed refuses no longer leaves the lane marked `working`. The bundled SQLite is now 3.55.0 (#435).
- `bin` under `[check_runner.runners]` must be a command name, a full path or start with `~/`. Another relative path was
  looked up in the checkout of the PR, and is now refused (#483).
- A manual `drover drive` records `checks-started` for a check of its own, as the daemon does, with the runners it left
  out and why (#483).
- A failed check is repeated for its failed gates only, when the Gatekeeper report covers every planned gate, and not
  for the whole command. Gates in legs that run after one another still repeat with the whole command. Each run gets the
  full `timeout_secs`, so a slow first run no longer makes the repeat time out. A `checks-repeat` event
  (`batch-checks-repeat` for a batch) names the gates that failed first. See [check
  runners](docs/configuration.md#check-runners) (#440).
- Outgoing webhooks send only the event, repo, issue, ask id and ask kind. Set `full_data = true` on a `[[webhook]]` to
  get the full record in `data` again (#351).
- The scheduled GitHub nightly always tests `staging`, whichever branch is GitHub's default, and its job summary
  names the tested branch and commit. A manual run still tests the branch it was started on (#280).

- Enforce the strict Rust and TypeScript comment policy in source and tests.
  Keep CLI help and document how lane reservations and asks stay consistent. See [API contracts](docs/public-contracts.md).

- HAR parsing, scrubbing and network analysis moved into the `drover-har` crate, allowing Cargo to cache them
  independently of `drover-core` (#179).

- A stopped fix lane can leave edits for the next registered repair when staging advances. Drive records
  one actionable wait for an unverified checkout and keeps the edits intact. Pending Git operations, unpushed
  local commits and late owners block the update, and damaged pointers use the normal checkout recovery.
  Checkout preparation never moves an editor's checkout or rebuilds over an unpublished branch tip (#238).

- The daemon runs local checks and their ratchet measurements on one worker, so it can collect finished
  lanes and dispatch other ready work while a build runs. Manual drives still run checks inline (#194).
- Fix lanes now check the pushed commit and refresh PR evidence. Starting at round five, reviewers reserve
  blocking verdicts for P0/P1 defects and suggest smaller follow-ups in their review (#155).
- drover is now dual-licensed `MIT OR Apache-2.0`, and the crates name their repository (#32).
- **Upgrade note (reserved built-in job names)**: `speed-app` and `speed-build` are now built-in weekly ratchet jobs
  enabled on every repo by default (#98). Any existing `[repo.<r>.job.speed-app]` or `[repo.<r>.job.speed-build]`
  table now overrides the built-in ratchet job (setting `enabled = false` switches it off); setting a custom `cmd`
  on either name fails config validation. Rename any custom job using those names, or move its measurement into
  `.drover/ratchet/<job>.toml`.

### Removed

- The rule `public_guard` in `crates/laws`, with its three proofs and its tests. It said which findings stay off a public
  tracker, but no code had asked it since #472. What holds such texts back today stays as it is: see
  [held texts](docs/public-contracts.md#held-texts) (#567).
- Drover no longer reads browser network captures (HAR files); no repo used this. Gone are the command
  `drover ratchet har`, the `[network]` table of a `speed-app` recipe with its `net-requests`, `net-bytes`, `net-dupes`
  and `net-slow` numbers, the variable `$DROVER_HAR_DIR`, the search for captures after a verify or second review, and
  the `har-finding` event. A recipe that still has a `[network]` table is refused as invalid.
  Capture folders beside a worktree (`<worktree>-har`) are no longer read or deleted. No saved data changes. The search
  for secrets in text that is posted or sent stays as it is (#472).

## [0.1.0]

The first version: a lean orchestrator that drives agent lanes from issue to merged pull request.

### Added

- `drover-laws`: `no_std` merge and issue invariants with Kani proofs: merges only into the integration branch,
  only with every check stage passed at the reviewed head, and a merged issue never reopens (#4).
- A drive loop that queues issues, spawns impl, review and fix lanes through shed in per-issue worktrees, runs
  each repo's checks, and merges verified PRs; optional design, architect and verify stages with owner approval
  and attached design images (#7, #25).
- `RepoHost` adapters for Anvil, GitHub and Forgejo, signed inbound webhooks and event-driven drive ticks (#18).
- Owner asks, issue-level and fleet-wide, with Web Push alerts for asks and rate-limit escalations (#10, #12).
- A REST API under `/api/v1` with a server-sent event stream and event pagination, an MCP server over stdio and
  Streamable HTTP with revocable agent keys, and `--ui-dir` to serve drover-ui (#21).
- Operations commands: `doctor`, `waiting`, `amend`, `land pause|resume`, `clean`, `triage` and
  `lessons check` (#19).
- Jobs: `nightly`, `rethink` (one architect issue for a run of bugs in one subsystem) and `hotspots` (split
  high-churn files), plus configured command and agent jobs (#3, #26).
- Mirrors with a leak check, a GitHub Actions watcher and release publishing (#9).
- Stalled-lane nudges and respawns, shed account rotation on rate limits, and a fleet-wide heavy build slot cap
  (#23, #24).
- GitHub release builds, `drover self-update` with an optional drover-ui sync, and `drover timer install|status`
  for the `dev.drover.serve` and `dev.drover.backup` user jobs (#17).
- Encrypted Litestream backups of `drover.db` (`drover backup`).
