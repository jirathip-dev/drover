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
   Shed changes it on the VM and Drover stays out. Before a start it is the same (drover#485): a pinned account at its
   limit is rotated or waited for, and without one the VM starts whatever the accounts here say. If that VM does not start
   and no account here has room, the issue waits for an account instead of a build slot.

9. **A cloud lane takes no heavy build slot of this host (drover#331).** The slots protect this host's CPU and memory, and
   the lane's builds run on the VM. So a cloud lane starts while all slots are full, or when `max_heavy_in_flight = 0`
   pauses builds here. `max_in_flight` of the repo and the number of VMs in Shed's own `[cloud]` section limit cloud
   lanes. Drover has no third number for it, because Shed owns the machines and their budget. A fallback does build here,
   so it starts only if a slot is free. Otherwise the failed start uses up the issue's one cloud try, and the issue waits
   for a slot like any local lane. Without that, every drive would wait up to 3 minutes for the same failing start.

   A failed start also ends the repo's cloud tries for that drive. A waiting issue does not count toward
   `max_in_flight`, so otherwise one outage would use up the try of every queued issue, each after its own wait. A scan
   that refuses does not end them, because it is about one issue and costs no wait.

   Shed's refusal because all VMs are in use is not a failure. The issue keeps its try and waits for a VM or a slot,
   whichever is free first. Shed 0.4.0 has no error code for it, so Drover knows it by its text
   (`cloud machine(s) in use, limit is`). If that text changes, the refusal counts as a failed start again: one issue per
   drive then loses its try.

10. **A VM that comes up after the wait is closed, not used (drover#331).** Shed 0.4.0 goes on with a start after Drover
    stopped waiting, and allows 7 minutes for creating the VM alone. A local lane that starts at once takes the name, so
    Shed deletes the late VM. An issue that waits for a slot leaves the name free, so the VM's lane comes up under it,
    without a prompt. It would use up a VM until its lifetime ends and block the local start. So the queue entry
    remembers a failed start (`cloud_late`), and each drive closes a cloud lane that has the issue's impl name. It looks
    again just before the local start. If the VM takes the name even later, only that issue waits for the next drive.

    Such a lane was never the issue's lane. Closing it asks the owner nothing, opens no PR and tells the next lane
    nothing about commits, whatever Shed says about the copy. If it cannot be closed yet, only its own issue waits. Drover
    remembers every failed start and not only a timeout, because looking costs one listing and a missed VM costs hours.

11. **In a cloud repo, every message to a running lane is scanned (drover#528).** Drover also writes to a lane after its
    start: `drover amend`, the note about an issue that left the bundle, the request to correct a PR body, the end of a
    spike's time and the nudge of a silent lane. All of them go through one function. It scans the text for secrets and
    private names, as it does with the first prompt, and also refuses text in which Drover masked a name (`***`). Such text
    is not sent. The caller is told what kind of finding it was, but not the text. `drover amend` still saves its note with
    the issue, and later impl and fix prompts have it.

    In a repo of `[cloud] repos` this holds for every lane, wherever it runs. Shed finds a lane by its name alone, and a VM
    that comes up late can take the name of a lane on this host at any moment. Drover tried to tell the two apart, and each
    review found one more order of events in which it could not. So it no longer tries. The price: a note with a private name
    reaches no running lane of such a repo, also none on this host.

    In every other repo a message is sent as it is if Shed lists the lane as one on this host with the right repo and issue.
    If Shed does not answer or lists something else, Drover scans.

    A text that did not arrive is reported as such, also for the nudge and the end of a spike's time. The time limits go
    on all the same: a silent lane is replaced and a spike is closed, whether or not the lane could be told. So `nudged` and
    `wrapup_at` in the database mean that Drover told the lane or tried to.

    What somebody sends with Shed itself (`shed send`) does not go through Drover and is not scanned by it. And a VM that
    comes up after its repo was taken out of `[cloud] repos` is no longer covered: see
    [cloud lanes](../configuration.md#cloud-lanes) for what to do before.

## Limits

- The drive waits for a start, at most 3 minutes.
- Checks, review and fix lanes of a cloud lane's PR run on this host, so its checks and fix lanes still use the heavy
  build slots.
- Drover drives no paused repo while its lanes are live, and no issue that left the queue. A late VM of one of these stays
  until the repo is resumed or its lifetime ends.
- The low-disk hold of heavy repos applies to cloud lanes too, because their worktree and later checks are on this host.
