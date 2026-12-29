# Outbound CI pilot

Anvil owns the PR, required checks, review and merge. A mirror publishes Git
history. A CI route can publish verified status, request one separate Linux
compatibility job, or do both. Neither operation can grant merge credit.

This feature ships off. It adds no workflow, credentials or paid jobs. The
examples below are inert. Use only an owner-approved repository and budget.
Keep existing push, release and promotion workflows unchanged during evaluation.

## What the user sees

| Event | Public result | Local evidence |
| --- | --- | --- |
| Anvil PR gate on a private head | None | Existing gate report and `drover/checks` |
| Verified gate on the exact mirrored integration tip | Optional aggregate commit status | Source event, commit, verdict and delivery ID |
| Drover merges a PR and the merge commit has the same Git tree as the checked PR head | Optional status that says the same files were checked before the merge | `outbound-same-tree` event with the PR, both commits, the tree and the verdict |
| Squash, rebase, merge or release with different files | No inherited status | The old report remains attached to its original commit |
| Optional Linux compatibility run | Native run and logs at the selected provider | Run ID, exact SHA, result and a provider link in Drover events |

A "Verified checks" status certifies only the gate recorded on that SHA. A
"Same files" status reports the gate of the PR head that was merged, as
described in [Squash merges with the same files](#squash-merges-with-the-same-files).
A batched push retains all intermediate commits but publishes evidence only for
the current integration tip. Drover sends a fixed description. It never uploads
PR bodies, test output, internal URLs, environment variables or local paths.
Remote jobs can produce public logs. Review their inputs and output before opting in.

## Configuration

Choose one of these examples per repository. Merge it into the existing config,
keeping one matching leak-checked mirror. The service needs a positive drive
interval and a positive global `mirror_push_secs`. Set the repository's
`batch_mirrors` to true first to move Git pushes off the merge path. The regular
mirror worker then pushes the latest branch tip, possibly combining several
landings. This can change how often staging push workflows start. Batching
needs `clone_url` to name the local bare Anvil clone by absolute path, the
default; remote clone URLs are rejected. If that path is missing or is not a
bare repository, each sync records `mirror-failed` instead of skipping silently.
An enabled Linux route also needs an absolute, file-backed `state_db`, so run
reservations and the daily budget survive a restart; `:memory:` is rejected.

```toml
[repo.demo]
provider = "anvil"
slug = "demo"
integration = "staging"
batch_mirrors = false

[[repo.demo.mirror]]
remote_url = "git@github.com:example/demo.git"
branch = "*"
leak_check = true

[repo.demo.outbound_ci]
enabled = false
provider = "github"
project = "example/demo"
publish_checks = true
```

```toml
[repo.demo]
provider = "anvil"
slug = "demo"
integration = "staging"
batch_mirrors = false

[[repo.demo.mirror]]
remote_url = "git@ssh.dev.azure.com:v3/org/project/demo"
branch = "*"
leak_check = true

[repo.demo.outbound_ci]
enabled = false
provider = "azure"
project = "org/project/demo"
publish_checks = true
```

Start with `publish_checks` alone. In a reviewed deployment, enable the route
only after confirming the existing CLI session and destination. Use the
GitHub CLI with github.com or the Azure CLI with dev.azure.com. No shell
commands, endpoints or tokens can be passed through the route. Only simple
repository, project, branch and file names are supported.

## Squash merges with the same files

A squash makes a new commit, often with exactly the files that were checked on
the PR head. When Drover merges a PR into the integration branch with
`publish_checks` enabled, it asks Anvil for the merge commit and compares the
full Git tree IDs of both commits in the local bare repository. If they are
equal and the latest official check of that PR head passed, Drover records an
`outbound-same-tree` event together with the merge. The original check event is
unchanged. A batch PR is handled the same way, using the check of its combined
commit.

The worker then applies every rule in [Delivery and recovery](#delivery-and-recovery)
to the merge commit, and also requires Anvil's `drover/checks` record on the
checked PR head. It sends one of two fixed texts with the short ID of the
checked commit:

- `Same files passed checks before the merge, at commit 1234567`
- `Same files failed a later check, at commit 1234567`, when a newer check of the
  same PR head failed after the merge

This status is for display. The gate also reads inputs outside the tree, such as
the base commit and the PR body, so it does not say that the merge commit was
checked. It adds no `drover/checks` record to the merge commit in Anvil, grants
no merge credit and does not replace promotion validation to `main`. A gate or
snapshot recorded on the merge commit itself takes precedence.

Nothing is published when the trees differ in any way, when the check is
missing, failed or was replaced by a failure, or when the PR head changed after
the check. The same applies if Anvil or Git cannot confirm the merge commit and
its tree at the time of the merge. Merges made while the route was off, or
outside Drover, are not backfilled.

## Recording an integration snapshot

To show a status for a merge commit that was itself checked, use the normal
promotion validation as the source of evidence. On the Drover host, run this
command **once in place of** the manual snapshot gate, only when that validation
is due. Use a clean, detached standalone clone of the trusted integration commit
outside the managed worktrees. Index flags such as assume-unchanged or
skip-worktree, including sparse checkouts, are refused. Set `HEAD_SHA` and `MAIN_SHA` to the two full
commit IDs already selected for the promotion. The evidence file is the same
one used by the owner for this snapshot.

```sh
drover mirror-check demo --head "$HEAD_SHA" --base "$MAIN_SHA" --pr-body "$EVIDENCE_FILE"
```

This optional local command requires an enabled status route. It never runs on
a drive tick or on a push. It starts one pinned Gatekeeper check with `--all`,
`--no-cache`, the selected base and the PR evidence file. Budget it as a full
local build. It does not coordinate with ordinary PR checks, so run it within
the existing release window. Use the pinned repository wrapper, a local clone
of the forge, and the configured lane environment. Custom check scripts are
unsupported. Do not run it for untrusted commits or after running the same
release gate elsewhere.

The command verifies the local checkout and both forge refs before and after
the gate. A successful receipt requires a fresh, full report with passing
`core/pin`, `core/hygiene` and `core/pr-body` gates. Inspect the full report
locally. A missing report or changed checkout cannot produce a green receipt.
The event retains the commit IDs and verdict. No body, paths or logs are sent.
The command cannot post checks, authorize a merge, or request remote CI.

Continue the existing promotion process, including verifying and recording
the result in Anvil on that exact SHA. The background worker requires both
records and a verified mirror for a "Verified checks" status. An older Anvil-only result cannot be backfilled
by pasting its summary into Drover. If no validation is due, do not run one
just for a status. Intermediate commits stay visible in Git history.

## Optional Linux job

Add the following table only after a separate review of the workflow, log
visibility, runner and budget. Use a dedicated, trusted, dispatch-only job.
Never point this setting at a release pipeline. Its one task must be distinct
from existing PR, staging and release gates. Remove a corresponding optional
local task before enabling it remotely. Required local gates stay in place.

```toml
[repo.demo.outbound_ci.linux]
workflow = "linux-compat.yml"
daily_limit = 1
```

The [GitHub example](outbound-ci/github.yml.example) and
[Azure example](outbound-ci/azure.yml.example) are inactive templates. Both
use the same [Linux smoke test](../ci/linux-compat.sh) for Drover. It builds
the locked CLI and checks that it can load its shared libraries and show help
with an empty home directory, a minimal PATH and the C locale. No release
artifact is published. This is an optional compatibility check with its own
build cost. It saves local work only if replacing an existing optional check.

Keep these files outside workflow directories until approved. Choose one
provider, set the reviewed integration branch in its guard, and use the
matching workflow file name or pipeline ID. Configure no additional triggers
in the host UI. Another repository can substitute its own fixed command
after verifying the commit. Never pass a command in dispatch inputs.

For Azure, use the quoted positive numeric pipeline ID as `workflow`. This
pilot requires a separate integration branch. It sends no draft or PR refs.

- GitHub uses [workflow dispatch](https://docs.github.com/en/rest/actions/workflows#create-a-workflow-dispatch-event)
  on the integration branch with the string input `expected_sha`. The reviewed
  workflow must also exist on the default branch. Grant read-only contents
  access, disable persisted checkout credentials, pin actions by digest and
  require a single `linux-compat` job on `ubuntu-latest`. Its `gate` step must
  fail unless both the event commit and the checked out HEAD match the
  supplied SHA before running the fixed Linux check. A moving ref can start a
  run for a newer SHA. Its result is rejected. Do not pass any secrets.
- Azure uses [Run Pipeline](https://learn.microsoft.com/en-us/rest/api/azure/devops/pipelines/runs/run-pipeline?view=azure-devops-rest-7.1)
  with a pinned self repository version, branch and string template parameter
  `expected_sha`. Require `trigger: none`, `pr: none`, no scheduled runs,
  read-only checkout, an approved Linux pool, one job displayed as
  `linux-compat` and one task displayed as `gate`. Verify the SHA in the task.
  The reviewed pipeline must bind the Linux pool. The run, build and timeline
  APIs establish source, attempt and step success. Before any dispatch,
  Drover reads the build definition and requires its repository ID and name to
  match the mirrored repository; a mismatch sends no request.

Verify that the chosen provider returns all required evidence. A missing run ID,
changed run, missing or skipped gate, retry or ambiguous response cannot turn
green. Set timeouts in the workflows. Never run a second local copy as a
fallback for a delayed request.

## Delivery and recovery

Drover rotates through enabled, unpaused repositories in a separate background
pass each minute. The worker uses the local integration ref, the successful
leak-checked mirror receipt and a fresh provider ref lookup. A changed push
acknowledgement cannot become a receipt for a newer commit. A commit that was
only read on the mirror, because the push got no answer or one that names
another commit, is no leak-checked receipt, so the next sync pushes again to get one. When the forge
reports a different tip, Drover records `mirror-drift`, which invalidates the
receipt so the next mirror sync pushes again. Receipts older than a day are
also revalidated by the next sync, for every mirror. Pushes keep the leak scan
and never force a remote ref. A status also
requires an exact Drover PR gate or integration snapshot event, or a
[same-files event](#squash-merges-with-the-same-files), plus a matching Anvil
check on the commit that was checked. Network calls
run outside the drive, CI slot and database locks. Provider requests have a
ten-second deadline. A failed pass defers that repository for five minutes.

Before each POST the worker atomically reserves a delivery in the state
database. It allows at most one unresolved Linux run per repo across restarts
and workflow changes. Each reservation consumes one of 1–24 daily starts
per repo, resetting at UTC midnight. An identical status is suppressed.
A verified new verdict can replace a completed status. The Linux key includes
the repository, destination, branch, workflow and commit.

Inspect `outbound-ci` events for `reserved`, `accepted` and `done`. A reservation
with no acknowledgement requires manual reconciliation with the provider.
Disable the route, preserve its ledger and verify what the provider accepted
before further action. This draft offers no automatic replay or reset.
A pending accepted job is observed by ID even if a new integration commit
lands. `outbound-ci-deferred` contains only the provider and cooldown.

To roll back, disable `outbound_ci.enabled` and reload the service. Restore
`batch_mirrors = false` to resume inline post-merge pushes if desired. Inspect
any running jobs through their provider. Disabling dispatch cannot cancel a
job that already started. No changes to Anvil protection are necessary.

## Adding a provider

Keep mirroring on the existing Anvil path. Before enabling any route, confirm
that Anvil scans and pushes the same immutable commit and reports that commit
even if the source branch advances during the push. Drover rejects mismatched
receipts. It cannot reverse a remote push.

The worker and database own eligibility, budgets, deduplication and evidence.
Implement the adapter in `crates/mirrors/src/features/outbound/provider/`. The adapter
owns the project path format, approved Git URLs, exact ref lookup, status
request and acknowledgement, dispatch, run verification and trusted log links.
The shared worker enforces the time limit and sends a fixed public description.
It never assumes a provider uses GitHub status fields. GitHub and Azure opt in
to the same context and state check. Reject ambiguous acknowledgements.

For GitLab, let the adapter check nested group paths. For a self-hosted
Forgejo instance, bind Git, API and log links to one approved host. Do not
let a repo supply arbitrary endpoints or credentials. Register a provider
only with offline tests for wrong projects, moved refs, missing evidence,
disabled routes, timeouts and recovery. Run these through the existing worker
so requests never enter the lane scheduler.

GitLab and Forgejo remain future adapters. Adding a Git mirror alone cannot
enable CI or change the PR host.
