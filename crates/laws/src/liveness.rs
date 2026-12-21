//! Lane stall-timeout statechart and wrap-around account rotation laws.

/// Early startup silence timeout (seconds) for a live scheduled job lane (`issue == 0`) with an empty log.
pub(crate) const JOB_EMPTY_LOG_TIMEOUT_SECS: u64 = 300;

/// What a lane's stall watch calls for on this tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub enum StallStep {
    Fine,
    Nudge,
    Respawn,
    Escalate,
}

/// Pure stall-watch inputs for one live lane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub struct StallWatch {
    pub changed_at: i64,
    pub nudged: bool,
    pub respawns: u32,
}

/// Silence timeout in seconds for a live scheduled job lane (`issue == 0`), or `0` when stall watching is off.
///
/// A job lane with an empty log uses the shorter startup timeout (`JOB_EMPTY_LOG_TIMEOUT_SECS`, capped by
/// `stall_timeout_secs` when that is smaller); once it has output, unchanged output is reaped after
/// `stall_timeout_secs`.
#[must_use]
pub(crate) fn job_stall_timeout_secs(stall_timeout_secs: u64, empty_log: bool) -> u64 {
    if stall_timeout_secs == 0 {
        0
    } else if empty_log {
        stall_timeout_secs.min(JOB_EMPTY_LOG_TIMEOUT_SECS)
    } else {
        stall_timeout_secs
    }
}

/// Whether a live scheduled job lane has been silent long enough to reap, returning its silence duration in seconds.
#[must_use]
pub fn job_lane_stalled(changed_at: i64, now: i64, stall_timeout_secs: u64, empty_log: bool) -> Option<i64> {
    let timeout_secs = job_stall_timeout_secs(stall_timeout_secs, empty_log);
    if timeout_secs == 0 {
        return None;
    }
    let timeout = i64::try_from(timeout_secs).unwrap_or(i64::MAX);
    let silent_secs = now.saturating_sub(changed_at);
    (silent_secs >= timeout).then_some(silent_secs)
}

/// The step for a lane last changed at `watch.changed_at`, at `now`: nothing until `timeout_secs` of silence, then a
/// nudge, then (silent a timeout after the nudge) a respawn while fewer than `max_rounds` were spent, then an
/// owner ask. A `timeout_secs` of `0` turns the watch off.
#[must_use]
pub fn stall_step(watch: StallWatch, now: i64, timeout_secs: u64, max_rounds: u32) -> StallStep {
    if timeout_secs == 0 {
        return StallStep::Fine;
    }
    let timeout = i64::try_from(timeout_secs).unwrap_or(i64::MAX);
    if now.saturating_sub(watch.changed_at) < timeout {
        StallStep::Fine
    } else if !watch.nudged {
        StallStep::Nudge
    } else if watch.respawns < max_rounds {
        StallStep::Respawn
    } else {
        StallStep::Escalate
    }
}

/// The first index after `current` in `eligible` (wrapping around, never `current` itself) whose entry is `true`.
#[must_use]
pub fn next_account_index(eligible: &[bool], current: Option<usize>) -> Option<usize> {
    let (offset, after, before) = match current.and_then(|c| Some((c, eligible.split_at_checked(c)?))) {
        Some((c, (before, [_, after @ ..]))) => (c + 1, after, before),
        _ => (0, eligible, &[][..]),
    };
    after
        .iter()
        .enumerate()
        .find_map(|(i, &ok)| ok.then_some(offset + i))
        .or_else(|| before.iter().enumerate().find_map(|(i, &ok)| ok.then_some(i)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_timeout_respects_zero_empty_log_and_cap() {
        assert_eq!(job_stall_timeout_secs(0, true), 0);
        assert_eq!(job_stall_timeout_secs(0, false), 0);
        assert_eq!(job_stall_timeout_secs(900, true), JOB_EMPTY_LOG_TIMEOUT_SECS);
        assert_eq!(job_stall_timeout_secs(900, false), 900);
        assert_eq!(job_stall_timeout_secs(120, true), 120);
        assert_eq!(job_stall_timeout_secs(300, true), 300);
    }

    #[test]
    fn job_lane_stalled_checks_exact_threshold_and_disabled() {
        assert_eq!(job_lane_stalled(100, 1000, 0, true), None);
        assert_eq!(job_lane_stalled(100, 399, 900, true), None);
        assert_eq!(job_lane_stalled(100, 400, 900, true), Some(300));
        assert_eq!(job_lane_stalled(100, 999, 900, false), None);
        assert_eq!(job_lane_stalled(100, 1000, 900, false), Some(900));
    }

    #[test]
    fn stall_step_follows_fine_nudge_respawn_escalate_statechart() {
        let w = StallWatch {
            changed_at: 100,
            nudged: false,
            respawns: 0,
        };
        assert_eq!(stall_step(w, 1000, 0, 2), StallStep::Fine);
        assert_eq!(stall_step(w, 199, 100, 2), StallStep::Fine);
        assert_eq!(stall_step(w, 200, 100, 2), StallStep::Nudge);
        let nudged = StallWatch { nudged: true, ..w };
        assert_eq!(stall_step(nudged, 200, 100, 2), StallStep::Respawn);
        let one = StallWatch { respawns: 1, ..nudged };
        assert_eq!(stall_step(one, 200, 100, 2), StallStep::Respawn);
        let spent = StallWatch { respawns: 2, ..nudged };
        assert_eq!(stall_step(spent, 200, 100, 2), StallStep::Escalate);
        assert_eq!(stall_step(nudged, 200, 100, 0), StallStep::Escalate);
    }

    #[test]
    fn next_account_index_wraps_skips_current_and_handles_empty() {
        assert_eq!(next_account_index(&[], None), None);
        assert_eq!(next_account_index(&[], Some(0)), None);
        assert_eq!(next_account_index(&[true], Some(0)), None);
        assert_eq!(next_account_index(&[true, true, true], Some(0)), Some(1));
        assert_eq!(next_account_index(&[true, true, true], Some(1)), Some(2));
        assert_eq!(next_account_index(&[true, true, true], Some(2)), Some(0));
        assert_eq!(next_account_index(&[true, true, true], Some(3)), Some(0));
        assert_eq!(next_account_index(&[true, false, true], Some(0)), Some(2));
        assert_eq!(next_account_index(&[true, false, true], Some(2)), Some(0));
        assert_eq!(next_account_index(&[false, true, false], Some(1)), None);
        assert_eq!(next_account_index(&[true, true, false], Some(1)), Some(0));
        assert_eq!(next_account_index(&[false, true, false], None), Some(1));
        assert_eq!(next_account_index(&[false, true, false], Some(5)), Some(1));
        assert_eq!(next_account_index(&[false, true, false], Some(usize::MAX)), Some(1));
        assert_eq!(next_account_index(&[false, false], None), None);
    }
}
