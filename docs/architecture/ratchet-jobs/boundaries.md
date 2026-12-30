# Module boundaries and statecharts

## Modules

The ratchet and setup modules are in `crates/ratchet/src/features/`, `needs.rs` and `jobs.rs` are in
`crates/base/src/`, and the doctor is in `crates/core/src/features/doctor/`.

| Module | Owns | May call | Called by |
|---|---|---|---|
| `ratchet/recipe.rs` | language detection, `resolve` | `needs` (paths), the checkout's files | `jobs`, `ratchet/measure`, `setup_scan` (the optional recipe gap) |
| `ratchet/measure.rs` | interleaved runs, medians, band | `runner` (the only process door), `gate_clock`, `heavy` | the `ratchet` check part, `jobs` (weekly head measure), `drover ratchet measure` |
| `ratchet/link.rs` | `Idea: #N` and `Whole goal:` in the PR body → `Link`, `WholeGoal` | `events` (read `ratchet-filed`, lanes, merges) | `gate` (merge), the check part (which metrics), `turn done` (`RATCHET_AIM`) |
| `ratchet/verdict.rs` | `verdict(&Row) -> Verdict`, `Refusal` | nothing (pure; a proptest law in S1: monotone in head, symmetric in `Better`) | `gate` (merge), the check part |
| `ratchet/store.rs` | `Held` projection, the `ratchet-*` events | `events` | `jobs`, `gate` (writes `ratchet-moved` at merge), `api` (read only) |
| `ratchet/file.rs` | `drover ratchet file`, `place(&Share)` | `hygiene::file`, `queue`, `curator::propose` (removal), the ask path | `cli` |
| `needs.rs` + `crates/base/needs/*.toml` | the registry, generated `Need`, `path(Need)` | nothing | every module that names a repo path |
| `setup_scan.rs` | `drover setup scan`: evaluate needs, run tools' `setup --json` | `needs`, `runner`, `tools` (the `.agents/tools.toml` CLIs), `ratchet/recipe`, `events` | `cli` (the `setup` job's check runs it as a command) |
| `jobs.rs` | `ratchet`, `playbook`, `close_gone` keys, item `fleet` | `ratchet/recipe`, `ratchet/measure`, `ratchet/store` | `timer` tick, `cli` |
| `gate.rs` | `RATCHET_WORSE`, `RATCHET_FLAT`, the law-digest `OWNER_APPROVE` | `ratchet/verdict`, `ratchet/link`, `ratchet/store` | `merge` |
| `doctor` | one row per open gap | `events` (last `setup-scanned`) | `cli` |
| `crates/api` `/api/v1/setup`, the Setup screen | read model | events only: no git, no runner on the request path | the board |

Rules:

- `jobs` never runs a tool's `setup --json` itself. The `setup` job's check is the `drover setup scan` command,
  so the job mechanism stays generic.
- `ratchet/verdict` is pure and the only place a "worse" is decided; merge, check and the weekly run share it.
- Only `ratchet/store` writes `ratchet-*` events; only `setup_scan` writes `setup-scanned`.
- No module reads `.drover/`, `.gatekeeper/` or `.agents/` by a literal path but through `needs::path`. A suite
  test enforces it.
- core gains no dependency on api or server; api reads the new events like any other.

## Statechart 1: a ratchet job's weekly run

```mermaid
stateDiagram-v2
    [*] --> Due: tick, every elapsed
    Due --> Skipped: resolve = Skip(why)
    Skipped --> [*]: job-skipped (once per why)
    Due --> Measuring: resolve = Recipe
    Measuring --> Seeded: no Held, or another host
    Measuring --> Slipped: head worse than Held past band
    Measuring --> Holding: within band or better
    Seeded --> Filed
    Slipped --> Filed: issue's first task: restore, PRs since named
    Holding --> Filed
    Filed --> Lane: queued by share (whole-goal ideas first), playbook mark
    Lane --> NoStep: done --no-change "no step this week"
    Lane --> PR: push, turn done
    PR --> FixRound: ratchet part red (RATCHET_WORSE / RATCHET_FLAT: no Better, no idea link)
    PR --> Linked: no Better, names Idea #N of this job
    Linked --> Moved: merged (flat: no ratchet-moved)
    FixRound --> PR
    PR --> Moved: merged, ratchet-moved per Better metric
    NoStep --> [*]
    Moved --> [*]
```

`Filed` also skips while the job's issue is still open (`its issue #N is open`), as every job does today.

## Statechart 2: one metric's held value

```mermaid
stateDiagram-v2
    [*] --> Unset
    Unset --> Held: ratchet-seeded (first)
    Held --> Held: ratchet-moved (a merge made it better)
    Held --> Slipped: ratchet-slipped (a weekly run found it worse)
    Slipped --> Held: ratchet-moved (the restoring merge)
    Held --> Held: ratchet-seeded (host changed)
    Held --> Recount: ratchet-recount (a merge with an approved lower count)
    Slipped --> Recount: ratchet-recount
    Recount --> Held: ratchet-seeded (the next weekly run)
```

A held value never moves toward worse: only `ratchet-moved` changes it, and merge writes that only from a row
whose verdict is `Better`. After an approved lower count there is no held value until a weekly run counts again.
From then on, an improvement of that count whose base is above the held value leads to a new count, not to a move.

## Statechart 3: one gap

```mermaid
stateDiagram-v2
    [*] --> Absent
    Absent --> Listed: scan finds it, required = false (Setup screen only)
    Absent --> Open: scan finds it, required (setup job files "setup: <fleet> <item>", queue end)
    Open --> Open: scan finds it again (title open: files nothing)
    Open --> Closed: scan no longer prints it (close_gone: gap-closed, issue closed)
    Open --> Closed: its PR merges (the next scan agrees, nothing to do)
    Closed --> Open: it comes back (a new issue; the title is free again)
    Listed --> Absent: scan no longer finds it
```

For `scope = "tool"` the same chart runs on the tool's fleet, keyed by the title there, so many callers reporting
one tool gap keep one issue.
