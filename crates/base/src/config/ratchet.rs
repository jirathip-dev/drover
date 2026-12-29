use serde::{Deserialize, Serialize};

/// How long the ratchet part of a check may measure.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RatchetLimits {
    /// The most one ratchet measure run may take, in minutes (a metric's `budget_secs` is capped by it).
    pub ratchet_measure_max_minutes: u64,
    /// The most all of one PR check's ratchet measure runs may take together, in minutes; past it the part fails.
    pub ratchet_check_max_minutes: u64,
}

impl Default for RatchetLimits {
    fn default() -> Self {
        Self {
            ratchet_measure_max_minutes: 30,
            ratchet_check_max_minutes: 60,
        }
    }
}
