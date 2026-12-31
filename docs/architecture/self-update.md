# ADR: Drover updates itself

Status: proposed (drover#390).

## In short

With `[self_update] auto = true`, `drover serve` installs newer builds of its channel by itself. It downloads the build
first, holds new checks back, lets the running ones finish, and only then restarts. It is off by default. How to use it:
[Configuration](../configuration.md#automatic-updates).

## The choice: wait for the checks, or let them outlive the restart

A restart of `drover serve` ends the checks under it. On 2026-12-26 an update waited 110 minutes for a moment without a
check and never got one, because a new check always started first. Checks took 25 minutes in the median and 108 at most.

| | Hold new checks and wait (chosen) | Let a check outlive the restart |
|---|---|---|
| Delay of an update | The longest check still running: about 25 minutes, 108 at worst | None |
| Cost to the queue | No new check starts during the wait, on any runner | None |
| Crash of `drover serve` | The next start ends the checks that were left, and they start over (until drover#430, see below) | Checks survive |
| What it needs | One reason to hold checks, and a helper for the restart | A process per check that also does the flaky retries, the ratchet measuring and the remote report, plus files for its input, result and lock |
| New risks | A long check delays the update, so the wait has a limit | The old build writes a result that the new build must read. Lost or orphaned check processes need their own recovery. On Linux each check needs its own systemd unit |

Waiting is chosen because it is small and leaves the way a check runs alone. The work of a check is spread over
`crates/queue/src/drive/checks.rs`, `crates/runners/src/remote.rs` and `crates/ratchet`, which the core split (#336) was
about to move at the time. The other way stays open: if `self-update-deferred` events turn out to be common, or crashes
cost many checks, it can be built now that the split is done.
The lookup, download, restart and rollback here would stay, and only the wait would go.

Since drover#430 the check of a single pull request on this host does outlive a restart, without a process of its own: the
shell of the check writes its output and exit code to files, and the next Drover takes it back. Flaky retries, ratchet
measuring, batches and remote checks still start over, so the wait stays. See
[operations](../operations.md#a-restart-during-a-check).

## Decisions

1. **Every runner is held, not only the local one.** A restart also stops the remote checks that Drover follows. If they
   could still start, the wait would never end. Lanes, reviews and merges go on, since lanes run in Shed.
2. **The download comes before the wait.** A build that is missing or damaged never holds a check back. The file waits
   next to the binary as `drover.next`.
3. **The restart takes the drive lock.** A drive that began before the wait can still start a check, and a manual drive
   through the API runs its check inside the drive. With the lock held and no check running, neither can be cut off.
4. **A helper process does the swap.** Drover cannot watch its own restart. It starts the installed binary again with a
   hidden `self-update --finish`, which does the swap, the health check and the rollback of `drover self-update`. On macOS
   the helper has its own process group, because launchd ends only the group of the job. On Linux `systemd-run --user`
   starts it, because systemd ends everything in the unit.
5. **Newer means that it contains the installed commit.** Git answers this from the local clone, or else GitHub. A branch
   that was moved back, or that never had the installed commit, installs nothing.
6. **A build is tried once.** `self-update-started` is stored before the helper starts. If that build is not running
   afterwards, for whatever reason, only a newer one is tried by itself. So there is no retry loop even if the helper
   dies. `drover self-update` by hand always tries.
7. **Only the service updates itself.** If launchd or systemd did not start this server, a restart would hit another
   process, so nothing is downloaded and the status says why.

## Limits

- Other work inside the server, such as a ratchet measurement, is not waited for. It starts over, as after any restart.
- The UI is not part of it. `ui_sync_repo` keeps a checkout current, and `drover self-update` installs `[self_update.ui]`.
