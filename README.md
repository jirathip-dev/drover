# drover

Lean workflow-lane orchestrator:

- **`crates/laws`** — `no_std`, Kani-verified merge & issue invariants (`MayMerge` proof token, `staging`-only merge gate).
- **`crates/core`** — Flow engine (`#3392` opt-in recovery cap + dependency deadlock escape), `RepoHost` adapters for **Anvil**, **GitHub**, and **Forgejo**, `shed-client` lane runner, `.drover/` & `.gatekeeper/` repo context, HMAC-SHA256 webhooks, git bare/worktree manager, SQLite WAL state store with fleet-wide asks (`#3406`) and SHA-256 revocable agent keys.
- **`crates/server`** — Typed `/api/v1` + SSE `/api/v1/stream`, JSON-RPC 2.0 MCP server (stdio + Bearer-authenticated Streamable HTTP `POST /mcp`), and static UI serving (`--ui-dir`, e.g. `drover-ui/dist`) with embedded fallback.
- **`crates/cli`** — Single `drover` binary (`init`, `attach`, `status`, `queue`, `issues`, `prs`, `lanes`, `asks`, `events`, `drive`, `serve`, `mcp`, `key`, `self-update`, `timer`, and the operations commands `doctor`, `waiting`, `amend`, `land`, `clean`, `triage`, `lessons`).

No embedded git forge (hosted separately by `anvil`), no `agent-threads`, no Blocks SDUI. Point it at any Anvil, GitHub, or Forgejo repository and connect any MCP-capable agent (T3 Code, Cooee, Claude Code, Codex).

## Quick start

```bash
drover init
drover attach my-repo \
  --provider anvil \
  --slug my-repo \
  --api-url http://127.0.0.1:7781 \
  --web-url https://forge.tailnet.ts.net:3443/api/v1/repos \
  --integration staging \
  --check-cmd "cargo test --workspace"

drover key create t3-code
drover serve --bind 127.0.0.1:7780 --drive-secs 30 --ui-dir ~/Projects/drover-ui/dist
```

Config lives in `~/.config/drover/drover.toml`, state in `~/.local/state/drover/drover.db`.

## Services, releases and self-update

`drover timer install [--force]` writes and loads drover's per-user jobs. On macOS they are LaunchAgent plists, on Linux `systemctl --user` units. `dev.drover.serve` runs `drover serve`, kept alive and logging to `serve.log` beside the state DB. `dev.drover.backup` runs `drover backup stream` when `[backup]` is set. Installing again changes nothing. A job file with other contents is kept unless you pass `--force`. `drover timer status` shows each job's files (`same`, `differs`, `missing`) and whether it is loaded. It exits 1 when a job is not current.

After `ci` passes on a push, `.github/workflows/release.yml` publishes `drover-aarch64-apple-darwin`, `drover-x86_64-unknown-linux-gnu` and `SHA256SUMS`. A push to `main` publishes `build-<sha7>`. A push to `staging` publishes the prerelease `build-staging-<sha7>`. `drover --version` names the build's commit.

`drover self-update [--dry-run] [--channel staging] [--no-restart]` installs the build of the channel's head:

1. It downloads the build to `drover.new`.
2. It checks the file against `SHA256SUMS` and checks that `--version` names the expected commit.
3. It keeps the old binary as `drover.old` and swaps the new one in with one rename.
4. It restarts `dev.drover.serve`. If the serve does not answer `/api/v1/health` with the new commit in time, the old binary is put back.

A build that is not published yet is reported as waiting, not as an error.

```toml
ui_dir = "~/Projects/drover-ui/dist"   # what `drover serve` serves when --ui-dir is not given
ui_sync_repo = "drover-ui"             # after each drive, fast-forward ui_dir's git checkout to the repo's integration branch

[self_update]
channel = "main"                       # or "staging"
# health_timeout_secs = 30

[self_update.drover]
repo = "drover"                        # its head on `channel` names the build
# github = "owner/drover"              # default: the repo's first GitHub mirror (read with `gh release download`)
# releases_dir = "~/forge/releases/drover"   # <tag>/<asset> read before GitHub

[self_update.ui]                       # optional: install drover-ui-dist.tar.gz into ui_dir
repo = "drover-ui"
```

`ui_sync_repo` and `[self_update.ui]` are two ways to keep the UI current. Use one: `self-update` leaves a `ui_dir` that is inside a git checkout to `ui_sync_repo`.

### Event-driven drive

`drover serve` runs a drive tick as soon as something happens, not only on the `--drive-secs` timer (which stays as a safety fallback):

- **Shed lane events**: a lane's turn ends (`reply`), it runs `git push`, or it exits.
- **Anvil webhooks**: `POST /api/v1/hooks/{repo}` (register with `anvil webhook add --repo <repo> http://127.0.0.1:7780/api/v1/hooks/<repo>`). When `hook_secret` is set, deliveries must carry a matching `X-Anvil-Signature-256`.
- **Changes through drover**: an answered ask or a newly queued issue.

Kicks that arrive within `kick_debounce_ms` (default 500) run as one tick.
A tick and a CLI `drover drive` take turns on `drive.lock`; one that waits longer than `drive_lock_wait_ms` (default 30000) gives up with an error instead of stalling.

### Per-repo lane settings

```toml
[repo.my-repo]
private_names = ["Client Co"]   # $DROVER_PRIVATE_NAMES for checks and lanes; scrubbed from stored logs
mcp = ["docs"]                  # the only MCP servers lanes get, from the worktree's .mcp.json
hook_secret = "…"               # optional Anvil webhook signing secret

[repo.my-repo.env]              # extra variables for check runs and lanes
FOO = "bar"
```

Lanes never inherit the user's global MCP servers from `~/.claude.json`: Claude lanes run with `strictMcpConfig`.

### Design and architect stages

```toml
[repo.my-repo]
roles = ["architect", "design", "impl", "rev"]  # pre-impl stages run in this order
approve_pre_impl = true                         # default: owner approves each stage before the next one
```

An issue runs a pre-impl stage when it carries the stage's label (`role_labels`, default the stage name). When a `design` or `architect` lane finishes, drover posts its notes on the issue and opens an owner ask (`kind` is the stage) with options `Approve and continue`, `Request revisions` and `Park issue`. Any `docs/design/*.png` the lane left in its worktree is attached: the ask's `images` lists them, and `GET /api/v1/asks/{id}/images/{name}` serves each by file name. Approving runs the next stage (or impl). Requesting revisions, or answering with your own feedback, reruns the stage with that feedback in its prompt. Repos without pre-impl stages never pause for approval.

### Heavy build slots

Repos with big builds (Rust, Xcode, Swift) can share a fleet-wide limit, so several of them never build at the same time and run the host out of memory:

```toml
max_heavy_in_flight = 1   # top level; default 2; 0 pauses heavy builds (old name `max_heavy` still works)

[repo.my-app]
heavy = true
```

Each impl or fix lane of a `heavy` repo holds a slot while it is building (`starting`, `running` or `working`). A lane stuck on the owner or a quota (`blocked`, `waiting-approval`, `rate-limited`) does not. A heavy repo's local check run needs a free slot but does not keep it, and a repo with no check command never waits for one. When no slot is free, the issue waits with `heavy build slot busy`, even when a dependency override would let it pass its repo's `max_in_flight`. Review, verify, design and architect lanes never take a slot. `GET /api/v1/status` reports `heavy: {active, max, holders}` (plus flat `heavy_in_flight` / `heavy_cap`), and each repo's `heavy` and `max_rounds`.

### Stalled lanes and account rotation

```toml
accounts = ["guyjrt", "jk", "work"]   # rotation order; empty: the signed-in accounts `shed account ls` lists

[repo.my-repo]
stall_timeout_secs = 1200             # 0 turns the stall watch off
```

Each drive tick fingerprints every live lane's recent output. A lane with no new output for `stall_timeout_secs` is nudged once; still silent a timeout later, it is closed and its stage respawned, at most `max_rounds` times before an owner ask (`lane-stalled` events). New output a timeout or more after the nudge or respawn counts as recovery: the lane's next silence is nudged again, and its respawn count starts over. A lane that reports `rate-limited` makes drover switch to the next account in `accounts` that Shed shows with headroom (signed in, no running limit, every usage window under 100%) and respawn it there (`account-rotated`). New lanes of that provider then start on the picked account, ahead of `[repo].account` and `default_account`. `/api/v1/status` lists each provider's active account, rotation order and quota under `accounts`.

## Operations

| Command | What it does |
|---|---|
| `drover doctor` | Checks shed, signed-in accounts, Anvil health, Gatekeeper, the Litestream backup and worktrees; exits 1 on a failed row |
| `drover waiting [--repo r]` | Why each queued or in-flight issue waits (cap, blocker, owner ask, checks, review, recovery, land hold), who it waits on, and the command that moves it |
| `drover amend <repo> <issue> "<line>" [--replace]` | Owner note on a queued or in-flight issue: issue body `## Amendments`, every later impl/fix prompt, and its live lane |
| `drover land pause\|resume [repo]` | Holds PR merges (per repo, or fleet-wide without one) while lanes keep working; `drover land status` lists holds |
| `drover clean [--repo r] [--yes]` | Prunes dead lanes, orphan worktrees and stale `drover/issue-*` / `wip/` remote branches; a dry run without `--yes` |
| `drover triage <verb>` | `close`, `fold`, `label`, `dedupe`, `age`, `promote`, `gather`; never touches an issue with a live lane, open PR, open ask or `keep` label |
| `drover lessons check [--run]` | Lints `.drover/rules.md` and `.drover/lessons/*.md`; `--run` runs their checks' shell commands (trusted repos only) |

`drover queue add` refuses a PR number or an issue the host doesn't have. See [docs/operations.md](docs/operations.md).

## Jobs

`drover jobs ls [--repo <r>]` lists every job of a repo; `drover jobs run [--repo <r>] [--force]` runs the due ones (`drover serve` does this on its own). Two jobs are built in:

- **`nightly`**: runs the full check on the integration branch daily when `local_nightly = true`, and files a `bug` issue when it fails.
- **`rethink`**: on for every repo, daily; it files nothing unless `architect` is in `roles`. When 3 or more bugs or follow-ups land in one subsystem within 14 days, it files one `rethink: <repo> <subsystem>` issue for the architect stage, listing them, and blocks the idle ones on it. When that issue's PR merges, drover closes the blocked issues and ticks the follow-ups fixed. See [docs/jobs.md](docs/jobs.md).

Override a built-in job key by key under the repo, for example:

```toml
[repo.my-repo.job.rethink]
enabled = false        # switch it off
# interval_secs = 3600 # or run it hourly
```

Other `[repo.<r>.job.<name>]` tables add jobs that run a `cmd`, or spawn an agent lane with `prompt`.

## Web Push alerts

Browsers and installed PWAs can get a push when an owner ask opens or a repo enters rate-limit or recovery mode. Turn sending on with a VAPID subject in `drover.toml`:

```toml
[push]
subject = "mailto:you@example.com"   # without it, subscriptions are kept but nothing is sent
# ttl_secs = 86400
```

The UI fetches `GET /api/v1/push/vapid-key`, registers `/sw.js`, and posts `PushSubscription.toJSON()` (plus an optional `label`) to `POST /api/v1/push/subscribe`. `DELETE /api/v1/push/subscribe` with `{"endpoint": …}` turns a device off. Subscriptions and the VAPID key live in `drover.db`. Devices the push service reports as gone (404/410) are pruned.
