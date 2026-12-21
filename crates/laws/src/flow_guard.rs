//! Flow safety guard laws: retry-round cap, repeated-failure recovery cap, spike branch isolation, and start-work gate.

/// Branch prefix for spike prototype branches; PRs from these branches are reference-only and never merged.
pub const SPIKE_BRANCH_PREFIX: &str = "wip/spike-";

/// Whether `branch` is a spike prototype branch (`wip/spike-*`), which must never be merged.
#[must_use]
pub fn is_spike_branch(branch: &[u8]) -> bool {
    branch.starts_with(SPIKE_BRANCH_PREFIX.as_bytes())
}

/// Decision when a check, review, verify, or conflict requires a fix round: proceed to `next_round` or escalate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoundOutcome {
    Fix { next_round: u32 },
    Escalate,
}

/// Decide whether another fix round fits within `max_rounds` without overflowing `round`.
#[must_use]
pub fn round_outcome(round: u32, max_rounds: u32) -> RoundOutcome {
    if round >= max_rounds {
        RoundOutcome::Escalate
    } else {
        RoundOutcome::Fix { next_round: round + 1 }
    }
}

/// Effective in-flight cap after applying the `#3392` repeated-failure recovery freeze.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecoveryCap {
    pub cap: usize,
    pub active: bool,
}

/// When `auto_recovery` is enabled, the repo is not paused, and at least 2 occupied issues have repeated
/// failures across distinct heads, freeze new starts at `configured_cap.min(occupied)` so existing work drains.
#[must_use]
pub fn recovery_cap(
    configured_cap: usize,
    auto_recovery: bool,
    paused: bool,
    occupied: usize,
    repeated_failures: usize,
) -> RecoveryCap {
    if !auto_recovery || paused || repeated_failures < 2 {
        RecoveryCap {
            cap: configured_cap,
            active: false,
        }
    } else {
        RecoveryCap {
            cap: configured_cap.min(occupied),
            active: true,
        }
    }
}

/// Gate result before starting work on an issue without an open PR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartGate {
    InFlightCap,
    RetryBackoff { remaining_secs: i64 },
    Allow,
}

/// Enforce the in-flight cap and pre-PR impl retry backoff before spawning pre-impl or impl work.
#[must_use]
pub fn start_work_gate(
    can_start_new: bool,
    in_flight: bool,
    has_pre_impl: bool,
    now: i64,
    impl_retry_after: Option<i64>,
) -> StartGate {
    if !can_start_new && !in_flight {
        return StartGate::InFlightCap;
    }
    if !has_pre_impl {
        if let Some(retry_after) = impl_retry_after {
            if now < retry_after {
                return StartGate::RetryBackoff {
                    remaining_secs: retry_after.saturating_sub(now),
                };
            }
        }
    }
    StartGate::Allow
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spike_branch_matches_exact_prefix_only() {
        assert!(is_spike_branch(b"wip/spike-"));
        assert!(is_spike_branch(b"wip/spike-123-explore"));
        assert!(!is_spike_branch(b"wip/spike"));
        assert!(!is_spike_branch(b"drover/issue-123"));
        assert!(!is_spike_branch(b"staging"));
    }

    #[test]
    fn round_outcome_enforces_max_rounds_without_overflow() {
        assert_eq!(round_outcome(0, 0), RoundOutcome::Escalate);
        assert_eq!(round_outcome(0, 3), RoundOutcome::Fix { next_round: 1 });
        assert_eq!(round_outcome(2, 3), RoundOutcome::Fix { next_round: 3 });
        assert_eq!(round_outcome(3, 3), RoundOutcome::Escalate);
        assert_eq!(round_outcome(4, 3), RoundOutcome::Escalate);
        assert_eq!(round_outcome(u32::MAX, u32::MAX), RoundOutcome::Escalate);
    }

    #[test]
    fn recovery_cap_activates_only_when_auto_recovery_unpaused_and_two_repeated_failures() {
        assert_eq!(
            recovery_cap(5, false, false, 2, 3),
            RecoveryCap { cap: 5, active: false }
        );
        assert_eq!(recovery_cap(5, true, true, 2, 3), RecoveryCap { cap: 5, active: false });
        assert_eq!(
            recovery_cap(5, true, false, 2, 1),
            RecoveryCap { cap: 5, active: false }
        );
        assert_eq!(recovery_cap(5, true, false, 2, 2), RecoveryCap { cap: 2, active: true });
        assert_eq!(recovery_cap(2, true, false, 4, 3), RecoveryCap { cap: 2, active: true });
    }

    #[test]
    fn start_work_gate_enforces_in_flight_cap_and_impl_backoff() {
        assert_eq!(start_work_gate(false, false, false, 10, None), StartGate::InFlightCap);
        assert_eq!(start_work_gate(false, false, true, 10, None), StartGate::InFlightCap);
        assert_eq!(start_work_gate(false, true, false, 10, None), StartGate::Allow);
        assert_eq!(start_work_gate(true, false, false, 10, None), StartGate::Allow);
        assert_eq!(
            start_work_gate(true, false, false, 10, Some(25)),
            StartGate::RetryBackoff { remaining_secs: 15 }
        );
        assert_eq!(start_work_gate(true, false, false, 25, Some(25)), StartGate::Allow);
        assert_eq!(start_work_gate(true, false, true, 10, Some(25)), StartGate::Allow);
    }
}
