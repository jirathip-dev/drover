# drover-v2

Lean workflow-lane orchestrator extracted from Drover:

- **`crates/laws`** — `no_std`, Kani-verified merge & issue invariants (`MayMerge` proof token, `staging`-only merge gate).
- **`crates/core`** — Flow engine (`#3392` opt-in recovery cap + dependency deadlock escape), `RepoHost` adapters for **Forgejo** and **GitHub**, `shed-client` lane runner, git bare/worktree manager, SQLite WAL state store with fleet-wide asks (`#3406`) and SHA-256 revocable agent keys.
- **`crates/server`** — Typed `/api/v1` + SSE `/api/v1/stream`, JSON-RPC 2.0 MCP server (stdio + Bearer-authenticated Streamable HTTP `POST /mcp`), and an embedded 4-tab monitor UI (`Asks | Lanes | Queue | Events`).
- **`crates/cli`** — Single `drover-v2` binary (`init`, `attach`, `status`, `queue`, `issues`, `prs`, `lanes`, `asks`, `events`, `drive`, `serve`, `mcp`, `key`).

No custom git forge, no `agent-threads`, no Blocks SDUI. Point it at any Forgejo or GitHub repository and connect any MCP-capable agent (T3 Code, Cooee, Claude Code, Codex).

## Quick start

```bash
drover-v2 init
drover-v2 attach my-repo \
  --provider forgejo \
  --slug owner/my-repo \
  --api-url http://127.0.0.1:3300 \
  --web-url https://forge.tailnet.ts.net:3443 \
  --token-file ~/.config/drover-v2/forgejo.token \
  --integration staging \
  --check-cmd "cargo test --workspace"

drover-v2 key create t3-code
drover-v2 serve --bind 127.0.0.1:7780 --drive-secs 30
```
