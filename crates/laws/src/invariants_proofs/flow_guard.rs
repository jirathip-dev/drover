use super::prefix;
use crate::flow_guard::{
    is_spike_branch, recovery_cap, round_outcome, start_work_gate, RoundOutcome, StartGate, SPIKE_BRANCH_PREFIX,
};

#[cfg(not(feature = "deep"))]
const BRANCH_LEN: usize = 12;
#[cfg(feature = "deep")]
const BRANCH_LEN: usize = 16;

#[kani::proof]
fn round_cap_never_exceeds_max_rounds_or_overflows() {
    let round: u32 = kani::any();
    let max_rounds: u32 = kani::any();

    match round_outcome(round, max_rounds) {
        RoundOutcome::Fix { next_round } => {
            assert!(round < max_rounds);
            assert!(next_round <= max_rounds);
            assert!(next_round == round + 1);
            assert!(max_rounds > 0);
        }
        RoundOutcome::Escalate => {
            assert!(round >= max_rounds);
        }
    }
}

#[kani::proof]
fn recovery_cap_freezes_when_repeated_failures_reach_two() {
    let configured_cap: usize = kani::any();
    let auto_recovery: bool = kani::any();
    let paused: bool = kani::any();
    let occupied: usize = kani::any();
    let repeated_failures: usize = kani::any();

    let res = recovery_cap(configured_cap, auto_recovery, paused, occupied, repeated_failures);
    assert!(res.cap <= configured_cap);
    if !auto_recovery || paused || repeated_failures < 2 {
        assert!(!res.active);
        assert!(res.cap == configured_cap);
    } else {
        assert!(res.active);
        assert!(res.cap <= occupied);
        assert!(res.cap <= configured_cap);
    }
}

#[kani::proof]
#[cfg_attr(not(feature = "deep"), kani::unwind(14))]
#[cfg_attr(feature = "deep", kani::unwind(18))]
fn spike_branch_guard_blocks_all_wip_spike_prefixes() {
    let raw: [u8; BRANCH_LEN] = kani::any();
    let branch = prefix(&raw);
    let pfx = SPIKE_BRANCH_PREFIX.as_bytes();

    let blocked = is_spike_branch(branch);
    let mut matches_prefix = branch.len() >= pfx.len();
    if matches_prefix {
        let mut i = 0;
        while i < pfx.len() {
            if branch.get(i) != pfx.get(i) {
                matches_prefix = false;
            }
            i += 1;
        }
    }
    assert!(blocked == matches_prefix);
}

#[kani::proof]
fn start_work_respects_in_flight_cap_and_retry_backoff() {
    let can_start_new: bool = kani::any();
    let in_flight: bool = kani::any();
    let has_pre_impl: bool = kani::any();
    let now: i64 = kani::any();
    let impl_retry_after: Option<i64> = kani::any();

    match start_work_gate(can_start_new, in_flight, has_pre_impl, now, impl_retry_after) {
        StartGate::InFlightCap => {
            assert!(!can_start_new && !in_flight);
        }
        StartGate::RetryBackoff { remaining_secs } => {
            assert!(can_start_new || in_flight);
            assert!(!has_pre_impl);
            assert!(remaining_secs >= 1);
            assert!(matches!(impl_retry_after, Some(t) if now < t));
        }
        StartGate::Allow => {
            assert!(can_start_new || in_flight);
            if !has_pre_impl {
                if let Some(t) = impl_retry_after {
                    assert!(now >= t);
                }
            }
        }
    }
}
