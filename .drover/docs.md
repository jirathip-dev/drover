# Drover Architecture Docs

- `crates/laws`: `no_std`, Kani-verified merge and issue invariants.
- `crates/core`: Flow engine (`#3392` recovery cap + dep override), `RepoHost` (Anvil, GitHub, Forgejo), `shed-client` lane runner, `.drover/` & `.gatekeeper/` loader, generic HMAC-SHA256 webhooks, Web Push (VAPID, RFC 8291) alerts, SQLite WAL store.
- `crates/server`: Typed `/api/v1` + SSE, inbound `/api/v1/hooks/{repo}`, Streamable HTTP + stdio MCP (22 tools, `docs/mcp.md`), optional `--ui-dir` static UI serving (`drover-ui`).
- `crates/cli`: Single `drover` binary; operations commands (`doctor`, `waiting`, `amend`, `land`, `clean`, `triage`, `lessons`) in `docs/operations.md`, backed by `crates/core/src/{doctor,waiting,amend,clean,triage,lessons}.rs`.
- Releases and services (#17): `.github/workflows/{ci,release}.yml` publish `build-<sha7>` / `build-staging-<sha7>`. `crates/core/src/self_update.rs` (`drover self-update`) installs them, using `release.rs`. `timer.rs` (`drover timer`) writes the launchd/systemd jobs through `farrier-service`. `ui_sync.rs` keeps `ui_dir` on `ui_sync_repo`'s integration branch.
- Jobs (`crates/core/src/ops.rs`): built-in `nightly` and `rethink` (`crates/core/src/rethink.rs`, see `docs/jobs.md`) plus configured `[repo.<r>.job.<name>]` jobs.
- Lane liveness (#23): `crates/core/src/liveness.rs` nudges, respawns or escalates silent lanes (`stall_timeout_secs`) and rotates rate-limited lanes to the next Shed account with headroom (`accounts`).
- Ratchet jobs S1 (#6): `crates/core/src/ratchet/` (`recipe`, `measure`, `store`, `verdict`, `link`, `check`, `share`, `file`, `prompt`, `job`; processes only in `lab.rs`), the `ratchet` check part after a green check in `drive.rs`, `drover ratchet ls|measure|file`, and the shared prompt `roles/ratchet.md`. See `docs/ratchet.md` and `docs/architecture/ratchet-jobs/`.
