# ADR: Cloud lanes

Status: accepted (owner decision, 2026-12-24, drover#327). Fix lanes were added later (drover#489).

## In short

An impl lane of a listed repo can run on a throwaway cloud VM, and so can a fix lane, with a list of its own. Shed owns
the VM. Drover decides which lanes may go, and keeps Git, the pull request, checks, review and the merge on this host.
It is off by default.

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

6. **Only the first try of an impl lane goes to the cloud.** If it ends without a result, the retry runs here. A broken
   setup on the VM then costs one try and not all of them. The queue entry remembers the try, so an owner's retry, an
   unparked issue and a stalled lane's replacement run here as well. Fix lanes have a rule of their own, in decision 11.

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

   This is how an impl lane ends. A fix lane ends as decision 11 says, without a question to the owner.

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
    again just before the local start. If the VM takes the name even later, only that issue waits for the next drive. A
    fix lane has a name of its own for each start, so this is only about impl lanes.

    Such a lane was never the issue's lane. Closing it asks the owner nothing, opens no PR and tells the next lane
    nothing about commits, whatever Shed says about the copy. If it cannot be closed yet, only its own issue waits. Drover
    remembers every failed start and not only a timeout, because looking costs one listing and a missed VM costs hours.

11. **In a cloud repo, every message to a running lane is scanned (drover#528).** Drover also writes to a lane after its
    start: `drover amend`, the note about an issue that left the bundle, the request to correct a PR body, the end of a
    spike's time and the nudge of a silent lane. All of them go through one function. It scans the text for secrets and
    private names, as it does with the first prompt, and also refuses text in which Drover masked a name (`***`). Such text
    is not sent. The caller is told what kind of finding it was, but not the text. `drover amend` still saves its note with
    the issue, and later impl and fix prompts have it.

    In a repo of `[cloud] repos` or `fix_repos` this holds for every lane, wherever it runs. Shed finds a lane by its name alone, and a VM
    that comes up late can take the name of a lane on this host at any moment. Drover tried to tell the two apart, and each
    review found one more order of events in which it could not. So it no longer tries. The price: a note with a private name
    reaches no running lane of such a repo, also none on this host.

    In every other repo a message is sent as it is if Shed lists the lane as one on this host with the right repo and issue.
    If Shed does not answer or lists something else, Drover scans.

    A text that did not arrive is reported as such, also for the nudge and the end of a spike's time. The time limits go
    on all the same: a silent lane is replaced and a spike is closed, whether or not the lane could be told. So `nudged` and
    `wrapup_at` in the database mean that Drover told the lane or tried to.

    What somebody sends with Shed itself (`shed send`) does not go through Drover and is not scanned by it. And a VM that
    comes up after its repo was taken out of the lists is no longer covered: see
    [cloud lanes](../configuration.md#cloud-lanes) for what to do before.

12. **Fix lanes may go to a VM too (drover#489).** A cloud fix works in a folder made only for it. It may only add commits on
    top of the exact PR head it started from, and its result is published as a whole or set aside as a whole. Every doubt
    means that the fix runs on this host. `fix_repos` is a list of its own, so nothing changes for a repo that already
    uses cloud VMs for new work.

    The issue asked for four answers before the build:

    | Question | Answer |
    |---|---|
    | Retries | A result that was set aside is followed by the same round on this host. If it was unknown, incomplete, empty or did not contain the start, all later fixes of the PR run here. After any other reason only the next one does. |
    | Merge conflicts | They stay here, and so do rebases, bundles and repos with `mcp` servers. The merge needs refs and tools of this host. |
    | What the prompt holds | The findings, the PR's text and both branch names. It is scanned like the prompt of new work. A finding, or `***` anywhere in it, keeps the fix here, because the owner decided that nothing is masked and then sent. |
    | Machine limit | Shed's own limit counts for both kinds of lanes. If no VM is free, the fix takes a VM or a build slot here, whichever is free first, and it goes before new work of its repo. |

    *A folder of its own.* The issue's normal checkout can hold work of the owner or of an earlier lane, and nothing
    proves whose it is. So a cloud fix never writes, resets or deletes anything there. It gets a new folder
    (`cloud-fix-<id>`) on a new local branch (`drover-cloud/<id>`), both at the PR's head. The lane's name ends with the
    same id. Drover looks at the id before it prompts, closes or removes a lane, so it never takes another lane for its
    own.

    *The start is exact.* Drover fetches the PR's branch and the integration branch. If the normal checkout or its local
    branch has something that the PR lacks, the fix stays here. The scan covers the prompt and every commit that is not on
    the integration branch. Refs of this run hold both commits. Shed packs the tip of the folder and the ref of the
    integration branch, and has no option to name the commit (Shed 0.7.0). So Drover looks at the folder right before it
    asks, and again before it sends the prompt. If the folder moved meanwhile, the lane is removed without a prompt.
    Shed gives the VM the Git name and email that are configured for the folder, so both are scanned like the prompt. In a
    repo of `fix_repos`, no fix or rebase starts, here or away, before Shed answers and lists no live lane for the issue,
    the PR or its branch. A lane that Drover just stopped can still work there.

    *One helper for Git.* All Git commands of a cloud fix ignore the settings of this host that change what a command
    does. The address comes from Drover's config and never from a remote's push address. If a Git setting replaces exactly
    that address, nothing starts and nothing is pushed. A push names one branch and sends no tags, no hook runs, and
    untracked files and files that Git is told to overlook count as edits. A command that takes longer than 2 minutes
    counts as no answer.

    *A table of its own.* The loan is a row in `cloud_runs`, and not a field of the queue entry. The entry is saved as a
    whole from many places, and each of them would have had to keep the loan. Saving the row takes the issue, the PR and
    its branch in one step. Until the row gives them back, nothing else works on them, also no other issue that uses the
    same branch, and a removal from the queue is refused with the reason.

    *Drover can stop at any point.* These steps are saved, and none is taken back. The next drive goes on at the first
    one that is not saved.

    | Step | What is saved | After a restart |
    |---|---|---|
    | Reserved | The issue, the PR and its branch are taken. | There is no lane yet. What was made is removed, and the fix starts anew without a round. |
    | Asked | Shed is about to be asked. | Drover never asks again and never sends the prompt. It removes the lane if it is there. The loan ends when Shed says that there is no such lane, 20 minutes or more after the request if nobody ever saw it. |
    | Prompted | The prompt may have been sent. | The lane is stopped, because nothing tells whether the prompt arrived. |
    | Running | The prompt was sent. | Drover goes on watching the lane. |
    | Stopped | The lane has ended. | Drover waits until Shed says that the VM is gone, or its lifetime is over. |
    | Noted | How the last turn ended, the proposed text, the folder's tip and every known doubt. | Only this note and the pins decide. Drover removes the lane until it is gone, and publishes the result or sets it aside. |
    | Decided | Published or set aside, and what it means for the next fix. | A decision is never looked at again. Only the cleanup is left. |

    The 20 minutes are a copy of Shed's own limit for a start. A new Shed can change it, so compare the two after an
    update.

    *Every known commit gets a ref that never moves.* Each commit that Shed names, and the folder's tip, is pinned in the
    clone. If Git cannot do that, nothing is noted, removed or published until it can. The first final report counts. If
    Shed changes it later, or has the lane no more before the note, the result is unknown for good.

    *Publishing depends on data, not on a sentence.* For an impl lane Drover reads what Shed wrote for people about the
    copy. For a fix it reads `cloud.ended`, which Shed 0.7.0 sends for shed#982 under other names than the issue
    proposed:

    | In the rule | In `cloud.ended` |
    |---|---|
    | `head` | `commit` |
    | `landed` | `branch` is `at`. With `past` or `lacks` the result did not arrive as a whole. |
    | `pending` and `gone` | `deleted`. Until it is true, Drover takes it that something may still arrive and that the VM may be up. |
    | `kept` | `kept`. Drover checks that this ref holds exactly the last commit. |
    | `unsaved` | `unsaved_lost`, only for people |

    A Shed that does not send it leaves the result unknown, so nothing is published and later fixes of the PR run here.

    *Text and commits count as one.* Drover replaces the PR's text and then pushes exactly the last commit, and Git
    compares the PR's head again during the push. If the host refuses the text, nothing is pushed. Drover does not read
    Git's error texts, because the push may have arrived in spite of them. It reads the branch again instead. If the
    branch is still at the start, the next drive pushes the same commit once more, three times at most. Each try is counted
    before it is made, so tries that got no answer and tries before a restart count too. If the branch has
    the commit, Drover is done. If it is somewhere else, the result is set aside. Without an answer Drover waits. Right
    before each change it reads the row once more, because the owner may have stopped the lane meanwhile.

    *A stop by the owner counts for good.* It is saved with the loan when it is asked for, also a park. A later unpark
    does not undo it.

    *Some fixes stay here.* Besides those in the table above, leaked text must not leave this host, and a fix with commits
    that an earlier impl lane left behind needs refs of this host. The reasons that may travel are listed in the code, so
    a new kind of fix stays here until somebody adds it.

    *A Shed that starts no VM is asked once in a drive.* A start can take the full 3 minutes, and several fixes of a repo
    would each wait that long while no other repo moves. So after a start that Shed refused or did not answer, no other lane
    of the repo asks for a VM until the next drive. A full machine limit is answered at once and does not count, and neither
    does a fix that Drover itself keeps here.

    *The checks in the prompt are for the VM.* It has no Drover and takes no part in the turns of this host, so the prompt
    names the check command without `drover full-check`.

    *Fixes go first in their repo.* In a repo that has both lists, a new issue is looked at after the PRs, so a fix
    gets the last VM. Nothing that runs is stopped. Repos keep their usual turns, because a repo that always came
    first would also take every free build slot from repos without cloud lanes.

    *An own event kind.* A cloud fix starts with `cloud-fix-started` and ends with `cloud-fix-ended`. `spawn-fix` and
    `lane-ended` stay for lanes on this host, because the recovery of a checkout reads them as proof of who worked in it.

## Limits

- The drive waits for a start, at most 3 minutes.
- Checks and review of a cloud lane's PR run on this host, and its fix lanes too if `fix_repos` does not list the repo.
  They still use the heavy build slots.
- The findings and notes in a fix prompt can name files, logs or addresses of this host. The prompt tells the agent that
  they are not on the VM, but Drover does not look for them.
- The PR's text goes out just before the push, as for lanes on this host, so that host CI sees it at the new head
  ([multi-host](multi-host.md)). If the host then refuses the push, or somebody pushes between Drover's look and its
  push, the PR has the new text without the new commits until a later lane replaces it. Drover says so in its report and
  to the next fix lane.
- A repo whose fixes need a Mac should not be in `fix_repos`. A single issue cannot be marked as needing this host.
- A new issue of one repo can take the last VM although a fix of another repo waits for one. The fix then waits for the
  next free VM or build slot.
- Drover drives no paused repo while its lanes are live, and no issue that left the queue. A late VM of one of these stays
  until the repo is resumed or its lifetime ends.
- Drover cannot tell whether a VM is really gone if Shed does not say so. It records such a VM once, with the lifetime of
  `vm_ttl_mins` at its start, and does not end it.
- Shed cannot be told which commit to send. If somebody changes the folder of a cloud fix in the seconds between Drover's
  look and Shed's copy, that commit reaches the VM without a scan. The lane then gets no prompt, and nothing it has is
  published.
- If a push arrived, its answer was lost, and somebody sets the branch back to exactly the start, Drover pushes the same
  commits once more.
- A push can arrive after Drover looked at the branch for the last time and set the result aside. The next fix then finds a
  moved branch, as after any push of somebody else.
- A fix whose result was set aside for a reason that counts only once can go to a VM again after its issue left the queue
  and came back.
- `drover kill` saves the stop of a cloud fix, and the next drive ends its lane. So the VM ends one drive later.
- A folder stays for good if Shed never says that nothing more will arrive, or if somebody changed or uses it. An event
  says where it is, and Drover never looks at it again.
- A fix that Drover first finds in the drive in which new work takes the last VM runs here.
- If the host never answers, the result of a fix waits for it, and the issue with it. Drover does not give up by itself,
  because a push may have arrived.
- A commit that somebody makes by hand in the folder of a cloud fix counts as the lane's.
- Do not go back to an older Drover while a cloud fix is out. It does not know the loan, so it would start another fix.
- The low-disk hold of heavy repos applies to cloud lanes too, because their worktree and later checks are on this host.
