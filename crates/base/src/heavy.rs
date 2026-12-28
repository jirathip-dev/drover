pub mod commands;
pub mod report;

use crate::config::Config;
use crate::model::LaneInfo;
use drover_laws::heavy::{lane_holds_slot, HeavyCap};
use serde::{Deserialize, Serialize};

pub const HEAVY_WAIT: &str = "heavy build slot busy";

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
    #[serde(skip)]
    taken: usize,
}

impl HeavySlots {
    pub fn cap(&self) -> HeavyCap {
        HeavyCap {
            active: self.active,
            max: self.max,
        }
    }

    #[must_use]
    pub fn from_lanes(cfg: &Config, lanes: &[LaneInfo]) -> Self {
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
            taken: 0,
        }
    }

    #[must_use]
    pub(crate) fn unknown_lanes(cfg: &Config) -> Self {
        let slots = Self::from_lanes(cfg, &[]);
        if slots.command_mode {
            return slots;
        }
        Self {
            max: 0,
            check_max: 0,
            ..slots
        }
    }

    pub fn snapshot(cfg: &Config) -> anyhow::Result<Self> {
        let mut slots = Self::from_lanes(cfg, &[]);
        slots.refresh_commands(cfg)?;
        Ok(slots)
    }

    pub fn refresh_commands(&mut self, cfg: &Config) -> anyhow::Result<()> {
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

    pub fn grants(&self) -> (usize, usize) {
        (self.taken, self.checks_used)
    }

    pub fn allows_overflow(&self) -> bool {
        self.command_mode || (self.max > 0 && self.check_max > 0)
    }

    #[must_use]
    pub fn free(&self) -> bool {
        self.command_mode || self.cap().free()
    }

    #[must_use]
    pub fn can_run_check(&self) -> bool {
        self.max > 0 && (self.free() || self.checks_used < self.check_max)
    }

    pub fn record_check_run(&mut self) -> bool {
        if self.free() {
            false
        } else {
            self.checks_used = self.checks_used.saturating_add(1);
            true
        }
    }

    pub fn take(&mut self, holder: HeavyHolder) {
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
        self.taken = self.taken.saturating_add(1);
    }

    /// Free the slot of a lane that was closed. The grants of this drive stay counted.
    pub fn release(&mut self, lane: &str) {
        if self.command_mode {
            return;
        }
        self.holders.retain(|h| h.lane != lane);
        self.active = self.holders.len();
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
    fn a_released_slot_is_free_again_and_its_next_taker_still_counts_as_a_grant() {
        let lanes = [
            lane("a", "big", 1, "impl", "running"),
            lane("b", "app", 2, "fix", "working"),
        ];
        let mut slots = HeavySlots::from_lanes(&fleet(2), &lanes);
        let (before, first) = (slots.grants(), slots.holders.first().cloned());
        slots.release("someone-else");
        assert_eq!((slots.active, slots.free()), (2, false));
        slots.release("a");
        assert_eq!((slots.active, slots.free()), (1, true));
        assert_eq!(slots.holders.first().map(|h| h.lane.as_str()), Some("b"));
        assert_eq!(slots.grants(), before);
        if let Some(holder) = first {
            slots.take(holder);
        }
        assert_eq!((slots.active, slots.free()), (2, false));
        assert_ne!(slots.grants(), before);
    }

    #[test]
    fn no_slot_or_check_pass_is_free_while_the_lanes_are_unknown() {
        let mut cfg = fleet_with_checks(3, Some(3));
        let slots = HeavySlots::unknown_lanes(&cfg);
        assert!(!slots.free() && !slots.can_run_check());
        cfg.heavy_commands = true;
        assert!(cfg.command_mode());
        assert!(HeavySlots::unknown_lanes(&cfg).free());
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
}
