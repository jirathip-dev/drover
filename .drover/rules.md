# drover rules

- Never use `unsafe`, `unwrap`, `expect`, `panic`, `todo`, `unimplemented`, `dbg!`, `as` conversions, or unchecked indexing in production code (enforced by: rust/clippy).
- Every PR targets `staging` only; `drover-laws` hard-refuses `main` and `master` (enforced by: local/law-merge-target).
- Merge only when every check stage passes at the exact reviewed head SHA (enforced by: local/law-merge-head).
- Never reopen a merged issue except via an explicit revert of its landing (enforced by: local/law-merged-stays).
- Keep all code formatted with `rustfmt.toml` (`max_width = 120`) and dependency licenses clean (enforced by: rust/fmt).

- Keep Rust, TypeScript and TSX source and tests free of comments except a single line of public API documentation, `// SAFETY:` directly above unsafe code and issue-linked `// TODO(#N)` notes (enforced by: core/arch). See [public API contracts](../docs/public-contracts.md) for field and error semantics.
