# ADR: Spike lane

Status: **accepted**. The owner approved it as drafted on 2026-12-20 (ask q7085: "Approve ADR as drafted — archive
#2085 blocker: none"). The Kani law is a follow-up.

## In short

A spike is a time-boxed research run with no gates. Its deliverable is an answer, not merged code. In drover it is a
**mode of the impl lane** with its own `spike` stage. It pushes to `wip/spike-<slug>`, never opens a PR, and always ends
with a findings note and one promote-or-drop ask. Promote files new issues that start fresh. Drop deletes the branch.

## Context

- Lanes today run `queued → [design] → [architect] → impl → checking → review → [verify] → fix* → ready-to-merge →
  merged` (`IssueStage` in `crates/base/src/model.rs`, `FlowAction` in `crates/queue/src/flow.rs`).
- Optional stages are lane kinds the flow schedules (`PreImplStage`). They hand their output on through
  `WorkflowState.notes`.
- Slots: `max_in_flight` per repo, the global `max_heavy` for `heavy = true` repos, and `serial` locks
  (`service.rs`, drive tick).
- Liveness: `stall_timeout_secs` nudges, then closes, a silent lane (`crates/queue/src/liveness.rs`). There is no wall-clock cap.
- `drover clean` already prunes `wip/` branches older than `wip_days` (default 14) that have no open PR (`crates/core/src/features/clean/`).

## Decisions

### 1. A stage of the impl lane, not a new role

- `queue add <repo> N --spike` sets `QueueEntry.workflow.spike` (a `SpikeState`; `None` means a normal entry). It is
  kept in the existing `workflow` JSON column, so no schema migration is needed. It also works from the REST/MCP
  queue-add calls, so the board and threads can start one.
- A new `IssueStage::Spike` sits between `queued` and the terminal states:
  `queued → spike → waiting-ask (promote|drop) → closed`.
  The `design`, `architect`, `checking`, `review`, `verify`, `fix` and `merge` stages are never entered.
- The flow has one new action, `SpawnSpike`. Its lane reuses the impl lane's runner and worktree. It gets a spike
  prompt: answer the question in the issue body, push to `wip/spike-<slug>`, don't open a PR, and end with the findings
  note.
- Laws: a spike entry can never reach `ready-to-merge` or `Merge`. This is enforced in the flow with a unit test. A
  Kani law in `crates/laws` (spike ⇒ never admits merge) is proposed as an optional follow-up.

*Why not a new role?* Roles are optional, label-selected stages layered around one PR. A spike has no PR, so it is a
different path through the statechart. A mode keeps that path in one place.

### 2. Where it runs and what it counts toward

- It runs where impl lanes run (shed on the mini). This change does not add Air or remote placement. If wanted, that
  is a separate shed-placement issue.
- It **counts toward `max_in_flight`**, because it is a live lane using an agent account. It does **not** take a heavy
  slot, because a spike has no CI build. It still honours `serial` locks.

### 3. Time box

- `spike_timebox_secs` per repo, default `7200` (2h). `--spike-timebox <dur>` overrides it for one entry.
- Drive checks wall-clock time since the spike lane spawned. At the box end it sends the lane one wrap-up prompt:
  "time is up; push what you have and write the findings note now". It allows a grace period
  (`spike_grace_secs`, default 600) and then closes the lane.
- If the lane ends, by itself or by force, without a findings note, drover writes the note itself. That note contains
  the question (from the issue body), "no answer reached in the time box", the last pushed commit on the branch, and
  the lane's last output summary. **The note and the ask are always written.**
- The note is read from the lane's own messages, each whole, not from a tail of its output (#365). A tool call or a plan
  update splits a message, so later messages that hold missing sections are joined on. If only part of a note is found,
  drover posts that part and says the findings were cut off. If the output cannot be read, the note says the answer is
  unknown. Neither recommends dropping the spike.
- A later `## Spike findings` note with its own answer, recommendation and ADR line replaces the earlier one, even when it
  proposes nothing: the lane may have changed its conclusion. A later message that has only some of these and leaves out
  the proposed issues does not replace a fuller note.
- A `## Spike findings` heading at the start of a line comes first. One glued to the text before it counts only when there
  is no such heading. A heading quoted inside a note does not start a new one, unless a section of the note repeats
  after it.
- What the lane says between the proposals and the ADR line is quoted in the note, and its bullets are not filed. If the
  note ends inside the proposals, later messages with ` :: ` items are joined on.
- A spike lane is never respawned on a stall or a quota stop. The time box replaces those retries.

### 4. End: findings note and one ask

- Comment on the issue under the heading `## Spike findings`, with these sections: **Question**, **Answer**,
  **Recommendation**, **Prototype** (a link to `wip/spike-<slug>` at its final sha), and **Proposed issues** (draft
  titles and one-line specs, plus "ADR needed: yes/no").
- A note that may not go on the tracker stays in Drover's database, and the ask says how to read it. See
  [held texts](../public-contracts.md#held-texts) (#197).
- Then one owner ask: `Promote` / `Drop`. The entry is set to `waiting-ask`.
- The ask lists each issue that a promote would file in another repo, with the repo and the title as filed there, and
  says when the tracker of that repo is public. It also says which proposals stay in the spike's repo and why (#385).
- On a public tracker the note, the issues filed there and Drover's own comments mask what belongs to other attached
  repos whose tracker is not public: their `private_names` and slugs, and the name of each one that an item of the note
  proposes an issue for. The ask shows where each issue goes (#197).
- The queue keeps the note without secrets and private names. When the tracker did not get all of it, a promote reads the
  whole one from the held texts, so each proposal is checked as the lane wrote it.
- When the note is held, the ask does not quote its answer or recommendation. It leaves out the title of a proposal that
  the tracker of the spike's repo may not get.
- The ask carries the short answer, the recommendation, a link to the issue, and the PNG mockups from
  `docs/design/spike-<N>/` (#366). Drover keeps its own copies in the `spike_images` table until the ask is settled, so
  cleaning the worktree does not lose them. Showing a lane's HTML in the app needs its own security decision.

### 5. Promote

- drover files **every** proposed issue as a new issue. The owner's 2026-12-03 amendment capped this at 5; #365 lifted
  the cap, because a note with 10 proposals lost half of them.
- Proposals may be grouped under subheadings or group bullets. Only another section of the note or the ADR line ends the
  list. Bullets indented under a proposal are its details and go into that issue's body. A bullet without a spec whose
  nested items have a ` :: ` spec is a group: the nested items are filed, not the bullet. A nested item with only a dash
  (` — `) is a detail, because details often use one. A bullet that says only "None" files nothing.
- An issue from a group names the group in its body. Only an exact repeat (same group, title and spec) is filed once.
- A proposal can name another repo (`- drover: <title> :: <spec>`), by its name in the config or its slug. It is filed
  there when that repo is attached. Otherwise it is filed in the spike's repo and the promote comment says so.
- An issue for another repo has the `private_names` of both repos masked. It is filed in the spike's repo instead when it
  looks like it holds a secret, or when the other tracker is public and the text is about security or names the spike's
  repo while that one is not public. Its branch and commit count as its name. The promote comment says so (#385).
- A promote files only where the ask said. Drover saves the repo, its slug and whether its tracker is public for each
  proposal. When one of these is different at the promote, it files nothing more and opens the ask again with the new
  list. An ask from before this was saved is opened again only when a proposal names another attached repo (#385).
- On a public tracker, the promote comment does not name another repo whose tracker is not public.
- Each new issue's body links back to the spike issue and to the prototype branch "for reference only". On another repo's
  public tracker it says only that a spike in another repo seeded it. A new issue is
  never queued automatically. The owner queues the ones they want.
- If the note says "ADR needed", the first filed issue is an architect-labelled ADR issue.
- The spike issue is closed as `promoted`. The spike branch is never turned into a PR. A PR whose head is a
  `wip/spike-*` branch is refused at merge.

### 6. Drop and retention

- Drop deletes `wip/spike-<slug>` right away and closes the issue as `dropped`.
- After a promote, the branch is kept as a reference and pruned by the existing `wip_days` rule in `drover clean`.
  Nothing new is needed.

### 7. Hard rules still apply

The spike runs under the same hook guard as every lane: no `main` or production, no secrets, no containers. Its
prompt limits pushes to the lane's own `wip/spike-*` ref. On a `drover_push` repo the lane only commits, and drover
scans and pushes the branch when the lane ends. The hook guard lives outside drover, so drover does not
enforce that ref itself. What drover does enforce is that a `wip/spike-*` head is never reviewed or merged.

## Board and thread

The board shows spike entries with a `spike` chip and the time left in the box. Thread events (`spike-started`,
`spike-timebox`, `spike-findings`) go through the normal event stream. drover-ui needs a matching change, filed there.

## Owner answers (q7085)

1. Archive #2085: no blocker.
2. Spikes run on the mini only, as drafted. Air placement is out of scope.
3. The Kani "spike never merges" law is a follow-up. The flow guard and its unit test ship now.

## Out of scope

- Air or remote placement of lanes.
- The drover-ui chip and countdown (a separate drover-ui issue).
