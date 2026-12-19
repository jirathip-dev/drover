# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- A README, logo, `CONTRIBUTING.md`, `SECURITY.md`, this changelog and focused docs for the commands, the config
  file and the MCP tools (#32).

### Changed

- drover is now dual-licensed `MIT OR Apache-2.0`, and the crates name their repository (#32).

## [0.1.0]

The first version: a lean orchestrator that drives agent lanes from issue to merged pull request.

### Added

- `drover-laws`: `no_std` merge and issue invariants with Kani proofs: merges only into the integration branch,
  only with every check stage passed at the reviewed head, and a merged issue never reopens (#4).
- A drive loop that queues issues, spawns impl, review and fix lanes through shed in per-issue worktrees, runs
  each repo's checks, and merges verified PRs; optional design, architect and verify stages with owner approval
  and attached design images (#7, #25).
- `RepoHost` adapters for Anvil, GitHub and Forgejo, signed inbound webhooks and event-driven drive ticks (#18).
- Owner asks, issue-level and fleet-wide, with Web Push alerts for asks and rate-limit escalations (#10, #12).
- A REST API under `/api/v1` with a server-sent event stream and event pagination, an MCP server over stdio and
  Streamable HTTP with revocable agent keys, and `--ui-dir` to serve drover-ui (#21).
- Operations commands: `doctor`, `waiting`, `amend`, `land pause|resume`, `clean`, `triage` and
  `lessons check` (#19).
- Jobs: `nightly`, `rethink` (one architect issue for a run of bugs in one subsystem) and `hotspots` (split
  high-churn files), plus configured command and agent jobs (#3, #26).
- Mirrors with a leak check, a GitHub Actions watcher and release publishing (#9).
- Stalled-lane nudges and respawns, shed account rotation on rate limits, and a fleet-wide heavy build slot cap
  (#23, #24).
- GitHub release builds, `drover self-update` with an optional drover-ui sync, and `drover timer install|status`
  for the `dev.drover.serve` and `dev.drover.backup` user jobs (#17).
- Encrypted Litestream backups of `drover.db` (`drover backup`).
