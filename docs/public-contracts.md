# Public API contracts

## Scheduling and state changes

- Before launching a lane, atomically recheck the stage, PR, lane, asks and
  blockers, then reserve the issue. A second drive can otherwise see the
  same eligible work while the first launch is still in progress.
- Save an open ask, its waiting state and the accompanying events together.
  A partial transition can leave the owner with an answer that resumes
  nothing or leave an issue waiting without a question.
- Keep network and subprocess waits outside database transactions. Readers
  use a separate connection when available. Cache invalidation has to cover
  writes through that connection's peers and writes by the service itself.
- A lane launch transfers the saved retry count to the new watch in the
  spawn transaction. The previous watch can still exist when both attempts
  happen in one tick. PR fix rounds have a separate limit.
- The first observation of a replacement lane starts its recovery clock.
  Waiting for admission or a drive tick cannot look like progress.
- A PR can improve on a regressed base and still miss the held ratchet value.
  Keep the original target and attribution window then. The noise band only
  controls the slip warning, so repeated changes inside it cannot add up to
  a weaker target.
- If the check worker fails to produce a result, the wait reason starts
  with `checks error, retrying after other ready checks`. Give ready work
  its turn before retrying that check.

## Merges, recovery and cleanup

- Merge only the reviewed target at the granted head. Success means the host
  confirmed that exact PR, repository, branches and head landed. A host
  answer naming another PR is never adopted, and a merged PR that is not the
  tracked one leaves the issue open and waiting for the owner.
- An Anvil 4xx answer is a definite refusal and voids the saved merge
  intent. Any other failure may hide a landed merge, so the intent is kept
  and the next tick confirms it with fresh host state instead of a rebase
  lane.
- A fix lane that exits mid-merge is recovered before any conflict fix or
  escalation is dispatched. Recovery compares the index with Git's original
  automatic merge and fails closed on Git versions without `AUTO_MERGE`. A
  staged resolution is never checked out over, even when its tree equals
  `HEAD`.
- A PR body file the host refused, or a stale one drive held back, keeps its
  fingerprint so it is neither pushed again nor taken as new evidence. A
  lane writing the same body again produces a new fingerprint and is heard.
- Cleanup only discards reproducible, idle state that Drover owns. Keep any
  worktree with a pending merge, uncommitted, unpushed or hidden
  (assume-unchanged or skip-worktree) edits, or a live or sleeping lane.
  Never follow links, sweep the system temp folder, or treat a recycled PID
  as ownership. Re-measure free space after cleanup before clearing a disk
  wait.
- Subprocesses run through one deadline-bound runner. A grandchild holding
  a pipe open never stretches the deadline, and a process group started
  for a build or measure is killed with its child. Output nobody reads goes
  to `/dev/null`, a failed pipe read is an error rather than empty output,
  and structured output is decoded strictly.
- Each check runner has its own slots per state database, one for `local` by
  default. Only admission and result publication take the drive lock, and a
  check counts as running only while its slot's sidecar lock is held. A remote
  run inherits that lock, so it outlives a crashed Drover or an interrupted
  manual drive.
- A remote check runs from a temporary checkout that holds only the PR head and
  the integration ref. Every object the PR's commits add is scanned for private
  names before anything is sent.
- A remote check without a receipt for this run and commit and a full report
  from the pinned Gatekeeper is an infrastructure error. It never becomes a
  pass, a failure or a fix round. Stop a run before offering its check to the
  next runner.

## Held texts

What a lane wrote is checked before Drover puts it on a tracker (#197). This covers review findings, design notes, and
the findings and proposed issues of a spike. GitHub counts as a public tracker, every other host as a private one.

- `private_names` are replaced by `***` on every tracker, also in what Drover itself writes about a spike, such as the
  name of its branch.
- Whatever reaches a public tracker without this check has its private names masked at the last step, or is refused when
  somebody typed it. See [private names in what Drover sends](configuration.md#private-names-in-what-drover-sends) (#555).
- A credential after `Authorization:`, a header or name such as `X-Api-Key`, `Bearer` or `Basic` counts as a secret, also
  in the middle of a sentence. The words alone do not.
- A public tracker gets no part of a text that looks like it holds a secret. A private one gets the rest of it, with
  `<redacted>` for the secret. When a secret cannot be cut out, no tracker gets the text.
- A public tracker does not get findings about security. Drover decides by a list of words such as `security`,
  `vulnerability`, `injection` and `bypass`, so it can hold a harmless text and can miss a finding that uses none of them.
- The whole text stays in Drover's own database for good, so also in its backup, and `drover held <id>` prints it. The
  issue gets a short notice with the id, and the owner gets one ask, except where another ask about the same text says
  it. The ask, the notice and the `text-held` event never repeat the text. The whole text is checked before a part of it
  is cut off for length, and before a private name in it is masked, because a mask can hide the name of a header.
- Spike findings that propose issues and hold a private name are kept whole too, without an ask. `Promote` plans from the
  original, so no proposal is lost or misses its repo, and the names are masked when an issue is filed (#385).
- Design and architect notes are the lane's own messages, all of them. Only a lane without a transcript is read from its
  screen, from the first line.
- An inbound signal (`drover signal`) is checked for private names and secrets the same way, also its source and key, but
  not for words about security (#198). A new signal that is held gets no issue and is not queued. When its issue is
  already open, that issue gets the short notice.
- When the source or key of a signal holds a private name or a secret, the issue shows it masked with a number behind the
  key, and its marker is `<!-- drover-signal: ***/<number> -->`. The number is a row in Drover's database, so it cannot be
  turned back into the name. An issue with the plain marker from before is still found. If that database is lost, the next
  signal with a masked name opens a new issue.
- A fix lane gets its findings from the database, so a held text does not stop a fix round.
- `drover held` is refused inside a lane. The event of a review verdict keeps the end of the findings, without a text
  that looks like a secret.

## Pets

- Every added pet is untrusted. The whole zip is checked in memory before
  anything is written, and Drover writes its own `pet.json` instead of keeping
  the one it was sent. Only a picture that passes the size and type check again
  is served, never another file.
- The address check covers every address a name resolves to, and the connection
  is pinned to those addresses. Checking the name alone would let a second DNS
  answer lead to this machine.
- An added pet never replaces another one. Otherwise a stranger's file could
  take the place of a pet the owner put in the folder.
- Unpacking stops after 1024 blocks plus one for each 64 bytes of the declared
  size. A block can add nothing, so the size limit alone would let a small zip
  keep a worker busy.

## [`crates/cli/tests/cli/workspace.rs`](../crates/cli/tests/cli/workspace.rs)

- `.gatekeeper/config.toml` turns `rust/doctest` off, so no lib crate may pay for an empty `rustdoc --test`
  pass on every `cargo test --workspace` (#178). Membership comes from `cargo metadata`, so implicit members
  (in-workspace path dependencies), globs, `exclude` and custom `[lib].path`s count exactly as Cargo counts
  them.
- Fixture directories are created exclusively under the system temp dir. `create_dir` fails on any existing
  entry, symlinks included, so stale contents or a planted link can't leak in.

## [`crates/store/src/db.rs`](../crates/store/src/db.rs)

**`list_events`**

Up to `limit` events (at most 500), newest `seq` first. Ordering is by `seq` alone (it used to be `ts`, then
`seq`). `seq` is assigned on insert, so this is append order even if a clock steps back. `before_seq` pages back: only events with a `seq`
strictly below it are returned, so passing the last `seq` of one page fetches the next. A non-empty `kinds`
keeps only events of those kinds.

**`queue_add_spike`**

Queue `issue` as a spike (drover#2): one time-boxed lane on `spike.branch`, never a PR or merge. The spike
state is written with the row, so no drive tick can see it as a normal issue first. An issue already queued
as a spike is returned as it is. One queued normally is refused, as its lanes may already be running.

**`queue_add_from_pr`**

Queue `issue` of `repo` adopting an existing open PR (`--from-pr` / `POST /api/v1/queue/adopt`).

Refuses if another active queue item already tracks the PR or its `head_branch`, or if `issue` is already
terminal (`merged` / `closed`). Emits `queued` (for a new row) and `pr-adopted`.

**`queue_set_parked`**

Park (`parked`) a `queued` issue so drive skips it, or return a `parked` one to `queued`. Returns whether
the stage changed: asking for the stage it already has is a no-op. Any other stage (in flight, waiting on
an ask, terminal) or a missing entry is an error, so this never yanks a running lane.

**`open_stage_approval_ask`**

Drive's owner approval ask for a finished `design` / `architect` stage (`kind` is the stage name), with
its mockup `images` attached. An open card for the same stage is reused. The boolean is `true` when a
brand-new ask was inserted.

## [`crates/checks/src/disk.rs`](../crates/checks/src/disk.rs)

- Disk reclaim claims one idle cache, then clears it. An `incremental` cache goes whole. `deps` and `build`
  lose only verified libraries, one batch per call. An aborted batch still counts what it removed before the
  abort. A cache that cannot be claimed is left alone.
- Checks and lanes run with `[repo.<name>.env]` over the host environment, so reclaim judges Cargo
  configuration under the same overrides.
- A checkout can redirect Cargo outputs to a shared directory. Reclaim refuses ambiguous configuration,
  including unparseable TOML and a relative or empty Cargo home or `HOME`, which Cargo would resolve against
  whatever directory a check runs in. An empty home has no configuration and is refused by itself.
- Configuration is judged decoded, never as raw text, because TOML lets a key be quoted, escaped, dotted or
  inlined. Any key or string naming an output directory, in either case and with `-` or `_`, and any `include`
  counts as a redirect.
- Case-insensitive volumes let a tracked `Target/` share the on-disk `target/`. Git reports such a checkout
  clean, so the tracked-output check ignores case on every volume.
- A cache's parent may be replaced between discovery and taking the lock, so it is resolved again under the
  lock.

## [`crates/checks/src/disk/merged.rs`](../crates/checks/src/disk/merged.rs)

- Every condition fails closed. A lane list, Git state, process list or directory that cannot be read keeps the folder.
- The process list is read before the drive lock is taken, so that a busy folder never takes the lock, and again under it
  by `recheck::evict`. After that only the drive lock, Cargo's locks and the five-minute idle rule guard the folder, and
  the output is moved, not deleted in place.
- `busy` guards every other removal in a merged issue's folder too: as an orphan, for the budget, or one profile of it.
  `recheck::evict` calls it for each of them under the drive lock, and `recheck::remove_checkout` for `clean`. A folder
  that `reclaim` leaves alone because it is in use or freshly built is therefore not removed by the housekeeping that
  follows.
- The Git state guards every removal in a merged issue's folder as well. `Inventory::output_hold` applies `merged_hold` to
  one profile that goes for the budget, when it is planned and again in `recheck::evict`, because the issue can merge in
  between. The output of an issue that is not merged has no such hold: only its checkout is kept.
- The idle rule (`targets::idle`) looks at every file below every `target` directory of the checkout, reports included. It
  looks twice: in the scan, and again under Cargo's locks (`evict::claim`) right before the move. Rewriting a file does
  not change the time of its directory, so the directories alone prove nothing. The time of a profile directory itself is
  ignored, because clearing its output changes it.
- `gatekeeper`, `nextest` and `tmp` directly in `target` are never cleared. Deeper down they are skipped only without a
  `.cargo-lock`. Fresh files in them keep the folder at any depth.
- The profiles are listed again under Cargo's locks, as the last step before the move. A list that differs from the scan,
  or that cannot be read in full, keeps the folder. A profile with a lock and no output yet is on the list too, so a
  build that has only just started counts.
- The search goes on inside a profile, except in the five output directories, and looks three levels below each profile.
  A build in `target/debug/<triple>/release` therefore keeps `target/debug` as well.
- The folder is all or nothing: one busy or unverified profile keeps every profile. Cargo's locks move into the trash
  with the output and are released after the deletion.
- `bytes` counts a hard-linked file once, and only when all its names were removed.
- `removed` holds only what was moved. A profile is named as a whole only when none of its output is left. Otherwise its
  moved directories are named one by one, and the rest is in `kept`. A folder where nothing could be moved has no event.
- A drive you ask for reloads the config and looks up its repo before it clears anything.
- Low space uses the same `reclaim`, with `wanted` ending it once the reserve is met. The sweep that runs under the drive
  lock skips every merged folder, also one that `reclaim` left alone.
- `reclaim` holds no lock itself. The caller's `evict` takes the drive lock, calls `recheck::evict` and releases the lock
  before it returns, so the files are deleted without it. `None` means the drive was busy, which ends the pass. The wait
  for the lock can be long, so the caller asks under the lock whether the space is still wanted.

## [`crates/checks/src/disk/elsewhere.rs`](../crates/checks/src/disk/elsewhere.rs)

- An entry of `target/debug` stays when a Cargo lock, a `.fingerprint` directory or a Git repository is anywhere below it.
  A linked worktree, a bare repository and files named like Git's objects or packs count too. Git ignores `target`, so the state of the checkout says nothing about
  them. When `target` or `target/debug` is a repository itself, nothing goes. The search has no
  depth limit and skips nothing, unlike `merged::profiles`. If any part cannot be read, nothing is moved.
- `removed` names `target/debug` only when nothing but Cargo's locks is left. Otherwise it names the moved entries, and
  `kept` those that hold a profile or could not be moved.

## [`crates/checks/src/disk/scratch.rs`](../crates/checks/src/disk/scratch.rs)

- `give` sets `DROVER_SCRATCH` and adds the text about it to the prompt in one step, so a lane is never told about a folder
  it does not have. It acts only on an `issue-N` or `job-*` checkout next to a `repo.git`. A cloud lane starts from its own
  prompt and gets neither.
- The folder is a sibling of the worktree, so the protection of a worktree covers it by name, and a move into the trash
  stays on one volume.
- A lane may run in a sandbox that allows writes to its worktree and temporary folders only. `lanes` passes the folder in
  `DROVER_SCRATCH` as `additionalRoots` in the session's `_meta`, which the Codex adapter adds to the writable roots. The
  name of the variable lives there for that reason.
- The search for work reads every folder of the part that goes, build output too, and follows no link. What cannot be read
  counts as work. `is_fixture` lets the repositories go that tests leave in Cargo's `target/tmp`, because these have no
  published history and would keep the folder forever. A repository with any remote outside that `tmp` is not one of them.
- Git says where a history lives, not the kind of `.git`. If it is inside the part that goes, all its branches, tags and
  its stash are checked. A linked worktree keeps its history in its own repository, but its submodules keep theirs in its
  administrative folder, which goes at the prune, so these are checked too. So are the submodules without a checkout.
- A linked worktree must be registered at its path and not locked, as `registration` asks of an ordinary worktree. After the
  removal the repository it came from is pruned, which need not be `repo.git`.
- `evict` runs under the drive lock and looks at everything again, takes Cargo's locks of the part that goes, checks the
  five minutes once more under them, and moves that part whole.
- `Eviction::Scratch(None)` is the whole folder and `Eviction::Scratch(Some(dir))` one build output in it. The second counts
  as `Room::Spare`, so a pass that makes room asks again under the lock whether it is still needed.
- An empty folder goes without an event, since every issue leaves one.

## [`crates/checks/src/disk/locks.rs`](../crates/checks/src/disk/locks.rs)

- `checkout_locks` takes every Cargo lock below every `target` directory, at any depth. One that is held, unreadable or not
  a file gives `None`, and so does a directory that cannot be read. Every removal of a checkout or of its output takes
  these locks first.
- The search goes into the output directories of a profile too, because a build script can run Cargo with a target
  directory of its own, such as `target/debug/build/<unit>/out/target`.
- A link in the first two levels gives `None`, because a build may run behind it. Deeper links are ignored: removing one
  never reaches what it points to.

## [`crates/checks/src/disk/activity.rs`](../crates/checks/src/disk/activity.rs)

- `None` means the activity is unknown, and the caller keeps the folder.
- Processes of other users are not known to Drover. On Linux a process belongs to this user when any of its user ids in
  `/proc/<pid>/status` is Drover's effective one. The owner of `/proc/<pid>` is not used, because it is root for a process
  that may not be dumped.
- A process or file descriptor that disappears while it is read counts as gone. Every other error is unknown.
- On Linux the open files of a process that has ended, but was not waited for, belong to root. A process in state `Z` or
  `X` without other threads counts as gone. A process that is just ending gives the same error before its state changes,
  so an unreadable process is read again for about 100 ms before the answer is unknown.
- The first thread of a process can end while others still run. Linux then shows no `cwd` and no open files for the
  process, although another thread may use the folder. A process in state `Z` or `X` is therefore unknown when it has
  other threads or its `Threads` count cannot be read, and so is any process whose `cwd` is missing. `cwd` is read last,
  so that a process that starts to end during the look is noticed.
- `(sd-pam)`, `sshd`, `sshd-session` and `ssh-agent` may not be dumped, so this user can never read them, and most Linux
  sessions have one. `systemd`, the user's service manager, can hold `CAP_WAKE_ALARM`, and the kernel then refuses its
  `cwd` and `exe` to a process without that capability. A running `sudo` keeps this user's real user id but acts as root,
  so it may not be read either, and what it starts belongs to root. A process with such a name, or whose effective user id
  is not Drover's, counts as idle only when every error is a refused permission and nothing that can be read is in the
  folder. Any other error is unknown.

## [`crates/checks/src/disk/old_copies.rs`](../crates/checks/src/disk/old_copies.rs)

- Cargo writes a unit's fingerprint when it builds the unit and never touches it when the unit is fresh. The fingerprints of
  `cargo check` and `cargo clippy` differ only in the results of their dependencies. So neither age nor a newer copy proves
  that a copy is unused. Only what makes Cargo compile it again does: its version left `Cargo.lock`, or a source is newer
  than the unit's `dep-<name>` file, the same comparison Cargo makes. Where Cargo compares checksums, times prove nothing.
- The `dep-<name>` file also lists the files whose times Cargo compares. For a registry or Git package it leaves out the
  package's own sources, also when they are vendored inside the checkout, while rustc's list names them all. So a source
  counts only when both lists have it. Cargo stores a path relative to the package or to the build folder, or an absolute
  one; a source matches when its full path ends with the stored one.
- Only the current form of the `dep-<name>` file without checksums is read (first bytes `01 00 00 00 ff 01`). In any other
  form, cut short, or as a link or a pipe, it proves nothing and times do not count for that unit.
- Cargo skips the times of everything in its home (`registry/src` and `git/checkouts`), also when a path package includes
  a file from there. Only sources inside the checkout count here.
- The file beside a unit's `.json` holds the unit's own result as little-endian hex. The last number of each entry in
  `deps` is the result of the unit it was built with. A unit goes when every unit with such a result goes. A result that no
  unit has proves nothing.
- The package version is the folder name after `registry/src/<index>/` of the crate root, which rustc lists first in its
  dep-info. The folder must carry the name of the unit's own package: any crate can include a file from the registry.
  Path packages have none, so only a changed source counts for them. Nothing proves a Git package unused by itself.
  rustc writes workspace sources relative to the workspace root. In a checkout with several lockfiles, a source must
  have changed under each root where one of the sources exists.
- Every `Cargo.lock` in the checkout is read, also in `target/` and in nested repositories, because a workspace there can
  share the checkout's `target/`. At least one must be outside `target/`. A unit is foreign when no lockfile names its
  package and its sources were not downloaded. A foreign unit and all it was built with stay: the lockfile that decides
  about them is unknown.
- With `--target`, build scripts and proc macros are in `target/debug` and their users in `target/<triple>/debug`, so the
  units of all profiles under `target/` are judged together.
- A fingerprint in an unknown form, without a complete result, or without exactly one `.json` file keeps the whole folder:
  its result is unknown, and another unit may have been built with it. Cargo empties the result before it compiles and
  fills it after. A unit folder without any file in it is skipped: Cargo makes the folders of all units first and writes
  `invoked.timestamp` before it starts rustc, so nothing was ever built there. Interrupted builds leave such folders.
- A `Cargo.lock` that names no package, or lists a dependency it has no package for, is incomplete and keeps the whole
  folder. Otherwise every version it misses would look replaced.
- A source list must be whole before it proves anything. rustc writes one rule per output, each with all sources, then
  one empty rule per source. The rules must agree with the empty ones, and one output must be the list itself. Anything
  else keeps the whole folder. A unit without a list is judged only by what it was built with.
- The hash alone does not make a file part of a copy. The kind of unit in the fingerprint's name decides which folders,
  file names and endings it can have; object files must have one of the two name forms of rustc. Every directory of a copy
  is read to the bottom before it goes. One other entry, or one other file with the hash, keeps the copy.
- The unit that ran a build script (`run-build-script-*`) stays when its `out` directory holds anything. The script chose
  those names, so they prove nothing even when they look like the compiler's. No source list is read from there either.
- A profile belongs to another workspace when a `Cargo.lock` is in any directory from the profile up to and including
  `target/`. The versions in the checkout's own lockfiles say nothing about its copies.
- Lockfiles, fingerprints and source lists are read only when they are regular files. A pipe would block the drive
  forever, and a link can lead to one, so either keeps the whole folder.
- The processes are read before Cargo's locks are taken, because Drover's own open lock files are inside the folder. The
  copies are determined again under the locks.
- The fingerprint moves first. If anything after it cannot be moved, Cargo builds the unit again instead of trusting it.

## [`crates/checks/src/disk/outputs.rs`](../crates/checks/src/disk/outputs.rs)

- The reserve fallback runs only after `incremental` is exhausted. It accepts only individually identifiable
  rustc library outputs, in the flat `<profile>/deps/` layout and in `<profile>/build/<package>/<hash>/out/`
  with a sibling `fingerprint/`. Build script units have no libraries. Dep-info, fingerprints, binaries, links,
  diagnostics, build script products, every `out/` directory itself and every unrecognized file are kept.
- A dep-info line names `target: inputs`. A file is an output only when a rule's whole left side equals an
  accepted target and lists inputs. Accepted targets are the file's absolute path, as walked or canonicalized,
  or its path relative to the checkout root, where Cargo runs rustc. rustc writes an empty rule for every
  input it read, such as an `include_bytes!` file, so an empty rule or any mention among inputs marks a
  compiler input. Dep-info escapes spaces, colons and other characters, and an escaped target is never
  guessed at.
- A recognized library stays open with the metadata it had when judged. It counts as unchanged only with the
  same identity, a single link, the same length and modification time, and the library header still at the
  start of the open file. An in-place rewrite keeps the identity but not the rest, so it is kept.
- Every file and directory is judged against the work directory, never a directory found inside the cache.
  Every directory from the file up to the work root must still be a real directory on the work volume, owned
  by the work root's owner, with the profile lock held, and the work root must be the very directory pinned
  when the batch began. A mount, a foreign directory, or a checkout, repository directory or work root replaced
  by a symlink, even one to the same locked tree, never qualifies. A nested `out/` on another volume or owner
  never becomes its own reference.
- A name can be swapped between any check and the unlink. Removal moves the candidate atomically into a fresh
  owner-only private directory directly under the work root, proves the moved object is the unchanged
  verified file and unlinks only that private name. The checkout and every ancestor through the work root are
  validated right before and right after the move. Anything else is put back with a hard link, which never
  replaces a file that took the original name meanwhile. In that case the moved object stays in the private
  directory for a person to inspect.
- Once the private name is unlinked the library is gone. A private directory that cannot be removed
  afterwards neither aborts the batch nor drops the removal from the count.
- A directory with links or unreadable entries is skipped. The first directory or removal that cannot be
  proven safe aborts the whole batch and the pass, whatever the directory order, and the count of earlier
  removals is kept.

## [`crates/checks/src/worktree/manager.rs`](../crates/checks/src/worktree/manager.rs)

- `WorktreeManager::prepare_for_lane` — A drive must check for live users before recovering a broken checkout. Return any recovery path.

- `WorktreeManager::run_checks` — Run `check_cmd` in `cwd` with `env` added. Whether it passed, and its output tail.

- `WorktreeManager::run_checks_limited` — The same within `Bounds`: a time limit, and a `stop` that ends the command with `TERM` when it turns true. The error is then `Stopped`. The default ignores the bounds. The error is a `HostFault` when Gatekeeper itself exits with 2, names a full disk or open-file table, and had no failed gate before.

- `WorktreeManager::confirm_base` — Makes sure `origin/<integration>` resolves in `cwd` before a command or the ratchet part
  compares with it, with one fetch if it does not. The lookups and the fetch together end at the limit of `Bounds`, or
  after 2 minutes, and when `stop` turns true. An error is a host error, never a failed check. Default: nothing to confirm.

- `BaseMissing` — The error of `confirm_base` when the ref is not there and the fetch did not bring it back, or the time ran
  out first, be it the limit of `Bounds` or the 2 minutes. A check ends with it as `checks-error` and skips no runner.

- `Bounds::after` — Runs `first` within the bounds and returns them with the time it left. It is a timeout when none is left.

- `WorktreeManager::prepare_job` — The worktree scheduled job `job` runs in: its own `job-<job>` directory at `origin/<integration>`.

- `WorktreeManager::branch_facts` — `BranchFacts` for each open PR head, keyed by head SHA. Default: none known.

- `WorktreeManager::heads_merge_cleanly` — Return true only when these exact commits are known to merge cleanly without
  touching a checkout, or to conflict only in `resolve_files` of a repo that sets `resolve_cmd`.

- `WorktreeManager::law_list_change` — `[law]` gate list diff between the merge base and commit `head`, read from the commits and not from a checkout. An error holds the merge. Default: no change, for test managers without git.

**`WorktreeManager::ratchet_lab`**

The base and head trees the `ratchet` check part measures a PR with, its head checked out at `cwd`.
Default: none, so the part applies its rules to no measured rows.

- `WorktreeManager::update` — Merge `origin/<integration>` into the PR branch at `head` and push it. Default: nothing to do.

- `WorktreeManager::update_prepared` — Update a checkout that drive already prepared, with the original hook for custom managers.

- `WorktreeManager::remote_head` — The commit remote branch `branch` points at, or `None` when it does not exist. Default: none.

- `WorktreeManager::changed_lines` — Added plus removed lines of `head` since its merge base with the integration branch, without lockfiles. Default: not known, so the size limit of a bundle does not apply.

- `WorktreeManager::batch_tree` — Scratch worktree operations for `batch_max`. Default: none, so every PR is checked alone.

- `WorktreeManager::issue_worktree` — Existing local worktree path for `issue`, if known, without running git or network commands.

- `WorktreeManager::delete_branch` — Delete remote branch `branch`. A branch that is already gone is fine. Default: nothing to do.

- `WorktreeManager::checked_out_head` — Current `HEAD` commit SHA in `cwd`, if verifiable. Default: `None` for non-git test managers.

- `WorktreeManager::checked_out_branch` — Local branch at publication time. A detached Git HEAD has an empty branch name.

- `WorktreeManager::is_dirty` — Whether worktree `cwd` has uncommitted changes, if verifiable. Default: `None` for non-git test managers.

- `WorktreeManager::checkout_within` — The commit, the branch and the uncommitted changes of `cwd` as one `Checkout`, read within `Bounds`. The time limit covers all its Git commands together, and a stop or the limit also ends the filters and hooks they run. The default reads `checked_out_head`, `checked_out_branch` and `is_dirty`, names no files in `Checkout::edited` and ignores the bounds.

## [`crates/queue/src/drive/checks/outdated.rs`](../crates/queue/src/drive/checks/outdated.rs)

- `HeadWatch` reads the PR on a thread of its own, so a slow host never delays the end of a check or its time limit. The
  thread ends when the `HeadWatch` is dropped.
- Each look reads the PR with `RepoHost::get_pr_fresh`, so a cached answer can neither hide a change nor make one up.
- A failed lookup, an answer with another PR number and an empty head are not a change. Only another head, another text
  or a state other than open is.
- Before a failed check is repeated, the PR, the queue and the checkout are each looked at on their own. One that cannot
  be read is no change and does not hide a change in the others. With no change seen, the check is repeated.
- Uncommitted edits at the same commit and branch do not make a failed check stale. They only end its repeats, because a
  repeat would run on other files, and the failure stands. `Remote::note` and `Rounds::note` return `false` for this.
- `Outdated::now` is `None` when the host could not be read at that look. The `checks-stale` event then has `null` as
  `new_head_sha` and `pr_state`.
- A check that already has its result still has to pass `Check::settle`. `Settled::Fits` holds the drive lock until the
  result is stored. `Settled::Stale` has the PR as it is now.
- `Check::settle` takes the result, since uncommitted edits make only a passed check stale. `Outdated::files` names them.
  Another commit or branch in the checkout makes both stale.
- A manual drive has no `HeadWatch` and holds the drive lock already. `Check::repeats` and `Check::publish_inline` look at
  the checkout there with the same rules. The PR and the queue are not compared again, except by `Store::queue_check_refusal`.
- `Check::settle` first looks at the commit, branch and uncommitted changes of the checkout, without the drive lock. A
  look may take at most `CHECKOUT_LIMIT` (5 minutes).
- A look counts only when the drive lock is free right after it. Otherwise the worker waits for the lock, lets it go and
  looks again, so an edit during the wait gives no verdict and a slow Git filter never holds the lock.
- Under the lock it compares the settings, the PR and the queue. It reads the PR with `RepoHost::get_pr_fresh`, so a
  cached answer cannot hide a push. A failed read is an error, never a verdict.
- A change `HeadWatch` sees ends the look and the wait for the lock. It also counts more than any error after it, such as
  a host that stops answering: the result is `Stale`.

## [`crates/base/src/process.rs`](../crates/base/src/process.rs)

- `is_host_fault` looks at the error codes `ENOSPC`, `EDQUOT`, `EMFILE` and `ENFILE` in the chain of an error, and at
  `HostFault`. Text decides only for what git or Gatekeeper says about itself, never for the output of a check.
- A check, a ratchet measure or another command that can be stopped gets `TERM` for its whole process group at a stop
  and at its time limit. A measure gets it also when nothing can stop it, as in a batch. The group has 30 seconds to end
  before `KILL`, even when its first process ends at once: a shell dies on `TERM` while the script it started still
  cleans up.
- `KILL` goes to the whole group, and to its first process wherever that has moved, before Drover waits for that process. One signal can miss a process that is being
  forked at that moment, so Drover sends it again until it sees nothing of the group at work, for at most 5 seconds. Then
  it waits for the first process, also after a normal exit, and looks whether the group is gone, each for at most 5
  seconds. Until that first wait the system gives the number of the group to nobody else. After it, Drover sends nothing
  to that number.
- What Drover can not see is not taken for an end. A process it can not read, for example because no file can be opened,
  counts as still at work, so the grace time goes on. If the look at the first process itself fails, its number may be
  somebody else's: Drover sends no further signal, and the run is `Unsettled`. A process that only stopped for a debugger
  has not ended.
- No system shows a whole group in one moment. Linux shows `/proc` one process at a time, and macOS also goes through the
  group one by one when it is asked for it, so a worker that hands over to a new process can slip through a look. The
  grace time therefore ends early only after two looks in a row that found nothing at work, and on Linux during which no
  process ended whose group Drover had not read. This makes a miss very unlikely, not impossible.
- When such a process ends during a look, the look goes through the list again, up to 5 times in all. It reads only the
  processes it does not know yet, so a worker that took over is found, and the many short processes of a busy machine do
  not use up the grace time.
- Two things are taken for granted: Drover was not started with `SIGCHLD` ignored, as every command would then fail, and
  on Linux `/proc` shows every process, under the numbers that Drover itself uses. Drover does not use a `/proc` that
  belongs to another number space, as in a container that shows the one of its host, or that is mounted with `hidepid`.
  Each command then takes 5 seconds longer, and one that is stopped uses its whole 30 seconds as well.
- Without `/proc`, as on macOS, Drover asks with a signal that does nothing. The answer "not allowed" means that only ended
  processes are left, or only ones of another user, which Drover may not signal. It takes the grace time as over then.
  Such a process gets no signal in either case. If its group is still there after the last wait, the run is `Unsettled`.
- The 30 and 5 seconds are looked at between two looks. A look that has begun is finished, so on a machine with very many
  processes each of these times can be longer by one look.
- A process group that is still there after `KILL` is the error `Unsettled`, after a normal exit too. So is a command
  whose own process does not end. It takes the place of the result, `TimedOut` or `Stopped`, so such a run never passes
  or fails a check.
- A process that left the group can hold the output open after the command ended. The stop and the time limit end that
  wait too. Drover does not end such a process, but it closes its own end of both output pipes, so nothing more is read
  or kept in memory, and the next write of that process fails.
- A `Limit` is the time a command may run and the waiting that may be added to it. While the file in `DROVER_CHECK_WAITING`
  exists, the time stands still, until the waiting is used up. A plain `Duration` allows as much waiting as time.
- All commands under one `Clock` share its time and its waiting. Give each of them `Clock::left()`: a wait in one command
  leaves less waiting for the next, so together they end after at most twice the limit.
- `run_last_lines` is for a program whose output only explains its exit code. Its stdout is discarded and its stderr is
  read to the end, but no more than the last `keep` bytes stay in memory. A line whose start was dropped is dropped whole.
- `run_group_stdout_until` returns all of stdout and, of stderr, only the whole lines in its last `keep` bytes.
- `last_words` is the end of a failed command's stderr and stdout for an error text. Its `mask` gets each stream whole,
  so a cut never leaves half of a value that the mask would have found.
- `login_shell` is the shell of a repo's check and of a ratchet measure. Its `outer` script must end with `LOGIN`.
  It sets `CARGO_CACHE_RUSTC_INFO=0` unless `env` has it, so an error that Cargo saved in `target/.rustc_info.json`
  decides no check and no measure. A lane gets the same value, so it saves none.
- `call_until` runs `work` on a thread of its own and stops waiting for it at a stop or at the time limit. A thread cannot
  be ended from outside: work given up on goes on until it ends by itself, and its result is dropped. Such work must
  only read and hold no lock.
- `go_on` is the error `Stopped` once `stop` is true. `unless_stopped` passes that error and `Unsettled` on as `Err` and
  hands back any other one, for a caller that collects errors.

## [`crates/base/src/process/running.rs`](../crates/base/src/process/running.rs)

- Every check, `resolve_cmd`, ratchet measure and remote plan (`gatekeeper list`) in a Git checkout has a folder in
  `drover-checks/` of the checkout's Git folder while it runs. `Running` removes it at the end, so a folder that stays belongs to a run whose Drover died.
- `Running::begin` names the folder after the Drover that owns the run and when that Drover began, before anything
  starts. The `RECORD` lines at the start of the script add the process group and when it began. They run before the login
  profile, so a profile that hangs is found too. The script must lead
  its own process group. If the record can not be written, the shell ends before the check, and `Running::started` is an
  error.
- If a Drover died before the record was there, the next one renames the folder. The shell then can not write its record,
  so its check never starts. A folder that ends in `.over` has no owner any more.
- `Running::keep` adds the files of a check that outlives its Drover: `note` (what the check is for), `out`, `err`, `code`
  (the exit code, written by the shell of the check) and `scratch` (temporary folders to remove after it). Only
  `Keep` in `crates/checks/src/worktree/kept.rs` uses it, for the first run of a single PR's check on this host. The script
  must begin with `KEEP` and `RECORD` and end with `KEPT_LOGIN`. A check that got `TERM` writes no code, so what a
  shutdown cut off never counts as failed.
- The folder of a kept check stays until its `Running` is dropped, which is after its result was saved. A repeat of failed
  gates drops it first, because the repeat replaces the Gatekeeper report.
- `end_leftovers` gives each note of a lost check to `wanted`. A wanted one that still runs, or that has a code, gets this
  Drover as its owner in the file `owner` and comes back in `taken`. The folder keeps its name, because the check knows it
  as `DROVER_CHECK_WAITING`. Every other one is ended.
- `Running::finish` waits for a check that was taken back. Its error is `Stopped` when the check ended without a code, and
  `Left` when `leave` is true. The caller must then call `Running::leave`: a drop would mark the check for its end.
- `end_leftovers` looks through the folders of all checkouts. It does not ask the slots or leases, because the locks of a
  dead Drover are free while its check still runs and holds the lease.
- A check is left behind only when `ps` succeeds, every line it gives is whole, with a complete start time, and the
  Drover that started the check is not among them. If `ps` fails or gives only a part, a folder or
  record can not be read, a cut record belongs to something that still runs, or the group is still there after `KILL`,
  nothing is forgotten: the folder stays, `begin` fails with `Unsettled`, and `end_leftovers` names the repo in
  `unsettled`. Drover then holds the checks of that repo and looks again at the next drive. No PR fails for it.
- `end_leftovers` and `begin` rename the folder to `.over` before they end a group. If that fails, the next look still
  knows the group, also when its first process is gone by then.
- `settle_checkout` does the same look for one checkout and starts nothing. Call it before a reset of a checkout in which
  a command could not be ended.
- `Running` keeps the folder, as `.over`, when the group of its own run is still there at the end. `drover serve` looks at
  every drive, not only at its first, so it finds such a group without a free slot or lease.
- The group can outlive its first process. It then still belongs to the check while something holds the `alive` pipe open,
  which everything the check starts inherits as descriptor 7. A process that closes it is not found once the first
  process is gone, unless the folder is `.over`. A process number that another process has at that look is left alone.
  Drover looks once, before it renames the folder and sends `TERM`. If the group ends after that and its number is given
  away, `TERM` or the later `KILL` can hit the wrong group. For an `.over` folder a group without its first process is taken
  for the old one, so there a group that got the number and lost its own first process can be hit too.

## [`crates/queue/src/drive/batch.rs`](../crates/queue/src/drive/batch.rs)

- A pass belongs to the exact commit the check ran on. It is recorded on the batch commit and on no member head,
  and it is void once the integration branch or any member's PR, head, verdict, ask or blocker changes.
- The merge grant is asked for every member, with that member's verdicts carried from its reviewed head to the
  batch commit. One missing or failed verdict refuses the whole batch.
- The batch row is saved before each outside effect: with its PR number before the merge, and with every member's
  `merged` event in the transaction that ends the landing. A restart asks the host whether the batch PR merged
  before it does anything else.
- A dissolved batch that had passed its check is kept until its PR and branch are retired. If the host merged it after all, its
  members are finished as landed.
- Finishing a member on the host repeats until it works. It never blocks the next batch.
- While a batch needs a check or pauses after a host error, no other PR of the repo gets a check runner. The batch
  itself only ever takes a `local` slot.
- Errors of a check and of a landing step share one count, pause and limit. At the limit the batch dissolves and its
  members go alone, but never before the host was asked whether the batch PR merged.
- `Batch::merge_sent` is the Unix time of the first merge request, saved before it is sent. While it is set and the
  batch is active, that merge may still be running: the batch keeps the check worker, and only a merged or closed PR,
  a refusal by the host or the time limit ends the wait. Errors do not count towards `MAX_ERRORS` then. A refusal
  counts only after the host was asked whether the PR merged, since a host also refuses a PR that an earlier request
  merged.
- `Batch::merge_refused` is the refusal, saved before that question. While it is set the merge is never sent again. If
  the question fails, only the question is repeated. At the time limit the batch dissolves with the refusal as reason.
- `Batch::merge_stale` is the reason why a sent merge must not be sent again: the integration branch, a member or the
  batch PR changed. Every tick checks for this, also in a pause, and so does the lookup after an accepted merge. A
  failed lookup never hides a change: the other tests still run, and a change found by any of them is saved. Once set it
  is never cleared, so an undone change or a restart does not allow another request. Only a merged or closed PR or the
  time limit ends the wait then.
- Only planning a batch moves its members to `Checking`. A later wait message changes the message and never the stage, so
  a member that left `Checking` meanwhile stays unfit to merge.
- Whether a batch is paused (`Batch::retry_at`) is decided once at the start of a tick for all batches of the repo,
  before any host lookup or cleanup of another batch. A tick that starts in the pause sends no merge, and a busy answer
  to a merge always starts a new pause.
- `Batch::integration` is the integration branch at the time the batch was planned. It never changes, also when the
  configuration does. A batch stored by an older version has none and takes the configured branch when it is first read.
- `Batch::target` is the only PR number, head, branch and base a batch may merge. A batch PR in state `merged` lands the
  members only when all four match and the PR is in the same repo, also after an accepted merge, after a restart and
  while a dissolved batch is retired. The open PR must match too, in a lookup made after all other gates and right before
  every merge request. No host API accepts an expected base, so the check after the merge covers the time in between.
- A PR body published while a batch forms is the body every later step of that turn uses, so a PR left out of the batch
  is checked with it.
- A host error never counts as a failed check. Exit codes of a killed process, a missing worktree, and full-disk or
  missing gate log lines in the output are host errors.
- `WorkflowState::batch_mark` holds for one head: that head is checked alone, and `failed` also asks for a fix
  round. The fix round clears `failed`. A mark with `base` ends once the integration branch leaves that commit. A mark
  with neither `why` nor `failed` was written before #340 and is ignored, so the PR is decided again.
- `WorkflowState::taken_out` holds for every head until it is `sent`: an issue left the bundle, but the PR may still have
  its change. No verdict counts until then and the next step is a fix round. Starting a fix or impl lane, whose prompt
  names the issue, sets `sent`. Only `drover triage unbundle` writes the mark, and a drive pass that loaded the entry
  earlier can't remove it.
- `guard = "pr"` rows are measured by the check worker, never while the batch forms. Every guarded member must pass at
  its own head before the first check, and every commit that counts as passed must pass them against `Batch::base`. A
  host error before that point leaves the members unmeasured.
- `QueueEntry::batch` and `QueueEntry::checks_alone` are filled in the status only and are never stored. Other readers
  of the queue get `None`.
- `WorkflowState::failed_input` that matches the PR's head puts the check before the review, also with `batch_max` on,
  and keeps the PR out of batches. A review first would leave stage `Fix`, which is what allows an unchanged recheck.
  `recheck_due` is set when a new check of that input starts and goes away with the next result. Until then the failure
  on the host does not count, whatever `QueueEntry::waiting` shows.
- `WorkflowState::checked_input` is what the `drover/checks` status on the host was made for. In every stage a status at
  that head counts only while the PR and `check_cmd` still match it. A result that cannot be saved is not posted. If the
  entry changes while the status is being posted, only `checked_input` is saved.
- `QueueEntry::round` is the only count `max_rounds` is compared with. `WorkflowState::review_rounds` holds the rounds it
  leaves out. A failed review or second review adds one to `free` at once, and a fix round Drover starts at the same head
  moves it to `round`, so one failed review is never two rounds. A review or second review that ends without a verdict
  adds one to `free` under a claim, and to `round` otherwise. A round the owner grants moves back to `free`.
  `granted` counts those alone, so `fix_rounds()` is what an ask shows. It misses rounds granted before the field existed.
- `WorkflowState::host_errors` counts the host errors in a row at one PR head. A check result or an answered ask of Drover
  clears it, and another head starts at one.
- `ReviewRounds::fix` is the fix round a lane was last started for. When Drover stops that lane for a stall or to change
  its account, `interrupted` makes the next lane at the same head go on with the same round and reason, also in the last
  round. The respawn limit still ends repeated stalls. A new head, another stage or a claim ends this. A new holder of
  the claim clears `fix`, also when the claim ends again before Drover starts the next lane, and a drive pass that loaded
  the entry earlier can't bring it back: a lane start from that pass is refused, and the lane is closed if it already
  runs. Pending host CI leaves such an entry in `Fix`.
- `FixRound::reason` is why the round began. Whether the next lane goes on with uncommitted edits, publishes local commits
  or starts from a clean checkout follows from the checkout each time, and is never kept.
- A fix lane Drover stops gets a `lane-ended` event in the transaction that saves the entry without its lane. The
  recovery of local edits and of an unfinished merge needs that event after the lane's `spawn-fix`, which every fix lane
  on this host has, also one that rebases after a failed merge. A fix on a cloud VM has other events, because it never
  works in that checkout. `Store::conflict_attempt` counts the lanes Drover stopped and
  started again in one round as one lane, so the conflict that began the round is still found.
- `WorkflowState::stopping` says why Drover closes the tracked lane. It is saved before Shed is asked, and stays until the
  lane is gone. What follows, such as a respawn, a new account or an ask, comes from it and not from how the lane
  ended, also when Shed killed the lane but could not remove it, or no longer lists it.
- A lane that started but got no work, because its first prompt failed or its issue changed meanwhile, is closed at once.
  If Shed cannot close it, `Store::queue_track_unused` keeps it as the lane of its issue, with a `lane-unclosed` event.
  Later drives close it, and then the issue goes back to the stage it had. If the issue left the queue or has another
  lane, the lane is kept in the `unused_lanes` table instead, also when the issue is dequeued later. An issue that is
  queued again tracks its lane again, so no new lane starts beside it.
- Such a lane holds its build slot, the `serial` locks and a place in `max_in_flight` from the moment it could not be
  closed, also when the drive then ends with an error. The drive that closes it frees the build slot at once.
- A `drive-error` event holds the error without the `private_names` of its repo.
- A lane is only closed for a stall or an account change after `WorkflowState::stopping` was saved. If that save is
  refused, for example after a forced claim, the lane goes on and the next drive decides again.
- `Closing::close` returns `None` while a lane may still run: Shed failed to close it. The entry keeps the lane. A lane Shed
  no longer knows counts as closed.
- `Closing::close_untracked` does the same for an idle lane of a paused repo that no entry tracks. A failed close is kept
  on the lane's issue if that has no other lane, and always as one `cloud-unclosed` event, so later tries do not look at
  the lane again.
- `Store::queue_end_lane` saves how a review or second review ended. In one transaction it takes over the claim the issue
  has at that moment, so a claim or an unclaim after the drive read the queue loses no round. If the issue was
  parked since, or its lane or PR head changed, nothing is saved or posted on the issue and the drive report says so.
- Before Drover uses a review or second review, it reads the PR from the host again, past any cache. The result is
  dropped if the head is not the reviewed one, if the PR was closed, or if the queue no longer knows the reviewed PR and
  head, as after another PR took its place. The lane then ends with a `lane-ended` event that has the `stage`, the reason
  in `note`, the `pr`, the reviewed `head_sha` and, after a push, the `new_head_sha`. It adds no round, verdict or
  comment. If the host does not answer, the lane and its result are kept for the next tick, and the lane does not count
  as stalled.
- `review-comment-failed` says the host refused a comment with the text of a saved review or second review. It has the
  `stage`, the `head_sha` and the reason in `comment_error`.
- `QueueEntry::all_rounds` is `round` plus `free`, and is the `round` of an issue in the API's issue list. The next
  review's number, `QueueEntry::review_round`, is one more. Adopting a different PR starts both over.
- `WorkflowState::failed_check` holds the gates the last official check of one PR failed and how many fix rounds in a row
  failed it. Its `tests` holds, by gate, the failed tests of the gates in `whole_suite_gates`, and stays empty without
  `light_fix_checks`. A gate whose log named no test has no entry. A pass clears it, another PR starts over, and a round
  counts once however often its check is repeated.
- `failed_gates` on `checks-fail` and `batch-checks-fail` comes from the Gatekeeper report of that run only. The old
  report is removed before each run. A missing or unreadable report, or a failure outside the gates such as a ratchet,
  gives an empty list and never changes the result.
- Batch branches and PRs titled `MERGED via #` are never adopted, and are not listed as external PRs.

- `Batch::good` and `Batch::bad` count members from the front: the first `good` passed together, the first `bad`
  failed together.

**`BatchTree`**

- `BatchTree::base` — The integration branch's current commit on the host, fetched and present locally.
- `BatchTree::checkout` — Resets the scratch worktree. Ignored build output is kept, everything else is dropped.
- `BatchTree::premerge_checkout` — Like `checkout`, in a scratch worktree of its own, because a batch check may still run in
  the other one. It first ends what a Drover that is gone left running there.
- `BatchTree::merge` — `None`: the head conflicts, or the checkout already holds it.
- `BatchTree::push` — Refuses to move a branch that exists at another commit.
- `BatchTree::landed` — Whether the integration branch took the exact tree of the commit after `base`.

## [`crates/queue/src/drive/stuck_merge.rs`](../crates/queue/src/drive/stuck_merge.rs)

- `WorkflowState::merge_retry` counts for one PR and head. An update Drover makes at that head moves it
  to the new head with its count; at any other head it is ignored.
- `unconfirmed` keeps `pending_merge`, so a merge that lands late is still credited to Drover. Before anything else
  is sent, the PR is read from the host again.
- `refresh` turns the next merge decision into the ordinary update, which owns the checks for local edits, conflicts
  and fix rounds. A failed update clears it and is named in the reason.
- `fix` means that `premerge_cmd` failed for this PR at this head. The next decision is then a fix round, which clears it.
- A PR known to conflict is never sent to the host again. If its update fails too, the tries still run out.
- `MergeDeferred` from a host means "may still be running", `MergeRefused` means "nothing was merged". Every adapter
  returns `MergeDeferred` for a timeout, a rate limit, a server error and a success reply that does not confirm the merge.

## [`crates/queue/src/drive/premerge.rs`](../crates/queue/src/drive/premerge.rs)

- `premerge_cmd` judges the tree a merge would create. A result counts only if the integration branch is at the same commit
  before and after the run, a failure too.
- Every outcome except a pass on the current base leaves the PR unmerged. A run without a result (time limit, signal,
  exit 126 or 127, a host fault) never blames the PR. A run that Drover stopped at shutdown counts as nothing.
- A run without a result while an earlier merge request is unconfirmed keeps `pending_merge`, as for `MergeDeferred`.
- It runs before every merge request, a repeated one too. A repeated request for a batch that fails it is not sent, and the
  batch is not dissolved, because the first request may still land.
- It gets the wrappers of a lane with the role `check`, not a permit. A wrapper that ends without a result prints
  `heavy::commands::NO_RESULT`, and a run that fails with that text in its output gave no result.
- It never sets a check status or a verdict, and it runs before the last look at the queue entry, so a change made while it
  ran still stops the merge.
- For a batch, the parts tried to find the PR that breaks it never passed `drover/checks`, so none of them lands. The batch
  is dissolved first and the PR is marked after that.
## [`crates/queue/src/drive/lane_error.rs`](../crates/queue/src/drive/lane_error.rs)

- An error from preparing a checkout or starting a lane is held on its issue in `WorkflowState::lane_errors`, one entry
  for each step, and the pass goes on. Only a `RepoWide` error is returned, which ends the pass. Wrap an error with
  `repo_wide` where it arises when it concerns every issue of the repo, such as a store error or a failed lane listing.
- An update of a PR prepares its checkout the same way. Only what fails after that is an `update-failed`.
- `paused` names the newest error until its `retry_at`. Everything that starts a lane, a check, an update or a batch must
  respect it. A merge does not.
- A `Deferred` error means that a live lane uses the checkout. It only sets the waiting reason.
- `Store::queue_save_lane_error` saves the errors, the waiting reason and the event in one transaction, and only while
  the issue still has the same stage, lane, PR, branch and head. The event is written for the first failure of a row.
- `DriveReport::lane_failed` keeps the `drive-error` alert of the repo active. It is read from the stored rows at the end
  of the pass, so a full in-flight cap does not clear it.
- `MayRun` marks a start without a clear answer from Shed. Its places count as taken for the rest of the pass. A lane
  that is known and could not be closed is `StillOpen`, and `drive/unused.rs` keeps it on record.

## [`crates/queue/src/drive/empty_pr.rs`](../crates/queue/src/drive/empty_pr.rs)

- A PR is empty when merging its head gives exactly the tree of the integration branch
  (`WorktreeManager::nothing_left`). This also holds before the PR is
  updated. A conflict is not empty, and a comparison that fails changes nothing. The comparison is an error when the
  fetch before it fails: refs from an earlier fetch are never used.
- A merge of the current head already sent to the host (`pending_merge`) is never called empty: the work can be on the
  integration branch because that merge landed.
- An action that the checkout repair changed (unpublished commits, local edits, an interrupted merge) is not stopped,
  except a fix lane for the edits a check left: an empty PR with such edits is held like any other with unpublished work.
  The ask and the close also check the checkout themselves: unpublished work prevents both, for an open and for an
  already closed PR. Before the ask it also holds the planned action, except another owner ask. Commits of the PR head
  count as published, also after the host deleted the branch.
- `WorkflowState::empty_pr` holds the PR, the head and the linked issue (or none) the ask was about, and `base`, the tip
  of the integration branch at that time. `close` is set only by one of the two closing answers, in the transaction that
  saves the answer. Adopting another PR or head removes it. The next drive does the closing, for an open and for an
  already closed PR only if the entry still tracks that PR, the head, the target, the repo and the linked issue are the
  same, and the PR is still empty. Otherwise the answer is dropped, the drive's copy of the PR is replaced, and the entry
  waits for the next drive. The row is read again right before each change on the host.
- A PR or its issue is closed as done, and bundled issues are settled, only while the integration branch stands at
  `base`. Drover does not try to follow work that was edited, moved or reverted since. For an open PR the answer is
  dropped, and the next drive asks again. For a closed PR that is still empty the same drive opens the new ask, since no
  later step asks about a closed PR and a new impl lane would do the work again. An answer without `base` is treated the
  same way, for both closing answers.
- `WorkflowState::left_branch` names the branch of a PR closed to start over. No new impl branch gets that name. The new
  name is reserved when the PR is closed, and the first impl lane starts only if its checkout has no commit that
  `origin/<integration>` does not have.
- The PR is closed first, then the issue, then the row is saved. Each step can run again after a crash or a failed request.

## [`crates/queue/src/drive/merge_turn.rs`](../crates/queue/src/drive/merge_turn.rs)

- `WorkflowState::merge_turn` has a place in line and the time it was taken. A new place is always later than every other
  in the repo, and only the time counts for `merge_turn_secs`. It is taken when an update replaces a head whose check
  passed, and when a ready merge is held.
- It only delays merges. It never lets a PR merge without a passing check and review at its exact head.
- A fix round, a new impl lane, a failed check at the PR's current head (also while a lane still works), an owner ask
  about the PR, a merge, and a detached or different PR clear it. Clearing reads and writes the row in one transaction,
  and only while it still has the same PR, branch and head.
- Every new ask for an issue clears it in the transaction that opens the ask, whoever opens it, so a quick answer does
  not keep the place. A drive save that loaded the row before that (`ExpectedPrState`) does not bring it back.
- Recording findings (`record_findings`) or a conflict (`WorkflowState::conflicted`) clears it in the same save, so a push
  before the next decision does not keep it. A correction of only the PR body keeps it.
- A PR holds others only while the host shows it open, ready, from the same repo, without a conflict and with the
  integration branch as its target. A PR that cannot be looked up holds nobody.
- A place older than `merge_turn_secs` holds nobody, but its PR still goes before later ones.
- A PR holds others only while its `waiting` text is one of the known waits that end by themselves (`MOVING`). Any other
  text, also a new one, holds nobody, so a stuck PR cannot stop the repo.
- A PR whose last update for a merge retry failed (`MergeRetry::update_error`) at the head the host shows now holds nobody,
  whatever it waits for, until an update works or its head changes. The stored head does not count: it stays the older
  one while a new push waits for host CI.
- A PR in `queued` holds others like one in `checking`, `review` or `verify`. An answered ask puts it back there, and it
  stays there while its merge is tried again.
- A merge of the current head already sent to the host (`pending_merge`) is never held, so its result is looked up as
  before. One of an older head does not count.
- With `merge_turn_secs = 0` or batches on, a stored place changes nothing, also not the order of the checks.

## [`crates/queue/src/drive/repair.rs`](../crates/queue/src/drive/repair.rs)

- A fix lane can exit in the middle of merging the integration branch. Only a known, interrupted Drover
  attempt is reconstructed. The ordinary fix path still owns the checkout and the round.
- Preparation may move a clean checkout to the published head, so ownership and local work are checked
  first. An editor may take the checkout after routing, and an update resets the branch, so it is checked
  again right before the update.
- No live lane may work on the issue or inside its checkout. An unavailable lane list fails closed.
- Edits outside the recorded conflict are listed in `UpdateConflict::extra` and in the `conflict-resumed` event.
  They are never changed here. Dispatch accepts the listed files or fewer. An edit that arrives later is
  recorded in a new `conflict-resumed` event before a lane starts, so the lane is always told about it.
- `Unresumable` marks a merge or history that cannot be verified, or a PR head that moved after the merge started.
  Only a person can move it on, so it opens an owner ask. Lane, store and preparation errors, and a queue entry
  that changed during the drive, can clear by themselves and only wait.
- A pending merge goes to recovery before any action that needs the checkout: fix, checks, review or verification.
  Otherwise a moved head that already contains the integration tip would be refused on every drive with no ask.
  A merge of the PR on the host does not need the checkout and is not held back.
- An owner ask that is due stays an ask when the checkout blocks the update. It then includes the blocking reason.

## [`crates/queue/src/drive/repair/dirty.rs`](../crates/queue/src/drive/repair/dirty.rs)

- A published fix may have local edits but no merge in progress. Only a registered, ended attempt at this
  exact head can return to a fix lane, and the checkout is never edited here.
- Edits in a checkout whose last user was a check need no ended fix. The issue is in stage `Checking`, or in `Queued` after
  an owner answer with no lane since the check (`Store::checked_after_lanes`). They go to a fix lane whose reason starts
  with `SETTLE` and names the files. If the PR, head, branch or index does not fit, or a Git operation is pending, the owner
  is asked instead. A live lane in the checkout only waits.
- If a `SETTLE` lane ended and its edits still block checks, review or an update, the owner is asked. The same holds when
  the next step is another fix lane, also if the lane pushed nothing. A lane that Drover stopped (`reason` in its
  `lane-ended` event) is resumed instead, and so are the edits after the owner granted a round
  (`Store::answered_after_lanes`).
- An owner ask for another reason, such as no round left, also names the uncommitted files and keeps its options.
- Older spawn events have no head. They are accepted only while the queue still records this head as failed
  and the last findings or the original conflict identify the same head.
- The checkout is validated before any Git command that can run repository configuration (`git status` runs
  `core.fsmonitor`). A missing `.git` in an existing directory is a broken checkout, and nothing at all at the
  path is a missing one. No Git command runs in a broken checkout.
- A recognized broken pointer goes to the save-and-rebuild repair, which backs up the checkout, pins the tip
  and waits for the checkout to be idle. A lone pending merge goes to interrupted-merge recovery. Any other
  pending operation (cherry-pick, revert, rebase, sequencer, bisect or index lock) blocks, also alongside a
  merge, since merge recovery would carry it along.
- Interrupted-merge recovery rebuilds a merge only from a recorded conflict. An in-place recovery lane starts
  from local edits instead, so a merge it leaves behind cannot be verified and the issue waits.
- After the owner answers an interrupted-merge ask, a checkout that still blocks the PR opens the ask again with
  the reason, until a new lane starts or the issue is requeued. A live lane in the checkout only waits.
- A fix lane that resumed an interrupted merge may push it and leave edits uncommitted. Its push moves the PR head, so
  the edits no longer match a known fix and cannot return to a lane. When they block an update, checks or review, the
  owner is asked and the files are named, whether they were there before the lane or not.
- A checkout that is gone entirely is rebuilt from local `branch` in the bare mirror, which resets it, so that
  branch must not hold commits no remote has.
- A clean checkout may still have a live editor or local commits, on its branch or a detached `HEAD`. Normal
  preparation would move it to the published head, so it waits.
- Clean local commits return to a fix lane that verifies and pushes them when they sit on the PR branch, descend
  from the published PR head and are no newer than the end of the issue's last impl or fix lane. A commit made
  later has another author, so it waits. At most three such lanes start for one PR head, within the round limit.
  This check also runs before checks, reviews, verification and merges, which would otherwise ignore the commits.
- Every fix or update dispatch against the checkout passes the same ownership checks, whatever stage queued
  it and whatever host signal (behind, unmergeable) triggered it. The checks run before preparation and again
  right before the update or fix uses the checkout: no live editor, pending Git operation, or commit no remote
  has (on `branch` or a detached `HEAD`), and, for a clean checkout, no uncommitted edit. An editor leaving
  does not release a detached commit no remote has.

## [`crates/queue/src/flow.rs`](../crates/queue/src/flow.rs)

- `takes_place` is the one rule for what counts toward `max_in_flight`. The drive, `auto_recovery`, `drover waiting`, the
  status and the dashboard numbers all use it. An issue with a claim, also an ended one that Drover has not released yet,
  counts only while a lane or a check of it runs, and is never a repeated failure for `auto_recovery`. The check of a
  batch counts for each PR in it until the check ends, also when the batch is dissolved before that. The drive counts a
  lane until it has closed it; the status, the dashboard numbers and `drover waiting` stop counting it once it ended. When
  shed can't list the lanes, every saved lane counts.
- `is_dependency_of_occupied` lets a blocker start in a full repo only for an issue that takes a place by the same rule.
- An issue whose PR is gone and that has no lane goes back to `queued` when the repo is over its limit. So an issue whose
  claim ended starts no new lane beside those that already fill the repo.

- `FlowAction::Update` — Merge `origin/<integration>` into the PR branch before its review lane.

- `FlowAction::SpawnSpike` — Spawn the time-boxed spike lane on its `wip/spike-*` branch.

- `FlowAction::FinishSpike` — The spike lane is gone without a harvested note: drover writes the findings note itself.

- `FlowAction::PromoteSpike` — The owner promoted the spike: file its proposed issues fresh and close it.

- `FlowAction::DropSpike` — The owner dropped the spike: delete its branch and close it.

## [`crates/har/src/lib.rs`](../crates/har/src/lib.rs)

- `drover-har` is a leaf crate that finds secrets in text and cuts them out. It depends only on `drover-laws`, so
  Cargo caches it apart from `drover-core`. Its name is from the browser captures (HAR files) it once read (#472).

## [`crates/base/src/backup.rs`](../crates/base/src/backup.rs)

- The stream takes its lock before it writes the settings or ends a leftover copy. A refused second stream therefore
  changes nothing.
- `install` takes the same lock. The stream makes the settings once and writes them before every start of Litestream, so
  a restart never uses the bucket of another configuration with the credentials of this one.
- Every configured value is a double-quoted YAML string, with `$` escaped because Litestream expands variables in the
  whole file first. The bucket folder that `databases` compares is therefore the one that Litestream uses.
- A process counts as a copy only when its executable is `litestream`, its command is `replicate` and its `-config` is
  this settings file, by device and inode. A relative path is resolved against the working directory of the process, and
  `~/` against the home folder, as Litestream does. A `..` is removed from the text of the path before any symlink is
  followed, and the working directory is the `PWD` of the process when that names the same folder, because Go does both.
  When the environment cannot be read, or fits two folders, a relative path with `..` cannot be told. Without
  `-config`, `LITESTREAM_CONFIG` from the environment of the process or `/etc/litestream.yml` counts; such a copy is named, not ended. A shell that names the same
  words and every other settings file do not count.
- When the settings of a Litestream cannot be told, the stream does not start, and `doctor` counts it beside a known
  copy. Alone it is a warning. This covers a path or a working directory that Drover may not read, and a missing
  `-config` when the environment of the process cannot be read.
- The stream looks for copies before every start of Litestream, also after a crash. It ends a copy only when `-config`
  and the whole path are its only arguments, because `ps` does not show where an argument ends. Any other copy that may
  use the settings makes the stream fail, and `doctor` counts it. That includes a path followed by `--`.
- `databases` fails when two databases share a file name or a bucket folder. Litestream logs only the file name, so one
  database could hide the errors of the other. It also fails for a database that is the status file, the settings or the
  lock, also through a link, and for a key file in such a place, because a lost SSE-C key makes the backups unreadable. Two paths to one file, by device and inode, are one database and are refused: Litestream
  looks for the WAL beside the path it was given, so it finds none for the second one. Nothing is then written, and `doctor` and `needs-you` say why, whichever
  Litestream runs.
- `databases` also fails when a database, or the settings file through `HOME`, is one file to Drover and another to
  Litestream because of a `..` after a symlink. It returns full paths without `..`, so the checks, the settings and
  Litestream use the same file.
- Every path is followed through at most 40 symlinks in all. One that leads further is an error of the configuration.
- The status is written to a new file beside it that no other file can stand in for, and then renamed. A link in the place
  of the status file is replaced, and its target stays as it was.
- Litestream writes a name with special characters as a quoted Go string. Its escapes are decoded, so the history belongs
  to the database as it is named in `drover.toml`.
- Each history in the status file names its database after all links, its endpoint, its bucket and its folder. A history
  with another origin is ignored by `doctor` and `needs-you`, and replaced when Litestream starts.
- `first_started_at` is saved only after Litestream was started, and stays while the origin stays. Retries of a service
  can therefore not keep a database without uploads healthy.
- A change of the status is saved at most five seconds after it was read, and always when the log ends. A new or cleared
  error is saved at once.
- The stream waits 35 seconds for a Litestream to end before it kills it, because Litestream itself gives its last
  upload 30 seconds.
- `uploaded_at` moves only when Litestream uploaded a file, or found the replica at the same transaction while it could
  read the database. A finished compaction is no proof, because it only rewrites files that were uploaded before.
- A database counts as failing after three errors of one kind without a success, the first at least `max_lag_secs` ago.
  Litestream logs a repeated error at most every 30 seconds, so its `consecutive_errors` counts when it is higher than the
  number of logged errors.

## [`crates/base/src/heavy.rs`](../crates/base/src/heavy.rs)

- `HeavySlots::check_max` — Per-tick overflow heavy check passes allowed while `active >= max` (0 when `max == 0`).

- `HeavySlots::checks_used` — Overflow heavy check passes already consumed in this drive tick.

- A heavy command lease follows the process that builds. `WorktreeManager::run_checks_limited`,
  `run_check_command_leased` and `Lab::hold_lease` hand a duplicate of the locked lease file to the check or each
  ratchet measure, so the reservation lasts while it and its children run, even when drover exits first. A
  manager or lab that starts no process ignores the lease. `process::run_group_stdout`,
  `process::run_until` and `process::run_holding` give their child the stdin they are handed: `/dev/null` or a lease
  the child must hold.
- `HeavySlots::bypass` — Why lane limits apply although `heavy_commands` is on, one line per shell and flag. Empty
  in command mode and when the setting is off. `Config::heavy_bypass` holds the same list in memory. It is never
  written to the config file.
- `heavy::commands::enforce` may start shells. Shims and `Config::load` never call it, so a wrapped tool pays nothing.
  A passing result in `shells.json` counts for ten minutes. A failing one counts for one minute, and only when a
  service opens. `enforce` and the check on a drive pass ignore a stored failure, because their answer lasts until a
  restart.
- `Command::runs_on` — The machine a heavy command runs on or waits for. Only commands on this host count toward `active`
  and the cap. `Command::fell_back` says why a command that `heavy_remote` lists runs here.
- `heavy::commands::run_shim` calls `send` for a listed command, without a slot. `Ok` is the exit code of the wrapper. An
  error means that nothing of the command has run, so the wrapper then takes a slot and runs it here.
- `lane_command::send` starts `runners` with `--or-local`. The wrapper that `runners` then finds on this host exits with 75
  at once and runs nothing, so the first wrapper runs the command under its own slot.
- `Frozen` is the copy that is sent. Everything in it comes from commits that `Frozen::scan` reads, so the scan and the
  transfer see the same bytes. `Frozen::bring_back` applies the changed files as one patch, and an error means that the
  checkout was not touched.
- `lane_command::send` falls back only when the status file says that nothing ran. Any other outcome, also a missing one, is
  exit code 76.
- `StatusReport::mismatch` compares the config file with the running service. It is empty when no service answers.
- A check deferred for command capacity keeps its retry and still counts any fast-path bypass.

### Turns of full checks

- `Turns` is a pool of its own beside the heavy commands, in the `.full-checks` directory next to the state database.
  `Config::load` sets it for every repo. A config that was not read from a file has none, and then nothing waits.
- `Turns::wait` keeps one place in line for as long as it waits. `None` means that the time was over first.
- `Turns::run` and an official check hold the turn in their own process. No child inherits it, unlike a command lease, so a
  daemon that a check leaves behind can not keep every later check waiting.
- `Permit::mark_turn` makes `RECORD` write the first process of the check, and when it began, to `holder-<nonce>` beside the
  queue. The turn is taken while its lock is held or that process runs. So it outlives a Drover or a `drover full-check`
  that was killed. If `ps` fails, the process counts as running.
- `Turns::take_back` gives a kept check its turn back after a restart. A check that runs without one gets one at once,
  with `within` false if that is beyond the limit. Drop that one when the check has ended, and wait in line for the rest.
- `Turns` reads `max_running` from the config file at each look, so a change needs no restart, in a waiting lane too. While
  the file can not be read or the number is not valid, the last good one counts.
- `Turns::run` starts the command in its own process group. The turn ends only when that group is gone, after a stop too.
  The command has the stdin, stdout and stderr of this process. That group is not in the foreground of a terminal, so a
  terminal as stdin is replaced by an empty one.
- An official check takes its turn before its heavy slot and never waits for a turn while it holds a slot.
- `Ran::NoCapacity` carries the reason that the entry shows while it waits.

### Command leases

Each check, retry, scheduled job and ratchet measure inherits a duplicate
of the locked file. The permit owns a plain `File`. Dropping it closes just
that descriptor. An explicit unlock would release the shared lock for every
holder, including detached children still building after the runner exits.

The shell receives its own duplicate on standard input, moves it to file
descriptor 8 and reopens standard input on `/dev/null`. Resetting standard
input again leaves the reservation intact. This avoids clearing close-on-exec
on a descriptor that concurrent launches could inherit. Without a lease the
script runs unchanged with standard input on `/dev/null`.

Tests cover a killed runner and a normal return with a detached child.
They verify the inherited file with a write through descriptor 8 and stop
stray builds on failure. A concurrent fork can hold a duplicate until exec.
Only the cleanup assertion waits for the final close, for up to five seconds.
Capacity and admission checks stay immediate.

## [`crates/base/src/host.rs`](../crates/base/src/host.rs)

- `RepoHost::list_issues` — Recent issues, as one bounded host page: what the drive loop, asks and listings need every tick.

**`RepoHost::list_all_issues`**

Every issue of the repo, open and closed, however many pages that is. Costly on a big repo: only for
infrequent jobs (the daily `rethink`) that must see the whole history, never a per-tick path.

- `RepoHost::reopen_issue` — Open a closed issue again. Default: an error that says this host cannot. Only
  bundles use it, for an issue that closed when it was bundled and then left the bundle or was not finished by its PR.
- `RepoHost::comment_max_bytes` — The longest comment the host takes, in bytes, or `None` when it has no limit that
  matters. GitHub refuses a comment over 65,536 characters, so its value stays just under that.
- `RepoHost::comment_issue_in_parts` — `comment_issue` for a text of any length: over the host's limit it is split at
  line ends into numbered comments. It stops at the first one that fails, so an error can leave some parts posted.
- `RepoHost::add_labels` — Add `labels` to the issue, keeping the ones it has.

**`RepoHost::list_open_prs`**

Every open PR of the repo across all host pages. Used by drive adoption and external PR status so older
open PRs are never hidden behind newer closed PRs or a single-page listing cap.

- `RepoHost::list_all_prs` — Every PR, open and closed, each with its full body. Costly: only for `drover move`.

**`RepoHost::edit_pr`**

Edit PR `pr_number` in one request: its title when `title` is given, its body when `body` is. A field not
given is not sent, so the host keeps it as it is.

- `RepoHost::mark_pr_ready` — Mark a draft PR ready for review on the host.
- `RepoHost::merge_commit` — The commit a PR landed as, or `None` when it has not merged or the host does not say.
- `RepoHost::confirmed_merge_commit` — The commit a PR landed as, only when the host confirms that exact merge: same
  repo, PR, head, branch and base. `None` otherwise. Only Anvil answers it.
- `RepoHost::close_pr` — Close a PR without merging it. `false`: this host cannot, and the PR stays open.
- `RepoHost::get_pr_fresh` — One PR as the host has it now, for a last look before a verdict. It clears the repo's cached
  answers first, and an answer that was asked for before that is not cached. A failed read is an error, with no older
  answer in its place. `get_pr` can answer from the cache (`poll_ttl_secs`), and with an older answer when the host fails.
- `RepoHost::list_pr_comments` returns the PR's conversation and, where the adapter reads them, its reviews.
- `RepoHost::unread_history` names what `drover move` cannot read from that host, in words for the move report.

## [`crates/mirrors/src/features/mirror_watch/mod.rs`](../crates/mirrors/src/features/mirror_watch/mod.rs)

- `GhRunner::gh_upload` — A call that sends release assets (`gh release upload`), which can take far longer.

- A `nightly` watch records each completed run attempt once as a `mirror-nightly-run` event, green or red. A cancelled
  or skipped run is not recorded. `GET /api/v1/jobs` reads the newest of these for the mirrors and branches still
  watched, and never calls GitHub.
- Reruns share the run ID, so a red event only covers its own attempt. Events written before attempts were
  recorded, and an unknown attempt (0), count as the first attempt. An upgrade never refiles a handled run,
  but a rerun gets a fresh look. A capacity event never masks a later failed attempt.
- With `nightly_tested_branch`, `mirror-ci-red`, `mirror-ci-capacity` and `mirror-nightly-run` events name the tested
  branch in `branch` and the branch GitHub lists the run under in `listed_branch`. When they differ, the run's head
  commit is `listed_sha` and `sha` is absent, because GitHub does not report the tested commit. `GET /api/v1/jobs`
  skips runs recorded under another listed branch. An event without `listed_branch` was listed under its `branch`.
- A hosted runner shortage is proven only by the complete attempt and GitHub's own check annotations.
  Lookups stop at one jobs page and four cancelled jobs. More evidence than a bounded pass can verify, or an
  API error, keeps the normal red-run path.
- The `nightly` watch trusts a run only when its event is `schedule` or `workflow_dispatch` and its commit is on
  the local copy of the branch GitHub lists it under. With `nightly_tested_branch`, only `schedule` is trusted. A
  pull request from a fork can reuse the branch and workflow names.
  Without a local branch to compare with, nothing is filed.

## [`crates/mirrors/src/features/mirror_watch/intake.rs`](../crates/mirrors/src/features/mirror_watch/intake.rs)

- An intake ask has no `issue`: a GitHub number must never match an issue on the repo's own host, where an open
  ask holds the queue entry. The ask and its `mirror-intake-asked` event are written in one transaction.
- Issue text is kept in the ask's question only. Events, pass reports and parse errors never quote it.
- `mirror-intake-copying` and `mirror-intake-commenting` are written before the outside call. A retry that finds
  one looks for the earlier result first, by the marker line in a copy or by our own comment on GitHub.
- The copy is made only from text whose digest matches the one the owner was asked about.
- For a fix that landed in a batch, the commit comes from the event's `batch_pr`. The member PR never merges.
- Every copied line is quoted and `<!--` is escaped, so outside text cannot forge a drover marker.

## [`crates/base/src/model.rs`](../crates/base/src/model.rs)

- `IssueStage::Spike` — A time-boxed spike lane is researching the issue's question (drover#2): no PR, review or merge.

**`SharedSlice`**

Immutable, O(1)-cloneable slice backed by `Arc<[T]>`, serialized and deserialized identically to `Vec<T>`.

Cloning increments one atomic reference count with zero heap allocations, allowing materialized read
projections such as `StatusSnapshot` to be served without deep-cloning every element.

## [`crates/core/src/ops.rs`](../crates/core/src/ops.rs)

- Housekeeping records one summary per periodic pass, never one event per held checkout. Repeated empty
  passes, including retries from separate clients, are coalesced. Actual removals are always recorded, and so
  is any pass whose disk pressure became unresolved or resolved since the last summary, even when a held pass
  hides `low-disk` in its outcome, and any pass whose stop reason changed.
- `StopReason` says why removals ended, separately from the outcome. A pass can be `busy` because the drive lock
  was taken during the free-space check and still end `budget-met`.
- `StopReason::LockContention` — The drive lock stayed taken for a whole wait.
- `StopReason::NoSafeCandidates` — Everything left is in use or held, or no budget is set.
- `StopReason::InventoryUnavailable` — Shed could not list its lanes, so nothing was judged idle.
- Protect a recently modified `.claude/worktrees/*` checkout for one hour
  while another lane is running in the same repository.
- Resume the hourly schedule from the last recorded pass after a restart.
  Retry a busy or unavailable inventory after five minutes. Only the
  background pass can wait up to a minute for each lock acquisition.
  The inventory walk runs outside the drive lock.

### Mirror sync and outbound dispatch

- A batched mirror requires a readable bare source repository. Report an
  unreadable source as a failure. An empty bare repository with no local
  branch needs no push or network request.
- Match the last push receipt by mirror branch and commit. Recheck after
  24 hours, after the forge confirms a different tip or after any
  recorded failure. A route that requires a leak scan can only reuse a
  scanned receipt.
- `mirror-push-started` is written before each push of the mirror pass. While it has no answer, no pass, in this process
  or another, starts a push of that branch for ten minutes. An answer is a `mirror-pushed` event or a `mirror-failed`
  event without `landed`, whose `started` is the `seq` of that start. An answer never ends another push, and a
  `mirror-failed` event without `started`, as when the commit to push could not be read, ends none.
- The push right after a merge writes no event and does not look for a running one, so it can overlap with the pass (#524).
- A push is done only for the commit that was read before it was sent. An answer that names another commit, or none, is
  treated like no answer.
- `landed` in a `mirror-failed` event says that the push got no answer for its commit: `no` when the mirror was read and
  lacked the commit, `unknown` when it could not be read. The next pass looks for that commit before it pushes. Without
  such an event someone may still wait, so for those ten minutes the mirror is not read and nothing ends the wait but the
  answer.
- `reason` in a `mirror-failed` event is `leak-refused`, `login-refused`, `names-unknown`, `no-answer`, `not-reachable`,
  `source-unreadable` or `other`. With `names-unknown` nothing was sent, and `detail` names the file of private names that
  cannot be used, never a name. It is chosen once, when the answer arrives. Whether there was an answer comes from the
  type of the result, never from its text. No text from Git, SSH or Anvil is stored, returned or shown.
- Events from before this rule hold such text in `error`. Readers get a `reason` made from it, never the text, and only
  there does `timed out` mean that no answer came. The stored rows do not change.
- A commit that was only seen on the mirror gets `leak_check` `false` and `seen_on_remote` `true`, whatever the settings
  say. It is never a scanned receipt, so a route that needs one pushes again. It does not end the ten minutes for the same
  commit, which may have been on the mirror before the push.
- `remote_url` in mirror events and results is the address without login and query, so HTTPS and SSH addresses of one
  place stay different. Older events are shown the same way, and they still match the configured address.
- A `mirror-failing` ask and its `mirror-ask` event, which names the mirror, are written in one transaction. Addresses of
  the same place share one ask. It closes, and another may open, only when no configured address of the place has a failure
  after its last success, however the failures of the addresses overlap and also when the owner answered it. Both follow
  from the order of the recorded events, so an outage that ended closes its ask even if another address failed since. That
  order is read again in the transaction that opens an ask, and no ask opens before the one of an earlier outage is closed.
- The count, the start and the length of an outage come from confirmed failures. A push with `landed` `unknown` adds to none.
- These asks follow from the recorded pushes alone, and only a mirror pass opens or closes them.
- The ask about a refused push names the repo, the branch and the commit, and the `anvil mirror` command that runs the
  same scan. It holds nothing that the scan found.
- The mirror pass of the service never pushes a commit again that the leak scan refused, whatever failed after that. Every
  other caller may. A successful push ends the refusal.
- Before dispatch, complete the provider's read-only preflight checks.
  GitHub owner and repository names compare case-insensitively. Check the
  index for assume-unchanged, skip-worktree and unmerged entries because
  a clean status can conceal edits.
- Carry a PR head's check to its merge commit only when both have the same full
  Git tree ID. `outbound-same-tree` records `pr`, `checked_sha`, `merge_sha`,
  `tree`, `passed` and `source_seq`, the event number of the check. The verdict
  is read again at delivery, so a later failure of that head replaces a pass.
  It is display evidence only and never a check on the merge commit.
- `outbound-ci` events name the commit whose check they report in `checked_sha`.
- Linux routes require a persistent database. In-memory fixtures can
  validate their configuration without dispatching work.

## [`crates/core/src/ratchet/bench.rs`](../crates/core/src/ratchet/bench.rs)

**`idle_pass_peak_mb`**

Run `passes` idle `drive_now` passes over a seeded fleet and report kernel peak RSS in MiB.

On macOS, `inner_exe` (the current `drover` binary) is required so `bench idle-pass --inner` runs under
`/usr/bin/time -l` and reports true `maximum resident set size` (`ru_maxrss`). On Linux, `/proc/self/status`
`VmHWM` is read directly in-process. Never falls back to end-of-run `ps` RSS.

## [`crates/ratchet/src/features/ratchet/bugs.rs`](../crates/ratchet/src/features/ratchet/bugs.rs)

**`scan_bugs`**

Scan `root` for linked bug tests (`bug_<n>_*`) and simulation seeds (`bug-<n>.toml`).
When `fixed_bugs` is `Some`, only tests/seeds whose bug number is in `fixed_bugs` (`fixed_bugs::fixed_bug_issues`) are
counted.

## [`crates/ratchet/src/features/ratchet/fixed_bugs.rs`](../crates/ratchet/src/features/ratchet/fixed_bugs.rs)

- `fixed_bug_issues` — the issues Drover merged that were queued `--repro`, filed as a counterexample or labelled `bug` or
  `repro`, together with the first `bugs-imported` event of the repo. Later `bugs-imported` events do not count.
- `import_closed` — saves that event: the numbers of the closed issues with one of these labels on the host. Every pass
  over a repo that is not paused calls it, and it asks the host only while there is no such event. A host error becomes a
  `bugs-import-failed` event, never an error of the pass, and the next try is an hour later.

## [`crates/ratchet/src/features/ratchet/check.rs`](../crates/ratchet/src/features/ratchet/check.rs)

- A `Stopped` measurement ends the part with that error. No later metric or built-in scanner starts. Any
  other failed measurement is listed in `Outcome::errors`, and the part goes on. That line names the side and its short
  commit, `base (1a2b3c4)` or `head (5d6e7f8)`.
- The built-in scanners `{drover} ratchet bugs` and `{drover} ratchet invariants` run inside Drover through `call_until`,
  so a stop and the metric's budget also end the wait for a scan that is already reading.
- A stop also ends the Git commands that check out the base, with the hooks and filters they run. These commands count
  towards `ratchet_check_max_minutes`.

- `Lab::base_sha` — The PR's merge base with the integration branch.

- `Lab::host` — The machine measuring.

- `Lab::resolve` — `job`'s recipe at the base, so a PR can't loosen the recipe it is judged by.

- `Lab::changed_files` — Files the PR changes since its base.

- `Lab::ab` — Base and head values of `metric`, interleaved.

- `Lab::compare_with` — Use commit `base` instead of the merge base from now on. Default: an error, so a lab that cannot do
  it never passes a batch on the wrong base.

- `Lab::names` — What the count of `metric` finds only at the base and only at the head. `None` when the recipe is the
  repo's own command, which gives a number and no names.

- `Lab::law_list_change` — Law-gate `about` list diff between merge-base and head, when any `[law]` gate was added or reworded.

## [`crates/ratchet/src/features/ratchet/lab/shell.rs`](../crates/ratchet/src/features/ratchet/lab/shell.rs)

- `ShellRunner::for_repo` gives a measure the environment of the repo's check. Without it a measure gets Drover's own.
- No error of a `ShellRunner` holds a private name or a value of that environment: the command, its output and a last line
  that is no number go through `Runner::mask` first. Values are masked line by line, the longest first.

## [`crates/ratchet/src/features/ratchet/recipe.rs`](../crates/ratchet/src/features/ratchet/recipe.rs)

- `Lang::Any` — A built-in that applies whatever the language (`<job>/any.toml`). Never detected.

- `Resolved::Skip` — Why the job skips quietly: no issue, no lane, one `job-skipped` line.

## [`crates/store/src/records/pr_match.rs`](../crates/store/src/records/pr_match.rs)

**`match_pr_for_issue`**

Strictly match an OPEN same-repo PR to an issue:
1. Authoritative `pr.issue == Some(issue)` (e.g. Anvil).
2. Reject any PR explicitly belonging to another issue (`pr.issue == Some(other)`).
3. Exact branch marker (`issue-<N>`, `drover/<N>`, `fix/<N>`, `feat/<N>`).
4. Exact `#<N>` token in title (word-bounded. Never arbitrary PR body mentions).

## [`crates/store/src/records/part.rs`](../crates/store/src/records/part.rs)

- `PrText` — A PR body and the web page of its repo, `home`. A number written with a repo name or a link counts only if it
  names that repo. With an empty `home` only a bare `#N` counts.
- `PrText::does_part_of` — The one rule for a PR that finishes only part of its issue, see
  [the workflow](workflow.md#around-the-main-path). A closing word for the issue always wins over `Refs` and `Part of`.

## [`crates/base/src/scratch.rs`](../crates/base/src/scratch.rs)

- Scratch paths stay short on macOS: test servers append their own paths, and Darwin limits a Unix socket
  path to 103 bytes.

## [`crates/core/src/service/ci.rs`](../crates/core/src/service/ci.rs)

### `begin_shutdown`

- It only sets a flag and returns at once. It cannot be undone in the same process.
- A drive asked for afterwards returns no reports, and one that is running returns the reports of the repos it finished.
  Neither is an error.
- A refused check or lane gives the error `Stopped`. A drive that ends with it records no `drive-error` and raises no
  warning. Any other error is still recorded, also during a shutdown.
- An agent job refused at its last look for a free slot is `deferred`, or `error` when it was started by hand.
- `drain_check_worker` begins the shutdown too, and then waits until each running check has ended or was left for the next
  Drover.

## [`crates/core/src/service.rs`](../crates/core/src/service.rs)

**`DroverService::read_store`**

Query-only connection for read-only endpoints so they never contend with `store` writes.
`None` (in-memory store) reads through `store`.

- `DroverService::cached_open_prs` — Per-repo open PR snapshot cache shared between drive ticks and `status` polls.

- `DroverService::status_projection` — Materialized CQRS read projection for `status_with_done_hours`, invalidated by store/config/PR generations.

**`DroverService::set_repo_paused`**

The lease in `.<config>.serve` decides who makes the change. A server holds it exclusively, and a process that found no
server holds it shared until the file is saved. A starting server therefore waits for that save and reads the file again
before it gives its address. A pause sent to a server names the config file, so an old address that now belongs to
another server is refused. Success is reported only for an answer that shows the repo in the wanted state.

**`DroverService::cached_vapid_key`**

In-memory cache of the initialized VAPID secret key (base64) so `GET /api/v1/push/vapid-key` never
takes the write lock once initialized.

- `DroverService::push_inline` — Send pushes on the calling thread instead of a background one (tests).

**`DroverService::apns`**

One worker per process sends iOS pushes, so alerts keep their order and the drive lock is never held across a
request. The worker also waits out a debounced Live Activity update. `drain_apns` cuts that wait short: the next
drive of any process sees the unsent state and sends it.

Before a Live Activity push, the token's row is claimed with a compare-and-swap on what it last showed and when.
The CLI and the daemon can plan the same push at once, and only one of them sends it. A failed push gives the
claim back but keeps its time, so the retry is paced. A token is pruned only if it was not registered again since
it was read.

Ask alerts are found in the `asks` table rather than sent by each caller, so an ask opened deep inside a drive is
announced too, and `apns_asks` makes sure only one process does it.

Webhooks and Web Push are sent by the caller: code that opens an ask through the store hands the new record back in
`opened`, and `DroverService::announce_ask` sends it once. A reused ask is not handed back.

- `DroverService::drive_lock` — Advisory lock file serializing `drive_now` across processes (CLI vs daemon). `None` skips locking.

**`DroverService::ratchet_run_lock`**

Serializes ratchet measurement runs within one service instance so concurrent ticks or API calls never distort
timings (also covers in-memory test stores that have no lock file).

**`DroverService::ratchet_lock`**

Advisory lock file serializing ratchet measurement runs across processes sharing `state_db` (CLI vs daemon).
`None` for in-memory stores.

- `DroverService::ratchet_worker` — Coordinates non-blocking background ratchet passes queued by HTTP/MCP `run_jobs`.

- `DroverService::ratchet_worker_done` — Notified whenever the active background ratchet worker clears `active_worker`.

- `DroverService::job_state` — In-process running jobs, pinned job worktrees, and active housekeeping worktree evictions.

- `DroverService::worktree_eviction_done` — Notified whenever `housekeep` finishes evicting a job worktree and clears `evicting_worktrees`.

**`DroverService::job_lane_lock`**

Serializes agent job-lane listing, harvesting, `max_job_lanes` checks, and spawning so concurrent manual
triggers and scheduled ticks cannot race past `max_job_lanes`.

**`DroverService::job_lane_gen`**

Incremented after an agent job lane spawns (before recording its `spawned` event or dropping its
`running` slot) so concurrent `begin_single_job`, `list_jobs_status`, and `housekeep` calls re-list Shed
lanes instead of acting on an ABA stale snapshot.

**`DroverService::job_locks_root`**

Directory holding cross-process advisory lock files for job reservations, worktree eviction coordination,
and job-lane serialization (`<work_dir>/.job-locks` in production and custom-`work_dir` tests).

**`queue_add_spike`**

Queue `issue` of `repo` as a spike (drover#2): a time-boxed lane on `wip/spike-<slug>` that answers the
question in the issue body, with no gates, review or PR. `timebox_secs` overrides the repo's
`spike_timebox_secs` (default 2h).

**`queue_add_from_pr`**

Queue `issue` of `repo` adopting an existing open PR (`--from-pr` / `POST /api/v1/queue/adopt`).

Refuses closed/merged PRs, fork or unverified head-repository PRs, spike branches, PRs linked to a different
issue, PRs whose head is a protected branch (`main`, `master`, the `integration` branch or `promote/*`), and PRs whose
`base_branch` does not match the repo's `integration` branch (`BASE_MISMATCH`).

**`amend`**

`drover amend`: add (or with `replace`, set) an owner note on a queued or in-flight issue. The note goes
into the issue body's `## Amendments`, the entry's owner notes (every later impl/fix prompt), and the
issue's live lane when it has one.

**`edit_pr`**

Edit PR `pr_number`: `body` replaces its body (kept when `None`), `title` its title. Returns the PR as the
host has it afterwards (`None` when it could not be read back) and the warnings for what failed after the
edit: the edit itself is done by then, so a failed read-back or a lost `pr-edit` event is not an error.

**`housekeep`**

Close finished or stalled scheduled job lanes, then remove orphaned worktrees (never a live lane's or an
active in-process job's). When shed cannot list lanes, subagent worktree pruning and budget eviction of
active/job worktrees are skipped so live lanes are never disrupted.

**`wait_for_ratchet_worker`**

Wait up to `timeout` for any in-flight background ratchet worker to finish draining its queue (used before
`drover mcp` exits). Returns `true` if the worker finished before `timeout`, or `false` if it is still
active (e.g. waiting behind a long benchmark or another process holding `ratchet.lock`).

**`list_jobs_status`**

Fast read-only status of every scheduled and ratchet job across one or all repos (`GET /api/v1/jobs`).

Uses `with_read_store` so it never blocks behind a slow `drive()` holding `store`. Surfaces Shed lane-listing
failures rather than falling back to an empty list that would misreport live or unconfirmed agent jobs.

**`begin_single_job`**

Validate `(repo, job)` and reserve it for an asynchronous single-job run (`POST /api/v1/jobs/{repo}/{job}/run`).

Surfaces Shed lane-listing failures and enforces `max_job_lanes` up front (returning
`JobStartError::LaneCapReached`) so manual runs never accept `202` and silently disappear as `deferred`.

**`poll_spawned_job_lane`**

Poll a spawned agent job lane for completion, harvesting it when it exits or stalls.

Used by the HTTP server so agent jobs started via the API still emit SSE completion updates even when
automatic drive ticks and the Shed follower are disabled (`serve --drive-secs 0`).

**`SingleJobPermit`**

Reservation for an asynchronous single-job execution returned by `DroverService::begin_single_job`.

Releases the in-process and cross-process running-job claim automatically on drop (whether `Self::run`
completes, errors, panics, or is never called).

- The hourly housekeeping timer can fire at the same time as the periodic drive. A pass retries the drive
  lock briefly, with a fresh wait for each turn. Only a drive holding the lock past that wait is contention,
  which ends the removals and defers the rest. Any other opening or locking failure ends the pass with an error.
- A turn checks a batch of candidates and moves them aside under one lock hold of bounded length. Each candidate's
  activity and Git state are read again right before its move. An unreadable reservation defers that candidate.
  The dispatcher is never held across the inventory walk, the deletion of a moved checkout, budget recounts or
  job-specific evictions.
- A moved checkout loses its Git registration under the same hold, so a drive can recreate it on the same branch
  while the old files are still being deleted.

## [`crates/lanes/src/shed.rs`](../crates/lanes/src/shed.rs)

- `LaneRunner::lane_messages` — Every message the lane's agent wrote, each whole and oldest first, without prompts,
  tool calls or subagent text. Shed's plain text of a lane joins all messages of a turn with nothing between them, so a
  heading can end up in the middle of a line (#365). A tool call or a plan update starts a new message, so one note can
  span several. Empty when the lane keeps no transcript.

- `LaneRunner::stop_lane` — Gracefully stop a drover-owned lane (cancel the active ACP turn, or signal a non-ACP process).

- `LaneRunner::kill_lane` — Forcibly terminate and remove a drover-owned lane.

- `LaneRunner::send_lane` — Type `text` into lane `name` as a new prompt (owner notes, the stall nudge).

- `ShedRunner::map_terminal` — A turn that ended is a finished lane, even while Shed reports `running: <command>`
  for a process it left behind: a lazily started MCP server would otherwise hold the lane forever. An impl or fix
  lane is the exception. It stays live with `background` set for up to an hour after its turn ended, unless the
  process is a helper: one of its configured MCP servers, or the git file watcher (`fsmonitor--daemon run`) that
  Claude Code keeps for the whole session. Shed names one process only and cuts its command short, so Drover looks
  the helper up in the lane's process tree and still holds the lane when anything else runs beside it. A process is
  an MCP server only if it runs the configured program (directly, as a script, or through `npx` or `uvx`) with exactly
  the configured arguments, so a command that only mentions them holds the lane. If the tree cannot be read, a lane
  whose note does not name an MCP server is held. The stall watch does not nudge it meanwhile: a new prompt makes
  Shed count the running process as the agent's own and stop reporting it.

- `LaneRunner::spawn_cloud_lane` — Starts a lane on a throwaway cloud VM through Shed, with Shed's own fallback off, so
  the caller starts a local lane with its usual prompt, account and environment. It never replaces a live lane: if the
  VM is ready only after the wait ended, Shed finds the name taken and deletes the VM. If no lane took the name, the VM's
  lane comes up under it after the error, without a prompt, so the caller must look for it and close it. Closing a cloud lane waits up to 3 minutes, because Shed first copies the commits back.

- `LaneRunner::close_lane` and `LaneRunner::kill_lane` — For a cloud lane, an error means that Shed has not confirmed
  the copy of its commits: the lane is still there and the caller tries again. `Closed` with `partial` means that the
  lane is gone and its branch may lack commits, so the caller must not treat the branch as finished. `unfinished` means
  that the commits are back but the agent did not end its last turn by itself (a kill, a usage limit, an expired login),
  so they are no finished result either. `gone` means that Shed no longer had the lane, so nothing is known about its
  commits. `note` is Shed's own text.

- `LaneRunner::accounts` — `provider`'s accounts as Shed lists them (`shed account ls`), in Shed's order.

**`LaneRunner::all_accounts`**

Every account Shed lists across all providers (`shed account ls`), grouped by normalized provider in Shed's
order.

**`follow_lane_events`**

Follow Shed's event stream for drover's lanes and call `kick(repo, reason)` for each event `kick_reason`
names, `repo` being the lane's `repo` label. Reconnects after `retry` when the stream ends or Shed is down,
resuming after the last event seen. Runs until `keep_going` returns false (checked at least every `retry`).

## [`crates/lanes/src/shed/lane_tmp.rs`](../crates/lanes/src/shed/lane_tmp.rs)

- Shed keeps a lane's environment in memory and never reports it, so an `owner.json` beside the lane's `TMPDIR`
  records the Shed socket and lane name. Without a readable record naming this socket, nothing is removed.
- A spawn locks its directory before it writes the record and until Shed answers. Every cleanup takes that lock
  first, and housekeeping lists the lanes only while holding it. A directory whose lane is still starting is
  therefore never mistaken for an orphan.
- Closing a lane claims its directories before the close and puts an `ended` file in them, whose time is the end of the
  run. The file holds `sure` if Drover closed or replaced the lane, or Shed listed it as ended. That time never changes
  again, also when a later run has the same name. A respawn under the same name in the meantime creates another
  directory, which that close does not touch.
- A lane that is missing from one list of Shed may still live, so its `ended` file stays empty. The file goes when Shed
  lists the lane again, in any state, or still has it at a stop, close or respawn. The time then starts at the real end.
- Starting a lane can close another one of that name: a stale one, or the new one if its first prompt fails.
  `LaneRunner::start_lane` hands what these left to its caller, also when the start fails, and `spawn_recorded` writes the
  `lane-closed` events. Drover starts every lane through `spawn_recorded`.
- Drover ends no process because of a directory. macOS gives no reliable way to tell whose a detached process is, so a
  suspicion only keeps the directory and never ends anything (#488).
- The look for users of a directory runs again right before each removal. The caller holds the directory open, and a list
  of open files that lacks this is not trusted: the directory stays.
- A spawn Shed refused removes its directory at once. After any other failure, such as a timeout, the lane may be
  running or still starting, so the directory stays, and housekeeping leaves it alone for five minutes before it
  trusts a lane list without that lane.
- A respawn claims the previous directories before it starts and marks them as ended only after Shed accepted the lane,
  so it never touches a directory another process made for the same name meanwhile.
- Contents go first, then the `ended` file and the record last, so a partly failed removal is retried and reported. Directories a test made
  read-only are opened up again before removal. Symlinks are unlinked, never followed.
- Drover processes on one host can have different temporary directories. Each records its base beside the state
  database before it creates a directory there, and cleanup searches every recorded base.
- macOS deletes files in `/tmp` that nothing touched for three days, which a sleeping lane can reach. Housekeeping
  refreshes the timestamps of live lanes' directories, launchers and records.

## [`crates/core/src/features/needs_you/mod.rs`](../crates/core/src/features/needs_you/mod.rs)

- The answer is `ok` only when every source was read. A failed read is named in `unreadable` and never becomes an
  empty list.
- Lane progress is recorded apart from the stall watch, whose clock restarts on every nudge and respawn. The answer
  reads the lane's output again before it calls a lane stuck, so a stale record alone never does.
- A lane that moved after its last recorded look is fine only while that look is newer than the limit. After that its
  silence is unknown.
- The mirror rule is shared with `doctor` and the owner ask (`mirror_health` in `crates/mirrors`). That ask uses the kind
  `mirror-failing`, and it is left out while the same repo has a mirror item.
- An `id` is listed once. When two mirror entries give the same `id`, the item that began first is kept.
- Items hold no remote credentials and no text from a GitHub mirror issue, so agents get the same answer as the owner.
- `needs_you.*` events are recorded in the state database before they are sent, so a crash can lose one but never repeats
  one. A pass reads that record before it builds its answer and saves only if the record is still the same. Otherwise a
  slow pass, in this process or another, could clear or reopen an item from an old answer.
- A missing item clears only when the source it comes from was read.

## [`crates/queue/src/waiting.rs`](../crates/queue/src/waiting.rs)

- `WaitKind::RepoPaused` — The repo is paused: drive starts and advances nothing.

- `WaitKind::Parked` — Parked by an ask answer: only the owner brings it back.

- `WaitKind::Claimed` — An outside agent holds the issue's lease, or the lease ended and Drover found a reason not to
  start its own work: an open or merged PR, a closed issue, or a failed host lookup.

- `WaitKind::OwnerAsk` — An open ask on the issue waits for the owner's answer.

- `WaitKind::Blocked` — A blocker issue has not merged yet.

- `WaitKind::ReviewInProgress` — A review or verify lane is judging the PR.

- `WaitKind::LaneWorking` — An impl, fix or pre-impl lane is working.

- `WaitKind::LandPaused` — Ready to merge, held by `drover land pause`.

- `WaitKind::ChecksFailing` — The PR's checks failed: drive starts a fix round (or asks once rounds run out).

- `WaitKind::ChecksPending` — The PR's checks are still running.

- `WaitKind::Conflict` — The PR conflicts with the integration branch: drive starts a rebase round.

- `WaitKind::Recovery` — Only `auto_recovery` holds the issue: `max_in_flight` has a free place, but two or more issues
  failed again and again. `why` names them.

- `WaitKind::CapReached` — `max_in_flight` is full. When `auto_recovery` holds new starts as well, `why` names it too.

- `WaitKind::Ready` — Nothing holds it: drive acts on its next tick.

- `WaitKind::Other` — Another reason drive recorded.

## [`crates/checks/src/worktree.rs`](../crates/checks/src/worktree.rs)

**`UpdateOutcome::Updated`**

A merge commit was pushed. The PR's new head and the files modified on both the PR and integration since their
merge base (empty when the two sides changed disjoint files). `rebuilt` names every file `resolve_cmd` changed or
resolved, and is empty when the merge was clean.

- `UpdateOutcome::UpToDate` — The branch already contains `origin/<integration>`.

- `UpdateOutcome::Conflict` — The merge conflicted in these files and was aborted. `refused` says why the result of
  `resolve_cmd` was not used, and is `None` when the repo sets no command.

- `UpdateOutcome::NoCapacity` — The merge conflicts and `resolve_cmd` found no free heavy command slot. The merge was not
  started and is tried again on a later pass.

- From before an update merge starts until it is pushed or undone, `drover-resolve` in the checkout's Git directory holds
  the PR head. This also covers clean merges and repos without `resolve_cmd`. A file left by a stopped Drover is handled
  on the next pass, before any lane starts. Drover resets the checkout to that head only when the PR branch is checked
  out there with a merge pending, with one clean, unpushed merge commit on top, or clean at that head with an
  `index.lock`. Otherwise it removes only the file.
- Drover locks `drover-resolve` while it updates. `resolve_cmd` and the Git commands of the update inherit the lock, so
  it lasts while any of them runs, even after Drover is killed. A pass that cannot take the lock keeps the file, changes
  nothing and lets the PR wait. Once it has the lock, an `index.lock` in the checkout is stale and is removed with the
  merge.
- `resolve_cmd` gets the lock on standard error, moves it to file descriptor 9 and sends standard error to standard
  output. The file is open for reading only, so output of a login profile cannot change it. Standard input stays free
  for the heavy command lease.
- `Prepared::stop` turns true when Drover shuts down. The running `resolve_cmd` is then stopped, the checkout is
  restored and the PR waits with `update stopped with drover, starting over`. No new update starts, and a run that fails
  during a shutdown never counts as refused.
- If something of `resolve_cmd` could not be ended, the error is `Unsettled`, during a shutdown too. The merge, its
  `index.lock` and `drover-resolve` then stay as they are. A later pass first makes sure that nothing of it runs, and
  only then resets the checkout.

- Preparation re-lists lanes right before moving, repairing or creating a checkout. An unavailable Shed is
  not evidence of idleness, and a caller without a lane runner may prepare a healthy checkout but never
  repair one.
- A registered checkout moves to the published head only when it is clean, has no pending operation and has
  no commit that no remote has (on `HEAD` or the local branch), and the remote branch exists. The lane lookup
  takes time and an editor may commit or start an operation meanwhile, so this is checked again after it.
- If the remote branch does not exist, a clean checkout on another branch moves to a new local branch from
  `origin/<integration>`. Commits of the old branch stay on it. The checkout stays where it is when a detached `HEAD` or
  the new branch's name holds commits no remote has. `LaneCtx::impl_checkout` starts no impl lane on a wrong branch.
- `worktree add -B` resets an existing local branch. It is refused when the branch holds commits that neither
  a remote nor the backup of a just-saved checkout has, or when a checkout appeared meanwhile.
- Moving `HEAD` would cancel or corrupt a pending cherry-pick, revert, rebase, sequencer, bisect or index
  lock. A local tip that is an ancestor of a published ref is safe.
- Right before an update resets the branch, the checkout must have no uncommitted change, pending operation
  or local commit no remote has: someone may have edited, committed or started an operation since routing.
## [`crates/lanes/src/check_env.rs`](../crates/lanes/src/check_env.rs)

- A check owns its scratch space, while the compiler cache server can outlive many checks. Its `TMPDIR` is
  the check's alone, and generated executables live in a separate `tools` directory, so a check may fill or
  wipe its temporary directory.
- Drover never changes which compiler wrapper Cargo selects, so a nested project keeps its own. It only
  intercepts `sccache` where Cargo already runs it: by name through `PATH`, or by name or
  absolute path in a wrapper variable, which Cargo applies over every project's configuration. In Cargo's order the first wrapper
  variable set decides, and an empty value turns the wrapper off.
- The launcher behind a wrapper variable is itself named `sccache`, because the `cc` crate only caches C code
  through wrappers whose name it knows.
- The launcher's temporary directory is restored on every cache invocation. Warming the server before the
  check would race with a timeout or restart during a long build.
- An unset or empty `PATH` keeps the shell's default search, with nothing to shadow. Mode bits cannot tell
  whether this user may run a candidate, so only the earliest candidate that might run is found. A relative
  or empty entry resolves against whatever directory the check is in when it runs the cache, so the shim goes
  before it too, and a relative entry is first looked up from where the check starts. Every other entry keeps
  its place, so earlier entries still win and later tools stay reachable. Without any candidate there is no
  shim, so a probe for an optional cache still sees it missing.
- The launcher unsets `CARGO_CACHE_RUSTC_INFO`, because `sccache` hashes it and would find nothing stored by a build
  without it.
- The shim removes every `PATH` entry whose `sccache` is the shim itself, comparing files rather than
  spellings, and lets the shell search the rest. A directory alias, a canonicalized path (macOS `/tmp` is
  `/private/tmp`), a direct symlink or an empty entry can't make the shim run itself forever. Its own
  variables are unset again so the cache sees the caller's environment.

## [`crates/laws/src/merge.rs`](../crates/laws/src/merge.rs)

**`Sha`**

Under Kani proof builds (`not(test)`), `grant` only compares `Sha` for equality (`==`). By the
small-model property of equality logic, a domain at least as large as the number of `Sha`
values in the harness (6 in fast mode, 13 in deep mode) is complete and sound while avoiding
256-bit struct bloat. Test builds (`--tests`) keep the production layout with `FromStr` and
`Display` so unit tests compile under Kani too.

## [`crates/laws/src/overlap.rs`](../crates/laws/src/overlap.rs)

- Overlap serialization decides which earlier open PR a later PR touching the same files waits for.
  Waiting follows the strict queue order `(position, issue)`, so the wait-for relation is irreflexive,
  antisymmetric and acyclic. A PR never waits on itself, two PRs never wait on each other, and every wait
  chain strictly descends (no deadlock).
- A PR waits only for a peer queued strictly earlier that can still land: not terminal, parked, waiting on an
  ask, or blocked on the waiting PR. Drive counts a claimed peer as one waiting on an ask, until its claim is
  cleared.

## [`crates/laws/src/public_guard.rs`](../crates/laws/src/public_guard.rs)

- Public-tracker isolation (`PUBLIC_FINDING`) decides which findings are never filed to a public tracker. The law is
  kept for its proofs only: since #472 no code asks it, so it is compiled for tests and Kani. Only `REDACTED` is in use.
  A finding is held exactly when it is a security finding, its path carries the scrubber's `REDACTED` marker
  anywhere, or it would disclose a co-occurring finding through shared endpoint metadata.
- Only a same-endpoint peer discloses: an `UnknownHost` peer always (the endpoint itself is sensitive), a
  `MixedContent` peer when its path or path template is the finding's path, and no other kind.

## [`crates/laws/src/queue.rs`](../crates/laws/src/queue.rs)

- Ratchet ideas are re-sorted only among the slots ideas already hold. Non-idea entries keep their slots,
  idea slots stay idea slots, and the result is a permutation of the queue in which every entry appears once
  with its own rank. Ideas go ahead-first, then biggest share first (`f64::total_cmp`, so every float
  including NaN has a place), and ties keep queue order (a stable sort).

## [`crates/laws/src/ratchet.rs`](../crates/laws/src/ratchet.rs)

**`judge_summary`**

Decide whether a PR triggers `RATCHET_WORSE` and/or `RATCHET_FLAT`.

A worse metric is never overridden by an idea link or another improved metric, only by the owner's approval of a lower
count. A ratchet job's PR with no improvement is refused `RATCHET_FLAT` unless linked to a valid filed idea.

**`approval_covers`**

An approval holds for a later commit of the same PR when the count is not below the approved number and the PR takes away
no more than was approved. Staging can add tests in between, so the second part matters: 30 → 8 does not cover 33 → 8.

## [`crates/laws/src/stage.rs`](../crates/laws/src/stage.rs)

- The issue stage statechart classifies in-flight, terminal and held stages and projects the fold's phase.
  Only merged and closed stages leave the open phase, and `decide` waits on exactly those.
- An issue is held when it is parked or waiting on an ask. An open PR can still land when its stage is
  neither terminal nor held, so overlapping later PRs wait for it.
- A merged issue is only ever touched by an unland, never respawned.

## [`crates/server/src/api.rs`](../crates/server/src/api.rs)

- `AppState::kicks` — Drive kicks the daemon's drive loop acts on.

- `AppState::job_watch_poll` — Poll cadence for watching spawned agent job lanes so SSE completion updates fire even when `--drive-secs 0`.
