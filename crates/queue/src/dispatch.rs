use crate::flow::FlowAction;
use crate::heavy::{HeavySlots, HEAVY_WAIT};
use crate::model::QueueEntry;
use drover_laws::heavy::{SlotAction, SlotDecision};

pub(crate) const HIGH_ROUND_FIX_THRESHOLD: u32 = 2;

#[must_use]
pub(crate) fn action_needs_slot(action: &FlowAction) -> bool {
    matches!(action, FlowAction::SpawnImpl | FlowAction::SpawnFix { .. })
}

pub(crate) fn release_closed(slots: Option<&mut HeavySlots>, before: &[QueueEntry], now: &[QueueEntry]) {
    let Some(slots) = slots else { return };
    for (old, new) in before.iter().zip(now) {
        if let Some(lane) = old.lane.as_deref().filter(|_| new.lane != old.lane) {
            slots.release(lane);
        }
    }
}

#[must_use]
pub(crate) fn gate(slots: &HeavySlots, action: FlowAction) -> FlowAction {
    let slot_action = if !slots.command_mode && action_needs_slot(&action) {
        SlotAction::Builds
    } else {
        SlotAction::NonBuilding
    };
    match slots.cap().gate(slot_action) {
        SlotDecision::Defer => FlowAction::Wait {
            reason: HEAVY_WAIT.into(),
        },
        SlotDecision::Allow => action,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchClass {
    Landing,
    Review,
    Update,
    NewBuild,
    NonHeavy,
    FastCheck,
    NormalCheck,
    FastBuild,
    NormalBuild,
    DeferrableBuild,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchCandidate {
    pub index: usize,
    pub position: i64,
    pub issue: u64,
    pub class: DispatchClass,
    pub heavy_bypasses: u32,
}

#[must_use]
pub(crate) fn is_fast_path_small_pr(
    round: u32,
    file_count: Option<usize>,
    has_overlap: bool,
    max_files: usize,
) -> bool {
    round == 0 && !has_overlap && max_files > 0 && file_count.is_some_and(|n| n <= max_files)
}

#[must_use]
pub(crate) fn classify_heavy_action(
    action: &FlowAction,
    round: u32,
    fast_path_pr: bool,
    prefer_prs: bool,
) -> DispatchClass {
    match action {
        FlowAction::Merge { .. } | FlowAction::MarkMerged if prefer_prs => DispatchClass::Landing,
        FlowAction::SpawnReview { .. } | FlowAction::SpawnVerify { .. } if prefer_prs => DispatchClass::Review,
        FlowAction::Update { .. } if prefer_prs => DispatchClass::Update,
        FlowAction::SpawnImpl if prefer_prs => DispatchClass::NewBuild,
        FlowAction::RunChecks { .. } => {
            if fast_path_pr {
                DispatchClass::FastCheck
            } else {
                DispatchClass::NormalCheck
            }
        }
        FlowAction::SpawnFix { .. } => {
            if fast_path_pr {
                DispatchClass::FastBuild
            } else if round >= HIGH_ROUND_FIX_THRESHOLD {
                DispatchClass::DeferrableBuild
            } else {
                DispatchClass::NormalBuild
            }
        }
        FlowAction::SpawnImpl => DispatchClass::DeferrableBuild,
        _ => DispatchClass::NonHeavy,
    }
}

fn interleave_builds(
    out: &mut Vec<usize>,
    repairs: Vec<usize>,
    fresh: impl Iterator<Item = DispatchCandidate>,
    limit: u32,
) {
    let mut repairs = repairs.into_iter();
    for candidate in fresh {
        let ahead = limit.saturating_sub(candidate.heavy_bypasses);
        out.extend(repairs.by_ref().take(usize::try_from(ahead).unwrap_or(usize::MAX)));
        out.push(candidate.index);
    }
    out.extend(repairs);
}

#[must_use]
pub(crate) fn order_heavy_dispatch(candidates: &[DispatchCandidate], max_bypasses: u32) -> Vec<usize> {
    let mut ordered = candidates.to_vec();
    ordered.sort_by_key(|c| (c.position, c.issue));
    let group = |class| ordered.iter().copied().filter(move |c| c.class == class);
    let checks: Vec<DispatchCandidate> = ordered
        .iter()
        .copied()
        .filter(|c| matches!(c.class, DispatchClass::FastCheck | DispatchClass::NormalCheck))
        .collect();
    let builds: Vec<DispatchCandidate> = ordered
        .iter()
        .copied()
        .filter(|c| {
            matches!(
                c.class,
                DispatchClass::FastBuild | DispatchClass::NormalBuild | DispatchClass::DeferrableBuild
            )
        })
        .collect();

    let mut out = Vec::with_capacity(candidates.len());
    out.extend(group(DispatchClass::Landing).map(|c| c.index));
    out.extend(group(DispatchClass::Review).map(|c| c.index));
    out.extend(order_pool_with_barriers(
        &checks,
        max_bypasses,
        |c| c.class == DispatchClass::FastCheck,
        |c| c.class == DispatchClass::NormalCheck && c.heavy_bypasses >= max_bypasses,
    ));
    out.extend(group(DispatchClass::NonHeavy).map(|c| c.index));
    let repairs = order_pool_with_barriers(
        &builds,
        max_bypasses,
        |c| c.class == DispatchClass::FastBuild,
        |c| {
            c.class == DispatchClass::NormalBuild
                || (c.class == DispatchClass::DeferrableBuild && c.heavy_bypasses >= max_bypasses)
        },
    );
    interleave_builds(&mut out, repairs, group(DispatchClass::NewBuild), max_bypasses);
    out.extend(group(DispatchClass::Update).map(|c| c.index));
    out
}

fn order_pool_with_barriers(
    pool: &[DispatchCandidate],
    max_bypasses: u32,
    is_fast: impl Fn(&DispatchCandidate) -> bool,
    is_barrier: impl Fn(&DispatchCandidate) -> bool,
) -> Vec<usize> {
    if max_bypasses == 0 {
        return pool.iter().map(|c| c.index).collect();
    }
    let mut out = Vec::with_capacity(pool.len());
    let mut segment: Vec<DispatchCandidate> = Vec::new();
    for candidate in pool {
        if is_barrier(candidate) {
            emit_fast_first(&segment, &is_fast, &mut out);
            segment.clear();
            out.push(candidate.index);
        } else {
            segment.push(*candidate);
        }
    }
    emit_fast_first(&segment, &is_fast, &mut out);
    out
}

fn emit_fast_first(segment: &[DispatchCandidate], is_fast: &impl Fn(&DispatchCandidate) -> bool, out: &mut Vec<usize>) {
    for c in segment.iter().filter(|c| is_fast(c)) {
        out.push(c.index);
    }
    for c in segment.iter().filter(|c| !is_fast(c)) {
        out.push(c.index);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, RepoConfig};
    use crate::model::LaneInfo;

    fn one_build_of(max: usize) -> HeavySlots {
        let mut cfg = Config {
            max_heavy_in_flight: Some(max),
            ..Config::default()
        };
        let heavy = RepoConfig {
            heavy: true,
            ..RepoConfig::default()
        };
        cfg.repo.insert("big".into(), heavy);
        let building = LaneInfo {
            name: "a".into(),
            repo: Some("big".into()),
            issue: Some(1),
            role: Some("impl".into()),
            state: "running".into(),
            ..LaneInfo::default()
        };
        HeavySlots::from_lanes(&cfg, &[building])
    }

    fn cand(index: usize, position: i64, issue: u64, class: DispatchClass, heavy_bypasses: u32) -> DispatchCandidate {
        DispatchCandidate {
            index,
            position,
            issue,
            class,
            heavy_bypasses,
        }
    }

    #[test]
    fn gate_defers_only_lane_spawns_that_build_when_full() {
        let full = one_build_of(1);
        let fix = FlowAction::SpawnFix {
            pr_number: 1,
            head_sha: "h".into(),
            next_round: 2,
            reason: "checks failed".into(),
        };
        let checks = FlowAction::RunChecks {
            pr_number: 1,
            head_sha: "h".into(),
        };
        let wait = FlowAction::Wait {
            reason: HEAVY_WAIT.into(),
        };
        for building in [FlowAction::SpawnImpl, fix.clone()] {
            assert_eq!(gate(&full, building), wait);
        }
        assert_eq!(gate(&full, checks.clone()), checks);
        let review = FlowAction::SpawnReview {
            pr_number: 1,
            head_sha: "h".into(),
        };
        assert_eq!(gate(&full, review.clone()), review);

        let open = one_build_of(2);
        assert_eq!(gate(&open, FlowAction::SpawnImpl), FlowAction::SpawnImpl);
        assert_eq!(gate(&open, checks.clone()), checks);
    }

    #[test]
    fn fast_path_predicate_requires_round_zero_small_non_overlapping_pr() {
        assert!(is_fast_path_small_pr(0, Some(1), false, 8));
        assert!(is_fast_path_small_pr(0, Some(8), false, 8));
        assert!(!is_fast_path_small_pr(0, Some(9), false, 8), "too many files");
        assert!(!is_fast_path_small_pr(0, None, false, 8), "unknown file count");
        assert!(!is_fast_path_small_pr(0, Some(2), true, 8), "overlapping");
        assert!(!is_fast_path_small_pr(1, Some(2), false, 8), "round > 0");
        assert!(!is_fast_path_small_pr(0, Some(2), false, 0), "max_files = 0 disables");
    }

    #[test]
    fn order_heavy_dispatch_runs_checks_before_builds_and_prefers_fast_path() {
        let items = [
            cand(0, 10, 10, DispatchClass::DeferrableBuild, 0),
            cand(1, 20, 20, DispatchClass::NormalCheck, 0),
            cand(2, 30, 30, DispatchClass::NonHeavy, 0),
            cand(3, 50, 50, DispatchClass::FastCheck, 0),
            cand(4, 60, 60, DispatchClass::FastBuild, 0),
        ];
        assert_eq!(order_heavy_dispatch(&items, 2), vec![3, 1, 2, 4, 0]);
    }

    #[test]
    fn order_heavy_dispatch_enforces_anti_starvation_and_normal_build_barriers() {
        let starved_build = [
            cand(0, 10, 10, DispatchClass::DeferrableBuild, 2),
            cand(1, 50, 50, DispatchClass::FastBuild, 0),
            cand(2, 60, 60, DispatchClass::FastBuild, 0),
        ];
        assert_eq!(order_heavy_dispatch(&starved_build, 2), vec![0, 1, 2]);

        let starved_check = [
            cand(0, 5, 5, DispatchClass::FastCheck, 0),
            cand(1, 10, 10, DispatchClass::NormalCheck, 2),
            cand(2, 50, 50, DispatchClass::FastCheck, 0),
        ];
        assert_eq!(order_heavy_dispatch(&starved_check, 2), vec![0, 1, 2]);

        let with_normal_build = [
            cand(0, 10, 10, DispatchClass::NormalBuild, 0),
            cand(1, 20, 20, DispatchClass::DeferrableBuild, 0),
            cand(2, 50, 50, DispatchClass::FastBuild, 0),
        ];
        assert_eq!(order_heavy_dispatch(&with_normal_build, 2), vec![0, 2, 1]);

        let strict = [
            cand(0, 10, 10, DispatchClass::DeferrableBuild, 0),
            cand(1, 20, 20, DispatchClass::NormalCheck, 0),
            cand(2, 50, 50, DispatchClass::FastCheck, 0),
            cand(3, 60, 60, DispatchClass::FastBuild, 0),
        ];
        assert_eq!(order_heavy_dispatch(&strict, 0), vec![1, 2, 0, 3]);
    }

    #[test]
    fn ready_landings_and_reviews_precede_check_and_update_work() {
        use crate::flow::FlowAction;
        let review = FlowAction::SpawnReview {
            pr_number: 5,
            head_sha: "a".repeat(40),
        };
        let update = FlowAction::Update {
            pr_number: 4,
            head_sha: "b".repeat(40),
        };
        let check = FlowAction::RunChecks {
            pr_number: 6,
            head_sha: "c".repeat(40),
        };
        let actions = [update, FlowAction::SpawnImpl, review, FlowAction::MarkMerged, check];
        let rows: Vec<_> = actions
            .iter()
            .enumerate()
            .map(|(index, action)| DispatchCandidate {
                index,
                position: 10,
                issue: u64::try_from(index).unwrap_or_default(),
                class: classify_heavy_action(action, 2, false, true),
                heavy_bypasses: 0,
            })
            .collect();
        assert!(rows.iter().any(|r| r.class == DispatchClass::Landing));
        assert_eq!(order_heavy_dispatch(&rows, 2), [3, 2, 4, 1, 0]);
    }
}
