# drover rules

- Never use `unsafe`, `unwrap`, `expect`, `panic`, `todo`, `unimplemented`, `dbg!`, `as` conversions, or unchecked indexing in production code (enforced by: rust/clippy).
- Every PR targets `staging` only; `drover-laws` hard-refuses `main` and `master` (enforced by: local/law-merge-target).
- Merge only when every check stage passes at the exact reviewed head SHA (enforced by: local/law-merge-head).
- Never reopen a merged issue except via an explicit revert of its landing (enforced by: local/law-merged-stays).
- Keep all code formatted with `rustfmt.toml` (`max_width = 120`) and dependency licenses clean (enforced by: rust/fmt).

- Keep Rust, TypeScript and TSX source and tests free of comments except a single line of public API documentation, `// SAFETY:` directly above unsafe code and issue-linked `// TODO(#N)` notes (enforced by: core/arch). See [public API contracts](../docs/public-contracts.md) for field and error semantics.

Reviews, as a trial until 31 December 2026:

- A review finding blocks a PR only if it can happen in real use: one owner, a private network, one Mac and a cloud machine, about 20 repos. The finding names that realistic case; anything else is a follow-up (enforced by: none).
- These always block: private names or secrets that get out, a security hole, lost work, a wrong merge, a wrongly closed issue, a PR or lane that is stuck without a word, and a missing main goal of the issue (enforced by: none).
- From the second review on, look only at the earlier findings, the lines changed since then, and what those lines can break (enforced by: none).
- A rare race, such as a process number that is used again between two looks, is a follow-up, unless it has a realistic trigger and can end a process that is not Drover's (enforced by: none).
