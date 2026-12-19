# Drover Architecture Docs

- `crates/laws`: `no_std`, Kani-verified merge and issue invariants.
- `crates/core`: Flow engine (`#3392` recovery cap + dep override), `RepoHost` (Anvil, GitHub, Forgejo), `shed-client` lane runner, `.drover/` & `.gatekeeper/` loader, generic HMAC-SHA256 webhooks, Web Push (VAPID, RFC 8291) alerts, SQLite WAL store.
- `crates/server`: Typed `/api/v1` + SSE, inbound `/api/v1/hooks/{repo}`, Streamable HTTP + stdio MCP (17 tools), optional `--ui-dir` static UI serving (`drover-ui`).
- `crates/cli`: Single `drover` binary.
