# Workflow

How a queued issue becomes a merge. `staging` stands for the repo's integration branch. The word in brackets is the
stage that `drover queue ls` and `drover waiting` show.

<!-- workflow diagram: generated from crates/queue/src/workflow.rs, do not edit -->
```mermaid
flowchart TD
    Queued["Queued<br/>(queued)"]
    Write["Lane writes the code and opens a PR<br/>(impl)"]
    Plan["Design or architect lane writes notes<br/>(design, architect)"]
    Spike["Spike lane looks for an answer<br/>(spike)"]
    Base{"Behind staging or conflicting?"}
    Update["Drover merges staging into the PR"]
    Check["Official check<br/>(checking)"]
    Rounds{"Fix rounds left?"}
    Review["Independent review<br/>(review)"]
    Merge["Merge into staging<br/>(ready-to-merge, merged)"]
    Verify["Second review<br/>(verify)"]
    Fix["Fix lane<br/>(fix)"]
    Ask["Ask the owner<br/>(waiting-ask)"]
    Parked["Parked<br/>(parked)"]
    Closed["Closed without a merge<br/>(closed)"]
    Queued -->|a slot is free, blockers done| Write
    Queued -->|asks for a plan first| Plan
    Queued -->|queued as a spike| Spike
    Queued -->|already has a PR| Base
    Plan -->|notes ready| Write
    Write -->|PR open| Base
    Base -->|behind| Update
    Base -->|up to date| Check
    Base -->|conflict| Rounds
    Update -->|new commit| Base
    Check -->|pass| Review
    Check -->|pass, but staging moved| Update
    Check -->|fail or conflict| Rounds
    Review -->|pass| Merge
    Review -->|pass, second review on| Verify
    Review -->|fail or conflict| Rounds
    Review -->|no verdict, and staging moved| Update
    Verify -->|pass| Merge
    Verify -->|fail or conflict| Rounds
    Merge -->|conflict| Rounds
    Rounds -->|yes| Fix
    Rounds -->|no| Ask
    Fix -->|new commit| Base
    Fix -->|no new commit, check still green| Review
    Ask -->|another round| Fix
    Ask -->|park| Parked
    Ask -->|spike: promote or drop| Closed
    Spike -->|findings ready| Ask
```
<!-- end of workflow diagram -->

A lane that ends without a result starts again at the same step. If that keeps happening, Drover asks the owner.
An impl lane that finds that no PR is needed or possible says so, and
[Drover asks at once](operations.md#an-impl-lane-that-ends-without-a-pr).

## Step by step

When something looks stuck, run `drover waiting`. It says why each issue waits, who has to act and, when there is
one, the command that moves it. The limits and switches behind each step are in [Configuration](configuration.md).

| Step | What happens | What it waits for | When it is stuck |
|---|---|---|---|
| Queued | Nothing yet. An issue queued from an existing PR joins at the "behind or conflicting" question. | A free slot in the repo, and every blocker merged or closed | `waiting` names the blockers, including one nobody queued |
| Design or architect lane | Optional. A lane writes notes for the code lane and touches no code. | The lane, then usually the owner's approval | Answer the ask |
| Code lane | A lane works in its own checkout, pushes a branch and opens a PR. | The lane; in repos with big builds, also a build slot | Read it with `drover lanes tail <name>` |
| Behind or conflicting? | Drover compares the PR with `staging`. It asks this again after every new commit. | Nothing | A draft PR, or one from a fork, stops here and `waiting` says so |
| Update | Drover merges `staging` into the PR itself, with no lane. A repo command can [rebuild conflicting generated files](configuration.md#conflicts-in-generated-files). The new commit needs a new check. | A clean, unused checkout | See [unfinished edits](operations.md#unfinished-edits-before-an-update) |
| Official check | Drover runs the repo's check command on the exact PR commit. With Gatekeeper, the [PR body](configuration.md#the-pr-body-gate) must pass its own gate first. | Its turn. By default full checks run one at a time on the Drover host, [those of lanes included](configuration.md#one-full-check-at-a-time), and big builds may also need a slot. A repo can use other check runners (see below) | `checks running` is normal. `waiting` names the runners a check waits for, or says why none can take it. For an error see [local checks](operations.md#local-checks-during-a-daemon-drive) or [check runners](configuration.md#check-runners) |
| Independent review | A separate lane reads the PR and answers pass or fail. | The lane, or an earlier PR that changes the same files (see below) | Read the review lane |
| Second review | Optional (`verify`). Another lane tests the PR against the issue's acceptance criteria. | The lane | Read the verify lane |
| Merge | Drover merges the reviewed commit and no other. A repo can set a [quick check](configuration.md#a-quick-check-right-before-a-merge) of the merged tree that must pass first. The stage stays `review` or `verify` until it lands. | A landing hold, if one is set, or the pause after a failed merge. After three failed tries it asks you | `drover land status`, then `drover land resume`. For a failed merge see [reviewed merges](operations.md#anvil-reviewed-merges) |
| Fix lane | A lane gets the failure or conflict and pushes a new commit, which starts again from the top of the loop. | The lane, and a build slot as for the code lane | Read the fix lane |
| Ask the owner | Drover stops and asks when the fix rounds are used up, or at once when a fix changed neither the code nor the PR description and the check failed again. | Your answer | `drover asks ls`, then `drover asks answer` |
| Parked | Drover leaves the issue alone. | You | `waiting` prints the command that queues it again |

## Around the main path

- **Design and architect lanes** run before the code when the repo turns them on and the issue has the matching label.
  The owner can approve the notes, ask for changes or park the issue.
  See [design and architect stages](configuration.md#design-and-architect-stages).
- **Second review** (`verify`) runs only in repos that turn the role on. A merge then needs both reviews to pass on
  the same commit.
- **A failed review** goes whole to the issue, in several comments if the host limits their length, and to the fix lane.
  The message with the latest verdict counts. Everything from the first earlier message with a finding or a list is
  included, and so is a later message with one. The message right before the verdict is included too, unless the verdict
  message has its own list that starts with a numbered first finding and a severity. A fail that names no finding of its
  own, with a number or a severity, keeps the last review that does, also when a pass came between. A message that only
  says what the reviewer does next, such as "Checking the tests now.", is left out. If other earlier messages are left
  out, the text says how many. `VERDICT: PASS` must stand alone on its line and does not count in a code block, in
  backticks, in a quote, indented like code or struck out. A quote goes on until a blank line or a heading, also on lines
  without `>`, and backticks can hold several lines. After a code fence whose end is unclear, no pass counts, so leave a
  blank line before the verdict and close each fence at its own indentation. A fail may have a label or a reason, such as
  `Final verdict: FAIL (blocking)` or `Correction: FAIL`, in any Markdown emphasis. If a later line may take a pass back
  but is not clear, such as "I retract that" or a new P1 finding, the review has no verdict and that round fails. A
  review over 12,000 characters is saved in the lane's worktree as `target/gatekeeper/findings.md`, and the prompt holds
  its beginning and names the file. The `tail` of a `review-verdict` or `verify-verdict` event is the start of the
  review, up to 1,200 characters. If the review is longer, the text before its first finding is held to 400 characters.
  Text that is cut says so. Drover posts on the issue only after the result is saved, so a result it drops, for example
  because the lane was stopped, or the PR was replaced or has a new head on the host, leaves no comment. If the host
  refuses a comment, a `review-comment-failed` event has the reason in `comment_error` and the drive report says it too.
- **Later reviews are less strict.** From the fifth review of a PR on, only P0 and P1 findings fail it, also in the
  second review (`verify`). Every failed review counts, whoever repaired the PR. `blockers_only_from_round` sets another
  number for a repo. See [review rounds](configuration.md#review-rounds).
- **A review that ended with an error** is never a pass. That is a turn the provider ended with an error, a refusal or a
  limit, or a lane that ended in the middle of its turn, also while it waited for an approval or an answer. A lane that
  is over counts as finished only if its last report to Shed says so. The transcript must also show that the last turn,
  the turn with the verdict and every turn between them ended normally (`end_turn`). Shed's report is only about the
  last turn, and it drops an early stop when an idle lane hibernates. If the transcript does not show it, cannot be read
  or has no message from the reviewer, that counts as an error too. Drover never reads a review from the screen, because
  the screen also shows the prompt with the owner's policy and older verdicts. Drover posts what the reviewer wrote on
  the issue, or nothing if there is no message, logs a `lane-ended` event with the reason in `error`, and runs the
  review again. After a second error at the same commit it asks the owner. This does not use up a fix round.
  A fail from such a turn still counts, and the findings then start with a note that some may be missing. The second
  review (`verify`) works the same way.
- **A PR that does only part of its issue** leaves the issue open. The rule: the PR body has `Refs #N` or `Part of #N`
  for its own issue, and no closing word right before that number, such as `Fixes #N` or `Closes #N`. A body with
  neither closes the issue, and so does a body with both. Drover reads the body when the PR merges. A closing word does
  not count in code, in a quote, in struck out text, or right after a word like "not", "partly" or "instead of", so
  "does not close #N" is fine. It covers the number right after it and a list joined by commas or `and`, not the next
  line or list item. A number that names another repo, such as `org/other#N` or a link to it, never counts.
  The issue then leaves the queue as merged, with a comment that names the PR and says that the rest is still to do.
  Drover does not queue it again by itself. File the rest as a new issue, or run `drover queue rm <repo> <N>` and then
  `drover queue add <repo> <N>`. An issue that waits on it may start, as after any merge. The `merged` event has
  `part: true`. The lane that writes the code is told this rule. A bundle issue always closes, because the issues its PR
  does not finish [go back to the queue](operations.md#bundles) on their own.
- **Spikes** answer a question instead of shipping code. They have a time limit and never get a PR, a check, a review
  or a merge. A spike ends with a findings note, and the owner promotes it into new issues or drops it.
  See [spikes](operations.md#drover-queue-add-repo-issue---spike---spike-timebox-2h).
- **Overlap holds**: when two PRs change the same files and may not merge cleanly together, the later one passes its
  check and then waits for the earlier one to land before its review.
  See [overlapping pull requests](configuration.md#overlapping-pull-requests).
- **Merge turns**: when the integration branch moves while a PR is checked, the PR is updated and checked again. It then
  has a place in line, and later merges in that repo wait until it lands or fails.
  See [merge turns](configuration.md#merge-turns).
- **Batches** are off by default. With `batch_max` above 1, the reviews come before the first check. Drover then checks
  several reviewed PRs once on their combined commit and merges that commit. If the check fails, it finds the PR that
  broke it, and only that PR goes to a fix lane. The diagram shows the default order.
  See [batches](configuration.md#batches-of-reviewed-pull-requests).
- **Check runners** are the places an official check can run. The default is the Drover host alone. A repo can list
  other machines in order of preference, and each runner can be set to take more than one check at once. A check goes
  to the first runner in the list with a free slot. If a runner is unavailable or gives no verdict, the next one gets
  the check. That is not a failed check and uses no fix round. If no runner is left, the issue waits. A check that
  this host breaks, such as with a full disk, [runs again](operations.md#a-check-that-the-host-breaks). Batches are
  always checked on the Drover host, and none form while another machine is the repo's first choice.
  See [check runners](configuration.md#check-runners).
- **A paused repo** starts nothing: no lanes, checks, reviews, merges or scheduled jobs. Lanes already running carry
  on, and Drover saves the result of each one that ends. Mirrors are still pushed. To hold only merges, use
  `drover land pause` instead.

Outside this loop:

- **Promotion to `main`** is the owner's step. Drover never merges an issue's PR into `main`.
  See [tested snapshots](commands.md#tested-snapshots).
- **Mirrors** copy branches to another host after a merge. They never decide one.
- **Releases** are built by the mirror's own workflows, from what is already merged.

## Checks

Only the official check can block a merge. The reviews are a separate requirement.

```mermaid
flowchart TD
    L["Lane's own check, before it hands over"] --> O["Official check: drover/checks on the exact PR commit"]
    O -->|fail| F["No merge: fix lane or owner"]
    O -->|"pass, and the reviews pass"| M["Merge into staging"]
    M --> C["Mirror's own CI, where the repo has one"]
    M --> N["Nightly jobs"]
    C -->|fail| B["Reported after the merge, which stays"]
    N -->|fail| B
```

- **The lane's own check** lets the lane find and fix failures while it still has the work in hand. Drover does not
  count it. An impl lane runs the tests that the issue and the repo's instructions ask for. A fix lane runs the full
  check, or a short one if the repo wants that. See [light checks](configuration.md#light-checks-in-fix-lanes).
- **The official check** is the run Drover starts itself, on its own host or on another check runner. The result is
  recorded as `drover/checks` on that one commit, so a new commit needs a new run. For a batch, that commit is the
  combined one.
- **One at a time.** A full check on the Drover host waits until no other one runs there, whether a lane or Drover
  started it. See [one full check at a time](configuration.md#one-full-check-at-a-time).
- **Nightly jobs** run slower checks on code that is already merged. A trusted red run files a bug.
  See [jobs](jobs.md).
- **The mirror's own CI** runs on the merged commit, on the mirror's host. It can hold back a promotion or a release,
  but it cannot undo the merge.

By default the full check runs twice, because the two runs answer different questions. The lane's run is a claim: it may have
covered an earlier commit or files that were never pushed. The official run is the proof, started by Drover on
exactly the commit it will merge.

"Heavy" is not a kind of check. It marks repos whose builds are big, and limits how many of those builds run at the
same time. A heavy repo runs the same checks and may wait longer for them.
See [heavy build slots](configuration.md#heavy-build-slots).

### What a public mirror shows

Nothing from Drover by default. A result belongs to one commit, and the merge makes a new one that the official check
never ran on. With status publishing on, the mirror can still say that the same files passed before the merge.

```mermaid
flowchart TD
    P["PR commit passes the official check"] --> S["Squash merge makes a new commit on staging"]
    S --> M["Mirror pushes staging"]
    M --> C["The mirror's own CI runs, where the repo has one"]
    M --> T{"Status publishing on for this repo?"}
    T -->|"no, the default"| X["The mirror shows no Drover result"]
    T -->|yes| E{"Result recorded for the exact commit at the tip?"}
    E -->|yes| G["The mirror shows drover/checks, pass or fail"]
    E -->|"no, the usual case"| F{"Did Drover record at the merge that the files equal the checked PR commit?"}
    F -->|yes| H["The mirror shows drover/checks: same files, checked before the merge"]
    F -->|no| X
```

The "same files" status is for display only. It names the PR commit that was checked, does not claim that the merge
commit was, and counts for no merge or promotion. If a newer check of that PR commit fails later, the status turns red.
See [squash merges with the same files](outbound-ci.md#squash-merges-with-the-same-files).

A merged commit gets its own result only when someone checks that exact commit, normally as part of a promotion.
[Outbound CI](outbound-ci.md) explains how to turn publishing on and record such a result.

## Changing this page

The first diagram is generated from the table in `crates/queue/src/workflow.rs`. A test compares that table with what
`flow::decide` really does and fails when either one has a move the other lacks. After changing the table, run:

```sh
cargo run -p drover -- workflow --write docs/workflow.md
```

The rest of the page, including the two check diagrams, is written by hand.
