//! Cross-repo heavy build slots and heavy-repo dispatch scheduling (#24, #144).
//!
//! Repos marked `heavy = true` (big Rust, Xcode or Swift builds) share `max_heavy_in_flight` slots across the whole
//! fleet, so several of them never build at once and run the host out of memory. A slot is held by each impl or fix
//! lane of a heavy repo while it is building. Heavy check runs use a free slot when available, or up to
//! `max_heavy_checks` overflow check passes per drive tick while building slots are full (paused when
//! `max_heavy_in_flight = 0`), so ready PRs can clear checks and advance into non-heavy `review` / `merge` stages.
//! Lanes that do not build (design, architect, review, verify) never take a slot, nor do lanes stuck on the owner
//! or a quota (`blocked`, `waiting-approval`, `rate-limited`).

pub mod commands;

use crate::config::Config;
use crate::flow::FlowAction;
use crate::model::LaneInfo;
use drover_laws::heavy::{lane_holds_slot, HeavyCap, SlotAction, SlotDecision};
use serde::{Deserialize, Serialize};

/// The `waiting` reason of an issue whose next build step waits for a free heavy slot.
pub(crate) const HEAVY_WAIT: &str = "heavy build slot busy";

/// Minimum current fix `round` at which a `SpawnFix` retry is considered high-round and may yield to a fast-path PR.
pub(crate) const HIGH_ROUND_FIX_THRESHOLD: u32 = 2;

/// Whether `action` spawns a building lane, and so needs a free heavy slot in a heavy repo. Check runs are gated
/// where drover runs them, once it knows a check command will actually run.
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
    /// Per-tick overflow heavy check passes allowed while `active >= max` (0 when `max == 0`).
    #[serde(skip)]
    check_max: usize,
    /// Overflow heavy check passes already consumed in this drive tick.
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

    /// The slots held by the building impl/fix lanes of `cfg`'s heavy repos in `lanes`.
    #[must_use]
    pub(crate) fn from_lanes(cfg: &Config, lanes: &[LaneInfo]) -> Self {
        let holders = lanes
            .iter()
            .filter_map(|l| {
                let repo = l.repo.as_deref()?;
                let role = l.role.as_deref()?;
                let heavy = !cfg.heavy_commands && cfg.repo.get(repo).is_some_and(|r| r.heavy);
                lane_holds_slot(heavy, role.as_bytes(), l.state.as_bytes()).then(|| HeavyHolder {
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
            command_mode: cfg.heavy_commands,
            commands: Vec::new(),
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

    /// Successful building-lane and overflow-check allocations in the current tick.
    pub(crate) fn grants(&self) -> (usize, usize) {
        (self.active, self.checks_used)
    }

    /// With an overflow budget a ready check is guaranteed a turn even if
    /// builders take every slot. Otherwise keep checks ahead of that repo's builds.
    pub(crate) fn allows_overflow(&self) -> bool {
        self.command_mode || (self.max > 0 && self.check_max > 0)
    }

    /// Whether a building lane (`impl`/`fix`) slot is free.
    #[must_use]
    pub(crate) fn free(&self) -> bool {
        self.command_mode || self.cap().free()
    }

    /// Whether a heavy repo's local check run may execute now.
    ///
    /// When `max == 0`, all heavy builds and checks are paused. When a building slot is free, checks run directly
    /// without consuming an overflow pass. When building slots are full, up to `check_max` overflow check passes per
    /// tick are allowed so ready PRs can advance to non-heavy `review` / `merge` stages.
    #[must_use]
    pub(crate) fn can_run_check(&self) -> bool {
        self.max > 0 && (self.free() || self.checks_used < self.check_max)
    }

    /// Record that a heavy repo check command ran in this drive tick. Returns `true` if it consumed an overflow check
    /// pass (i.e. all building slots were full).
    pub(crate) fn record_check_run(&mut self) -> bool {
        if self.free() {
            false
        } else {
            self.checks_used = self.checks_used.saturating_add(1);
            true
        }
    }

    /// Record a lane that now holds a slot.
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

    /// `action`, or a wait on [`HEAVY_WAIT`] when it builds and no slot is free.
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

/// Dispatch priority category for one entry in a `heavy = true` repo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DispatchClass {
    /// These four classes are split out only when `finish_prs_first` is enabled.
    Landing,
    Review,
    Update,
    NewBuild,
    /// Non-heavy draining/control action (`Merge`, `SpawnReview`, `SpawnVerify`, `Update`, `Wait`, etc.).
    NonHeavy,
    /// `RunChecks` for a small, non-overlapping, `round == 0` ready PR.
    FastCheck,
    /// `RunChecks` for any other PR (higher round, large diff, overlapping, or unknown file count).
    NormalCheck,
    /// `SpawnFix` for a small, non-overlapping, `round == 0` ready PR.
    FastBuild,
    /// `SpawnFix` with `round < HIGH_ROUND_FIX_THRESHOLD` that does not qualify for `FastBuild`.
    NormalBuild,
    /// High-round `SpawnFix` (`round >= HIGH_ROUND_FIX_THRESHOLD`) or fresh `SpawnImpl` (no PR yet).
    DeferrableBuild,
}

/// Scheduling metadata for one queue entry in a `heavy = true` repo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DispatchCandidate {
    pub index: usize,
    pub position: i64,
    pub issue: u64,
    pub class: DispatchClass,
    pub heavy_bypasses: u32,
}

/// Whether an open, non-draft PR qualifies as a fast-path small non-overlapping ready PR.
#[must_use]
pub(crate) fn is_fast_path_small_pr(
    round: u32,
    file_count: Option<usize>,
    has_overlap: bool,
    max_files: usize,
) -> bool {
    round == 0 && !has_overlap && max_files > 0 && file_count.is_some_and(|n| n <= max_files)
}

/// Classify `action` into a heavy-repo [`DispatchClass`].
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

/// Insert one eligible implementation after each bounded group of repairs. If the oldest
/// implementation already yielded to a repair on a previous tick, its wait carries over.
/// Exhaust either group and the other gets all spare turns.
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

/// Order entry indices for a `heavy = true` repo drive tick. Opted-in repos first finish
/// ready merges and send reviews, and leave slow branch updates until after lane admission.
/// The usual pools keep their internal fast-path and starvation barriers.
///
/// 1. The `RunChecks` pool, preferring `FastCheck` ahead of `NormalCheck` unless a higher-position `NormalCheck`
///    has reached `max_bypasses`. The drive keeps this pool first without overflow, or schedules it in a separate
///    fleet pass when overflow guarantees a check can run after all building slots are taken.
/// 2. `NonHeavy` draining/control actions in `(position, issue)` order.
/// 3. Heavy building lanes (`SpawnFix` / `SpawnImpl`), preferring `FastBuild` ahead of `DeferrableBuild` (`round >= 2`
///    fix or fresh `impl`) unless a higher-position `NormalBuild` or anti-starvation-protected `DeferrableBuild` sits
///    ahead of it.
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

/// Order one competing pool (sorted by `(position, issue)`) so `is_fast` candidates run ahead of deferrable
/// candidates without jumping past any earlier `is_barrier` candidate. `max_bypasses == 0` keeps strict position order.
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
        // Check runs are gated in drive, once it knows a check command will run.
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
        // Default max_heavy_checks = 1 allows one overflow check pass while building slots are full.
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
        // Checks first (FastCheck 50 ahead of NormalCheck 20), then NonHeavy 30,
        // then Builds (FastBuild 60 ahead of DeferrableBuild 10).
        assert_eq!(order_heavy_dispatch(&items, 2), vec![3, 1, 2, 4, 0]);
    }

    #[test]
    fn order_heavy_dispatch_enforces_anti_starvation_and_normal_build_barriers() {
        // Position 10 reached max_bypasses=2: FastBuild 50 and 60 cannot jump ahead of it.
        let starved_build = [
            cand(0, 10, 10, DispatchClass::DeferrableBuild, 2),
            cand(1, 50, 50, DispatchClass::FastBuild, 0),
            cand(2, 60, 60, DispatchClass::FastBuild, 0),
        ];
        assert_eq!(order_heavy_dispatch(&starved_build, 2), vec![0, 1, 2]);

        // Position 10 NormalCheck reached max_bypasses=2: FastCheck 50 cannot jump ahead of it,
        // while FastCheck 5 (already ahead of 10) still runs before 10.
        let starved_check = [
            cand(0, 5, 5, DispatchClass::FastCheck, 0),
            cand(1, 10, 10, DispatchClass::NormalCheck, 2),
            cand(2, 50, 50, DispatchClass::FastCheck, 0),
        ];
        assert_eq!(order_heavy_dispatch(&starved_check, 2), vec![0, 1, 2]);

        // NormalBuild (round < 2) is a barrier: FastBuild behind it does not jump ahead,
        // while FastBuild behind a later non-starved DeferrableBuild still jumps ahead of that DeferrableBuild.
        let with_normal_build = [
            cand(0, 10, 10, DispatchClass::NormalBuild, 0),
            cand(1, 20, 20, DispatchClass::DeferrableBuild, 0),
            cand(2, 50, 50, DispatchClass::FastBuild, 0),
        ];
        assert_eq!(order_heavy_dispatch(&with_normal_build, 2), vec![0, 2, 1]);

        // max_bypasses == 0 keeps strict position order inside checks and builds.
        let strict = [
            cand(0, 10, 10, DispatchClass::DeferrableBuild, 0),
            cand(1, 20, 20, DispatchClass::NormalCheck, 0),
            cand(2, 50, 50, DispatchClass::FastCheck, 0),
            cand(3, 60, 60, DispatchClass::FastBuild, 0),
        ];
        assert_eq!(order_heavy_dispatch(&strict, 0), vec![1, 2, 0, 3]);
    }
}
