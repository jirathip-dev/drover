# Contributing

Issues are welcome. Pull requests are by invitation: open an issue first, and a maintainer will ask for a PR
when one fits.

## Where development happens

Primary development runs on a local [anvil](https://github.com/jirathip-dev/anvil), with drover itself driving
the agents that work the issues: branches, pull requests, checks and merges all live there first.
[GitHub](https://github.com/jirathip-dev/drover) is the public mirror and the release channel: `staging` and
`main` are mirrored to it (leak-checked by `drover mirror-sync`), and its release workflow publishes the binaries
that `drover self-update` installs. Issues opened on GitHub are read and carried over
once the owner approves them.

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

## The line-count list

`.drover/arch-baseline.txt` lists the Rust files over 600 lines, so PRs often conflict there. Never take the list from
one side, because its numbers would be wrong. `ci/rebuild-arch-baseline.sh` rebuilds it from the merged code in the
middle of a merge. It refuses when another file conflicts too, or when a listed file is longer than on the branch that is
merged in. Drover runs it with these settings of this repo:

```toml
[repo.drover]
resolve_cmd = "ci/rebuild-arch-baseline.sh"
resolve_files = [".drover/arch-baseline.txt"]
```

## The nightly run on GitHub

`.github/workflows/nightly.yml` runs the gates that only run at night, on Linux and on a Mac: the deep Kani proofs
every day, and the mutation gate `rust/mutants` on Sundays (UTC). `rust/mutants` runs in the Linux half only, because
GitHub's Mac cannot finish it within `cap_secs`. The files under `[rust.mutants]` in `.gatekeeper/config.toml` hold no
code for one system or one processor only, so Linux on x86-64 gives the same answer as the ARM Mac. A test in `ci/tests`
keeps it so.

Every action in `.github/workflows` is pinned to a full commit, with its version in a comment. A test in `ci/tests`
refuses a branch or a tag. It also refuses YAML it cannot read, so write workflows in plain block style: no `{ ... }`
mappings, quoted keys, tags or anchors.

## Pull requests

- Only when invited (see above). Open the PR against `staging`; `main` is reached by promotion.
- New behaviour comes with a test that fails without it.
- A test leaves nothing behind, also when it fails: put its files in a `drover_base::scratch::ScratchDir`, and make a
  template that many tests copy with `drover_store::test_support::shared_fixture`, which keeps it in
  `target/tmp`. `ci/test-leftovers.sh "$(command -v cargo-nextest)"` runs every test and names what is left in the temp
  folder.
- No `unsafe`, `unwrap`, `expect`, `panic!`, `todo!`, `unimplemented!`, `dbg!`, `as` conversions or unchecked
  indexing in production code; clippy enforces it. Code is formatted with `rustfmt.toml` (`max_width = 120`).
- Keep the layers in `.drover/arch.toml`: `laws` uses nothing of ours, the leaf `har` uses `laws`, `core` uses both,
  `server` uses those, and `cli` uses all four.
- The rules for agents and humans alike are in [`.drover/rules.md`](.drover/rules.md).
- Placeholders only in docs, tests and fixtures (`example.com`, `127.0.0.1`, `alice`, `/home/user`): no real
  names, hostnames, tokens or keys.
- Note user-visible changes under `## [Unreleased]` in [CHANGELOG.md](CHANGELOG.md).

By contributing you agree your work is dual-licensed under MIT OR Apache-2.0.

## Milestone releases

Every promotion to `main` publishes `build-<sha7>`. The owner can also publish a `v0.x.y` release:

1. In a PR to `staging`, set `version` in `Cargo.toml` (and refresh `Cargo.lock`), and move the `## [Unreleased]` notes
   in `CHANGELOG.md` under `## [0.x.y] - <date>`.
2. Promote it to `main` and wait for its `build-<sha7>` release: the tag itself does not wait for `ci`.
3. Tag that commit and push the tag to GitHub, since the mirror pushes only branches:

```sh
git tag v0.x.y <sha>
git push git@github.com:jirathip-dev/drover.git v0.x.y
```

`.gitattributes` lets Git keep the lines of both sides when two PRs add to `CHANGELOG.md`. After merging a PR that was
open during a release cut, check that its entry is still under `## [Unreleased]`: the merge could leave it in the
released section.

`.github/workflows/release.yml` publishes nothing when the commit is not on `main`, the version differs from the tag
or the changelog has no section for it. The newest `v0.x.y` by version is marked Latest.

## Signing the macOS binary

`release.yml` runs `ci/release-sign.sh` on the macOS binary of `build-<sha7>` and `v0.x.y` releases. The script signs and
notarizes it, checks the result and removes its temporary keychain. Prereleases from `staging` are not signed.
This happens in the `sign` job, which only downloads the built file: it compiles nothing, installs no toolchain and never
starts the file. The `verify` job after it, without secrets, starts the files that will be published.
The signed file is uploaded as `signed-aarch64-apple-darwin` and the built one stays as it was, so "Re-run failed jobs"
can repeat a failed signing.

The script needs five Actions secrets, which the owner must make available to this repo:

| Name | What |
|---|---|
| `MACOS_CERT_P12` | the Developer ID Application certificate and key, a base64 `.p12` |
| `MACOS_CERT_PASSWORD` | that file's password |
| `ASC_API_KEY_P8` | the App Store Connect API key, a base64 `.p8` |
| `ASC_API_KEY_ID` | its key id |
| `ASC_API_ISSUER_ID` | its issuer id |

If a secret is missing, or Apple refuses the binary, the run fails and publishes nothing. `drover self-update` keeps the
installed version until a rerun succeeds. To check a downloaded release on a Mac:

```sh
shasum -a 256 -c --ignore-missing SHA256SUMS
codesign -dvv drover-aarch64-apple-darwin      # Authority=Developer ID Application: ..., Identifier=drover
codesign -v -R=notarized --check-notarization drover-aarch64-apple-darwin
```
