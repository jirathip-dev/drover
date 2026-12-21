//! Ratchet jobs (ADR `docs/architecture/ratchet-jobs`, slices S1, S4–S8): weekly goal jobs whose number drover
//! measures and that may only improve.
//!
//! - [`bench`]: built-in benchmarks (`status-ms`, `idle-pass-mem`) and wall-clock timing for `speed-app` / `speed-build`.
//! - [`bugs`]: deterministic bug-test and mutant-survivor scanner (`drover ratchet bugs`).
//! - [`evidence`] reconciles law and Kani declarations with a Gatekeeper execution report.
//! - [`invariants`]: `[law]` gate, Kani proof, and property-test scanner plus law-list owner approval (`drover ratchet invariants`).
//! - [`recipe`]: how a job finds its recipe in a repo (built-in `speed-build`, `shrink`, `bug-tests`, and `invariants`
//!   language recipes); no recipe is a quiet skip.
//! - [`measure`]: interleaved runs, medians and the noise band.
//! - [`store`]: held values, rows, law approvals, and filed ideas/removals/counterexamples in the event log.
//! - [`verdict`]: the one place a "worse" is decided.
//! - [`link`]: `Idea: #N` and `Whole goal:` in a PR body.
//! - [`check`]: the `ratchet` check part.
//! - [`share`], [`file`]: each job's whole goal, and `drover ratchet file --kind idea|removal|counterexample`.
//! - [`prompt`]: `roles/ratchet.md`, built-in job prompts (`roles/{speed-app,speed-build,shrink,bug-tests,invariants}.md`),
//!   and the hedging rule.
//! - [`job`]: built-in weekly ratchet jobs (`speed-app`, `speed-build`, `shrink`, `bug-tests`, `invariants`),
//!   `drover ratchet ls` and `measure`.

pub mod bench;
pub mod bugs;
pub mod check;
pub mod evidence;
pub mod file;
pub mod invariants;
pub mod job;
pub(crate) mod lab;
pub(crate) mod link;
pub(crate) mod measure;
pub(crate) mod prompt;
pub mod recipe;
pub(crate) mod share;
pub(crate) mod store;
pub(crate) mod verdict;
