# Drover Engineering Rules

- Zero `unsafe` code (`unsafe_code = "forbid"`).
- Zero `unwrap()`, `expect()`, `panic!()`, or `todo!()` in production or tests.
- All merges must pass through `drover-laws::merge::grant` (`MayMerge` proof token) and target `staging`, never `main`.
- Keep Drover strictly headless workflow orchestration: no embedded git forge (use `anvil`/GitHub/Forgejo), no Blocks SDUI, no `/desk`, no Cooee-specific hardcoding (use generic webhooks + MCP).
- Preserve compatibility with repo `.drover/` and `.gatekeeper/` conventions.
