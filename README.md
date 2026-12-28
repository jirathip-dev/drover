# <img src="assets/logo/drover.svg" width="48" height="48" alt=""> drover

**Drives a herd of coding agents through your issue queue: one lane per issue, checked, reviewed and merged into `staging` only when every gate passes.**

drover is a lean workflow orchestrator for agent lanes. You queue issues; drover gives each one a git worktree and
an agent lane in [shed](https://github.com/jirathip-dev/shed), runs the repo's checks on the pushed branch, sends
it to a review lane, feeds failures back to a fix lane, and merges the pull request when the checks pass at the
exact head that was reviewed. When it needs a decision it opens an owner ask instead of guessing. The merge rules
live in a small `no_std` crate checked by Kani, and a CLI, a REST API with a live event stream and an MCP server
all drive the same core.

> **0.x:** the CLI, API, config and MCP tools may break between minors. drover is developed on a local
> [anvil](https://github.com/jirathip-dev/anvil) (with drover running its own agents) and mirrored to
> [GitHub](https://github.com/jirathip-dev/drover), which carries the releases. Platforms: macOS (Apple silicon)
> and Linux (x86_64). Related tools: [shed](https://github.com/jirathip-dev/shed) (runs the agent lanes),
> [anvil](https://github.com/jirathip-dev/anvil) and [anvil-ui](https://github.com/jirathip-dev/anvil-ui) (the
> local forge and its web UI), [drover-ui](https://github.com/jirathip-dev/drover-ui) (the web UI for drover)
> and [gatekeeper](https://github.com/jirathip-dev/gatekeeper) (the checks).

## Why drover

- **One issue, one lane, one PR.** Each queued issue gets its own worktree, branch `drover/issue-<n>` and agent
  lane. Caps per repo (`max_in_flight`) and across the fleet (heavy build slots) keep the machine responsive.
- **Merges you can trust.** A merge needs a passing check run *and* a passing review at the same head sha, and
  only ever targets the integration branch: `drover-laws` refuses `main` and `master`, and Kani proves it.
- **Asks, not guesses.** Design approvals, stuck lanes, exhausted fix rounds and blocked merges become owner
  asks you answer from the CLI, the UI, a phone push or an MCP client.
- **Any forge, any agent.** Repos can live on Anvil, GitHub or Forgejo. Lanes run through shed, so Claude Code,
  Codex or any other ACP agent can do the work, and drover rotates to another signed-in account when one hits
  its limit.
- **Built for agents on both sides.** [25 MCP tools](docs/mcp.md) (stdio, or Streamable HTTP with revocable
  per-agent keys) let an orchestrating agent queue work, read lanes, answer asks and drive the fleet.
- **Keeps itself current.** `drover self-update` installs the newest build after checking its `SHA256SUMS`,
  restarts the background service and rolls back if the new build does not come up. With `[self_update] auto = true`
  the service does this by itself once its running checks are done.

## Goals

- One owner runs a fleet of repos and agents from one small binary, with the owner deciding only what needs them.
- The merge rules are enforced in code that cannot be skipped, and proved where that is practical.
- The same core behind the CLI, the API and MCP, so every client sees the same state.

## Non-goals

- No git forge of its own: repos are hosted by [anvil](https://github.com/jirathip-dev/anvil), GitHub or Forgejo.
- No agent runtime: lanes run in [shed](https://github.com/jirathip-dev/shed).
- No CI service: checks run locally through each repo's check command or [gatekeeper](https://github.com/jirathip-dev/gatekeeper).
- No multi-tenant hosting or user accounts beyond agent keys. No built-in UI beyond a fallback page:
  [drover-ui](https://github.com/jirathip-dev/drover-ui) is served from a directory.
- No Windows.

## Install

The recommended install is a [GitHub Release](https://github.com/jirathip-dev/drover/releases) binary, checked
against the release's `SHA256SUMS` and then kept current by `drover self-update`. There are two kinds:

- **`v0.x.y`**: a milestone the owner picked, with notes from [CHANGELOG.md](CHANGELOG.md) on what changed. The newest
  one is GitHub's Latest release, which the commands below download. Until the first one is out, Latest is the
  newest `build-<sha7>`.
- **`build-<sha7>`**: every promotion to `main`, named by its commit. `drover self-update` follows these and ignores
  `v0.x.y`, so it can move you past the milestone you installed. `build-staging-<sha7>` are prereleases from `staging`.

Each release carries `drover-aarch64-apple-darwin`, `drover-x86_64-unknown-linux-gnu` and `SHA256SUMS`. The macOS
binary is signed and notarized, except in `staging` prereleases.

```sh
gh release download --repo jirathip-dev/drover --pattern 'drover-aarch64-apple-darwin' --pattern SHA256SUMS
shasum -a 256 -c --ignore-missing SHA256SUMS
install -m 755 drover-aarch64-apple-darwin ~/.local/bin/drover
drover init                  # writes ~/.config/drover/drover.toml
drover timer install         # run `drover serve` as a user job (launchd or systemd) on 127.0.0.1:7780
drover self-update           # later: fetch, check and swap in the newest build, then restart the job
```

Or build from source with a stable Rust toolchain:

```sh
cargo install --locked --path crates/cli
```

drover needs a running [shed](https://github.com/jirathip-dev/shed) 0.5.0 or later for its lanes. Config lives in
`~/.config/drover/drover.toml`, state in `~/.local/state/drover/drover.db`.

## A short tour

```sh
drover attach demo --provider anvil --slug demo \
  --api-url http://127.0.0.1:7781 --integration staging \
  --check-cmd "./.gatekeeper/run check"                   # a repo hosted on a local anvil
drover doctor                                             # shed, accounts, anvil, gatekeeper, backup, worktrees
drover issues new demo --title "Parse dates in UTC" --label bug --enqueue
drover queue ls                                           # queued and in-flight issues
drover drive                                              # one tick: spawn lanes, sync checks, review, merge
drover lanes ls                                           # the agent lanes at work
drover lanes tail drv-demo-1-impl --lines 40              # what a lane is doing
drover needs-you                                          # open questions, stuck lanes and failing mirrors
drover waiting                                            # why each issue waits, and the command that moves it
drover asks ls                                            # decisions waiting on you
drover asks answer <ask-id> "Approve and continue"
drover land pause demo --reason "release freeze"          # hold merges; lanes keep working
drover key create my-agent                                # a Bearer key for MCP over HTTP
drover serve                                              # API, event stream, /mcp and the UI on 127.0.0.1:7780
```

How an issue becomes a merge, in one diagram: [docs/workflow.md](docs/workflow.md).
Every command: [docs/commands.md](docs/commands.md). The config file: [docs/configuration.md](docs/configuration.md).
Everything else: [docs/README.md](docs/README.md).

## Contributing

Issues are welcome; pull requests are by invitation ([CONTRIBUTING.md](CONTRIBUTING.md)). Security reports:
[SECURITY.md](SECURITY.md). Changes: [CHANGELOG.md](CHANGELOG.md).

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your
option (`MIT OR Apache-2.0`).
