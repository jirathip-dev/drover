# drover

Lean workflow-lane orchestrator:

- **`crates/laws`** — `no_std`, Kani-verified merge & issue invariants (`MayMerge` proof token, `staging`-only merge gate).
- **`crates/core`** — Flow engine (`#3392` opt-in recovery cap + dependency deadlock escape), `RepoHost` adapters for **Anvil**, **GitHub**, and **Forgejo**, `shed-client` lane runner, `.drover/` & `.gatekeeper/` repo context, HMAC-SHA256 webhooks, git bare/worktree manager, SQLite WAL state store with fleet-wide asks (`#3406`) and SHA-256 revocable agent keys.
- **`crates/server`** — Typed `/api/v1` + SSE `/api/v1/stream`, JSON-RPC 2.0 MCP server (stdio + Bearer-authenticated Streamable HTTP `POST /mcp`), and static UI serving (`--ui-dir`, e.g. `drover-ui/dist`) with embedded fallback.
- **`crates/cli`** — Single `drover` binary (`init`, `attach`, `status`, `queue`, `issues`, `prs`, `lanes`, `asks`, `events`, `drive`, `serve`, `mcp`, `key`).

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

Managed on macOS via LaunchAgent `dev.drover.serve` (`~/Library/LaunchAgents/dev.drover.serve.plist`), storing config in `~/.config/drover/drover.toml` and state in `~/.local/state/drover/drover.db`.

### Event-driven drive

`drover serve` runs a drive tick as soon as something happens, not only on the `--drive-secs` timer (which stays as a safety fallback):

- **Shed lane events**: a lane's turn ends (`reply`), it runs `git push`, or it exits.
- **Anvil webhooks**: `POST /api/v1/hooks/{repo}` (register with `anvil webhook add --repo <repo> http://127.0.0.1:7780/api/v1/hooks/<repo>`). When `hook_secret` is set, deliveries must carry a matching `X-Anvil-Signature-256`.
- **Changes through drover**: an answered ask or a newly queued issue.

Kicks that arrive within `kick_debounce_ms` (default 500) run as one tick.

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
