# Operations commands

Owner-facing commands for running the fleet day to day. All take `--json` for machine output.

## `drover doctor`

One row per check: `✓` ok, `!` warning, `✗` failure, with ` → <fix>` on rows that need one. Exits 1 when a row
fails. Read-only.

| Check | Fails when |
|---|---|
| `shed` | no socket at `shed_socket`, or it does not answer |
| `account <agent>` | no signed-in (`signed_in` or `at_limit`) shed account for an agent a repo uses (`agent`, `review_agent`) |
| ``account `<name>` `` | a configured `account` / `default_account` is missing from shed or signed out |
| `anvil <api>` | an Anvil repo's `api_url` `/api/v1/health` is not `{"ok": true}` |
| `gatekeeper <repo>` | the repo has `.gatekeeper/config.toml` on its integration branch but no `.gatekeeper/run` wrapper and no `gatekeeper` on PATH, so its gate never runs (a configured `check_cmd` wins; no gatekeeper and no `check_cmd` is a warning) |
| `required_checks <repo>` | warns when a `github` or `azure` repo has no `required_checks`, because none of its PRs can merge. See [required checks](configuration.md#required-checks-on-github-and-azure) |
| `backup …` | `[backup]` is set and one of these is true: `litestream` is missing, the config was never installed, the configured databases cannot be streamed together, no Litestream or more than one runs with it, the newest upload of a database is more than `max_lag_secs` older than its newest write, or its sync errors have repeated for that long. When only a Litestream with other or unknown settings runs, the row is a warning, because Drover cannot see its uploads. See [the backup stream](configuration.md#the-backup-stream) |
| `mirror <repo> <branch> <host>` | the mirror keeps failing: three failed pushes in a row, or one the leak scan refused. One or two failed pushes, or pushes nobody can confirm, are a warning. Without a failed push there is one `mirrors` row |
| `worktrees <repo>` | warns on issue worktrees no queued or in-flight issue owns, and names the dirty ones `clean` will keep |

## `drover waiting [--repo r]`

One line per queued or in-flight issue: `<repo> #<n> <who>: <why> (<stage>, <age>) → <next command>`. `who` is
`owner`, `drive`, `ci`, `reviewer` or `lane`. The first that applies wins: repo paused, parked, open owner ask,
unmerged blocker (naming an unqueued one), a live review or work lane, a land hold, a held PR that needs a setting or an
answer from the owner, conflict, checks pending, checks failing, then for issues not started yet the full in-flight cap,
`auto_recovery` with the issues that keep failing, or "next in the queue". When the cap and `auto_recovery` both hold an
issue, the line names both.
It refuses to answer when shed can't list lanes, since it then can't tell a live lane from a gone one.

### A lane or check that cannot start

An error while Drover prepares the checkout or starts the lane of one issue holds only that issue. The rest of the repo
goes on in the same pass. The issue's reason starts with `preparing the checkout failed` or `starting a lane failed` and
names the try and the pause before the next one: 30 seconds, then 1, 2 and at most 5 minutes. The first failure writes a
`drive-error` event with the issue number, the `step` (`worktree` or `lane`) and the `error`. More failures of the same
step in a row write no event, also when the text differs: `drover waiting` shows the newest text. A success ends the row.

During the pause the issue starts no lane, no check and no update of its PR, and joins no batch. A PR that is ready
still lands. The repo's `drive-error` alert stays on while an issue is paused. A parked or claimed issue, or one that
waits for your answer, does not keep it on.

`worktree … deferred while <lane> is active` and `checkout in use by <lane>` are normal waits, with no event and no
pause: a lane still uses that checkout. It goes on when the lane ends or is closed.

An error of the whole repo still ends its pass, with a `drive-error` that has no issue number: the host does not
answer, Shed cannot list lanes, the first clone fails, or the state database cannot be read or written.

If Shed gives no clear answer to a start, the lane may be running. Its place in `max_in_flight` and its build slot count
as taken for the rest of that pass. The next pass counts from Shed's list.

## Local checks during a daemon drive

The daemon reserves one local check worker across the fleet. Long commands, their configured retries
and PR ratchet measurements run outside the drive lock. Other passes can collect lanes, start work and
land eligible PRs. A heavy check keeps its existing build or overflow allowance. This adds no build slots.
Manual drives still run their own checks inline when the worker is free.

During a run, the issue shows `checks running`. Other local checks can show `waiting for local check worker`.
With `batch_max` set, a PR in a batch also shows the batch and its other issues, such as
`checks running (in batch 0123456789ab with #7, #9)` ([configuration](configuration.md#batches-of-reviewed-pull-requests)).
The daemon and other Drover processes share an advisory lock next to the state database. They leave the
reserved checkout alone. Housekeeping scans disk usage, deletes files and recounts after each batch without holding
the drive lock. Before removing a checkout it checks live lanes and the current CI reservation again.
A busy drive defers the removal. The worker's checkout and measurement base stay protected, and
`clean --yes` asks you to retry after the run. An unlocked file left by a stopped daemon is harmless. Do not remove the lock file.

While a check runs, the daemon looks at the PR on its host about once a minute. If the PR has another head or another
text, or was closed or merged, the check ends early: its command gets `TERM` and up to 10 seconds to clean up, then
`KILL`. A `checks-stale` event names both commits as `head_sha` and `new_head_sha`, with the PR's state in `pr_state`,
and gives the `reason`. It uses no fix round. An old commit is not tried again, and the next check takes the PR as it
is then. A push that only merges the base counts as a new commit too. When the host cannot be reached, the check goes
on. Batch checks and the checks of a manual `drover drive` are not stopped this way.

The `reason` is `new head`, `text changed`, `PR closed`, `PR changed` (draft, branch or base), `queue entry changed`,
`settings changed` or `checkout changed`. The issue then shows `the check no longer counts` with that reason, and while the
repo is paused that it waits for the end of the pause. Drover looks once more at the PR, the queue and the
checkout before it repeats a failed check, and does not repeat one whose result can no longer count. When the host
cannot be reached, a change in the queue or the checkout is enough; `new_head_sha` and `pr_state` are then `null`.

Files that changed in the checkout while the check ran make only a passed check stale. A failure still counts and goes to
a fix lane, which is told the names of the files. See [checks that change files](#checks-that-change-files).

Two things leave the result of a running check alone:

- **A claim.** The result is saved, the claim stays, and Drover goes on from the result when the claim ends. This also holds
  for the part of a check that ran on another machine.
- **A pause of the repo.** The result is saved, and Drover goes on from it when the pause ends.

A saved result counts only for the PR, branch, base, text and `check_cmd` it was made with. If one of them is different
when Drover wants to go on from it, the check runs again. This holds until the merge, also when the review came first or
has passed since. Other repo settings are compared when a check ends, but not again later. A batch check that ends during
a pause is still thrown away.

A check that runs again after a failure stays due until it ends with a result. A claim, a stop or an error in between does
not bring the old failure back, and what another machine already passed is kept.

Hand an issue back with `drover queue unclaim` while its check still runs. `drover queue add --from-pr` queues it anew: the
running check then ends with `checks-stale`, or with `checks-unsaved` in a manual `drover drive`. It posts no status, and a
fresh one starts.

If something else about the issue changed, its check ends with `checks-stale` too. If that happens in the last moment, while
the result is being saved, a `checks-unsaved` event names the `reason`.

Before posting a status the worker looks at the checkout: its commit, branch and uncommitted changes. This runs outside
the drive lock, ends when the PR changes and may take 5 minutes, after which the check counts as an error and is tried
again. The worker then reacquires the drive lock. If another drive holds it, the worker waits and looks at the checkout
again, and a change of the PR ends that wait. Under the lock it reads the PR from the host, not from the cache, and
checks its branch, commit and body and the queue state.
A changed input produces `checks-stale` and a fresh pass. A command
failure still goes through the normal fix and review process. On `checks-error`, inspect the event for
an infrastructure error. One cause is a missing `origin/<integration>` in Drover's clone: a check fetches it once before
it runs, before it sends the commit to another machine and before its ratchet part, within the runner's time limit. When
that does not bring it back in time, it gives `checks-error` instead of a failed check or a skipped runner. The
reservation is released and the next periodic pass can retry. Graceful shutdown stops a running
[`resolve_cmd`](configuration.md#conflicts-in-generated-files).

### Checks that change files

Files that changed in the checkout while the check ran, such as a failing case that a property test saves, are handled by
what the check found:

- **The check failed.** The failure counts, as long as the PR, the commit and the branch are the same. The check is not
  repeated, since a repeat would run on other files. The fix lane gets the failure and the names of the files, and is
  told to commit or remove them.
- **The check passed.** The result does not count: `checkout changed`, and the issue shows the names of the files. The next
  drive starts a fix lane that is told to commit or remove them and to make the next check leave the checkout clean.
- **The checkout has another commit or branch.** The check ends with `checkout changed`, also when it failed.

A manual `drover drive` looks at the checkout in the same way before it repeats a check and before it posts the result. New
files count one by one, whatever `status.showUntrackedFiles` says in Git's settings. Ignored files do not count.

The same holds for edits that are found later in a checkout whose issue waits for a check, for example when the
integration branch moves on. Such a lane counts as a fix round. The owner is asked once instead, with the names of the
files, when no round is left, when the checkout is not on the PR's branch and commit or has another Git operation
pending, or when the lane ended and left an edit, whether it pushed or not. A lane that Drover stopped itself, for a
stall or an account at its limit, goes on without a question. If you grant another round, it goes on with the edits. A
live lane in the checkout only delays this, and
[a PR whose work is already on staging](#a-pr-whose-work-is-already-on-staging) is held instead. Drover itself never
commits, stashes or resets the files.

### A restart during a check

The check of a single pull request on this host does not need Drover to finish. Its output and exit code go to files in the
Git folder of its checkout. When Drover stops, also by a crash or `launchctl kickstart -k`, the check goes on. The next
`drover serve` looks at it at its first drive:

- **The pull request is unchanged.** Drover takes the check back, waits for it if it still runs, and uses its result. A
  `checks-taken-back` event says so, and no second check starts. A time limit begins again.
- **The pull request has another commit, text or base, was closed, or its `check_cmd` or `env` changed.** The check gets `TERM`
  and up to 30 seconds to clean up, then `KILL`. The new commit is checked after that.
- **The check ended without an exit code**, for example because the machine shut down. It starts over.

Not taken back are a repeat of failed gates, a ratchet measurement, a batch check, and a check on another machine. They
are ended the same way and start over. If only the ratchet measurement was cut off, the result of the check before it still
counts. On Linux, systemd by default ends everything in the unit, also after a crash, so checks start over there.

### A check that the host breaks

A disk or an open-file table that is full says nothing about the PR. When the check on this host ends for that reason,
Drover records `checks-error`, posts no status, and starts no fix lane. This counts as a host error:

- Gatekeeper itself stops with exit code 2 and its own `gatekeeper: ...` line names the problem. The same words in the
  output of a gate do not count, because a test can print them.
- Gatekeeper stops with exit code 2 without that line, and the disk has no room for it.
- The ratchet part cannot read a file or start a command, or its git command names the problem.

If a gate had failed before that, or the ratchet part refuses the PR for something it did measure, the check has failed as
usual. A ratchet measure of your own that fails in its shell command is a failed measurement, whatever it prints.

The check runs again after 1 minute, then after 2, 4 and 8. After five host errors in a row at one commit Drover asks you:
free up the host, then answer `Run the check again`. A batch has [its own count](configuration.md#batches-of-reviewed-pull-requests).

## When the server ends

On `SIGTERM` or Ctrl-C, `drover serve` does this:

- It takes no new connections, and `GET /api/v1/stream` ends, so that clients connect again to the next server.
- No new drive, timer job, check or lane starts. A drive that is running stops before its next repo, issue or lane, and a
  job or mirror pass before its next repo. What they left is picked up by the next server. This records no `drive-error`
  and sends no push.
- Other open connections get three seconds to finish.
- The check of a single pull request on this machine goes on without Drover, and the next server
  [takes it back](#a-restart-during-a-check). Other checks end and start over.
- A step that has already begun, such as a merge or the start of a lane, is not cut off. The API does not answer during
  that time.

## `drover amend <repo> <issue> "<line>" [--replace]`

Only for a queued or in-flight issue. The line is added (or with `--replace`, set) as
`- **Amendment (YYYY-MM-DD)**: <line>` under the issue body's `## Amendments`, saved as the entry's owner notes
(an `## Owner amendments` section in every later impl and fix prompt), and sent to the issue's live lane, if it
has one, as a new prompt. A failed send is reported; the note is saved either way.

If Shed does not list its lanes, that is reported as a failed send too.

On a public tracker a line with a private name is refused, and nothing is saved or sent. See [private names in what Drover
sends](configuration.md#private-names-in-what-drover-sends).

In a repo of `[cloud] repos` or `fix_repos`, no running lane gets a note with a secret, a private name or masked text
(`***`), also not a lane on this host ([why](architecture/cloud-lanes.md)). `drover amend` then says that the running lane did not get it and
what kind of finding it was. The note stays with the issue, and later impl and fix prompts have it. The answer and the `amended` event
show `***` in place of a private name, and only `***` if the text holds a secret.

## `drover land pause|resume [repo] [--reason …]`, `drover land status`

A hold stops only the final merge: impl, check, review and fix lanes keep working, and a ready PR waits with
`landing paused …` (shown by `waiting`). Without a repo the hold is fleet-wide and wins over repo holds. Resuming
kicks a drive; the merge is then re-earned at the PR's current head, as always.

## Anvil reviewed merges

Install Anvil with `POST /api/v1/repos/{repo}/prs/{number}/merge-reviewed` before updating Drover.
Every automated merge sends the full approved commit as `expected_head` and requires a matching merged PR in
the response. Anvil checks the live branch under its lock and requires `drover/checks` at that commit.
When a head changes, the next drive tick reevaluates the PR. Drover never retries through the old unpinned endpoint.

A merge that fails leaves its reason in `drover waiting` and one `merge-refused` event per try:

- **Refused with HTTP 409**, or a Git conflict: the next tick merges the integration branch into the PR. A conflict
  goes to a fix lane as usual. A clean update makes a new commit, which is checked and reviewed again.
- **Refused with another 4xx**: tried again after 1 minute, then 2. A missing route (404 or 405) means Anvil is too
  old. For a 400, the reason holds Anvil's own words, such as a failed check.
- **Unconfirmed**: Anvil did not answer in time, answered with something else, or said the PR is busy. The merge may
  still be running, so Drover sends nothing for 10 minutes, then 20, then 40. Every tick still looks whether the PR
  merged, and it is asked for once more before another merge is sent. If the PR conflicts by then, it is updated
  instead.

- **`premerge_cmd` gave no result**: tried again after 1 minute, then 2. See
  [the quick check](configuration.md#a-quick-check-right-before-a-merge). When it fails, the PR goes to a fix round
  instead, with one `premerge-failed` event.

After three failed tries for a PR, Drover asks the owner once, naming the PR and the reason. "Retry the merge" starts
with three new tries. An update made by Drover keeps the count; any other new commit starts it again. A
[rule](configuration.md#answers-drover-may-give-itself) can allow one more try before you are asked.

### An impl lane that ends without a PR

An impl lane that finds that no PR is needed, or that none is possible now, ends its last message with one line:

| Line | Meaning |
|---|---|
| `NO PR: blocked - <reason>` | Something the work needs is missing |
| `NO PR: already done - <reason>` | The change is there already |
| `NO PR: not a code problem - <reason>` | The cause is outside the repo |

Drover then starts no other lane. It asks the owner at once, with the lane's last message in the question. Commits that are
in the checkout stay there: Drover does not push them and opens no PR, unless the issue has an open PR. It never closes
the issue by itself: if nothing is left to do, park the issue and close it on the host.

A lane that ends without a PR and without such a line, for example after a crash, is tried again, after up to 5 minutes and
at most `max_rounds` times. The last question holds what the last lane said. In both cases the next impl lane is told the
last message of the one before.

The `lane-ended` event has the reported kind in `no_pr` and the end of the last message in `tail`. Private names are masked
there, in the question and in the next prompt, and secrets are taken out.

### A PR whose work is already on staging

Before Drover updates, checks, reviews, fixes or merges a PR, it looks whether merging the PR would still change the
integration branch. If not, for example because the work was squashed in with another PR, Drover stops and asks the owner
once. The question names the commit that brought the work, if Drover finds one. An Anvil refusal with "no changes to
squash" leads to the same question after that one try. The answers are:

- **Close the PR and the issue as done**.
- **Close only the PR and queue the issue again**: the next impl lane starts on a new branch from the integration
  branch, never on the old one, also when the host deleted that branch. If local work keeps the checkout on the old
  branch, or the new branch already holds other commits, no lane starts and `drover waiting` says where to look.
- **Keep the PR and park the issue**: nothing is closed.

A PR can also end up empty because its work was lost or reverted, so Drover never closes anything without an answer.
Right before it closes something, it looks up the PR and compares it with the integration branch again. Drover drops the
answer, closes nothing more, and the PR goes on as usual from the next tick in these cases:

- The PR has a new commit, another target or another linked issue, or the issue has another PR now.
- A merge would change something again, for example after a revert.
- You chose to close the issue as done, and the integration branch has moved since the question. Then Drover cannot be
  sure that the work is still there: it may have been reverted, also after somebody moved or edited it. If a merge would
  still change nothing, Drover asks again about the new state, and says so when it sees that a part of the work is
  missing. So answer soon after the question.

All of this also holds for a PR that is already closed, by hand or by Drover, for example when closing the issue failed
the first time. If only the integration branch moved, Drover asks again at once, and the issue and its bundled issues
stay open until you answer. A lookup, comparison or close that fails is tried again on the next tick.

A draft PR and a PR with a live lane are left alone. An empty PR whose checkout has unpublished work, such as uncommitted
edits, is held: it is not checked, reviewed or merged, and `drover waiting` says why. If such work appears after the
answer, the PR and the issue stay open until the work is published or moved. The comparison needs a successful fetch. If
it fails before the question, the PR goes on as usual.

Drover ignores curl configuration and refuses redirects. It saves the reviewed PR, branch, commit and
target before sending a merge. If the response is lost, the next drive can confirm that exact merge
from Anvil. A direct merge answer counts only when it names the same repo, PR, branch, target and commit.
It records completion and benchmark changes in one transaction before requesting the mirror.
A different merged commit remains an external merge and receives no credit for the previous tests.
A definite refusal (any HTTP 4xx) clears the saved merge, so a later manual merge is also external. A merged PR
from another repository, or with another number, never closes the issue; it waits for the owner to check the host.
A host lookup that answers the tracked PR with another number is treated as a failed lookup.

## One-time owner review waiver

An owner may accept a specific change when independent review is unavailable. Inspect the diff, the
last review and the full gate report first. Record a named PR or a fixed set of PRs and when that
permission ends. Check each head individually. Use the local owner shell outside any managed lane.

```sh
drover land override demo 12 --pr 17 --head "$sha" --actor owner --reason "Owner accepted PR 17 during a review outage"
```

This preflight leaves the queue and forge alone. Repeat with `--apply` to request the one merge.
Use `--actor agent` only when explicitly acting for the owner. The actor and reason are recorded
statements in the [single-owner trust model](../SECURITY.md). Never include credentials or private details.

The PR must be linked to the issue, on the checked branch, open and targeting Anvil staging. A
current local gate and passing Anvil checks are required. Resolve holds, owner asks, outstanding
work, dependencies, conflicts, failed findings, an unconfirmed automated merge and unapproved `[law]`
changes first. Required verification still applies.
Anvil must support the head-pinned merge endpoint. A missing endpoint stops the operation.

`owner-merge-refused` records a refused application. `owner-merge-requested` precedes the POST.
Success records a single `merged` event with the checked head, merge commit, operator, reason and
waiver. A readback after a lost reply is labelled as an observation. For `owner-merge-unconfirmed`,
inspect both histories before considering another request. Check issue closure and the mirror.
The operation never sets a check or review verdict. It cannot promote to main.

## Resuming an interrupted merge

If a fix lane stops mid-merge, drive can return that same checkout to a fix lane. It checks the prior
conflict, fix round and lane exit against the current PR branch and head. Git must still have a single
merge parent in the integration history and its original `AUTO_MERGE` tree. Both staged and unstaged
resolutions of the recorded conflicts are kept. A different branch, an active lane, an open ask or an
unverifiable checkout stops recovery.

Files edited outside the recorded conflict, including new files, do not stop recovery. The fix lane is told
which ones they are and to keep them. If rounds run out, the owner ask names them too. If another file is edited
after the merge was queued, drive records the new list first and starts the lane on the next drive.

When the merge or its history cannot be verified, or the PR head moved after the merge started, drive records one
`update-failed` event and asks the owner, naming the checkout and the reason. This also holds back checks, review
and verification of the new head, since they need the checkout. Finish the merge there **and push it**, or abort it,
then answer `Retry after fixing the checkout`. If the PR head moved, a finished merge must include the new head
before Git accepts the push. Abort it instead when the new head already has that work.

Drive asks again if it still cannot verify the merge, or if the checkout still blocks the PR after that answer, for
example with commits that were not pushed. A live lane in the checkout only delays recovery and never raises an
ask. Drive records a repeated update failure once while its head and error stay the same.

The lane finishes the merge but leaves an edit uncommitted when it does not belong to the PR. The checkout then blocks
the next update, checks or review, so drive asks the owner and names the uncommitted files. Commit and push them, or
move them out of the checkout, then answer `Retry after fixing the checkout`.

These cases still wait without an ask, unless an escalation was already due or the owner already answered an
interrupted-merge ask:

- Another Git operation is pending in the checkout, with or without the merge. A lane killed during a Git command can
  leave a stale `index.lock`. Drive records one `update-blocked` event that names it. Check that no Git process is
  using the checkout, then remove the lock.
- The merge was already queued for a fix lane and then changed or was aborted before the lane started, for example
  while a round-limit ask was open. Drive then reports `refused fix`, and `resume-conflict` refuses because a conflict
  is already queued. A new PR head clears the queued conflict.
- A lane that was resuming unfinished edits left a merge, as described next.

A merge left by a lane that was resuming unfinished edits (see below) has no recorded conflict to check against.
Drive records one `update-blocked` event and waits for someone to finish or abort it. It asks the owner only when
an escalation was already due.

Use `drover queue resume-conflict <repo> <issue>` to inspect a stranded repair. Add `--apply` to restore
the fix request. The command shares the drive lock and records a `conflict-resumed` event. It leaves Git
untouched. The next available fix lane finishes the merge in place, subject to the normal round limit,
checks and independent review. If the command refuses, inspect the reported mismatch before retrying.

## Unfinished edits before an update

When a fix lane stops with edits and no merge in progress, drive checks the registered checkout, branch,
published head, last fix round and current lane owners before offering the same checkout to a new fix lane.
The lane receives the prior findings and possible overlaps with the integration branch. Round limits,
checks and independent review still apply. Drive never stashes, commits or resets the edits for recovery.

Edits that a check left behind have no fix lane before them. They go to a lane as described under
[checks that change files](#checks-that-change-files).

When ownership or history is unclear, inspect the `update-blocked` event and `git status`. Drive checks
again on the next tick without repeating the same event or attempting an update while the edits remain.
When the checkout is clean the ordinary update path resumes. A pending merge uses the stricter procedure above.

Drive validates the checkout before running `git status` in it, so an unrelated repository at the issue path
never runs its own configuration. A damaged Git pointer goes to the recovery below. A pending cherry-pick,
revert, rebase, sequencer, bisect or `index.lock` blocks the update whether or not the checkout looks clean.
Drive never resets a checkout that holds commits no remote has, on its branch or a detached `HEAD`, and checks
ownership and unpushed commits again right before the update resets the branch.

When an impl or fix lane ends with a clean checkout and unpushed commits on top of the PR head, drive starts a
fix lane to verify and push them, at most three times for one PR head. Diverged branches, commits made after the
lane ended and checkouts with other edits wait for a person.

An ordinary fix or update checks ownership, Git operations and unpushed commits before checkout preparation
can move anything, and a fix checks again, with cleanliness, right before its lane starts. Preparation itself
lists Shed lanes before it moves a clean checkout or creates a missing one, then repeats its own checks after
that lookup. It refuses to rebuild a missing checkout while the local branch in `repo.git` holds commits no
remote has; inspect or push that branch first. A damaged-pointer repair may rebuild only when its saved
`refs/drover/recovered-*` backup still covers the branch tip.

## Recovering a damaged issue checkout

If an issue directory has lost its Git pointer, drive first checks Shed for active users. It defers repair
when Shed is unavailable or a lane still uses the checkout. Otherwise it moves the old files to
`recovered-<issue>-<n>/checkout` alongside the worktree, prunes stale Git registrations and recreates the
checkout. The `worktree-repaired` event records the original path and the saved location. An existing local
branch tip is preserved in the bare repository under `refs/drover/recovered-<issue>-<n>`. A matching Git
index is saved alongside `checkout`. When Git can write a tree from it, the `-index` ref next to the
saved branch tip preserves staged content. For an unmerged index inspect the saved copy promptly with
`GIT_INDEX_FILE` set to its absolute path. Housekeeping leaves the recovery directory alone.

## `drover clean [--repo r] [--yes] [--wip-days 14]`

A dry run unless `--yes`. Refuses to run when shed can't list lanes. Prunes:

- lanes that are not live, whose queued issue is merged or closed, or has moved on to another lane (live lanes,
  lanes with no issue or an unqueued one, and an in-flight issue's lane are never closed);
- `issue-N` worktrees with no queued or in-flight issue and no live lane in them; dirty or unpushed ones are kept
  and listed. One with a running build or recent build output stays too, and its line says why
  ([rules](configuration.md#build-output-of-merged-issues));
- orphaned subagent worktrees under `repo.git/.claude/worktrees/*` not owned by a live lane (dirty or unpushed ones
  are kept and listed), followed by `git worktree prune`;
- remote `drover/issue-N` branches with no open PR and no live lane, whose issue is merged or closed in the queue,
  or (not queued) closed on the host; an open, unqueued issue keeps its branch;
- remote `wip/` branches untouched for `--wip-days`, with no open PR.

## `drover queue add <repo> <issue> --spike [--spike-timebox 2h]`

Runs the issue as a spike: throwaway, time-boxed research whose deliverable is an answer, never merged code. The
issue body states the question. REST (`POST /api/v1/queue` with `"spike": true`, optional `"spike_timebox_secs"`) and
MCP (`drover_queue_add` with `spike`) start one too. Design: [architecture/spike-lane.md](architecture/spike-lane.md).

- One lane (`drv-<repo>-<N>-spike`) works on `wip/spike-<N>-<slug>`. There are no gates, review, CI, PR or merge.
  It counts toward `max_in_flight`, takes no heavy build slot, and is never nudged or respawned on a stall or quota
  stop. The queue shows it in the `spike` stage.
- Time box: `spike_timebox_secs` per repo (default 7200), or `--spike-timebox` for one spike. At its end drover sends
  one wrap-up prompt; `spike_grace_secs` (default 600) later it closes the lane.
- It always ends with a `## Spike findings` note on the issue (Question, Answer, Recommendation, Prototype, Proposed
  issues, `ADR needed`) and one ask, `Promote` or `Drop`. When the lane left no note, drover writes one. If only part
  of the note is found, drover posts that part and the ask says the findings were cut off. Drover adds the branch and
  its final sha. A note over the host's comment limit is posted as several numbered comments. If posting fails, the ask
  says so and names the command that shows the note.
- The ask shows the start of the answer and the recommendation, and links to the issue for the full note. A note that
  has to stay off the tracker is read with `drover held <id>` ([held texts](public-contracts.md#held-texts)).
- PNG files the lane saved in `docs/design/spike-<N>/` are attached to the ask. Each file name is the caption, such as
  `five problems, dark.png`. Drover copies them into its database when the lane ends, so they outlive the worktree, and
  deletes the copies once the ask is settled. Symlinks are skipped. Images over 16 MiB, or past 64 MiB in total, are
  not attached, and the note names them. HTML files are never attached.
- **Promote** files every item fresh, not queued: an `architect`-labelled ADR issue first when `ADR needed: yes`, then
  the proposed issues. Items may be grouped under subheadings, and bullets indented under an item go into its issue
  body. An issue from a group names the group in its body. An item that starts with an attached repo's name or slug (`- drover: <title> :: <spec>`) is
  filed in that repo, and the ask lists it. A public tracker never gets the name of a private spike repo: such a
  proposal, and one with a secret, is filed in the spike's repo (#385). Any other name in front is kept in the title, and
  the promote comment says the issue was filed in the spike's repo. Each new issue names the branch for reference only. The spike issue is closed and the branch kept
  until `drover clean` prunes it after `--wip-days`.
- **Drop** deletes the branch and closes the issue.
- A PR whose head is a `wip/spike-*` branch is never reviewed or merged.

## `drover triage <verb>`

Issue verbs refuse, naming why, any issue with a live lane, an open PR, an open ask, an active claim, or the
`keep` label:

- `close <repo> <issue> --why done|duplicate|superseded --evidence <#N|https URL|sha>`: comments
  `triage: <why>: <evidence>` with how to undo, closes it and dequeues it. `#N` must be another issue or PR the
  host has. A sha is accepted only for `done`, and only when it is on `origin/<integration>`.
- `fold <repo> <issue> --spec FILE`: makes FILE the issue's `## Spec (current)`, folding the old body (which must
  have `## Amendments`) into a closed `<details>`.
- `label <repo> <issue> <labels…>`: adds labels.

Digest verbs edit the repo's open `follow-ups: <repo>` issue (the one `rethink` reads). If only a `follow-ups: …` issue
under another name is open, such as after the repo was renamed, they stop and name it. Retitle it to
`follow-ups: <repo>` to go on with it:

- `dedupe <repo> --line <keep> --dup <gone>`: drops the duplicate line; each must match exactly one open line.
- `age <repo> [--days 30]`: drops open lines whose trailing `, YYYY-MM-DD` is older, counting them in `Dropped: N`.
- `promote <repo> --line <text>`: files a line tagged `[bug]`, `[safety]`, `[robustness]`, `[correctness]`,
  `[security]`, `[reliability]` or `[crash]` as its own issue, ticks it `(promoted: #N)` and queues it; at most 2
  per repo per day.
- `gather <repo>`: folds every open issue titled `follow-up: …` into the digest (made if missing) as a dated line,
  closing it. Protected ones, ones with a body over 2 KiB and digests under another name are listed and left. Other
  titles, such as `Follow-up #12: …`, are not touched.

### Bundles

`bundle <repo> <n> <n>… --title <title> --spec FILE [--keep-open]` files one issue for 2 to 6 small, related open
issues. They are then built on one branch, with one check and one review for the whole change.

- **The bundle issue** holds the spec and each issue's title and text. It takes the earliest queue place of its
  issues, all their labels and owner notes, and every blocker outside the bundle. Issues that waited on one of them
  now wait on the bundle, and so does a blocker you set on a bundled issue later. An issue that closed with its bundle
  counts as done.
- **The bundled issues** leave the queue. With `--keep-open` they stay open and close when the bundle's PR merges.
  Without it they close at once. Either way, an issue the PR body names, by number or link, without a closing word such
  as `Fixes`, or lists under `Not fixed`, is not done: after the merge it goes back to the queue, reopened if it closed
  with its bundle. A closing word covers a list joined by commas or `and`, up to the end of the sentence.
  If the body says `Refs` or `Part of` for the bundle issue itself and has no closing word for it, only the issues named
  after a closing word are done, by the [same rule](workflow.md#around-the-main-path) as for a single PR.
- **Refused**, with nothing changed: a closed issue, one the other triage verbs would not touch, one that has been
  started or is in another bundle, and one that needs its own run. That last group is any issue with an `architect` or
  `design` stage, a rethink or ratchet issue, and one whose title or label has a `bundle_never` word. No bundle is filed
  while `bundle_max_waiting` finished PRs wait for a check or review.
- **Undo**: the command prints `drover triage unbundle <repo> <bundle>`. It gives each issue its old place, notes and
  blockers, reopens the ones the bundle closed, and closes the bundle issue. A bundle that was started can be undone
  too, but not while a lane works on it, somebody has claimed it, or its PR is open, merging or merged. That includes a
  PR drover has not recorded yet. Taking out the last issue is the same as an undo. A parked bundle can be undone while
  its PR is open, since Anvil can't close a PR: the PR stays on the host and none of the issues adopts it. An open ask
  about the bundle is answered with "Park issue". `drover queue rm` refuses a bundle and names this command.
- **One issue out**: `drover triage unbundle <repo> <bundle> <n> --why "too large"` puts that issue back in the queue
  alone, also while the bundle is being built. If the issue closed when it was bundled, it is reopened. With
  `--keep-open`, an issue somebody closed since then must be reopened on the host first. The lane that builds the
  bundle is told to do this for an issue that turns out large or blocked. Once work on the bundle has started, its
  review no longer counts and its PR can't merge until a new lane is told to take the issue's change out. Then the PR
  is checked and reviewed again. A lane that is already running gets a message, but the PR still gets that round of its
  own, whatever the lane pushes. This also holds for a PR drover has not recorded yet. Only the bundle's own lane skips
  the round, for an issue it takes out itself. The command is refused while the PR is being merged.
- **The PR of a bundle** is never adopted for another issue, also when its body still says `Fixes` for an issue that
  was taken out. `drover queue add <repo> <n> --from-pr <pr>` refuses it too.
- **Bundle issue closed on the host**: drover starts no lane for it, and the next drive pass settles it. This waits
  while a lane works on the bundle, a claim holds it or its PR is open.
  - With a merged PR that closes the bundle issue or comes from its branch, its issues close as after any merge, also
    when an outside agent merged it under a claim.
  - Without one, its issues that are still open go back to the queue. The ones closed on the host stay closed and are
    not built. A comment on each says how to queue it alone.
- **Waiting on a bundle**: an issue that waits on a bundle starts only after every issue of the bundle is settled. If the
  host refuses to close or reopen one, it keeps waiting while drover tries again. When an issue leaves the bundle, what
  waited on it waits on that issue again, also when the waiting issue is in another bundle. An issue told to wait on the
  bundle itself waits on each issue that leaves it. A blocker that would make a bundle wait on itself is refused, and the
  refusal names the `unbundle` command.
- **Size**: a bundle's PR over `bundle_max_lines` goes to a fix round before its check and before its review. After
  `max_rounds` the owner is asked.

`drover queue ls` and `drover waiting` show a bundle's issues, and the [API](api.md#bundles) links them in both
directions. The scheduled `triage` job can file bundles too, once `auto_bundle` is
[turned on](configuration.md#bundles-of-small-issues).

## `drover lessons check [--root .] [--run]`

Lints `.drover/rules.md` and every `.drover/lessons/<kebab-case>.md`: each `- ` rule line ends
`(enforced by: <check>)` or `(enforced by: none)`, a file has at most 30 lines, and a lesson has at least one rule.
A rule may carry a check: ``- don't X (enforced by: <name> `<cmd>`, shadow since YYYY-MM-DD)`` (or
`active since`); the name and command are read from the `enforced by:` clause only. With `--run` each runs with `sh -c` at the root: a failing `active` check fails, a failing `shadow`
one is reported as would-fail. Exits 1 on any failure.

`--run` executes shell commands taken from the repo's own `.drover/` files, as you, with your environment. Only use it
on a checkout you trust, as you would its build scripts.

Lesson files are also given to lanes with the repo rules, at most 8 KiB of lesson text in all: past that the text is
cut with a note naming the lessons left out.
