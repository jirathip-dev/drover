//! Speed-app network leg (ADR `docs/architecture/ratchet-jobs`, S9): HAR capture parsing, secret scrubbing, and
//! deterministic network metrics, budgets, and findings.
//!
//! A leaf crate with no dependency on `drover-core`, so Cargo caches it independently (core depends on it, so the
//! two still build in sequence). Filing findings as issues and locating a worktree's HAR directories stay in
//! `drover_core::har`. Raw HAR serde types are crate-private; consumers only see [`scrub::Scrubbed`].
//!
//! Invariant: nothing reads, counts, or attaches a HAR except through [`scrub::Scrubbed`]. Raw HAR files are deleted
//! immediately on ingestion.

pub mod analyze;
pub mod b64;
pub mod parse;
pub mod scrub;
pub mod time;
