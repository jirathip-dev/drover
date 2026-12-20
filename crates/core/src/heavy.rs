//! Cross-repo heavy build slots (#24).
//!
//! Repos marked `heavy = true` (big Rust, Xcode or Swift builds) share `max_heavy_in_flight` slots across the whole
//! fleet, so several of them never build at once and run the host out of memory. A slot is held by each impl or fix
//! lane of a heavy repo while it is building, and is needed (but not kept) while drover runs a heavy repo's check
//! command. Lanes that do not build (design, architect, review, verify) never take a slot, nor do lanes stuck on
//! the owner or a quota (`blocked`, `waiting-approval`, `rate-limited`).

use crate::config::Config;
use crate::flow::FlowAction;
use crate::model::LaneInfo;
use serde::{Deserialize, Serialize};

/// The `waiting` reason of an issue whose next build step waits for a free heavy slot.
pub(crate) const HEAVY_WAIT: &str = "heavy build slot busy";

/// Lane roles that build, and so hold a heavy slot while they are live.
const SLOT_ROLES: [&str; 2] = ["impl", "fix"];

/// Whether a lane with `role` holds a heavy slot while live.
#[must_use]
pub(crate) fn role_holds_slot(role: &str) -> bool {
    SLOT_ROLES.iter().any(|r| r.eq_ignore_ascii_case(role))
}

/// Lane states in which a lane is actually building. Live lanes stuck on the owner or a quota (`blocked`,
/// `waiting-approval`, `rate-limited`) build nothing, so they do not hold a slot.
const BUILDING_STATES: [&str; 3] = ["starting", "running", "working"];

/// Whether a lane in `state` is building, and so holds a slot when its role builds.
#[must_use]
fn state_holds_slot(state: &str) -> bool {
    BUILDING_STATES.contains(&state)
}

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
}

impl HeavySlots {
    /// The slots held by the building impl/fix lanes of `cfg`'s heavy repos in `lanes`.
    #[must_use]
    pub(crate) fn from_lanes(cfg: &Config, lanes: &[LaneInfo]) -> Self {
        let holders = lanes
            .iter()
            .filter(|l| state_holds_slot(&l.state))
            .filter_map(|l| {
                let repo = l.repo.as_deref()?;
                let role = l.role.as_deref()?;
                let heavy = cfg.repo.get(repo).is_some_and(|r| r.heavy);
                (heavy && role_holds_slot(role)).then(|| HeavyHolder {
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
        }
    }

    /// Whether a slot is free.
    #[must_use]
    pub(crate) fn free(&self) -> bool {
        self.active < self.max
    }

    /// Record a lane that now holds a slot.
    pub(crate) fn take(&mut self, holder: HeavyHolder) {
        self.holders.push(holder);
        self.active = self.holders.len();
    }

    /// `action`, or a wait on [`HEAVY_WAIT`] when it builds and no slot is free.
    #[must_use]
    pub(crate) fn gate(&self, action: FlowAction) -> FlowAction {
        if action_needs_slot(&action) && !self.free() {
            FlowAction::Wait {
                reason: HEAVY_WAIT.into(),
            }
        } else {
            action
        }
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
        let mut cfg = Config {
            max_heavy_in_flight: Some(max),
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
        assert!(!HeavySlots::from_lanes(&fleet(0), &[]).free());
        let mut slots = HeavySlots::from_lanes(&fleet(1), &[]);
        assert_eq!(slots.max, 1);
        assert!(slots.free());
        slots.take(HeavyHolder {
            repo: "big".into(),
            issue: Some(1),
            lane: "a".into(),
            role: "impl".into(),
        });
        assert_eq!(slots.active, 1);
        assert!(!slots.free());
    }
}
