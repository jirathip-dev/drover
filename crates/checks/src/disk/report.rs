use crate::shed::{EarlyLaneTmp, HeldWorktree};
use serde::{Deserialize, Serialize};

/// Why a housekeeping pass stopped removing checkouts and build output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StopReason {
    LockContention,
    NoSafeCandidates,
    BudgetMet,
    InventoryUnavailable,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HousekeepReport {
    pub removed_worktrees: Vec<String>,
    /// Relative paths to idle Cargo profiles emptied to meet the worktree budget, keeping their checkouts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed_build_output: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<StopReason>,
    /// Checkouts skipped because a lane, check or job is using them.
    #[serde(default)]
    pub in_use: usize,
    /// Relative paths to ignored Cargo scratch removed to restore the free-space reserve.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed_caches: Vec<String>,
    /// A remaining block on heavy starts, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_wait: Option<String>,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub budget_bytes: u64,
    /// Finished scheduled job lanes closed by this pass.
    #[serde(default)]
    pub harvested_job_lanes: Vec<String>,
    /// Stale Xcode `DerivedData` subdirectories removed by this pass.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed_derived_data: Vec<String>,
    /// Private lane temporary directories removed because their lane is no longer alive.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed_lane_tmp: Vec<String>,
    /// Those of `removed_lane_tmp` that went before their time, because free disk space was below the limit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub early_lane_tmp: Vec<EarlyLaneTmp>,
    /// Worktrees kept because they have uncommitted or unpushed work (or unreadable git state), and lane temporary directories that could not be removed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held: Vec<HeldWorktree>,
    /// Capacity percentage (0..=100) of the filesystem holding `work_dir`, when readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_used_pct: Option<u8>,
}
