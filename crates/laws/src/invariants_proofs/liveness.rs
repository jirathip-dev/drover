use super::prefix;
use crate::liveness::{
    job_lane_stalled, job_stall_timeout_secs, next_account_index, stall_step, StallStep, StallWatch,
    JOB_EMPTY_LOG_TIMEOUT_SECS,
};

#[cfg(not(feature = "deep"))]
const ACCOUNTS: usize = 4;
#[cfg(feature = "deep")]
const ACCOUNTS: usize = 8;

#[kani::proof]
fn stall_step_never_skips_nudge_or_exceeds_max_rounds() {
    let watch: StallWatch = kani::any();
    let now: i64 = kani::any();
    let timeout_secs: u64 = kani::any();
    let max_rounds: u32 = kani::any();

    let step = stall_step(watch, now, timeout_secs, max_rounds);

    if timeout_secs == 0 {
        assert!(step == StallStep::Fine);
        return;
    }

    let timeout = i64::try_from(timeout_secs).unwrap_or(i64::MAX);
    let silent = now.saturating_sub(watch.changed_at);

    if silent < timeout {
        assert!(step == StallStep::Fine);
    } else if !watch.nudged {
        assert!(step == StallStep::Nudge);
    } else if watch.respawns < max_rounds {
        assert!(step == StallStep::Respawn);
    } else {
        assert!(step == StallStep::Escalate);
    }

    if !watch.nudged {
        assert!(step != StallStep::Respawn && step != StallStep::Escalate);
    }
    if step == StallStep::Respawn {
        assert!(watch.nudged && watch.respawns < max_rounds);
    }
}

#[kani::proof]
fn stall_step_is_monotone_in_time() {
    let watch: StallWatch = kani::any();
    let now1: i64 = kani::any();
    let now2: i64 = kani::any();
    kani::assume(now1 <= now2);
    let timeout_secs: u64 = kani::any();
    let max_rounds: u32 = kani::any();

    let s1 = stall_step(watch, now1, timeout_secs, max_rounds);
    let s2 = stall_step(watch, now2, timeout_secs, max_rounds);

    if s1 != StallStep::Fine {
        assert!(s2 == s1);
    }
}

#[kani::proof]
fn job_stall_timeout_bounds_and_silence() {
    let changed_at: i64 = kani::any();
    let now: i64 = kani::any();
    let stall_timeout_secs: u64 = kani::any();
    let empty_log: bool = kani::any();

    let t = job_stall_timeout_secs(stall_timeout_secs, empty_log);
    assert!((t == 0) == (stall_timeout_secs == 0));
    assert!(t <= stall_timeout_secs);
    if empty_log && stall_timeout_secs > 0 {
        assert!(t <= JOB_EMPTY_LOG_TIMEOUT_SECS);
    }

    match job_lane_stalled(changed_at, now, stall_timeout_secs, empty_log) {
        Some(silent) => {
            let threshold = i64::try_from(t).unwrap_or(i64::MAX);
            assert!(t > 0);
            assert!(silent >= threshold);
        }
        None => {
            let threshold = i64::try_from(t).unwrap_or(i64::MAX);
            assert!(t == 0 || now.saturating_sub(changed_at) < threshold);
        }
    }
}

#[kani::proof]
#[cfg_attr(not(feature = "deep"), kani::unwind(6))]
#[cfg_attr(feature = "deep", kani::unwind(10))]
fn next_account_never_repeats_current_and_is_complete() {
    let raw: [bool; ACCOUNTS] = kani::any();
    let eligible = prefix(&raw);
    let current: Option<usize> = if kani::any() {
        Some(kani::any_where(|i| *i <= ACCOUNTS))
    } else {
        None
    };

    match next_account_index(eligible, current) {
        Some(pick) => {
            assert!(pick < eligible.len());
            assert!(Some(pick) != current);
            assert!(eligible.get(pick).copied() == Some(true));
        }
        None => {
            let mut i = 0;
            while i < eligible.len() {
                assert!(Some(i) == current || eligible.get(i).copied() != Some(true));
                i += 1;
            }
        }
    }
}
