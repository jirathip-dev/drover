# Contributing

Issues are welcome. Pull requests are by invitation: open an issue first, and a maintainer will ask for a PR
when one fits.

## Where development happens

Primary development runs on a local [anvil](https://github.com/jirathip-dev/anvil), with drover itself driving
the agents that work the issues: branches, pull requests, checks and merges all live there first.
[GitHub](https://github.com/jirathip-dev/drover) is the public mirror and the release channel: `staging` and
`main` are mirrored to it (leak-checked by `drover mirror-sync`), and its release workflow publishes the binaries
that `drover self-update` installs. Issues opened on GitHub are read and carried over.

## Run the gates locally

```sh
./.gatekeeper/run check
```

It runs every gate through the pinned [gatekeeper](https://github.com/jirathip-dev/gatekeeper), which fetches
itself (checked against the sha256 in `.gatekeeper/config.toml`) and its tools: the core and rust packs (fmt,
clippy with the banned APIs, tests, cargo-deny, the layer check in `.drover/arch.toml`, hygiene, the PR body) and
drover's own law gates in `.gatekeeper/gates/` (the Kani proofs of `crates/laws`). One gate runs alone with
`--gate`, e.g. `./.gatekeeper/run check --gate rust/clippy`; `./.gatekeeper/run list` lists them. A merge into
`staging` needs the gates to pass on the PR's head.

For a quick loop on one crate, `cargo nextest run -p drover-core <filter>`.

## Pull requests

- Only when invited (see above). Open the PR against `staging`; `main` is reached by promotion.
- New behaviour comes with a test that fails without it.
- No `unsafe`, `unwrap`, `expect`, `panic!`, `todo!`, `unimplemented!`, `dbg!`, `as` conversions or unchecked
  indexing in production code; clippy enforces it. Code is formatted with `rustfmt.toml` (`max_width = 120`).
- Keep the layers in `.drover/arch.toml`: `laws` uses nothing of ours, the leaf `har` uses `laws`, `core` uses both,
  `server` uses those, and `cli` uses all four.
- The rules for agents and humans alike are in [`.drover/rules.md`](.drover/rules.md).
- Placeholders only in docs, tests and fixtures (`example.com`, `127.0.0.1`, `alice`, `/home/user`): no real
  names, hostnames, tokens or keys.
- Note user-visible changes under `## [Unreleased]` in [CHANGELOG.md](CHANGELOG.md).

By contributing you agree your work is dual-licensed under MIT OR Apache-2.0.
