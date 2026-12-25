# ADR: Cloud lanes

Status: accepted (owner decision, 2026-12-24, drover#327).

## In short

An impl lane of a listed repo can run on a throwaway cloud VM. Shed owns the VM. Drover decides which lanes may go, and
keeps Git, the pull request, checks, review and the merge on this host. It is off by default.

## Decisions

1. **Shed owns the machine.** Creating, limiting, syncing and deleting VMs, and signing the agent in without a login on
   the VM, is `run` with `cloud` in Shed. Other tools use the same code. Drover holds no provider name, key or budget.

2. **Drover decides who goes.** Shed cannot know which repos the owner allows or which names are private. The scan runs
   on this host before Shed is asked, and any error in it keeps the lane here.

3. **Drover does the fallback, not Shed.** The cloud prompt says that there is no remote and that Drover opens the PR,
   which is wrong for a lane on this host. The account, environment and `TMPDIR` differ too. So Shed is told not to fall
   back, and Drover starts its ordinary lane instead.

4. **Drover pushes for a cloud lane on every host.** On Anvil a local lane pushes and opens its PR itself. A VM cannot, so
   the queue entry remembers that its last lane was a cloud lane, and Drover takes the path it already has for GitHub and
   Azure DevOps, with its leak scan.

5. **The PR's text comes in the final message.** Only commits leave the VM, and the text names the head commit, so it
   cannot be in a commit. Drover reads it from the lane's separate messages, because Shed's plain text can join two of
   them on one line, and writes it to the usual file in the worktree. It reports a PR that got no text, since the VM is
   gone by then. The commits that come back could contain a link that leads out of the worktree, so Drover never reads or
   writes a PR body file through one, then or in a later check.

6. **Only the first try goes to the cloud.** If a cloud lane ends without a result, the retry runs here. A broken setup
   on the VM then costs one try and not all of them. The queue entry remembers the try, so an owner's retry, an unparked
   issue and a stalled lane's replacement run here as well.

7. **A cloud lane is harvested only after it closed.** Closing copies the last commits back. Shed answers `kill` with
   success even if that copy failed and only says so in the lane's report, so Drover reads the report before it removes the
   lane. If the copy is not confirmed, the lane stays tracked and the next drive tries again. The stall watch and account
   rotation wait for it too, and the queue entry remembers that such a lane was stopped before its work was done. If
   commits are missing for good, the owner decides, because a partial branch looks like a finished one. A text Drover does
   not know counts as not confirmed. The wait ends when the VM's lifetime is over: Shed 0.4.0 keeps an old failure in the
   report after a later copy worked, so waiting for the text to go could take forever.

   Copied commits are not a finished result either. Shed writes the same "uncommitted changes" note for a lane that
   ended its turn and for one that its lifetime cut off. So Drover also reads the lane's transcript: only a last turn
   that ended by itself counts as finished. That is one with the stop reason `end_turn`: Shed also writes a reply for a
   turn that a usage limit, an expired login or a cancel cut off, so any other or unknown reason counts as cut off. Shed
   gives a reply that is only a limit message the reason `end_turn` too, so Drover asks Shed (`agents.match`) whether
   the text is one. A lane that was `rate-limited` just before the close counts as cut off as well. Shed replaces that
   state with its note when it closes the VM, so Drover looks before the kill and remembers it if the close fails. The
   time Shed keeps for the last ended turn is not enough, because it stays while a later turn runs and is set for failed
   turns, so a lane without a readable transcript is not finished. A lane that is gone from Shed before Drover closed it
   has neither a note nor a transcript, so the owner decides.

8. **A repo's pinned account rotates on a VM as it does here.** A lane that Shed may not move to another account would sit
   at its limit and hold its slots. So Drover closes it and goes on here with the next account. Without a pinned account,
   Shed changes it on the VM and Drover stays out.

## Limits

- The drive waits for a start, at most 3 minutes.
- A cloud lane still takes a heavy build slot of this host while it runs.
