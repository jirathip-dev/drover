# Configuration

drover reads one TOML file, `~/.config/drover/drover.toml` by default (`--config` picks another). `drover init`
writes a starting one and `drover attach` adds or updates a `[repo.<name>]` table. State lives in
`~/.local/state/drover/drover.db` (SQLite, WAL mode).

## Repos

```toml
[repo.my-repo]
provider = "anvil"                  # or "github", "azure", "forgejo"
slug = "my-repo"                    # "owner/repo" for GitHub, "org/project/repo" for Azure DevOps
api_url = "http://127.0.0.1:7781"
integration = "staging"             # the only branch drover merges into
check_cmd = "./.gatekeeper/run check"
required_checks = []                # GitHub/Azure: the CI checks that must pass; without it no PR merges
allow_skipped_checks = false        # GitHub/Azure: a skipped required check counts as passed
protected_ci_paths = []             # extra CI/policy paths requiring owner approval on host-CI repos
trusted_authors = []                # authors whose PRs Drover may adopt on remote hosts (besides repo owner & agent)
drover_push = true                  # default true on GitHub/Azure: agents commit locally, Drover leak-scans & pushes
poll_ttl_secs = 15                  # ETag/TTL cache window for remote host reads (default 15s)
host_timeout_secs = 15              # per-request HTTP timeout for host API calls (default 15s)
max_in_flight = 4
agent = "claude"                    # or "codex", "antigravity-acp"
model = "claude-sonnet-4-6"         # optional model override for impl/fix lanes
effort = "high"                     # optional reasoning effort for impl/fix lanes
review_agent = "codex"              # optional agent override for review/verify lanes
review_model = "gpt-5.4"            # optional model override (falls back to `model`)
review_effort = "high"              # optional reasoning effort (falls back to `effort`)
private_names = ["Client Co"]       # $DROVER_PRIVATE_NAMES for checks and lanes; masked in logs and issues, refused in pushes (commit authors too)
private_names_files = ["~/.config/drover/secrets/private-names.txt"]  # more of them, from a file on this host
mcp = ["docs"]                      # the only MCP servers lanes get, from the worktree's .mcp.json
hook_secret = "…"                   # optional Anvil webhook signing secret

[repo.my-repo.env]                  # extra variables for check runs and lanes
FOO = "bar"
```

Set `paused = true` to stop new work in a repo. A pause or resume from the app or an agent changes only that value in the
file, and works at once. After an edit by hand, the next drive follows it, with no restart and no event. Drover replaces
the file in one step and keeps two small files next to it, `.drover.toml.lock` and `.drover.toml.serve`, so that its
processes do not overwrite each other. See [stdio and a running server](mcp.md#stdio-and-a-running-server).

Lanes never inherit the user's global MCP servers from `~/.claude.json`: Claude lanes run with
`strictMcpConfig`.

### Required checks on GitHub and Azure

On a `github` or `azure` repo the host runs the checks, and Drover merges only when it knows which ones count:

```toml
[repo.my-repo]
required_checks = ["test", "lint"]
```

- Use the names the host shows. On Azure DevOps a status with a genre is `<genre>/<name>`.
- Without `required_checks` Drover reviews and merges no PR of the repo. A green licence or preview check, or a fast first job, does
  not prove that the tests ran. `drover status` and `drover waiting` then give the reason with the names of the checks at
  that head, a `pr-held` event records it, and `drover doctor` lists the repo. A failed check still starts a fix round.
- A check that is missing or still runs keeps the PR waiting.
- A required check that the host skipped (`skipped` or `neutral` on GitHub, `notApplicable` on Azure) does not count as
  passed, unless another run with the same name passed. Set `allow_skipped_checks = true` if your CI skips a required
  job on purpose, for example for changes to the docs only.

### Repo names

Shed knows a lane by its name, and Drover builds that name from the repo's: every character that is not a letter from a to
z, in either case, or a digit becomes `-`. So `a.b` and `a-b` would share their lanes' names. Drover refuses such a pair when it
starts, when it reads the file again, and in `drover attach`. The error names both repos: give one of them another name.

### Host logins

`token_file` is the path of a file that holds the repo's API token. It must belong to the user Drover runs as and be
closed to everyone else (`chmod 600 <file>`; `400` works too). Drover does not use a token file that another user could
read or change: the repo stops with an error that names the file, other repos go on, and `drover doctor` shows a failed
`token_file <repo>` row. This also applies to a secret that is mounted readable for a group. Without `token_file`, a `github` or
`azure` repo uses a login of this machine, but only one that belongs to the server in `api_url`:

| Server | Login without `token_file` |
|---|---|
| `api.github.com` (the default) | `GITHUB_TOKEN`, `GH_TOKEN`, then `gh`'s login for github.com |
| Another GitHub server | Only `gh`'s login for that server (`gh auth login --hostname <host>`) |
| `dev.azure.com` (the default) | `AZURE_DEVOPS_EXT_PAT`, `AZDO_PAT`, then `az login` |
| Another Azure DevOps server | None: set `token_file` |

If no login fits another server, Drover reports an error that names `token_file` and sends nothing. The same holds for
`drover move`, which takes `--token-file`. For these two providers `api_url` must start with `https://`, unless it points
to this machine.

For a `forgejo` repo, Drover also hands the token to Git, for clone, fetch, push and the steps that can load LFS files.
It is passed in Git's environment, never on the command line, and only for the server in the repo's `clone_url`, or in
`api_url` when no `clone_url` is set. A submodule or LFS server at another address does not get it. If the server
redirects to another address, Git stops with an error, because it would send the token on: set the final address in the
config. This needs Git 2.31 or newer.

Drover's own clone follows the config for every provider: when `clone_url` or `api_url` changes the clone address, Drover
sets it as the `origin` of the clone it already has before the next fetch. You do not need to clone again. A redirect in
that fetch stops the repo with the error above.

### Private names from a file

`private_names` stand in `drover.toml`. If that file is kept in a Git repo, put a longer list in a file of its own:

```toml
[repo.my-repo]
private_names_files = ["~/.config/drover/secrets/private-names.txt"]
```

- A path starts with `/` or `~/`. A new or other path in `drover.toml` counts after Drover starts again; an edit of the file
  itself counts at once.
- The file has one name per line. Empty lines and lines that start with `#` or `?` are skipped. Use `?` for a name that
  is also an ordinary word.
- The names add to `private_names` and work in the same places: `$DROVER_PRIVATE_NAMES`, the scan of commits, PR texts
  and prompts before they leave this host, and the scrubbing of stored logs and events.
- Drover reads the file each time it needs the names. An edit counts for every lane, check and push that starts after it. A
  lane or check that already runs, and the repeat of a failed check, goes on with the names it started with. Drover's own
  events and logs still mask a name that was taken out, until Drover starts again. It never copies a name into `drover.toml`.
- As with `private_names`, a push is refused when a new line only contains a name inside a longer word. The scan of
  PR texts, of commit authors, of prompts and new lines for a cloud machine, and of the commits of a check on another
  machine does the same. The other scans look for the whole word.
- Upper and lower case do not matter, also for letters such as `É`.

**A file that cannot be used never means "no names".** This is so when a file is missing, is open to other users of the
machine (run `chmod 600`), belongs to another user, is not a plain file or not UTF-8, holds no name, or has a name of fewer
than 3 characters or with a control character. The drive of that repo then stops with an error: it starts no lane or
check, pushes no branch, merges nothing and sends nothing to a mirror or a cloud machine. What already runs goes on. No
try is used up, and work goes on by itself once the file is right. If the file breaks in the seconds while a drive is
under way, that drive can still finish a merge it had begun, or count one failed try. Until the file is right:

- each drive records a `drive-error` event that names the file, and the line if one is wrong, but never a name
- `drover doctor` shows a failure in the row `private_names_files <repo>`
- text that Drover would have scrubbed is replaced by the reason, because a name could be in it

**Remove `DROVER_PRIVATE_NAMES=…` from the start of `check_cmd`** when you use a file. Such a prefix replaces the whole
list for that check, so the names from the file would be missing there.

### Private names in what Drover sends

Everything Drover writes on a tracker goes through one place, and so does everything it sends to an outside service (#555).

| Text | Goes to | With a private name |
| --- | --- | --- |
| What a person or an agent typed: `drover issue create`, `amend`, `triage bundle`, `triage fold`, `triage unbundle --why`, `ratchet file`, and the same through the API or MCP | a public tracker | Refused, and nothing is changed. The error names the line and not the name |
| A PR title or text, also from `drover prs edit` | any tracker | Refused, also for a secret |
| What Drover writes itself, also when it writes an issue text again that already had the name | a public tracker | The name becomes `***` |
| A signal | any tracker | The name becomes `***`, see [held texts](public-contracts.md#held-texts) |
| A label | a public tracker | Refused |
| A webhook with `full_data`, and a push to a browser or phone | an outside service | The names of every repo become `***`, and a note says that Drover has the whole text |
| `drover move`, also the authors of comments | the new tracker | The move stops, see [private names in authors](architecture/multi-host.md#private-names-in-authors) |

GitHub counts as a public tracker, every other host as a private one. A name counts in any case and inside a longer word,
and needs at least 3 characters. When a file with names cannot be used, a public tracker gets nothing, and an outside
service gets a fixed text in place of each text.

Left out on purpose:

- **A lane on this host** gets the issue text and the diff of a PR as they are, with private names. It needs the real text
  to work, and it runs here. What it writes back is scanned: commits and PR texts before a push, notes and findings before
  they go on a tracker. For a cloud lane, see [cloud lanes](architecture/cloud-lanes.md).
- **A private tracker** gets a typed issue, note or reason as it is.
- **The name of a repo in `drover.toml`, ids and kinds** stay in webhooks and pushes, because a receiver needs them to tell
  events apart. The id of a mirror item holds the mirror's address. Do not put a client's name in the name of a repo when
  you send events to an outside service.
- **Text that is already on a tracker** stays there until somebody edits it.

## Outbound mirrors and checks

Anvil repos can opt into `batch_mirrors` to leave Git pushes to the periodic mirror worker. Batching needs a
local bare clone path. Mirror sync skips a branch whose push receipt is current, and pushes again when the
receipt is over a day old, the forge reported a different tip or a failure was recorded after it.

A push in the mirror pass has two minutes to finish. Other calls to Anvil, and the push right after a merge, keep
`host_timeout_secs`. A push is done when Anvil names the commit that Drover read before it. When no answer comes in time,
or the answer names another commit, the mirror pass reads the branch on the mirror with `git ls-remote`. A commit that is
there counts as pushed, but not as scanned, and one that is not is recorded as `mirror-failed` and tried again. Anvil may
still be working on a push that got no answer, so the pass starts no second push of that branch for ten minutes and only
looks whether the commit has arrived. When `clone_url` is not a local path, Drover asks Anvil for the branch's commit.

The push right after a merge is sent without a record, and its answer is dropped. It can overlap with the mirror pass,
and a failed one is noticed only by the next pass, so with `mirror_push_secs = 0` only by `drover mirror-sync` (#524).

A failed push is recorded with one `reason`. Texts from Git, SSH or Anvil can hold logins, so Drover neither stores nor
shows them. Older events are shown with a reason too, and the stored rows do not change.

| `reason` | Meaning |
|---|---|
| `leak-refused` | The leak scan refused the push |
| `login-refused` | The mirror refused the login |
| `names-unknown` | A [file with private names](#private-names-from-a-file) cannot be used, and `detail` says why. Nothing was sent |
| `no-answer` | The push got no clear answer, and the commit was not seen on the mirror |
| `not-reachable` | Anvil or the mirror could not be reached |
| `source-unreadable` | The branch to push could not be read |
| `other` | Any other failure |

When a mirror keeps failing, you get one ask per branch and mirror, with the time of the first failure and the reason.
It opens after three failed pushes in a row over at least an hour, so a short outage of the mirror's host asks nothing.
Pushes that nobody could confirm count neither as failures nor for that hour. The ask is not repeated while the failure
lasts, also when you answered it, and it closes by itself after a successful push. `drover doctor` has a row for each
mirror whose last push failed.

A push the leak scan refuses asks at once, and the mirror pass does not try that commit again. It goes on when the branch
gets a new commit. The ask names the commit, but not what the scan found. To see the rule and the file, run this on the
machine that runs Anvil:

```sh
anvil mirror <repo> <mirror address> --branch <branch>
```

It runs the same scan, and **it pushes the branch to the mirror if the scan finds nothing**. The ask shows the address
without login and query, so add them if the push needs them. Then run `drover mirror-sync`, so that Drover tries that
commit too.

The [outbound CI pilot](outbound-ci.md) documents status publication for checked commits and
the separate Linux runner. Both are disabled by default.

### Nightlies that test another branch

GitHub runs scheduled workflows only from its default branch. When that is `main` but the nightly checks out
`staging`, name the tested branch on the mirror:

```toml
[[repo.my-repo.mirror]]
remote_url = "https://github.com/example/my-repo.git"
branch = "*"
nightly_tested_branch = "staging"
```

The `nightly` watch then reads only scheduled runs listed under `main` (or under `branch`, when it names one
branch) and reports them against `staging`. Manual runs and older runs listed under `staging` are ignored. Until
the first scheduled run finishes, the watch reports `pending`. `GET /api/v1/jobs` shows the same runs. Set it
together with the default branch switch. Without it, each mirrored branch reports the runs listed under it.

## Issues from a GitHub mirror

```toml
[[repo.my-repo.mirror]]
remote_url = "https://github.com/owner/my-repo.git"
branch = "*"
issue_intake = true          # default false: no GitHub issue is read
issue_intake_max_asks = 5    # default: open asks about single issues, for this mirror
```

With `issue_intake` on, each mirror watch pass (`mirror_watch_secs`, or `drover mirror-watch` to run one now) does
three things through the `gh` CLI:

1. **Ask.** Each new open issue gets one `mirror-intake` ask with its title, author, link and a short quoted
   excerpt. Pull requests are ignored. The options are `Copy` and `Skip`. Once `issue_intake_max_asks` of these are
   open, all further issues share one ask, `Ask one by one` or `Skip all`. The first pass covers the issues that are
   already open.
2. **Copy.** The pass after you answer `Copy` files the issue on the repo's own host with the text quoted, a link
   to the original and its author. It is not queued: use `drover queue add`. If the author edited the issue after
   the ask, drover asks again.
3. **Comment.** When the copy's PR, or the PR of the bundle that holds the copy, has merged and GitHub shows that
   commit on a mirrored branch, drover posts one comment on the GitHub issue with a link to the commit. It never
   closes the issue. A PR that [does only part of the copy](workflow.md#around-the-main-path) gets no comment. A
   comment that contains one of the repo's `private_names` or looks like a secret is refused, and the pass reports the
   error.

A GitHub error is reported and changes nothing, so the next pass tries again. The events hold issue numbers, never
the outside text. Agents see these asks without the text over MCP and in a lane's CLI, and can't answer them there.

## Check runners

A repo's PR check runs on this host by default. It can run on another machine instead, so other repos do not wait for
it. This setting never moves agent lanes; see [cloud lanes](#cloud-lanes). Remote runners ship off, and turning one on is the owner's decision.

```toml
[check_runner.local]                # optional; this host, always on
max_running = 1                     # checks at once, 1 to 16; default 1
timeout_secs = 7200                 # one run of a check; a repeat gets its own; default: no limit
label = "Host"                      # the machine's name in apps and status; default "Host", others: the runner's name

[check_runner.runners]              # the `runners` tool: cloud VMs or SSH machines
enabled = true                      # default false
repos = ["my-repo"]                 # repos whose code may go there; every other repo skips it
max_running = 3                     # default 1
timeout_secs = 3600                 # one run; default 3600; a wait for a machine can add as much again
tag = "linux"                       # or "macos"
label = "Nimbus"                    # default: the runner's name, here "runners"
# bin = "~/.local/bin/runners"      # default: `runners` on PATH; else a full path or from `~/`

[check_runner.nimbus]               # a runner of your own: any name of a-z, 0-9 and -, up to 24 characters
enabled = true                      # default false
repos = ["my-repo"]                 # as above, and so are max_running, timeout_secs and label
max_running = 5
bin = "~/bin/nimbus-check"          # needed: your adapter, as a full path or from `~/`

[repo.my-repo]
check_runners = ["nimbus", "local"]    # first choice first; default ["local"]
```

**A runner of your own** is a small program, the adapter, that runs one command on a machine elsewhere and brings the
report back. Drover knows nothing about the provider. The [contract](architecture/check-runners.md#the-adapter-contract)
has two calls. Drover first asks `fits` if the commit belongs there, before the check takes one of the runner's slots.
The adapter can keep it on this host, for example because most of its results are already saved here. The check then takes
a local slot, or waits for one, and goes to no other runner in the list. `skipped` in the `checks-started` event says
why. The choice counts for that commit, for up to a day, while the list has both that runner and `local` and the runner
is on. A list without `local` skips this question. If you remove `local` while such a check waits, the runner gets it.

Each runner has its own slots. A check on another machine takes no local slot, no [heavy build slot](#heavy-build-slots)
and, with `heavy_commands`, no command slot. When it falls back to this host, it waits for all of those first, so an
outage never starts more local checks than `[check_runner.local] max_running` allows.

**Stopping and waiting.** A check that passes its time limit is asked to stop (`SIGTERM` to it and everything it
started) and is killed 30 seconds later. The same happens to a check that a stopped, crashed or killed Drover left running,
before a new one starts in that folder, unless Drover [takes it back](operations.md#a-restart-during-a-check). If something of a check is still there after the kill, its result does not count.
While Drover can not make sure that none is left, the checks of that repo wait with the reason, and each drive looks
again. This needs `ps` on the `PATH` of Drover. A command or adapter that waits for a machine can create the file named in
`DROVER_CHECK_WAITING` and remove it when the work begins. The time limit stands still meanwhile, for at most
`timeout_secs` in one run, so a long wait does not use up the time for the check. All commands of a run share that.

**Move a repo, or move it back,** by editing its `check_runners` list and saving the file. The next drive reads it, with no restart and no
commit to the repo. A check that is already running stays where it is, and its result counts. To move the repo back,
use `["local"]` or remove the line. A `check-runners` event confirms the change. If the file has a mistake, Drover keeps
the settings it had and records `check-runners-invalid` once. Until the mistake is fixed, pausing or resuming a repo is
refused, because Drover only saves a file that loads. Except for `paused`, other settings still need a restart.

**Before the first remote check**, the owner prepares the tool, which has its own switches:

1. Set the spend cap (`usd_month`) and machine limit (`max_vms`) in the `runners` settings. Drover does not track spend.
2. Prove the machine on the repo with `runners qualify`. An unqualified machine is never used.
3. Set `enabled` and `repos` above, then change the repo's list.

**Order and fallback.** A check goes to the first runner in the list with a free slot. If a runner is unavailable, over
budget, too slow, or returns no usable report, a `checks-fallback` event gives the reason. The next runner then gets the
check, and the first one is left out for that commit for 15 minutes. This never counts as a failed check or uses a fix
round. If no runner is left, the issue says why and waits. A list without `local` never uses this host for a full check.

**Repeats.** A failed check is repeated up to `ci_flaky_retries` times (default 1, set per repo) before it counts as
failed. The repeat runs only the gates that failed, one `--gate` run each. The plan comes from `list --json` of the same
Gatekeeper that the check command calls, so the pinned wrapper and an installed `gatekeeper` both work. It runs the
whole command instead if the report does not cover every shard of every planned gate, if a gate could not run on this
host, if a failed gate is in a leg with `after` or in a leg that another one runs after, or if the check command is more
than one plain Gatekeeper call. A repeated gate passes only if its own report is from the pinned version, has exactly
one outcome for each planned shard, says passed or cached, and agrees with the exit code. A gate with `shards` is
repeated once with all its shards; an empty shard is fine, a missing one is not. A skipped gate is no pass. On this host
a gate without such a report still counts as failed, and the next repeat runs everything this host was asked to run: the
whole command, or after a remote pass only the gates that were left for this host. If those cannot be planned, none of
them runs and the run counts as failed. On another machine it is no result at all, as above. Each run has the full
`timeout_secs` for itself, including the time to work out which gates to repeat, so a check with one repeat can take
twice as long. The ratchet part shares the limit of the last run. When a repeat starts, a `checks-repeat` event names
the `failed_gates` of the run before it, says in `whole` if the whole command runs again, and keeps the end of the
failed output in `tail`. For a batch the event is `batch-checks-repeat`, and a host error while the repeat is planned
ends the batch check as a host error, without a repeat.

**What counts as a pass.** Only a full report from the repo's pinned Gatekeeper version, for the exact commit. After a
repeat, the first report counts for the gates that passed there, and the repeat must have a verdict for each of its
gates. So a remote runner needs `check_cmd` to be unset or exactly `./.gatekeeper/run check`, and a pinned release. If
you change `check_cmd` before the local part has run, the remote pass is dropped and the new command runs in full. A
pass also counts for one PR body only. If the body changes before the local part starts, the check starts over.

**What is sent.** The PR's commits, the integration branch with its history, and the PR body. No other branch is sent.

**What stays here.** `core/hygiene` runs on this host before anything is sent, and a failure ends the check there. The
private names are never sent, and an adapter does not get them. It does get the `[repo.<name>.env]` variables, as its own
settings on this host, and must not send them. A private name in the PR body, or in any commit on
the PR branch, keeps the check here, even if a later commit removed it. Squash those commits to use the remote runner.
The integration branch's own history is not scanned. Gates that need macOS, and
ratchet measuring, run on the local worker after the remote gates pass, even if `local` is not in the list. The
`checks-pass` event lists the gates under `remote` and `here`, and names the machine.

A manual `drover drive` waits for the check it starts, remote or not. If you interrupt it, a remote run keeps its slot
until it ends, and only then can the check start again. The daemon does not wait. Stopping the daemon ends its
remote checks, and the next start begins them again. The reasons behind this design are in [the decision record](architecture/check-runners.md).

## Cloud lanes

An impl or fix lane can run its agent on a throwaway cloud VM instead of this host.
[Shed](https://github.com/jirathip-dev/shed) (0.5.0 or later, and 0.7.0 for fix lanes) makes the VM, signs the agent in without putting a login
on it, copies the commits back into the issue's worktree and deletes the VM. Drover only decides which lanes may go. It
ships off, and turning it on is the owner's decision.

```toml
[cloud]
enabled = true                # default false
repos = ["my-repo"]           # repos whose impl lanes may go to a cloud VM
fix_repos = ["my-repo"]       # repos whose fix lanes may go too; default empty
vm_ttl_mins = 120             # default 120; keep it equal to ttl_mins in Shed's own [cloud]
label = "Nimbus"              # the machine's name in apps and status, 1 to 40 characters; default "Cloud"
```

The two lists do not depend on each other, and the lanes of a repo that is in neither stay here. Restart Drover after a
change. The provider, machine size, lifetime and number of VMs are in the `[cloud]` section of Shed's own `config.toml`,
which must be on too.

**Before you take a repo out of `repos` or `fix_repos`, or turn `enabled` off,** pause the repo and wait `vm_ttl_mins`, at
least 30 minutes, because Shed can work on a start for up to 20. Then `shed ls --json` must show no lane of the repo
with a `cloud` field. Now change the file, restart Drover and resume the repo. A machine that comes up after the
change is no longer covered by the scan of [messages to running lanes](architecture/cloud-lanes.md).

**Which lanes go.** The first try of an impl lane, and [fix lanes](#fix-lanes-on-a-cloud-vm), each in a repo of its list
without `mcp` servers. Every other role runs here. An issue gets one impl lane on a VM: after that, "Retry impl", "Retry
lane" and unparking run here too. Before the start, Drover scans the prompt and every commit that is not on the
integration branch yet. A private name or a secret in either keeps the lane here, even if a later commit removed it.

**Fallback.** If the scan refuses, or Shed cannot start the VM within 3 minutes, the same lane starts on this host as
usual, once a heavy build slot is free if the repo needs one. A `cloud-fallback` event has the reason. The drive waits
during a start. After a start that Shed refused or could not finish, the repo's other issues try no VM for the rest of
that drive, so a failing cloud provider delays the drive by up to those 3 minutes per listed repo. Those issues start
here if they can, without a `cloud-fallback` event. If they have to wait, they can still go to a VM in a later drive.
This is how an impl lane starts. A [fix](#fix-lanes-on-a-cloud-vm) falls back only after a clear refusal: while nobody
knows whether its VM started, nothing else starts for that PR, and Drover asks Shed again.

Shed can finish a start after those 3 minutes. If the issue still waits for a slot then, the next drive closes that VM's
unused lane, with a `cloud-late-closed` event, and the issue runs here as planned.

**How many run at once.** A cloud lane builds on its VM, so it takes no [heavy build slot](#heavy-build-slots) and starts
while all of them are full, also with `max_heavy_in_flight = 0`. Two limits apply instead: the repo's `max_in_flight`,
which counts cloud lanes like any other, and the number of VMs in Shed's own `[cloud]` section. To run more lanes than
this host can build, raise `max_in_flight`, and `max_machines` in Shed too.

If a lane cannot go to a VM in a `heavy` repo while the slots are full, it depends on the reason:

- **All VMs are in use:** the issue waits with `cloud VMs and heavy build slots busy` and takes whichever is free first.
  It keeps its try.
- **The scan refused, or the start failed:** the issue waits with `heavy build slot busy` and then runs here. It does not
  try a VM again.

**What is sent.** The issue's branch, the integration branch, and the prompt, which has the repo's rules and your fleet
policy. The private names and the `[repo.<name>.env]` variables are not sent, and host tools are not offered.

**After the turn.** The VM has no Git remote and no login for the repo's host, so Drover scans and pushes the commits and
opens the PR itself on every host, also on Anvil. The agent gives the PR's text in its final message. If it
gives none, Drover opens the PR with only the issue link and reports that. Checks, review and the merge run as they do
for any other lane. Uncommitted work on the VM is lost.

If the scan stops a push, the branch gets no check, review or merge until its commits are clean, also when a later lane on
this host pushes it itself. Drover sends it to a fix lane, or to you when no rounds are left.

#### Fix lanes on a cloud VM

With the repo in `fix_repos`, a fix after a failed review, second review or check runs on a VM. It starts from the PR's
head, in a folder and on a local branch of its own, and gets all the findings and the PR's text in its prompt. The issue's
normal checkout is never touched. Drover scans the new commits, adds them to the PR, and replaces the PR's text if the
agent gives a new one. Everything above about the scan, slots and VMs applies to these lanes too.

**Shed must report the end.** Drover publishes a result only if Shed says which commit was the VM's last and that it
arrived here (`cloud.ended`, Shed 0.7.0). A Shed that does not report this leaves each result unknown: nothing is
published, and the fix runs again on this host. Do not turn `fix_repos` on with such a Shed.

**After a result that was not published** the next fix of the PR runs here. If the lane itself went wrong, all later fixes of
that PR do.

| What happens | What Drover does |
|---|---|
| The lane ended its turn and brought commits or a new text | Drover publishes them. The next fix of the PR may use a VM again. |
| It was cut off, killed or is gone from Shed, its result is unknown or incomplete, it brought nothing back, or it replaced commits of the PR | Nothing is pushed. The round goes on here, and all later fixes of this PR run here. |
| You stopped it or parked the issue | Nothing is pushed, also if you unpark the issue before Drover has settled the result. The next fix runs here. If the stop cut the lane off, all later ones do. `drover kill` counts too: the next drive ends the lane and its VM. |
| The PR got other commits meanwhile, the scan found a leak, or the host refused the push or the text | Nothing is published. A push that did not arrive is tried three times in all, once per drive. Only the next fix runs here. |
| Shed refused to start the VM, the scan refused, the prompt has `***`, which Drover writes in place of a private name, or the normal checkout or its branch has work that the PR lacks | This fix runs here, in the same round. The next one may use a VM again. |
| Shed does not say whether the VM started | Drover asks for no other VM. The issue waits until Shed says, 20 minutes or more after the request, that there is no such lane. Then the fix runs here, in the same round. The next one may use a VM again. |
| Another lane still works on the issue, the PR or its branch, or Shed does not say which lanes run | The fix waits, also one that would run here. |
| Shed refused to start a VM or did not say whether it started | In the same drive no other lane of the repo asks for a VM, so that several fixes do not each wait for Shed. They take a build slot here or wait for the next drive. |
| The repo has an `account` and no account has room | The fix waits, as on this host. Another account that has room is used before the VM starts. |
| Drover is shutting down | It asks for no VM. The next Drover starts the fix. |
| All VMs are in use | The fix takes a VM or a build slot, whichever is free first, before new issues of its repo get a VM. A `cloud-full` event says once that it waits. |
| The PR was merged or closed, or its branch is gone | Nothing is pushed, and no further fix starts. If the PR is opened again, its next fix runs here. |
| Somebody changed the PR's text meanwhile | Their text stays. New commits are pushed, a new text alone is not. |
| The host does not answer | Nothing is decided. The issue waits and says so, and the next drive tries again. |
| The repo is paused | The lane goes on to its end. The result is published after the pause. |

Until Drover has settled the result, no other lane of the issue starts, and `drover queue rm` and `drover triage close`
refuse the issue with that reason. If you want it back sooner, stop the lane first.

**What is kept.** Each commit that came back has a ref in the repo's clone, `<work_dir>/<repo>/repo.git`:
`refs/drover/cloud/<id>/pin/<commit>`. A text that was not published is at `refs/drover/cloud/<id>/text`. The
`cloud-fix-ended` event, the issue and the next fix lane name them. You are asked only if the PR's own commits already
have a leak. These refs never leave this host, and Drover never deletes them. To look at them and to remove those of one
run:

```sh
git -C <work_dir>/<repo>/repo.git for-each-ref refs/drover/cloud
git -C <work_dir>/<repo>/repo.git cat-file blob refs/drover/cloud/<id>/text
git -C <work_dir>/<repo>/repo.git for-each-ref --format='delete %(refname)' refs/drover/cloud/<id> |
  git -C <work_dir>/<repo>/repo.git update-ref --stdin
```

Drover removes the lane's folder, `cloud-fix-<id>` beside the clone, and its branch, `drover-cloud/<id>`, if Shed says
that the VM is gone, so that nothing more will arrive there. If it does not, or if somebody changed or uses one of them, both stay for
good and a `cloud-fix-kept` event says where and why. Commits that arrive there later are only there. When you no longer
need them:

```sh
git -C <work_dir>/<repo>/repo.git worktree list
git -C <work_dir>/<repo>/repo.git worktree remove <work_dir>/<repo>/cloud-fix-<id>
git -C <work_dir>/<repo>/repo.git branch -D drover-cloud/<id>
```

`worktree remove` refuses if the folder has edits that are not committed. Look at them before you add `--force`.

**Machines.** If Shed does not confirm that a VM is gone after its lane ended, a `cloud-machine-up` event says so once,
with the lane and the VM. It may stay up for the `vm_ttl_mins` that counted at its start, 120 by default, and up to 15
minutes more, because the provider ends it that much later. If Shed refuses a start and names a VM that it could not
delete, the `cloud-fallback` event has its name and Shed's text. There is one `cloud-fallback` event for each start that
failed, so one head can have several. `vm_ttl_mins` is Drover's own setting, so keep it equal to
the one in Shed.

The new text goes to the PR just before the push. So if the push fails, or somebody pushes in that moment, the PR has the
new text without the new commits until a later lane replaces it. Drover's report says so.

These fixes always run here: merge conflicts and rebases, leaked text, a correction of only the PR's text, one that goes
on with work already in the checkout, and fixes of a bundle. Leave a repo out of `fix_repos` if its fixes need a Mac.

Do not go back to an older Drover while a cloud fix is out. It does not know about the fix and would start another one.

#### Accounts and closing

**Accounts.** With `account` under `[repo.<name>]`, the VM starts on the account that any new lane of that repo would get,
so on the one Drover [rotated to](#stalled-lanes-and-account-rotation), if it did. When that account reaches its limit,
Drover closes the lane and goes on here with the next account. If no other account has room, the lane waits. Without
`account`, Shed picks the account and changes it at a limit.

**Closing.** Shed copies the commits back before it deletes the VM. Drover reads what Shed says about that copy before it
removes the lane. This is how an impl lane ends. For a fix lane the table above counts, and Drover asks you nothing about
missing commits.

- **Not copied yet**, for example during a network failure: Drover keeps the lane, opens no PR and tries again on the
  next drive. A `cloud-unclosed` event tells it once. A stalled, limited or killed lane that closes late goes on here
  and gets no PR for its unfinished work.
- **Commits are missing for good:** Shed kept them in a `refs/shed-cloud/<commit>` ref because the branch could not take
  them, the VM vanished, or the lifetime ended and Shed says nothing else about the work. Drover opens no PR and asks you,
  with Shed's note. "Retry impl lane" starts a lane here that is told where the commits are.
- **The lane is gone from Shed** before Drover closed it, for example after a manual `shed rm`: nothing tells whether the
  work is complete, so Drover opens no PR and asks you too.
- **The agent was cut off in the middle of its turn**, for example by the VM's lifetime, a usage limit, an expired
  login, a crash or a kill: the commits that came back are unfinished work. Drover opens no PR for them and goes on
  here, on the same branch. A [`cloud-lane-seen` event](api.md#where-a-lane-runs) keeps what Drover saw of the lane
  right before closing it, with the kinds of its last steps.
- **Only uncommitted work was lost** after the agent ended its turn: the PR opens as usual, and the drive reports the
  loss.

Shed 0.5 can repeat an old "not copied" note after a later copy worked, and Drover cannot tell the two apart. So it
waits at most `vm_ttl_mins` and 5 minutes from the lane's end, when the VM must be gone, and then asks you. To be asked on
the next drive instead, run `shed rm <lane>`.

Antigravity agents do not work on a VM yet (a limit in Shed 0.5). Why it is built this way is in
[the decision record](architecture/cloud-lanes.md).

## Light checks in fix lanes

By default a fix lane runs the repo's full check before it finishes, and the official check then runs it again. Each of
these runs [waits for its turn](#one-full-check-at-a-time). A repo can leave the full run to the official check:

```toml
[repo.my-repo]
light_fix_checks = true             # default false
whole_suite_gates = ["rust/test"]   # default none: gates that run the whole test suite
```

A fix lane then runs, on the exact commit it pushed:

1. Each gate that failed in the last official check, on its own. Of a gate in `whole_suite_gates`, only the tests that
   failed, by name.
2. The core gates (`--pack core`), which take seconds and include `core/pr-body`.
3. Tests related to its change, with the repo's own quick command if its instructions name one.

**Gates that run the whole suite.** Such a gate can keep the host busy for many minutes, so list it in
`whole_suite_gates`, by its Gatekeeper name. A fix lane is then not asked to run it on its own. For each such
gate Drover takes up to 50 names of failed tests from the `failed:` and `flaky:` lines that Gatekeeper writes to the log of
a gate that times each test, such as `rust/test`. A check on another machine sends these lines back. For a gate without
such lines Drover has no names, and the lane is told to take them from the check's output or the gate's log. The official
check still runs the gate itself. A gate that is not on the list is asked for whole when it fails. The list does nothing
without `light_fix_checks`: Drover then collects no names.

**No failed gate on record.** Without a readable Gatekeeper report Drover knows only the command that failed. The lane is
then told to rerun a failing command from the findings, but never the full check or a gate in `whole_suite_gates`.

**Two failed fix rounds in a row.** When the official check has failed on two fix rounds of the same PR with no pass
in between, each later fix lane also runs the full check once, until the official check passes. That run includes the
gates in `whole_suite_gates`, and it waits for its turn.

**What does not change.** `drover/checks` on the exact commit still decides the merge, and a lane's own check never
counts for it. A repo whose `check_cmd` does not start with `./.gatekeeper/run check` or `gatekeeper check` keeps the
full check. A `DROVER_PRIVATE_NAMES=…` prefix that repeats the repo's `private_names` is fine.

**Why it is off by default,** also for a repo with Gatekeeper:

- The turns already keep full checks from running at the same time, with the setting on or off.
- With one local slot, the official check reuses the gate results of the lane. The setting then saves little, and a
  failure that the lane would have found costs a fix round.
- It needs `whole_suite_gates` to be right for the repo. Without that list, a lane runs a failed test gate whole, and
  such a single gate takes no turn.

**Before you turn it on.** The official check reuses gate results from lanes, so without them it has more to run. Give
the repo a [remote check runner](#check-runners) or more than one local slot first. Start with one repo and restart the
daemon after the edit. For a few days compare its failure rate, fix rounds per PR and host load with the days before.
`checks-fail` and `batch-checks-fail` events list the gates that failed in `failed_gates`, which is empty when no gate
was named. Turn the setting off again if fix rounds rise.

## One full check at a time

Full checks of several lanes at once overload the host, and tests that depend on time then fail. So a full check on this
host waits for its turn, across all repos. This needs no setting.

| Who | What it runs | Takes a turn |
|---|---|---|
| Impl lane | What the issue and the repo's own instructions ask for. Drover's prompt says "run tests", not which. If it runs the full check or the whole test suite, it is told to do so in its turn | For those two, yes |
| Fix lane | The full check, or the [light check](#light-checks-in-fix-lanes) and after two failed rounds the full check once | For the full check, yes |
| Official check and batch check on this host | The repo's check command, with its repeats and ratchet part | Yes |
| Official check on another machine | The same, there | No |
| Lane on a [cloud VM](#cloud-lanes) | The same as an impl lane, there | No |
| Single gates, tests of a change, scheduled [jobs](jobs.md) | | No |

A lane takes its turn with a command that its prompt spells out:

```sh
drover full-check --repo my-repo --issue 12 --role fix -- ./.gatekeeper/run check
```

It waits, runs the command in a process group of its own, and ends with the same exit code. What the command leaves
running in that group is ended with it, and then the turn ends. When `drover full-check` gets a stop signal, it asks the
whole group to stop and ends what is left after 30 seconds. If `drover full-check` itself is killed, the command goes on
and keeps the turn until it ends. A lane that does not use `drover full-check` is not held back, so the turns depend on lanes following
their prompt.

- **How many at once.** As many as this host may run official checks: `max_running` under
  [`[check_runner.local]`](#check-runners), 1 by default. A change counts at once, also for checks that wait already.
  With a lower number, running checks go on and the next one starts when there is room.
- **Order.** First come, first served. Official checks and fix lanes go before impl lanes, but after two of them in a
  row the longest waiting impl lane is next.
- **Seeing it.** A check that waits for its turn keeps its place and shows as `checks running`. `drover waiting` names the
  lane or check it waits for, with its process group. A manual `drover drive` does not wait: the check says `waiting until another full check on this host ends` and is tried again at
  the next drive.
- **Ending one that hangs.** A turn has no time limit. If `drover waiting` says `process group 4321`, run
  `kill -TERM -- -4321`, with the `--` and the minus sign before the number. Without the `--`, `kill` can fail on Linux.
  If it is still there after a minute, run `kill -KILL -- -4321`. That ends this check only, and it counts as failed. A
  check that Drover started never shows the process of Drover itself: `between two steps of Drover` means that nothing of
  it runs at the moment, so look again.
- **With [command limits](#command-limits-for-heavy-repos).** A full check takes its turn first and then its build slots.
- **Restarts.** A check that goes on while Drover restarts keeps its turn, and the new Drover takes both back. If such a
  check has no turn, for example because an older Drover started it, it counts at once, even beside a lane that has the
  only turn. Nothing else starts until there is room again.

The turns are kept in the `.full-checks` directory next to the state database. `state_db` must be an absolute path, as it
is by default. With a relative one there are no turns.

## The PR body gate

This applies to a repo whose `.gatekeeper/config.toml` has the `core` pack and does not turn `core/pr-body` off. It needs
no setting, and works with any `check_cmd` and check runner.

- **New PRs.** The impl prompt states the body rules, gives a template to fill in, and asks the lane to run the gate on
  its body at the pushed commit before it opens the PR. With `drover_push` the lane checks the body at its last commit
  instead, and Drover opens the PR with it.
- **When an impl or fix lane ends its turn**, Drover runs `core/pr-body` alone on the body it would publish. If the gate
  fails and the lane is still open, Drover sends it the gate's output. A lane whose commits Drover still has to push is
  not asked, because the next step covers it.
- **Before the official check**, Drover publishes the lane's body and runs the gate alone again. If it fails, the check
  does not start. A small fix lane corrects only the body and uses no fix round.

GitHub and Azure repos get only the first part, because their own CI runs the checks and Drover starts none.

Drover also refuses a `## For humans` section that is empty or still holds the template text. It never writes the head
SHA into a body, because the SHA is the lane's evidence that it tested that commit.

**Limits.** After three requests without a passing body, or five failed tries to update the body on the host, the owner
gets one ask. `Try the PR body again` starts the count over. The tries wait 30 seconds longer each time.

**What does not change.** `drover/checks` on the exact commit still decides the merge, and still includes
`core/pr-body`. If the host cannot run the early gate, that is no failed check: the official check starts and decides.

The events are `pr-body-asked`, `pr-body-gate-fail` and `pr-body-gate-error`. A `spawn-fix` event for a lane that
corrects only the body has `body_only`, and a `pr-body-sync-failed` event that is tried again has `retry`.

## Event-driven drive

`drover serve` runs a drive tick as soon as something happens, not only on the `--drive-secs` timer (which stays
as a safety fallback):

- **Shed lane events**: a lane's turn ends (`reply`), it runs `git push`, or it exits.
- **Anvil webhooks**: `POST /api/v1/hooks/{repo}` (register with
  `anvil webhook add --repo <repo> http://127.0.0.1:7780/api/v1/hooks/<repo>`). When `hook_secret` is set,
  deliveries must carry a matching `X-Anvil-Signature-256`.
- **Changes through drover**: an answered ask or a newly queued issue.

Kicks that arrive within `kick_debounce_ms` (default 500) run as one tick. A tick and a CLI `drover drive` take
turns on `drive.lock`; one that waits longer than `drive_lock_wait_ms` (default 30000) gives up with an error
instead of stalling.

## Design and architect stages

```toml
[repo.my-repo]
roles = ["architect", "design", "impl", "rev"]  # pre-impl stages run in this order
approve_pre_impl = true                         # default: owner approves each stage before the next one
```

An issue runs a pre-impl stage when it carries the stage's label (`role_labels`, default the stage name). When a
`design` or `architect` lane finishes, drover posts its notes on the issue and opens an owner ask (`kind` is the
stage) with options `Approve and continue`, `Request revisions` and `Park issue`. Any `docs/design/*.png` the lane
left in its worktree is attached: the ask's `images` lists them, and `GET /api/v1/asks/{id}/images/{name}` serves
each by file name. Approving runs the next stage (or impl). Requesting revisions, or answering with your own
feedback, reruns the stage with that feedback in its prompt. Repos without pre-impl stages never pause for
approval.

## Overlapping pull requests

With `serialize_overlaps = true` (the default), each eligible PR can run its own CI before waiting for
another PR's review. A branch behind integration still updates first when `update_before_review` is enabled.
A failed check can go straight to repair.

Before a green PR starts review, Drover tries a local `git merge-tree --write-tree` for each earlier
eligible PR sharing a changed file, in queue order. A clean result lets it check the next peer. The first
conflict or inconclusive probe holds review. The probe uses the two exact heads in the bare cache and makes
no extra fetch. It never checks out a branch or changes a lane's index. A new head gets a new comparison.
With Git 2.41 or newer it follows the `.gitattributes` of the earlier PR, so files set to `merge=union` do not conflict.
A conflict only in [`resolve_files`](#conflicts-in-generated-files) counts as clean.
A PR whose issue is parked, waits on an ask or is claimed by an outside agent holds nobody.
A PR in a fix lane holds nobody either: it has to be repaired before it can land. The PR behind it gets its review and can
land first. When that review starts, a `passed-over` event names the PR in front, its fix round and the files both change.
No queue position changes. To make one PR land first in any case, use `blocked_by`.
Setting `serialize_overlaps = false` skips these probes and holds. Neither setting transfers approvals,
waives dependencies or changes heavy scheduling priority, which still uses the changed files.

## Merge turns

When a PR has passed its full check but the integration branch moved in the meantime, Drover updates the PR and checks
it again before the review. Without a limit, another merge during each check would repeat this for ever. So a PR that
has to repeat a passed check gets the next free place in line:

- PRs behind it can still be checked and reviewed, but their merges wait until it lands or fails. A ready PR that has to
  wait gets a place too, so PRs that join the line later cannot pass it. `drover waiting` names the PR it waits for
  and its issue.
- The check of a PR with a place runs before the repo's other waiting checks.
- A failed check or review, a conflict, an owner ask or another PR for the same issue gives up the place at once, also
  when a new push follows, a review still runs or the ask is answered right away. After that the PR joins at the back
  when it needs a place again. The rules for a merge stay the same: the full check and the review must pass at the
  exact head.
- A PR that cannot move holds nobody: it is parked, claimed or a draft, targets another branch (also while its
  checks still run), waits on an ask, a blocker, an overlap hold, local edits or disk space, or its update or
  check hit an error.

```toml
[repo.my-repo]
merge_turn_secs = 14400   # default 4 hours; 0 turns merge turns off
```

A PR holds others for at most `merge_turn_secs` from the moment it got its place. Set it above the time of one full
check plus one review. Merges you make yourself, on the host or through Drover, do not wait. With `batch_max` above 1
there are no turns, because the review and the update then come before the check.

## Conflicts in generated files

Before a review, Drover merges the integration branch into a PR that is behind it (`update_before_review`). A conflict
aborts that merge and starts a fix lane. When the conflict is only in generated files, a command of the repo can
rebuild them instead:

```toml
[repo.my-repo]
resolve_cmd = "node scripts/regen.mjs --resolve"   # unset (the default): every conflict goes to a fix lane
resolve_timeout_secs = 300                         # default 300; a run past it counts as failed
resolve_files = ["gen/routes.json"]                # default none; the files the command rebuilds
```

The command runs with `sh -lc` in the PR's checkout, in the middle of the merge, with the same environment as the
check. It must resolve and `git add` the files it owns, then exit 0. It must fail when a conflicted file is not one it
can rebuild. It must not commit, abort the merge or switch branches.

Drover commits the merge and pushes it only when all of this holds:

- The command exited 0 in time, and no path is unmerged.
- No conflict marker is left in the files that conflicted.
- Nothing is left unstaged or untracked. Ignored files are fine.
- Every other file the command changed was already changed by one side of the merge, or is marked `linguist-generated`
  in `.gitattributes`. The marks are read from the merge as it was before the command ran.

Otherwise Drover restores the checkout and starts the fix lane with the original list of conflicts. The
`update-conflict` event then has the reason in `resolve_error`. After a rebuild, `pure-update` lists the files in
`rebuilt`. The new commit needs its own check and review, like any other update.

`resolve_files` is for the [hold of overlapping PRs](#overlapping-pull-requests). Two PRs that conflict only in these
files do not wait for each other, because the command repairs that conflict once the first one lands. Write each file as
its path from the top of the repo; folders and patterns do not work. The setting needs `resolve_cmd`. It does not limit
what the command may resolve.

Drover does not check that each conflicted file is marked generated. If the command resolves a code file, Drover
accepts it, so keep that refusal in the command.

The run happens inside the drive pass, and other repos wait for it. Keep the command short. In a `heavy` repo it counts
toward the build limit. With `heavy_commands` it takes one command slot. Drover first tests in memory whether the merge
conflicts. If it does and no slot is free, the update waits for a later pass: the merge does not start and the pass
does not wait. PRs that merge cleanly need no slot. With lane limits, updates of a repo that sets `resolve_cmd` wait
while no check could start, and a run that finds the slots full uses one of the `max_heavy_checks` passes.

A conflicted PR tries for a slot once per pass and does not queue for it, so commands that do queue can go first. On a
host that stays full it can wait a long time, with `waiting for heavy command capacity` as its reason. It does not fall
back to a fix lane, because that lane would need the same slots. Raise `max_heavy_in_flight` if this happens often.

When Drover shuts down, it stops the command, restores the checkout and starts the update again after the restart. If
Drover is killed instead, the command may still be running. The PR then waits, and no lane starts in its checkout, until
the command and every process it started have ended. The reason names the lock file they hold. Drover has no time limit
on such a run, so end it yourself if it hangs, and do not leave a background process behind from the command.

After that, the next pass drops the unfinished merge, or a finished one it had not pushed, removes a leftover
`index.lock` and starts again. It never drops a merge it did not start. Edits without a pending merge also stay, and
Drover reports them as [unfinished edits](operations.md#unfinished-edits-before-an-update).

Batches do not use the command. Their members are already reviewed, so a file rebuilt in the combined commit would land
without a review. A member that conflicts drops out as before. Once the batch lands, that PR is updated on its own,
where the command runs and the result is reviewed.

## A quick check right before a merge

Two PRs can each pass the full check against the same integration branch and still be wrong together, without a text
conflict: a migration that is older than one that just landed, or a generated file with a stamp over many sources. A
command of the repo can look for that on the tree the merge would create:

```toml
[repo.my-repo]
premerge_cmd = "node scripts/premerge.mjs"   # unset (the default): no such check
premerge_timeout_secs = 60                   # default 60; a run past it blocks the merge
```

Right before Drover merges a PR, it merges the PR's head into the current integration branch in the scratch worktree
`<work_dir>/<repo>/premerge` and runs the command there with `sh -lc`, with the same environment as the check. The
merge is the checked-out commit, and `origin/<integration>` is the branch it lands on. Nothing is installed there and
nothing is pushed.

| Result | What Drover does |
|---|---|
| Exit 0 | Merges, if the integration branch is still at the same commit. |
| The integration branch moved during the run | Runs it again on the new tree, up to three times. After that the merge waits for the next pass. |
| Any other exit | Does not merge. The PR gets a fix round with the command's output, and a `premerge-failed` event. |
| No result: it timed out, was killed, could not start (exit 126 or 127), or the disk is full | Does not merge and blames no PR. `drover waiting` shows why. It tries again like a [failed merge](operations.md#anvil-reviewed-merges) and asks you after three tries. |
| The PR conflicts with the integration branch | Does not run the command. The PR is updated, like after a merge the host refused. |

The command is not a review and does not replace `drover/checks`, which must still pass on the PR's exact head. It does
not run while landing is paused, or for a merge you make yourself.

A [batch](#batches-of-reviewed-pull-requests) is judged on the combined commit it would land, after its check passed. If
the command fails there, Drover runs it on the batch with one PR, then two, and so on, to find the PR that breaks it.
Only that PR gets a fix round. The batch is dissolved, and the others form a new one that is checked again. If the
integration branch moved, the batch is dissolved as usual. No result counts as a host error of the landing.

When the host did not answer a merge request for a batch, the command runs again before Drover repeats the request. If it
fails then, Drover does not ask again. It waits to see whether the first request still lands, and after 30 minutes it
dissolves the batch, so each PR is checked and judged alone.

The run happens inside the drive pass, and other repos wait for it. Use it for checks that take seconds. It takes no
heavy slot itself: with `heavy_commands` on a `heavy` repo, a build tool inside it waits for a slot like in a lane, and
that time counts toward the limit. If it gets no slot, for example with `max_heavy_in_flight = 0`, the run gives no result
and no PR is blamed.

Hosts offer no merge that pins the base, so a push by someone else in the moment between the last look and the merge is
not judged.

## Batches of reviewed pull requests

When checks are the slow part, several reviewed PRs can share one check run and land together:

```toml
[repo.my-repo]
batch_max = 4   # most PRs in one batch; unset or 1 checks and lands every PR alone (the default)
```

`0` is refused. Any repo can set it, on any host. It has no effect while the repo has a `serial` lock, or while a
remote runner is first in its `check_runners` list. A batch is always checked on this host.

**Order.** With `batch_max` above 1, each PR is reviewed (and verified, when that role is on) at its own head
before its first check. A PR body the lane left in its checkout is published before the review starts, so the
reviewer reads the current one. Overlap holds and the update before review work as they do without batches.
A PR that failed its own check is the exception: at that head the check runs again before the next review, and the PR
joins no batch. A flaky failure can then clear, and a second one with nothing changed asks the owner.

**Picking.** When the check worker is free, Drover takes the oldest reviews first, up to `batch_max` PRs. It never
waits for more: one ready PR is checked and landed alone. A PR stays out while it is a draft, has an open ask,
an unmet blocker, failed findings or a live lane. No batch forms while landing is paused.

**Checked alone.** A reviewed PR is checked and landed alone, at that head, for one of these reasons:

| Code | Reason |
|---|---|
| `conflict` | It does not merge into the integration branch. It is considered again once that branch moves. |
| `law` | It changes the `[law]` gate list. |
| `ci_edit` | It changes CI or policy files the owner has not approved at this head. |
| `ratchet` | It belongs to a ratchet job or names one of its ideas, or it makes a `guard = "pr"` metric worse. |
| `failed_check` | It failed its own check, or it was the PR that broke a batch. |
| `error` | A ratchet measurement failed, or its batch gave up after host errors or a refused landing. |

A PR that only touches the paths of a [`guard = "pr"` metric](ratchet.md#the-ratchet-check-part) can join a batch.
Each time a PR is left out, Drover records `batch-left-out` with the PR, head, code and reason, once per head and
reason, also when no batch forms. That includes a PR that conflicts with an earlier member, which can join the next
batch. The PR that broke a batch gets `batch-culprit` instead. `drover status --json` shows the
[same facts](api.md#batches-in-the-status) for each queue entry.

**Checking.** Drover merges the picked heads onto the current integration branch in the scratch worktree
`<work_dir>/<repo>/batch` and runs the check command there once. Before that command, the check worker measures the
`guard = "pr"` metrics of each member at its own head, as it would for a PR checked alone. If one is refused, the batch
is dissolved, and the other PRs form a new one without it. After the command passes, the same metrics must also pass on
the combined commit, compared with the integration commit the batch is built on. A refusal there is a failed batch
check. If that measurement itself fails, no PR is blamed and the members go alone.

A PR that conflicts drops out and keeps its own path, also with [`resolve_cmd`](#conflicts-in-generated-files) set. A
failed run is repeated at least once, or `ci_flaky_retries` times if that is higher, as described under [check
runners](#check-runners). Until its checks end, a batch gets the check worker before any other PR of the repo, also
between the steps of a split and while it pauses after a host error. Once a batch check runs or has finished a step, a
PR outside the batch waits to merge too, since that merge would void the work. The base and every member are compared
again right before each check starts.

**Landing.** The checked commit is pushed as `drover/batch-<sha>` and merged through one batch PR. `drover/checks`
is posted on that commit only, never on a member's head. If the integration branch or a member changed since the
stack was built, the batch is dissolved, and the PRs are stacked and checked again. Afterwards Drover marks each
member merged, closes its issue and closes its PR. The issue stays open if the member's PR
[does only part of it](workflow.md#around-the-main-path). Drover reads the members' PR bodies again right before each
merge request and updates the batch PR, so an edit made during the check counts. On a host that cannot close
a PR (Anvil today) the PR is renamed `MERGED via #<batch PR>: …` instead.

**Failing.** A failed batch is split in halves until one PR is found. Only that PR gets a fix round, with the log.
The PRs below it land on their own passing check, and the ones above it join the next batch. A full disk, a
missing gate log, a killed check, one that overruns the `local` runner's `timeout_secs`, or a result that could not
be recorded counts as a host error. The same batch is checked again after a pause that starts at one minute and
doubles. After five host errors in a row its PRs are checked one by one.

A landing step the host refuses, such as the push of the batch branch, the batch PR or the commit status, is retried
with the same pauses and the same limit. Each try records `batch-error`, and `drover waiting` shows the reason. After
the fifth, Drover retires the batch PR and branch, and each member lands alone.

**A merge without a clear answer.** The host may say the PR is busy, not answer in time, or Drover may restart before
the answer. That merge can still be running, so the batch stays together. `drover waiting` shows `waiting for the merge
of batch PR #<n>`. Until the outcome is known, no member is checked alone, no other batch is planned for the repo and no
other PR of it is checked or merged. Every tick looks whether the batch PR merged. If it is still open after 10 minutes,
Drover asks for the merge again. If a tick sees that the integration branch, a member or the batch PR changed meanwhile,
Drover never asks again for this batch and only keeps looking. This is saved, so it also holds after a restart and after
the change is undone. It also counts when another lookup fails in the same tick, or when Drover sees it right after the
host accepted the merge. Otherwise Drover looks first after a restart and then asks. 30 minutes after the first request
Drover gives up: `batch-dissolved` gives the reason, the batch PR and branch are retired, and each member lands alone. A
clear refusal, such as a moved head, a failed check or a conflict, still dissolves the batch at once. If the host cannot
say right after a refusal whether the PR merged, Drover keeps the refusal, does not send the merge again and only looks
again, within the same 30 minutes. If the host accepts the merge but does not show it yet, Drover waits in the same way.
It checks the limit again right before each new request, so none is sent after the 30 minutes.

Only a merge of the checked head from the batch branch into the integration branch counts. If the batch PR merged
anything else, no member is marked merged: the batch dissolves with a reason that names both, and each member lands
alone. Drover looks at the open batch PR once more after all other tests and right before each merge request, and sends
nothing if its head, branch or base changed. Before the first request, such a change counts as a host error. No host
lets a merge request name the base it expects, so a base that changes in the moment between that look and the merge is
only found afterwards, as described above. The integration branch is the one the batch was built for. If you change
`integration` while a merge may be running, that merge still counts, but Drover does not ask for it again. A batch
without a sent merge dissolves, and its PRs are planned again.

`drover waiting` names the batch of each member, for example `checks running (in batch 0123456789ab with #7, #9)`.
The events are `batch-planned`, `batch-left-out`, `batch-checks-started`, `batch-checks-pass`, `batch-checks-fail`, `batch-error`,
`batch-stale`, `batch-culprit`, `batch-dissolved`, `batch-landed` and `batch-tree-mismatch`. The last one means
someone pushed to the integration branch in the moment of the merge, so the landed tree differs from the checked
one. Hosts offer no merge that pins the base, so Drover compares the base right before the merge and the tree
right after it.

Setting it back to `1` dissolves a batch that has no batch PR yet, even one that has passed its check. The
scratch worktree is kept for the next batch, and can be deleted while no batch check runs.

## Bundles of small issues

[`drover triage bundle`](operations.md#bundles) builds small related issues as one PR. These keys go under
`[repo.<name>]`:

```toml
[repo.app]
auto_bundle = false       # let the scheduled triage job file bundles (off by default)
bundle_max_lines = 800    # most changed lines in a bundle's PR; 0 turns the limit off
bundle_max_waiting = 3    # finished PRs waiting at which no new bundle is filed; 0 turns it off
bundle_never = ["security", "production"]   # replaces the default list
```

- `auto_bundle`: with it on, the repo's `triage` job (a job named `triage` or with `kind = "triage"`) gets a bundling
  step. It may take 2 to 5 issues, only ones already in the queue, never one that has a branch or was in a bundle before.
  The issues always stay open until the bundle merges. With it off, a bundle from that job is refused. Other lanes can
  never bundle.
- `bundle_max_lines`: added plus removed lines against the integration branch, without lockfiles and binary files. The
  limit ends when only one issue is left in the bundle.
- `bundle_max_waiting`: counts open, finished PRs that still need a check, a review or a fix. It holds for bundles you
  file by hand too.
- `bundle_never`: whole words, in any letter case, that keep an issue out of every bundle when its title or a label has
  them. The default is `security`, `vulnerability`, `cve`, `secret`, `secrets`, `production`, `prod`, `deploy`,
  `rollout`, `design first` and `plan first`.

A bundle is unrelated to a [batch](#batches-of-reviewed-pull-requests): a bundle is one PR for several issues, a batch
checks several PRs together.

## Heavy build slots

Repos with big builds (Rust, Xcode, Swift) can share a fleet-wide limit, so several of them never build at the
same time and run the host out of memory:

```toml
max_heavy_in_flight = 1   # top level; default 2; 0 pauses heavy builds and checks (old name `max_heavy` still works)
max_heavy_checks = 1      # top level; default 1; overflow heavy check runs per tick while building slots are full (0 = wait for a free slot)

[repo.my-app]
heavy = true
fast_path_max_files = 8     # default 8; max changed files for a round-0 non-overlapping PR to get fast-path priority (0 disables)
fast_path_max_bypasses = 2  # default 2; anti-starvation cap on fast-path PRs jumping ahead of a waiting higher-position item (0 = strict position order)
finish_prs_first = false    # opt in per heavy repo to prioritize landing and reviewing open PRs
```

The service gives each ready heavy repo one building slot per pass before returning for another. Repos that
cannot start work reserve nothing. When a slot opens, the least recently served repo goes first. Overflow check
passes have their own turn order. Repos sharing a `serial` lock can start a lane only when that lock is free.
A lane event also wakes peers waiting for the released resource. A manual `drive --repo` stays scoped.

The service rotates the first repo independently for regular jobs, ratchet jobs, mirror sync and mirror watch.
These turns and the recent drive order live in memory and reset on restart. Listing repos or jobs consumes no turn.

Each impl or fix lane of a `heavy` repo holds a slot while it is building (`starting`, `running` or `working`). A
lane stuck on the owner or a quota (`blocked`, `waiting-approval`, `rate-limited`) does not, and neither does a
[cloud lane](#cloud-lanes), which builds on its VM. A lane that Drover closes gives its slot back in the same drive.
If Shed cannot close it, the lane stays tracked, keeps its slot and is closed at a later drive. The same holds for a new
lane whose first prompt failed (`lane-unclosed` event), also when its issue has left the queue meanwhile.
While Shed cannot list the lanes, no slot and no `serial` lock counts as free. With overflow checks
enabled, the fleet starts ready lanes before running synchronous heavy checks. Repos then take turns running one
check at a time. A check uses a free slot without keeping it. When slots are full, the fleet shares up to
`max_heavy_checks` overflow passes per tick. With overflow disabled, each heavy repo keeps its checks ahead of
its builds. A repo with no check command never waits for a check slot. Setting `max_heavy_in_flight = 0` also
pauses heavy checks.
When multiple items compete for a heavy check pass or building slot, small non-overlapping `round == 0` open PRs
(`<= fast_path_max_files` touched files) are preferred ahead of high-round `fix` retries (`round >= 2`) and fresh
`impl` spawns, while `fast_path_max_bypasses` caps how many times a waiting higher-position item can be bypassed so
it always makes progress. Overlap holds (`serialize_overlaps = true`) and `blocked_by` dependencies remain strictly
enforced. When no slot or overflow check pass is available, the issue waits with `heavy build slot busy`, even when a
dependency override would let it pass its repo's `max_in_flight`. Review, verify, design and architect lanes never
take a slot. `GET /api/v1/status` reports `heavy: {active, max, holders}` (plus flat `heavy_in_flight` /
`heavy_cap`), and each repo's `heavy` and `max_rounds`.

### Command limits for heavy repos

Opt in on one host only after verifying that every participating agent can use the wrappers.

```toml
heavy_commands = true
max_heavy_in_flight = 4

[repo.example]
provider = "anvil"
slug = "example"
heavy = true
max_in_flight = 3
```

With this option, the host counts command trees. A lane can read, edit or review independently of the
four builds. Its own `max_in_flight` still applies. The default command limit is four when both limit
settings are absent. The older `max_heavy` still supplies a limit if present. A zero limit prevents new
heavy work. There is no overflow, including for `max_heavy_checks`. A check waiting for a slot can
defer to a later tick without a failed status or another fix round. Checks and fixes take priority.
Once two priority commands start, the oldest waiting ordinary command gets the next turn.

Lane environments prepend wrappers for Cargo, nextest, Clippy, rustc, Swift, xcodebuild, xcrun,
Gatekeeper, npm, pnpm, Yarn, Bun, Vitest and tsc. Version and help probes can run immediately.
A nested tool in a live command tree uses the same reservation. A scheduled heavy job or a PR
check, including its retries and ratchet work, holds one reservation. That command keeps the reservation
on file descriptor 8 with stdin reset to `/dev/null`, so it stays held until the build exits even if
Drover stops first. Any descendant that keeps an inherited lease descriptor also keeps the slot. A check, a job or a
measure ends the background children in its process group when it exits, but not one that moved to its own process group.
The slot is freed when the last copy closes. A
long-lived tool daemon first started by a heavy command (for example an sccache, Gradle or Bazel server, a watch
mode or a build service) can hold the slot after the real build exits, until that daemon stops. Start such daemons
outside heavy commands, or stop them, when status shows a finished command still active. `lsof` on the
`lease-N.lock` file in the `.heavy` directory next to the state database lists the holders. Agent commands wait for up to
30 minutes. A timeout returns an error and never starts an extra command. A process that exits
releases its file lock. The next reader discards stale queue records.

Use `drover heavy status` to see active and waiting commands, role, repo, issue, process ID and
seconds spent waiting. The same data is in `heavy.commands` on the status endpoint. For a tool
outside the wrapper list run `drover heavy run --repo example --wait-secs 300 -- ./build.sh`.
Subcommands can use their own parallelism. Set suitable thread counts inside each build.

#### Long commands on a build machine

A repo can let its lanes send long builds and tests to a machine of the `runners` tool. Agents and worktrees stay on
this host. Off by default, and turning it on is the owner's decision:

```toml
[check_runner.runners]              # the same permission as for PR checks
enabled = true
repos = ["example"]

[repo.example]
heavy = true
heavy_remote = ["nextest", "gatekeeper"]   # default: none
```

An entry is `gatekeeper`, `nextest`, `clippy`, or `cargo` with a subcommand, such as `cargo test`. More words narrow it.
`nextest` also covers `cargo nextest`. Anything else is refused: macOS tools need a Mac, and JavaScript tools need
installed packages, which are not sent. List only commands that take minutes. A small job on a machine that already runs
takes about 50 seconds in total.

The wrapper hands the arguments to `runners run --tag linux --or-local`. It works on a copy of the lane's checkout, kept in
the checkout's Git folder as `drover-sent`, so edits and fetches during the run change nothing that is sent. A path to the
checkout in an argument or in the output is translated. A Gatekeeper check uses the version the repo pins. Changed source
files come back; files that Git ignores, such as `target/`, stay there. Variables set for the command and its standard input
are not sent. The spend cap and machine limit of `runners` stay in force.

- **Slots.** A command on another machine holds no slot. If no machine takes it, it waits for a slot on this host and then
  runs as usual, so an outage starts no extra builds. `drover heavy status` shows the machine in `runs_on` and the reason
  in `fell_back`.
- **Lost connection.** The wrapper says that it is an infrastructure error and exits with 76. The command does not start
  again by itself. Stopping the lane's command also stops it on the machine.
- **Changed files.** They go into the checkout together, or not at all. If the lane has edited the same lines meanwhile, the
  wrapper exits with 76 and names a patch file that holds them.
- **What is sent.** The files of `HEAD`, of the integration branch and of the commit where the two split, and changed and new
  files that Git does not ignore. Drover first scans all of these, their names, links and the command for private names and
  secrets. A hit, or an `.env` file, keeps the command here. The history is not sent: the machine sees a few commits by
  `drover` instead, and of the branches only `origin/<integration>`. A command that reads old commits, tags or other branches
  gives another result there, so do not list it.
- **Where it may start.** Only in a checkout that Drover made for this repo. In any other folder, and in a Git hook, the
  command stays here. So does a second command of the same checkout while the first one is away.
- **Gatekeeper.** A check that includes `core/hygiene` or a gate for macOS stays here, and so does one with `--pr-body` or
  a `--base` other than the integration branch, and every check of a repo that pins no release (`pin = "checkout"`). In a
  repo that uses `core/hygiene`, name the long gates: `gatekeeper check --gate rust/clippy`. `./.gatekeeper/run` is a path,
  so it does not pass through the wrapper.
- **Nested tools.** A tool that a command on this host starts stays on this host.

Try one long command in one repo first, and compare the time and the load of this host with local runs.

Use a single local absolute state database path for all processes. Before either switching modes
or changing that path, drain existing checks, jobs and agents. Restart Drover and start new sessions.
Hold a build, inspect status and check that another repo waits at the cap. Measure free disk, memory pressure
and wait times before increasing it.

Login shells rebuild `PATH`, so each lane also gets startup hooks for zsh, bash and sh. They live in the
`.heavy` directory next to the state database. Drover never edits your shell startup files. The hooks load your
own profile first, then put the wrappers back at the front of `PATH`:

- zsh reads them through `ZDOTDIR`. Your files still see your own `ZDOTDIR`, but commands that run later see
  the hook directory.
- bash reads them through `BASH_ENV`. Lanes also set `SHLVL=1`, because bash ignores `BASH_ENV` when it thinks ssh
  started it.
- A login `sh` reads no file after `~/.profile`, so lanes export a small `[` function that restores `PATH` before
  the first command. This needs an `sh` that is bash, as on macOS. The function stays defined in `sh` scripts and
  calls the builtin `[`, so scripts behave as usual, but `sh -x` also traces the function.
  With `POSIXLY_CORRECT` set for one command, `sh` on macOS cannot import it and prints one line to stderr.
- In `zsh -c` and `bash -c`, the hooks also repair `PATH` once if the command itself replaces it, for example by
  loading a saved shell snapshot.

Before it uses command limits, Drover asks each shell, as a login and a non-login shell, where it finds every
wrapped tool. It checks zsh, bash and sh in `/bin` and on `PATH`, plus `$SHELL`. If any shell misses a wrapper,
lane limits stay in effect. The reason appears in `heavy.bypass` on the status endpoint, in `drover heavy status`,
in `drover doctor`, as a warning when `drover serve` starts and as a `heavy-bypass` event. The event is recorded once
and again only when the reasons or heavy repos change, or after the shells have passed. Fix the shell, drain the host
and restart Drover.

A shell that takes longer than 30 seconds is asked once more before it counts as a bypass. Other CLI commands reuse
a failed check for one minute. `drover serve` and `drover heavy status` always ask again after a failure.

Drover repeats the check on a drive pass when a startup file changes, and at least every ten minutes. A new
bypass moves the running service to lane limits until it restarts. Where `sh` is dash, as on Debian and Ubuntu, a login
`sh` cannot be covered. If your agents never use it, list the shells they do use:

```toml
heavy_shells = ["/bin/bash"]   # top level; replaces the automatic list
```

The check covers how a shell finds a tool. It cannot see absolute tool paths, tools that discard the environment, a
login `sh` started by a program that drops exported functions, or interactive bash and sh.

A service keeps the configuration it started with. `drover heavy status` reads the config file, asks the service on
`bind` for its limit and lists any difference in `mismatch`. It also prints a warning. `service` is null when no
service answers, and `service_error` says why.

To roll back, drain the host, set `heavy_commands = false`, restore the
previous lane cap and start fresh sessions. Existing repos keep their lane behavior by default.

### Finishing a PR backlog

For a trial, set `finish_prs_first = true` on one heavy repo with a positive
`fast_path_max_bypasses` and reload the fleet configuration. Ready merges go first, then independent
reviews and verification. Drover can dispatch work before it prepares slow staging updates. A change in
order never grants permission to merge or weakens a dependency, overlap hold, or check.

When fixes compete with eligible new builds, Drover schedules up to `fast_path_max_bypasses` repairs
before giving an implementation a turn. At the default of two and one free slot, two successive repair
starts give the first waiting implementation priority for the next opportunity. Ticks with zero repair
starts earn no credit. Uncontested work can use all available slots.

The normal in-flight cap and recovery policy still apply. Tracked PRs count toward the cap, except those of a
claimed issue while no lane and no check of it runs. So a large import may temporarily leave no eligible
new starts. Check `drover waiting` for the reason. To revert, set `finish_prs_first = false` and reload
the configuration. Setting the bypass limit to zero also disables this ordering. Queue positions are
preserved throughout.

## Review rounds

```toml
[repo.my-repo]
blockers_only_from_round = 5   # default 5; 1 is the first review
max_rounds = 3                 # default 3
```

**Which findings fail a PR.** A full review fails a PR for any defect worth fixing. From review round
`blockers_only_from_round` on, only P0 and P1 findings fail it: wrong behaviour, security holes, data loss, broken
requirements and regressions. Smaller findings are then listed as follow-ups in a passing review. The second review
(`verify`) follows the same rule. A lower number ends long reviews sooner, a higher one lets fewer small defects through.

**What counts as a review round.** The first review of a PR is round 1. Every failed review adds one, whoever repairs
the PR: a fix lane, an outside agent that claimed the issue, or a person who pushes. A claim or an unclaim changes
nothing, also when it comes while Drover saves the review. Fix rounds for a failed check or a conflict add one too, and
so does a lane that ended without a result. For a review that includes one that ended while the issue was claimed. A
review that ended with an error adds none, unless it says `VERDICT: FAIL`. Such a fail counts like any other. A review
of a commit that is no longer the PR's head on the host, or of a PR that was closed or replaced, adds none either: Drover
drops it, and the new head or PR gets its own review.
`spawn-review` events carry the review's number in `round`.

**When Drover asks you.** `max_rounds` counts only the rounds Drover spent itself: fix lanes it started and lanes that
ended without a result while nobody had claimed the issue. A repair by someone else is not counted, so it never brings
the question closer. "Give one more fix round" gives one back, and the review round still goes on from where it was.

## Answers Drover may give itself

Without rules, Drover asks you everything. A rule lets it give one routine answer itself, so that no ask opens:

```toml
[[repo.my-repo.auto_answer]]
kind = "merge-stuck"
answer = "Retry the merge"
limit = 1                      # default 1, counted per PR

[[repo.my-repo.auto_answer]]
kind = "escalate"
answer = "Give one more fix round"
```

These are the only rules there are:

| `kind` | `answer` | Given when |
| --- | --- | --- |
| `merge-stuck` | `Retry the merge` | Checks and review passed at the current head, and Git shows no conflict. The merge gets one more try |
| `escalate` | `Give one more fix round` | The last fix round changed the code, and it now fails in another way |
| `escalate` | `Rebase in another fix round` | The same, for a conflict |

- Everything else goes to you: plans, laws, ratchet baselines, promotion to main, spending, dependencies and deletions. A
  rule for another kind or answer is a config error, and so is `limit = 0`.
- Once a PR used up `limit`, the next ask opens as usual. So does one whose conditions do not hold or cannot be known.
- A merge by Drover of the integration branch into the PR is not a change of the code.
- A failure is another one when it is of another kind (a check, a review, a conflict), names other conflicting files, or
  has other words in its report. Numbers do not count, so a new duration or line number is no difference. A review that
  puts the same finding in other words does count as another failure.
- Each answer records an `ask-auto-answered` event with `pr`, `kind`, `answer`, `times`, `limit` and the `evidence`: the
  heads, the failures and the tries it was based on.

## Stalled lanes and account rotation

```toml
accounts = ["alice", "bob", "work"]   # rotation order; empty: the signed-in accounts `shed account ls` lists

[repo.my-repo]
stall_timeout_secs = 1200             # 0 turns the stall watch off
```

Each drive tick fingerprints every live lane's recent output. A lane with no new output for `stall_timeout_secs`
is nudged once (if the text cannot be delivered, the report says so and the clock runs on); still silent a timeout later, it is closed and its stage respawned, at most `max_rounds` times
before an owner ask (`lane-stalled` events). New output a timeout or more after the nudge or respawn counts as
recovery: the lane's next silence is nudged again, and its respawn count starts over. A lane that reports
`rate-limited` makes drover switch to the next account in `accounts` that shed shows with headroom (signed in, no
running limit, every usage window under 100%) and respawn it there (`account-rotated`). New lanes of that
provider then start on the picked account, ahead of `[repo].account` and `default_account`.

Drover also asks Shed before it starts a lane, for an issue or a scheduled job. If the account it would use has no
headroom, it switches to the next one in the same way, and the `account-rotated` event then has `new_lane` instead of
`lane`. If no account has headroom, no lane starts: `drover waiting` shows
`no account has room for claude lanes: the first limit ends <time>`, and a job is `deferred` and stays due. The same
happens if Shed refuses the start with `ACCOUNT_LIMITED`. If Shed cannot list the accounts, or none of them is at a limit
(for example, the only one is signed out), Drover keeps the account it would use. A cloud lane of a repo without
`account` is left alone, because Shed picks its account.

A fix lane that is respawned at the same PR head for either reason goes on with its fix round, so it uses up no round of `max_rounds`.
Its end is logged as `lane-ended` with `reason: "stalled"` or `"rate-limited"`, and the next lane goes on with the local
edits or the unfinished merge it left. If Shed cannot close a lane, Drover keeps the reason and tries again at each drive.
`/api/v1/status`
lists each provider's active account, rotation order and quota under `accounts`. Scheduled job lanes (`issue == 0`)
are also reaped when their log stays empty past `min(stall_timeout_secs, 300)` seconds or unchanged past
`stall_timeout_secs`, logging a `lane-ended` event with `reason: "stalled"`.

### Stuck lanes

```toml
stuck_lane_secs = 28800               # the fleet's limit: 8 hours; 0 never lists a lane

[repo.my-repo]
stuck_lane_secs = 14400               # this repo's own limit
```

[`drover needs-you`](api.md#what-needs-you) lists a live lane that has made no progress for `stuck_lane_secs`. Progress
is new output. A reply to a nudge and the start of a respawned lane do not count, unless output still changes
`stall_timeout_secs` later. Each drive records progress, also for lanes the stall watch leaves alone: rate-limited
lanes, repos with `stall_timeout_secs = 0` and paused repos. Without drives, an old lane is reported as unreadable.

### Lanes that wait for their own task

An impl or fix lane whose turn ended while a task it started still runs stays open for up to an hour, without
stall nudges. After that drive closes it like any finished lane. It makes no difference if Shed shows that task or still
shows a step of the agent that was never closed. Any other lane, such as a review, is finished when its turn is.

## Jobs

Built-in `nightly` is configured with `local_nightly` / `nightly_cmd` on `[repo.<r>]`; the other built-in jobs
(`rethink`, `hotspots`, `setup`, and built-in ratchet jobs) are overridden key by key under `[repo.<r>.job.<name>]`,
and any other `[repo.<r>.job.<name>]` table adds a job that runs a `cmd` or spawns an agent lane with `prompt`:

```toml
[repo.my-repo.job.rethink]
enabled = false        # switch it off
# interval_secs = 3600 # or run it hourly
```

See [jobs](jobs.md).

## Host names of the server

`/api/v1` asks for no key, so `drover serve` checks who a request is for and where it comes from. It answers to `localhost`
and to every IP address. Any other name you use to reach it must be listed, at the top of the file, before the first
`[table]`:

```toml
allowed_hosts = ["drover.example.com"]
```

- **You need this** when a browser or the phone app opens Drover under a host name: behind a reverse proxy, or with the
  name of the machine on a private network. Restart `drover serve` after a change.
- **You do not need it** for the CLI, for addresses such as `http://127.0.0.1:7780`, for webhooks and for `/mcp`. A webhook
  has its own signature and `/mcp` its key, so both work under any name. Set `hook_secret` for an Anvil repo: without it
  Drover takes its webhooks unsigned, and a page that gets through can start a drive tick, but nothing else.
- An entry is a full host name without `https://` or a path. Wildcards are not supported. The port of a request does not
  matter for this check.

A request for another name gets `403` with the name in the error. This stops a web page that points its own host name at
your machine (DNS rebinding).

A page of another site cannot change anything either: a request other than `GET` or `HEAD` is refused with `403` when the
browser says that it comes from elsewhere, in `Sec-Fetch-Site` or `Origin`. Programs that send neither, such as `curl` and
native apps, are not affected. If your reverse proxy changes the `Host` header and the UI runs over plain `http://`, add the
address of the UI as the browser shows it, with its port: `allowed_hosts = ["my-mac:8080"]`.

The listener of `--hooks-bind` follows the same rules: a webhook works there under any name, one sent by a page of
another site is refused, and `/api/v1/health` under a host name needs that name in `allowed_hosts`.

## Self-update and the UI

```toml
ui_dir = "~/Projects/drover-ui/dist"   # what `drover serve` serves when --ui-dir is not given
ui_sync_repo = "drover-ui"             # after each drive, fast-forward ui_dir's git checkout to the repo's integration branch

[self_update]
channel = "main"                       # or "staging"
# health_timeout_secs = 30

[self_update.drover]
repo = "drover"                        # its head on `channel` names the build
# github = "owner/drover"              # default: the repo's first GitHub mirror (read with `gh release download`)
# releases_dir = "~/forge/releases/drover"   # <tag>/<asset> read before GitHub

[self_update.ui]                       # optional: install drover-ui-dist.tar.gz into ui_dir
repo = "drover-ui"
```

`ui_sync_repo` and `[self_update.ui]` are two ways to keep the UI current. Use one: `self-update` leaves a
`ui_dir` that is inside a git checkout to `ui_sync_repo`. The commands are in
[commands](commands.md#services-and-self-update). A file in `ui_dir` that is a symlink to a place outside it is not served.

### Automatic updates

```toml
[self_update]
auto = true               # drover serve installs newer builds of `channel` by itself (default false)
# check_secs = 300        # how often it looks for one
# max_wait_secs = 7200    # how long new checks are held back for the running ones
# on_timeout = "later"    # or "restart": what happens after that
# retry_secs = 3600       # with "later": time until the next wait
```

`drover serve` needs a restart to pick these settings up. It then looks for a build of the channel's newest commit and:

1. downloads and checks it, as `drover self-update` does;
2. starts no new check on any runner, and lets the running ones finish and count. Lanes, reviews and merges go on. A
   check whose PR got a new commit [ends early](operations.md#local-checks-during-a-daemon-drive), so it is not waited for;
3. swaps the binary and restarts when no check is left. If the new build is not healthy in time, the old one is put back.

If checks still run after `max_wait_secs`, `"later"` lets checks start again and waits anew after `retry_secs`.
`"restart"` updates anyway. Drover then [takes back](operations.md#a-restart-during-a-check) the checks of single pull
requests that still run on this host, and the others start over.

It never installs a build that does not contain the installed commit. Each build is tried once: after a rollback Drover
waits for a newer one, and `drover self-update` tries the same one again by hand. The server must run as
`dev.drover.serve` ([`drover timer install`](commands.md#services-and-self-update)) with its drive timer on. A local build
names no commit, so install a release once with `drover self-update`. `[self_update.ui]` is only installed by that command.

`self_update` in the [status](api.md#the-servers-own-update) shows what it waits for. The events are
`self-update-waiting`, `self-update-deferred`, `self-update-started`, `self-update-done`, `self-update-rolled-back` and
`self-update-failed`, in the repo of `[self_update.drover]`. Why it works this way:
[architecture](architecture/self-update.md).

## Web Push alerts

Browsers and installed PWAs can get a push when an owner ask opens or a repo enters rate-limit or recovery mode.
Turn sending on with a VAPID subject:

```toml
[push]
subject = "mailto:you@example.com"   # without it, subscriptions are kept but nothing is sent
# ttl_secs = 86400
```

The UI fetches `GET /api/v1/push/vapid-key`, registers `/sw.js`, and posts `PushSubscription.toJSON()` (plus an
optional `label`) to `POST /api/v1/push/subscribe`. `DELETE /api/v1/push/subscribe` with `{"endpoint": …}` turns a
device off. Subscriptions and the VAPID key live in `drover.db`. Devices the push service reports as gone
(404/410) are pruned.

## iOS pushes (APNs)

The iOS app can get native alerts and a Live Activity. Drover never holds Apple's `.p8` key: it signs each request
with its own key and hands it to a relay on the same machine, which several apps can share.

```toml
[push.apns]
enabled = true                                        # default false: tokens are kept but nothing is sent
relay_url = "http://127.0.0.1:7790/push"              # http:// on a loopback host only, used exactly as written
bundle_id = "com.example.drover"                      # the APNs topic, and the app name the relay knows drover by
app_identity_key_file = "~/.config/drover/apns.pem"   # drover's own P-256 key, mode 0600; not Apple's
```

Make the key pair, then give the relay the public half:

```sh
(umask 077; openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out ~/.config/drover/apns.pem)
openssl pkey -in ~/.config/drover/apns.pem -pubout
```

`enabled = true` without the other three settings, or a `relay_url` that is not on loopback, fails the config load.

| Sent | When |
| --- | --- |
| Alert | an owner ask opens; disk space runs low; a repo's lanes hit a rate limit or quota; a repo fails to drive; a repo enters recovery mode |
| Live Activity start | an ask is open or a warning is active, once per device until both clear (again after about 8 hours, when iOS has ended the first one) |
| Live Activity update | the counters changed: at most every 15 seconds for asks and warnings, every 60 for the rest |
| Live Activity end | no ask is open and no warning is active, unless the activity is pinned |

After an alert for a warning, that kind stays quiet for 15 minutes in every repo. A warning raised in that time
alerts once afterwards if it is still active. An ask more than an hour old when drover first sees it does not alert.
"Disk space runs low" means a drive is under its `min_free_disk_gb` reserve or housekeeping found the volume more than
85% full.

A payload never holds a repo name, issue title, question, log or private name: alerts carry fixed text, a kind and
the ask's id, and Live Activities carry five numbers. Alerts reuse `[push] ttl_secs`. Delivery runs on a background
thread, never under the drive lock. A failed alert is not retried; a failed Live Activity push is tried again on the
next drive. The `apns-sent` and `apns-activity` events count what was sent, started, ended and pruned, and never hold
a token. The endpoints and the relay contract are in the [HTTP API](api.md#ios-pushes-apns).

## The backup stream

```toml
[backup]
bucket = "my-bucket"
endpoint = "https://account.r2.example.com"
access_key_file = "~/.config/drover/secrets/r2-access-key"
secret_key_file = "~/.config/drover/secrets/r2-secret-key"
ssec_key_file = "~/.config/drover/secrets/r2-ssec-key"
extra_dbs = ["~/.local/state/anvil/anvil.db"]
sync_interval = "1m"                  # default
max_lag_secs = 600                    # default: 10 minutes
```

`drover backup stream` runs `litestream replicate` for the state DB and the `extra_dbs`. Only one Litestream may
replicate a database, so:

- A lock beside `~/.config/drover/backup/litestream.yml` refuses a second stream. `drover backup install` takes the same
  lock, so it is refused while a stream runs. The stream writes these settings again before each start of Litestream. To
  apply a changed `drover.toml`, restart the stream.
- On `TERM`, `INT` or `HUP` the stream ends its Litestream, waits up to 35 seconds for the last upload and exits with 143.
- A stream that was killed cannot do that. Before each start and each automatic restart of Litestream, the stream looks
  for another one that uses this settings file and ends it first. It compares the files themselves, so a symlink, a hard
  link or a relative path to the settings counts too. A `..` in a path is read as Litestream reads it, which is by the
  text of the path and not through symlinks. A Litestream with other settings is never touched.
- The process list does not show where a path ends. When more flags or a `--` follow the path, the stream does not end that
  Litestream. It names the process and stops, so that you can decide.
- The stream also names the process and stops when it cannot tell which settings another Litestream uses. That is so for a
  path or a working directory that it may not read, and for `litestream replicate` without `-config` when its environment,
  which may hold `LITESTREAM_CONFIG`, cannot be read. Start such a Litestream with `-config` and the full path of its own
  settings, in a folder that Drover may read.
- Two databases with the same file name, or with the same folder in the bucket, are refused. The folder is
  `drover-stream` for the state DB and the file name without its extension for the others, such as `anvil-stream`. The
  same database under two names, such as a symlink or a hard link, is refused too.
- A database or a key file in the place of a file that the stream writes, such as `backup-status.json` beside the state
  DB, is refused, also through a link. So is a path with control characters, or one whose symlinks never end.
- A path with a `..` after a symlink, such as `link/../a.db`, is refused when Litestream would open another file than
  Drover. Write it without `..`. Litestream gets every database as a full path without `..`, and all other names and
  values exactly as you wrote them.

The stream reads Litestream's log and saves the last upload and the open errors of each database in
`backup-status.json`, beside the state DB, at most five seconds later. Debug lines are read but not printed. A database that is `max_lag_secs`
behind, or whose errors repeat for that long, fails [`drover doctor`](operations.md#drover-doctor). Repeated errors are
also listed in [what needs you](api.md#what-needs-you).

A database that was never uploaded gets `max_lag_secs` from the first time Litestream started with it. A refused start or
a restart does not begin that time again. When the database file, the endpoint, the bucket or the folder changes, the
saved uploads and errors no longer count, and the time begins again when the stream starts with the new settings.

A `dev.drover.backup` job from before this change still tells launchd to leave child processes running. Run
`drover timer install --force` once to replace it.

## Outgoing webhooks

Drover can POST a small event to an address of yours, for example to wake an agent when an ask opens:

```toml
[[webhook]]
url_file = "~/.config/drover/hook-url"        # or `url = "https://…"`
secret_file = "~/.config/drover/hook-secret"  # or `secret = "…"`; without either, events are unsigned
events = ["ask.opened", "ask.answered"]       # empty or "*" sends every event
# full_data = true                            # also send the full record, texts included (default false)
```

| Event | Sent when |
| --- | --- |
| `ask.opened`, `ask.answered` | An ask opens or is answered |
| `pr.merged` | Drover merged a PR |
| `needs_you.opened`, `needs_you.cleared` | Something [needs the owner](api.md#what-needs-you), or no longer does |

The default event names what happened and holds no question, answer, option or summary text. Fields that do not
apply are left out:

```json
{"event": "ask.opened", "repo": "my-repo", "issue": 42, "ask_id": "q7", "ask_kind": "escalate"}
```

Look the ask up by its id to read it. Each new ask sends one `ask.opened`, whether a person, an agent or a drive
opened it. With `full_data = true` the event also has `data`: the whole ask, the `needs_you` item, or
`{"summary": "…"}` for `pr.merged`.
That text can hold client details and words quoted from public issues. Private names in it become `***`, and the event then
has a `note` that says so. See [private names in what Drover sends](#private-names-in-what-drover-sends).

- `url_file` and `secret_file` are read for every event, so a new value needs no restart. `~` is expanded and
  surrounding whitespace is trimmed. Setting a value and its file together is a config error.
- If a file is missing, unreadable or empty, nothing is sent and the drive goes on. A `webhook-skipped` event names
  the file.
- With a secret, `X-Drover-Signature-256: sha256=<hex>` is the HMAC-SHA256 of the exact body. `X-Drover-Event`
  repeats the event name.
- The address and secret are kept out of logs, status, errors and process arguments. Config errors give the line
  number and never quote the line.
- A delivery counts when the receiver answers with a 2xx code within 8 seconds. Redirects are not followed. A failed one
  is tried again after 5 seconds, 30 seconds and 2 minutes, and then given up. When Drover stops or a CLI command ends,
  the tries that are left follow at once, for at most 10 seconds.
- Each failed try records a `webhook-failed` event with `webhook` (the number of the hook in the file, from 1), `event`,
  `try`, `of` and `error`. A later success records `webhook-delivered`. Neither holds the address, the secret or the
  body. `drover events` shows them.
- The same event can arrive twice, for example when the first answer was lost, and a retried one can arrive late. Read
  the ask by its id before you act on it.
- To let a woken agent answer, give it a [key for some ask kinds](mcp.md#keys-that-may-answer-some-asks).

### Watch what needs you

`needs_you.opened` and `needs_you.cleared` cover open asks, stuck lanes, a full disk and failing mirrors:

```toml
[[webhook]]
url = "https://example.com/hook"
events = ["needs_you.opened", "needs_you.cleared"]
```

```json
{"event": "needs_you.opened", "repo": "my-repo", "issue": 42, "id": "stuck-lane:drv-my-repo-42-impl", "kind": "stuck-lane"}
```

- `id`, `kind` and `repo` are those of the item in [`GET /api/v1/needs-you`](api.md#what-needs-you). A mirror's `id`
  contains its remote address without credentials. With `full_data = true`, `data` is the item with its title, as it was
  when it opened.
- Each item sends one event when it opens and one when it clears. What was sent is kept in the state database, so a
  restart does not send it again. An item that comes back after it cleared sends both again.
- The first pass after you add the events sends `needs_you.opened` for every item that is already open. A webhook added
  next to one that already gets these events does not receive the old items.
- An item whose source cannot be read is not cleared until the source can be read again.
- Asks are looked at when they open and when they are answered. Everything else is looked at after each drive and each
  mirror pass.
- `needs_you.cleared` is about one item. For "all clear", read `ok` from `GET /api/v1/needs-you` or, with a
  [read-only key](mcp.md#watch-drover-from-any-tool), from the MCP tool `drover_needs_you`.

## Housekeeping

```toml
worktree_budget_gb = 120          # total work_dir size limit (counts repo.git/.claude/worktrees and scratch folders; evicts idle issue/job worktrees when over)
# min_free_disk_gb = 32           # override the default of 10% of the work volume, capped at 32 GiB (0 disables)
derived_data_max_age_hours = 24   # macOS: prune Xcode DerivedData dirs older than this (0 disables; 1h hard floor)
# derived_data_dir = "~/Library/Developer/Xcode/DerivedData"  # optional override
```

`drover housekeep` (and the daemon's hourly pass) prunes finished issue worktrees, removes clean orphaned subagent
worktrees under `<repo>/repo.git/.claude/worktrees/*` (with `git worktree prune`; skipped if shed cannot list lanes, and
holding any with uncommitted or unpushed work or unreadable git state in `held`, matching `drover clean`), and on macOS
removes stale subdirectories under `~/Library/Developer/Xcode/DerivedData/*` (never touching directories modified within
the last hour). It also removes the [temporary directories](#temporary-directories-of-agent-lanes) of lanes that ended a day ago, or an hour ago when disk space is short. Total `work_dir` usage (including `repo.git/.claude/worktrees`) is then checked against
`worktree_budget_gb`. When over budget, a pass first empties idle Cargo profiles and removes idle build output in
[scratch folders](#scratch-folders-of-lanes), then evicts the oldest idle `issue-*`/`job-*` worktrees and scratch folders
until under budget. When the filesystem
holding `work_dir` exceeds 85% capacity, it emits a `disk-warning` event.

Worktree removal requires a lane inventory and an idle drive. A synchronous PR check owns both its issue checkout
and its `issue-N-ratchet-base` checkout until it finishes. An unharvested session, including a sleeping lane,
protects its checkout too. Inspect `held` in the housekeeping report for uncommitted changes, commits missing
from origin and unverifiable Git state. Scheduled jobs retain their own in-process and cross-process locks.
Drover rechecks the current queue, registered lanes, local CI reservation and Git work at eviction time.
An active check protects both its issue checkout and its ratchet base. A busy drive, unavailable lane
inventory, unresolved Git state or an occupied Cargo profile leaves the affected checkout for a later pass.

Emptying a profile keeps the checkout, so it also works for an open PR with uncommitted or unpushed work. For a
merged issue the [stricter rules below](#build-output-of-merged-issues) apply instead. It removes
`.fingerprint`, `incremental`, `deps`, `build` and `examples` from `target/<profile>` and `target/<triple>/<profile>`
of issue and ratchet checkouts. The profile must have a `.cargo-lock` that nothing holds, be Git-ignored with nothing
under `target/` tracked, and have no file changed within five minutes. Binaries directly in the profile and
everything else under `target/`, such as `target/gatekeeper` reports, stay.

Drover checks candidates and moves them into a private `.drover-evicted-*` directory under `work_dir` while it holds
the drive lock, and deletes them after releasing it. It holds the lock for a quarter of `drive_lock_wait_ms`, at most
five seconds, plus the candidate in progress. It leaves drives a gap of half a second before the next turn. The next pass
deletes what an interrupted one left behind.

### Build output of merged issues

`drover serve` looks every minute for merged issues whose folder still holds build output, and clears it without
waiting for low space. This covers `issue-N` and its `issue-N-ratchet-base`. A folder is cleared only when all of this
is true, and is looked at again a minute later when something cannot be read:

- The issue is merged. A folder whose issue closed without a merge is not part of this.
- No lane, check or job uses it, and no process of this user has its working directory, program or an open file there.
  On Linux, a process of this user that `/proc` does not let Drover read keeps every folder, except the session helpers
  `(sd-pam)`, `sshd`, `sshd-session`, `ssh-agent` and `systemd` (the user's service manager), which are often not
  readable and do not work in a checkout, and programs that act as another user, such as a running `sudo`. What can be
  read of such a process still counts.
- The checkout is clean, and its commits are on origin or are the merged head.
- Every Cargo lock below a `target` directory, at any depth, can be read and is free.
- Nothing below a `target` directory changed within five minutes: not the libraries, not a finished binary directly in a
  profile, not a report. Every file is looked at again once Drover holds the locks, right before the move.
- Every Cargo profile under `target/` can be read, and no profile appeared or disappeared since the folder was first
  looked at.

Drover removes `.fingerprint`, `incremental`, `deps`, `build` and `examples` from every Cargo profile under `target/`, for
any target triple, also below one more directory such as `target/linux/<triple>/debug`, and inside another profile, such as
`target/debug/<triple>/release`. A profile is a directory with a `.cargo-lock`. Everything else stays: reports, logs,
`target/gatekeeper`, `target/nextest`, `target/tmp` and files directly in a profile, such as finished binaries. Deeper
down, a directory with one of these three names is a profile when it has a `.cargo-lock`, as in
`target/<triple>/nextest`.

Housekeeping also removes whole folders of merged issues, and empties or removes them when `work_dir` is over
`worktree_budget_gb`. It first makes sure that no process uses the folder and that nothing below a `target` directory
changed within five minutes, and that the checkout is clean and published. A folder that fails this stays whole and is
looked at again in a later pass. `drover clean --yes` checks the same. For a folder of any other issue, both keep it
while a Cargo lock at any depth is held or cannot be read.

The output is moved into a private `.drover-evicted-*` directory under the drive lock and deleted
after the lock is released, so drives go on. Cargo's locks stay held until the files are gone. Each cleared folder gets
one `disk-reclaimed` event on its issue, with the freed size in `bytes`. `removed` names each emptied profile, or the
single directories when only a part of a profile could be moved. `kept` names what could not be moved and is still there.

### Build output while a check runs elsewhere

A pull request that is checked on [another machine](#check-runners) does not need the debug build in its own checkout
meanwhile. When free space is below `min_free_disk_gb`, Drover removes what is in `target/debug` of such a checkout. It
takes these folders largest first and stops when there is enough space. The next local build in that checkout starts from
nothing. All of this must be true:

- The check of this one pull request runs on another machine. A check on this host counts as use, and so does a batch.
- No lane or job works in the checkout or its `issue-N-ratchet-base`, and no process of this user has its working
  directory, program or an open file in the checkout.
- The checkout is clean and its commits are on origin.
- `target/debug` is a real directory that Git ignores, every Cargo lock can be taken, and nothing in it changed within
  five minutes.

Drover looks at all of it, and at the free space, again under the drive lock, right before the move: the check may have
ended or moved to this host, and there may be enough space by then. What cannot be read counts as use. Cargo's lock files and everything else in `target/` stay. So does each entry
of `target/debug` with another Cargo profile or lock, or a Git repository in it, at any depth, such as the output of a
build script that runs Cargo or clones something. Any other file in `target/debug` goes with it, as with `cargo clean`: a
note or a capture that must stay belongs in another folder of `target/`. Each folder gets one `disk-reclaimed` event on its issue. When something
stayed, `removed` names the entries that went and `kept` the others.

### Old copies in a lane's build folder

Cargo keeps every copy of a program or library it built before, for example with an older dependency or other features.
Right before a lane or a local check starts, also when it waits for disk space, Drover removes old copies from every Cargo
profile under `target/` of that `issue-N` checkout. A copy goes only when Cargo cannot use it again, for one of these
reasons:

- It is a registry package in a version that no `Cargo.lock` of the checkout names any more, also none inside `target/`.
  A crate that only includes a file from the registry does not count as one.
- A source file in the checkout that it was built from changed after it was built, so Cargo compiles it again in any
  case. Only files that Cargo itself lists for the copy count. It lists no sources of registry and Git dependencies, also
  when they are vendored in the checkout, so a new time on those files removes nothing.
- It was built with a copy that goes, directly or through others, also across target triples.

Every other copy stays, however old it is. Two commands of one check can each need their own copy, for example with `-p`
and with `--workspace`, or `cargo check` and `cargo clippy`. Cargo leaves no trace when it uses a copy again, so a newer
copy is no proof that the older one is unused. The next build therefore compiles nothing that it would not compile
anyway. Going back to an older `Cargo.lock` builds the older versions again.

Drover reads this from the fingerprints and source lists Cargo writes, in both of its layouts (`.fingerprint` with `deps`,
and `build/<package>/<hash>`).

Another workspace can build into the same `target/`, for example with `--target-dir`. A `Cargo.lock` inside `target/`
therefore counts like the others. A crate that no lockfile names comes from a workspace Drover does not know, or was
renamed or removed: it stays, together with everything it was built with.

That workspace can also have a package with the same name as one of yours. A copy built from a local source therefore
goes only when its own files record that it was compiled in this checkout. Without such a record it stays, with
everything it was built with. A program compiled without debug information has no record of its own and goes only
together with the library of its package.

The folder stays whole when a lane is in it, a process of this user has its working directory, program or an open file
there, a Cargo lock is held, the checkout has uncommitted or unpushed work, `target/` is not Git-ignored, there is no
`Cargo.lock` outside `target/`, one of them cannot be read, names no package or misses a package that another one needs,
or a fingerprint or source list cannot be read or is incomplete. A source list is complete when every output in it names
the same sources that it lists, and one of those outputs is the list itself. A link or a pipe in place of one of these
files counts as one that cannot be read. Cargo leaves an incomplete fingerprint when a crate fails to compile, until it
compiles again. With the older layout, `cargo doc` can put two fingerprints in one folder, which also keeps everything.
A copy with a file changed within five minutes also stays. This limit counts per copy and not for the whole folder,
because a check starts right after the lane's last build.

Only files with a name that Cargo or rustc gives to this kind of copy are removed: a library, a program, or a build
script and its run. One other file with the same hash, or in a directory of the copy, keeps the whole copy. Files
generated by a build script can have any name, also one that Cargo uses, so its output stays when it generated some.
`incremental`, finished binaries directly in a profile, and the output of a workspace with its own `Cargo.lock` inside
`target/` are not touched. A `Cargo.lock` directly in `target/` keeps everything in it.

Each time it removes something, the issue gets one `disk-reclaimed` event: `old_copies` is the number of copies, `removed`
names the profiles that held them, and `bytes` is the space freed. The checkout of a batch is not covered.

### Scratch folders of lanes

A lane sometimes needs another checkout, or builds outside its worktree. Every lane Drover starts on this host in an
issue or job worktree gets one folder for that, and `DROVER_SCRATCH` names it: `<work_dir>/<repo>/scratch-issue-<N>`, or
`scratch-job-<name>` for a scheduled job. All lanes of one issue share it, so a fix lane finds the build output of the
lane before. The prompt tells the lane to put extra checkouts and build output there and nowhere else, and to reuse one
target folder. Nothing forces it to: what a lane puts elsewhere is still not counted. Drover also names the folder to Shed
as an extra root of the session, so a Codex lane can write there from its sandbox. Cloud lanes get no such folder.

The folder is part of `work_dir`, so it counts towards `worktree_budget_gb`. Drover removes from it:

- **After the issue has merged or closed:** the whole folder. `drover serve` looks every minute, and housekeeping looks
  too. If a checkout in it holds work, the folder stays, only its build output goes, and `held` in the housekeeping
  report names each such checkout and the reason.
- **When free space is below [the limit](#free-space-for-builds):** build output, largest first, until there is enough,
  also while the issue is open.
- **When `work_dir` is over `worktree_budget_gb`:** build output, and then whole folders without such work, oldest first.

Work means uncommitted changes, commits that are not on `origin` (the merged head counts as published), a repository without
an `origin`, a bare repository, and anything that cannot be read. Where the history goes with the folder, as for a clone and
for every submodule, a stash, another branch or a tag that is not on a remote is work too. Git does not record which tags came
from a remote, so a tag outside every remote branch counts as work unless the lane's own repository has it. A worktree that
is locked, was moved by hand or is not registered stays as well. Files outside a Git checkout are not work and go with the
folder.

Build output is a directory with Cargo's lock file, or one marked as a cache with a `CACHEDIR.TAG`, as Cargo marks each
target folder it creates. It stays when Git tracks a file in it, and when a checkout inside it holds work. The one exception
is Cargo's folder for the files of tests, `tmp` in a target folder: a repository there without a remote, or with remotes only
in that same folder, is a test's and goes with the output.

Nothing goes while the folder is in use, by the same rules as for a worktree: a lane, check or job works on the issue, a
process of this user has its working directory, program or an open file in the folder, a Cargo lock at any depth of what
would go is held or cannot be read, or something in it changed within five minutes. Each removal by the pass that runs
every minute, or for low space, gives one `disk-reclaimed` event. A removal by the hourly pass is in `removed_worktrees`
or `removed_build_output` of its report. `drover clean` does not touch these folders.

When space is still low after a housekeeping pass, its `housekeep` event and report name the five largest entries of all
scratch folders in `largest_scratch`, each with `dir` and `bytes`. These may belong to a lane that is still running. Run
`drover housekeep` to get the list at once.

### Free space for builds

`min_free_disk_gb` applies to free space on the entire volume containing `work_dir`. Choose a reserve large
enough for the remaining output of concurrent builds. Drive checks it before granting a heavy implementation,
fix or local check (including overflow checks), and at the end of a drive. Housekeeping also checks it before
applying the separate worktree budget.

Under pressure, housekeeping and a drive you ask for first clear [merged issues](#build-output-of-merged-issues) by the
rules above, one folder at a time until the reserve is met, before they take the drive lock for the rest. The daemon's own
drives leave that to the pass that runs every minute, and a drive of an unknown repo clears nothing. The
debug output of checkouts [checked on another machine](#build-output-while-a-check-runs-elsewhere) and the build output in
idle [scratch folders](#scratch-folders-of-lanes) go next in the same way. Then Drover tries the oldest idle Cargo `target/debug/incremental`
directories, including the supported Apple debug targets. This step never touches the folder of a merged issue, so a
folder that the rules above protect stays whole. Only registered issue and ratchet checkouts with clean, published work qualify.
The cache must be Git-ignored, untracked, free of links and recognizable as compiler output. Drover takes Cargo's
locks without waiting and skips caches modified within five minutes. It checks actual free space after each
removal. If space is still low it can reclaim hashed debug libraries and metadata from idle `deps` directories
and from `build/<package>/<hash>/out/` unit directories with a sibling `fingerprint/`. One limit of three
batches per pass covers both layouts together. Each file needs a dep-info rule that names exactly that file
and lists its inputs, a compiler file header and a single link. Every directory from the work directory down to
the file, including the checkout and its repository directory, must be a real directory on the work volume with
the work directory's owner, checked again right before and after the move, and the profile's Cargo lock must
stay held.
Drover moves each verified file into a fresh private directory under the work directory and deletes it only after
confirming there that it is the same, unchanged file it checked. Anything else goes back to its name, never over a
newer file, and ends the pass; libraries already removed still count.
Drover skips the fallback when the repo's `[repo.<name>.env]` or the host sets a Cargo target or build
directory, or when the effective Cargo home (repo env first, then host) is relative or missing. Cargo config files
are judged after TOML decoding. Any key or string naming a target or build directory, any `include`, or config that
does not parse also skips the fallback. This keeps binaries, dep-info, fingerprints, build script products, every
`out/` directory, unknown files, reports, source and whole worktrees in place.

With automatic drive enabled, the daemon checks the last recorded housekeeping pass every five minutes,
starting five minutes after launch. A completed pass is due again after one hour. A busy dispatcher or
unavailable inventory makes the pass eligible again after five minutes. The daemon waits up to one minute for
the drive lock on each turn, and a turn that runs out of time ends the removals. While a scheduled cleanup is waiting, the next
automatic drive on that daemon yields until cleanup acquires the lock or runs out of time. Drive keeps its
usual timeout. Only one periodic pass can run at a time on a daemon. The directory scan runs outside the
drive lock and gives dispatch its usual access. Explicit requests wait one second per turn.
The `housekeep` event
records the budget, bytes before and after, removal counts and whether the pass was busy, lacked inventory,
held work, ended still below the disk reserve (`low-disk`, with the `disk_wait` reason and `largest_scratch`), reclaimed space or had
nothing to do. `stop` says why removals ended: `budget-met`, `no-safe-candidates` (the rest is held or in use, or no
budget is set), `lock-contention` or `inventory-unavailable`. `held_why` counts held items by reason and `in_use`
counts checkouts a lane, check or job was using. Repeated empty results are coalesced for five minutes, unless the
stop reason changes or a disk wait appears or clears.

Use `drover waiting` for the free and reserved amounts and look for `disk-reclaimed` events or `removed_caches`
in the housekeeping report. When space is insufficient or cannot be measured, drive leaves heavy work queued
and retries on a later tick. Existing lanes keep running and reviews can start. Setting the reserve to zero
leaves the worktree budget and the 85% warning in effect.

Synchronous checks, including nightly mutation tests, get a private temporary directory that is removed when
the command returns, even on failure. An explicit `TMPDIR` in the repository environment stays caller-owned.
On macOS Drover shortens long scratch roots to leave room for nested Unix sockets. Drover restores the
parent's temporary directory for the `sccache` server, including restarts during the check, wherever Cargo
already runs it: by name on `PATH`, or as an absolute path in `RUSTC_WRAPPER` or `CARGO_BUILD_RUSTC_WRAPPER`.
It never changes which wrapper Cargo selects, so a nested project keeps its own. An absolute `sccache` path in a
Cargo config file is not intercepted; write `rustc-wrapper = "sccache"` there instead.

Checks, ratchet measures and lanes on this host run with `CARGO_CACHE_RUSTC_INFO=0`, unless `[repo.<name>.env]` sets another value. Cargo otherwise
saves the compiler's first answer in the build folder, also when it is an error. A review in a sandbox that cannot
reach `sccache` would then make the next check fail. Each Cargo call takes a little longer. `sccache` counts this
variable as part of its key, so Drover removes it before it starts `sccache`. Where Drover does not intercept
`sccache`, as in a ratchet measure, older cache entries may not be found.

### Temporary directories of agent lanes

Every Shed lane Drover starts (`impl`, `fix`, reviews, scheduled jobs and the rest) gets its own `TMPDIR`, so files
left by `cargo mutants`, test runs or a killed agent go away after the lane. Drover creates
`drv-<pid>-<n>-lane/` with mode `0700` in the host's temporary directory, or in `/tmp` on macOS when that path is too
long for nested Unix sockets. The lane's `TMPDIR` is `t/` inside it. An `owner.json` next to it records the Shed
socket and the lane name.

- **Lane end:** the directory stays when Drover closes, harvests, stops or kills the lane, because a process that the
  lane started may still run in it. Only housekeeping removes it. A respawn starts with a new directory. The events
  `lane-closed`, `lane-stopped` and `lane-killed` say until when it stays (`temp_folder_until`) and give the name and
  number of each process below the lane that still runs (`still_running`). Drover does not end such a process.
- **Housekeeping:** a pass removes directories whose run ended at least 24 hours ago and reports them in
  `removed_lane_tmp`. If Shed no longer lists the lane, or lists it as `exited` or `gone`, the first pass that sees this
  counts as the end. If Shed did not list the lane and has it again later, the time starts anew at the real end.
  Running, sleeping and finished but unharvested lanes keep theirs, and
  each pass refreshes their timestamps so macOS does not clean them out of `/tmp`. Directories younger than five
  minutes wait for a later pass, because Shed may still be starting the lane. Nothing is removed when Shed cannot
  list its lanes.
- **Low disk:** while free space is below [Drover's limit](#free-space-for-builds), a pass may remove a directory from
  1 hour after its run ended, biggest first, until there is enough space. The `housekeep` event lists these with their
  size in `removed_early_on_low_disk`.
- **In use:** right before each removal, Drover looks for a process that names the directory in its command or
  environment, or has a file open in it. Then the directory stays, also when this cannot be read, and is reported in
  `held`. The system hides the environment of some programs and the processes of other users from this look.
- **Safety:** Drover only removes a real directory owned by its user, on the same volume as its parent, with a
  record naming its own Shed socket. It leaves the directory alone if another volume is mounted inside. It never
  sweeps anything else in the host's temporary directory, including files left there before this version.
- **Several Drover processes:** the daemon and the CLI may run with different temporary directories. Each one records
  where it creates lane directories in a `.lane-tmp` file next to the state database, and they all search every
  recorded place.
- **Opt out:** set `TMPDIR` in `[repo.<name>.env]`. Lanes then get that value unchanged and Drover never cleans it.

`sccache` keeps the host's temporary directory in lanes, as it does in checks. When Drover finds `sccache` on the
lane's `PATH` (the repo's `PATH`, else Drover's own), it passes that `PATH` to the lane with its launcher added. Set
`PATH` in the repo environment if lanes need a different one. A `RUSTC_WRAPPER` set to `sccache` or its absolute path
points at the launcher too. `DROVER_HOST_TMPDIR` holds the host's directory for Drover commands run inside a lane.

Drover cannot intercept `sccache` in a lane when Cargo's config names it by absolute path, when only Shed's
environment sets the wrapper, or when the config says `rustc-wrapper = "sccache"` and a login shell moves another
`PATH` entry ahead of the launcher. A cache server started that way breaks builds on the host once the lane's
directory is gone (`Failed to create temp dir`; `sccache --stop-server` recovers). If one of these applies, set
`RUSTC_WRAPPER = "sccache"` in the repo environment (with `sccache` on the repo's or Drover's `PATH`), or point Cargo at a small script that exports a lasting `TMPDIR`
and then runs `sccache`.
