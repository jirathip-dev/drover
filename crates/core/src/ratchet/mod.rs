//! Ratchet jobs (ADR `docs/architecture/ratchet-jobs`, slice S1): weekly goal jobs whose number drover measures
//! and that may only improve.
//!
//! - [`recipe`]: how a job finds its recipe in a repo; no recipe is a quiet skip.
//! - [`measure`]: interleaved runs, medians and the noise band.
//! - [`store`]: held values, rows and filed ideas in the event log.
//! - [`verdict`]: the one place a "worse" is decided.
//! - [`link`]: `Idea: #N` and `Whole goal:` in a PR body.
//! - [`check`]: the `ratchet` check part.
//! - [`share`], [`file`]: each job's whole goal, and `drover ratchet file --kind idea --share`.
//! - [`prompt`]: `roles/ratchet.md` and its hedging rule.
//! - [`job`]: the weekly run, `drover ratchet ls` and `drover ratchet measure`.

pub mod check;
pub mod file;
pub mod job;
pub(crate) mod lab;
pub(crate) mod link;
pub(crate) mod measure;
pub(crate) mod prompt;
pub mod recipe;
pub(crate) mod share;
pub(crate) mod store;
pub(crate) mod verdict;
