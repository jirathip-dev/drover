pub mod commands;
pub mod report;

use crate::config::Config;
use crate::flow::FlowAction;
use crate::model::LaneInfo;
use drover_laws::heavy::{lane_holds_slot, HeavyCap, SlotAction, SlotDecision};
use serde::{Deserialize, Serialize};

pub(crate) const HEAVY_WAIT: &str = "heavy build slot busy";

pub(crate) const HIGH_ROUND_FIX_THRESHOLD: u32 = 2;

#[must_use]
pub(crate) fn action_needs_slot(action: &FlowAction) -> bool {
    matches!(action, FlowAction::SpawnImpl | FlowAction::SpawnFix { .. })
}

/// One lane holding a heavy slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeavyHolder {
    pub repo: String,
    pub issue: Option<u64>,
    pub lane: String,
    pub role: String,
}

/// Fleet-wide heavy slot use: the cap and the lanes holding a slot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeavySlots {
    /// Slots in use (`holders.len()`).
    pub active: usize,
    /// The configured `max_heavy_in_flight`; `0` pauses heavy builds.
    pub max: usize,
    #[serde(default)]
    pub holders: Vec<HeavyHolder>,
    #[serde(default)]
    pub command_mode: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<commands::Command>,
    /// Shells that miss the wrappers, so lane limits stay in effect although `heavy_commands` is on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bypass: Vec<String>,
    #[serde(skip)]
    check_max: usize,
    #[serde(skip)]
    checks_used: usize,
}

impl HeavySlots {
    fn cap(&self) -> HeavyCap {
        HeavyCap {
            active: self.active,
            max: self.max,
        }
    }

    #[must_use]
    pub(crate) fn from_lanes(cfg: &Config, lanes: &[LaneInfo]) -> Self {
        let holders = lanes
            .iter()
            .filter_map(|l| {
                let repo = l.repo.as_deref()?;
                let role = l.role.as_deref()?;
                let heavy_here = !l.cloud && !cfg.command_mode() && cfg.repo.get(repo).is_some_and(|r| r.heavy);
                lane_holds_slot(heavy_here, role.as_bytes(), l.state.as_bytes()).then(|| HeavyHolder {
                    repo: repo.to_string(),
                    issue: l.issue,
                    lane: l.name.clone(),
                    role: role.to_string(),
                })
            })
            .collect::<Vec<_>>();
        Self {
            active: holders.len(),
            max: cfg.heavy_cap(),
            holders,
            command_mode: cfg.command_mode(),
            commands: Vec::new(),
            bypass: cfg.heavy_bypass.clone(),
            check_max: cfg.heavy_check_cap(),
            checks_used: 0,
        }
    }

    pub fn snapshot(cfg: &Config) -> anyhow::Result<Self> {
        let mut slots = Self::from_lanes(cfg, &[]);
        slots.refresh_commands(cfg)?;
        Ok(slots)
    }

    pub(crate) fn refresh_commands(&mut self, cfg: &Config) -> anyhow::Result<()> {
        if self.command_mode {
            self.commands = commands::status(cfg)?;
            self.holders = self
                .commands
                .iter()
                .filter(|c| c.started_at.is_some())
                .map(|c| HeavyHolder {
                    repo: c.repo.clone(),
                    issue: c.issue,
                    role: c.role.clone(),
                    lane: format!("{}-{}", c.tool, c.pid),
                })
                .collect();
            self.active = self.holders.len();
        }
        Ok(())
    }

    pub(crate) fn grants(&self) -> (usize, usize) {
        (self.active, self.checks_used)
    }

    pub(crate) fn allows_overflow(&self) -> bool {
        self.command_mode || (self.max > 0 && self.check_max > 0)
    }

    #[must_use]
    pub(crate) fn free(&self) -> bool {
        self.command_mode || self.cap().free()
    }

    #[must_use]
    pub(crate) fn can_run_check(&self) -> bool {
        self.max > 0 && (self.free() || self.checks_used < self.check_max)
    }

    pub(crate) fn record_check_run(&mut self) -> bool {
        if self.free() {
            false
        } else {
            self.checks_used = self.checks_used.saturating_add(1);
            true
        }
    }

    pub(crate) fn take(&mut self, holder: HeavyHolder) {
        if self.command_mode {
            return;
        }
        let next = HeavyCap {
            active: self.holders.len(),
            max: self.max,
        }
        .with_taken();
        self.holders.push(holder);
        self.active = next.active;
    }

    #[must_use]
    pub(crate) fn gate(&self, action: FlowAction) -> FlowAction {
        let slot_action = if !self.command_mode && action_needs_slot(&action) {
            SlotAction::Builds
        } else {
            SlotAction::NonBuilding
        };
        match self.cap().gate(slot_action) {
            SlotDecision::Defer => FlowAction::Wait {
                reason: HEAVY_WAIT.into(),
            },
            SlotDecision::Allow => action,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DispatchClass {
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
pub(crate) struct DispatchCandidate {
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
    use crate::config::RepoConfig;

    fn lane(name: &str, repo: &str, issue: u64, role: &str, state: &str) -> LaneInfo {
        LaneInfo {
            name: name.into(),
            repo: Some(repo.into()),
            issue: Some(issue),
            role: Some(role.into()),
            state: state.into(),
            cwd: String::new(),
            exit: None,
            acp: None,
            account: None,
            ..LaneInfo::default()
        }
    }

    fn fleet(max: usize) -> Config {
        fleet_with_checks(max, None)
    }

    fn fleet_with_checks(max: usize, max_checks: Option<usize>) -> Config {
        let mut cfg = Config {
            max_heavy_in_flight: Some(max),
            max_heavy_checks: max_checks,
            ..Config::default()
        };
        for (name, heavy) in [("big", true), ("app", true), ("web", false)] {
            cfg.repo.insert(
                name.into(),
                RepoConfig {
                    heavy,
                    ..RepoConfig::default()
                },
            );
        }
        cfg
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
    fn only_live_building_lanes_of_heavy_repos_hold_slots() {
        let lanes = [
            lane("a", "big", 1, "impl", "running"),
            lane("b", "app", 2, "fix", "working"),
            lane("c", "big", 3, "review", "running"),
            lane("d", "app", 4, "design", "running"),
            lane("e", "web", 5, "impl", "running"),
            lane("f", "big", 6, "impl", "exited"),
            lane("g", "gone", 7, "impl", "running"),
            lane("h", "big", 8, "impl", "blocked"),
            lane("i", "app", 9, "fix", "waiting-approval"),
            lane("j", "big", 10, "fix", "rate-limited"),
            LaneInfo {
                cloud: true,
                ..lane("k", "big", 11, "impl", "running")
            },
        ];
        let slots = HeavySlots::from_lanes(&fleet(2), &lanes);
        assert_eq!(slots.active, 2);
        assert_eq!(slots.max, 2);
        let held: Vec<&str> = slots.holders.iter().map(|h| h.lane.as_str()).collect();
        assert_eq!(held, ["a", "b"]);
        assert!(!slots.free());
    }

    #[test]
    fn gate_defers_only_lane_spawns_that_build_when_full() {
        let full = HeavySlots::from_lanes(&fleet(1), &[lane("a", "big", 1, "impl", "running")]);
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
            assert_eq!(full.gate(building), wait);
        }
        assert_eq!(full.gate(checks.clone()), checks);
        let review = FlowAction::SpawnReview {
            pr_number: 1,
            head_sha: "h".into(),
        };
        assert_eq!(full.gate(review.clone()), review);

        let open = HeavySlots::from_lanes(&fleet(2), &[lane("a", "big", 1, "impl", "running")]);
        assert_eq!(open.gate(FlowAction::SpawnImpl), FlowAction::SpawnImpl);
        assert_eq!(open.gate(checks.clone()), checks);
    }

    #[test]
    fn take_fills_slots_and_a_zero_cap_pauses_heavy_builds() {
        let paused = HeavySlots::from_lanes(&fleet(0), &[]);
        assert!(!paused.free());
        assert!(!paused.can_run_check(), "zero cap pauses heavy checks too");

        let mut slots = HeavySlots::from_lanes(&fleet(1), &[]);
        assert_eq!(slots.max, 1);
        assert!(slots.free());
        assert!(slots.can_run_check());
        assert!(
            !slots.record_check_run(),
            "free slot does not consume overflow check pass"
        );
        slots.take(HeavyHolder {
            repo: "big".into(),
            issue: Some(1),
            lane: "a".into(),
            role: "impl".into(),
        });
        assert_eq!(slots.active, 1);
        assert!(!slots.free());
        assert!(slots.can_run_check());
        assert!(slots.record_check_run());
        assert!(!slots.can_run_check());
    }

    #[test]
    fn check_pass_budget_respects_max_heavy_checks_config() {
        let mut strict = HeavySlots::from_lanes(
            &fleet_with_checks(1, Some(0)),
            &[lane("a", "big", 1, "impl", "running")],
        );
        assert!(!strict.free());
        assert!(!strict.can_run_check(), "max_heavy_checks = 0 disables overflow passes");
        assert!(strict.record_check_run());

        let mut two = HeavySlots::from_lanes(&fleet_with_checks(1, Some(2)), &[lane("a", "big", 1, "fix", "working")]);
        assert!(two.can_run_check());
        assert!(two.record_check_run());
        assert!(two.can_run_check());
        assert!(two.record_check_run());
        assert!(!two.can_run_check());

        let paused_with_checks = HeavySlots::from_lanes(&fleet_with_checks(0, Some(3)), &[]);
        assert!(!paused_with_checks.can_run_check());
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
}
