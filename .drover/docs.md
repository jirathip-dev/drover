# Drover Architecture Docs

- `crates/laws`: `no_std`, Kani-verified merge and issue invariants.
- `crates/core`: Flow engine (`#3392` recovery cap + dep override), `RepoHost` (Anvil, GitHub, Forgejo), `shed-client` lane runner, `.drover/` & `.gatekeeper/` loader, generic HMAC-SHA256 webhooks, Web Push (VAPID, RFC 8291) alerts, SQLite WAL store.
- `crates/server`: Typed `/api/v1` + SSE, inbound `/api/v1/hooks/{repo}`, Streamable HTTP + stdio MCP (17 tools), optional `--ui-dir` static UI serving (`drover-ui`).
- `crates/cli`: Single `drover` binary; operations commands (`doctor`, `waiting`, `amend`, `land`, `clean`, `triage`, `lessons`) in `docs/operations.md`, backed by `crates/core/src/{doctor,waiting,amend,clean,triage,lessons}.rs`.
- Releases and services (#17): `.github/workflows/{ci,release}.yml` publish `build-<sha7>` / `build-staging-<sha7>`. `crates/core/src/self_update.rs` (`drover self-update`) installs them, using `release.rs`. `timer.rs` (`drover timer`) writes the launchd/systemd jobs through `farrier-service`. `ui_sync.rs` keeps `ui_dir` on `ui_sync_repo`'s integration branch.
- Jobs (`crates/core/src/ops.rs`): built-in `nightly` and `rethink` (`crates/core/src/rethink.rs`, see `docs/jobs.md`) plus configured `[repo.<r>.job.<name>]` jobs.
