//! Cross-repo heavy build slot accounting and gating laws.

/// Whether a flow action launches a building lane that consumes a heavy slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub enum SlotAction {
    Builds,
    NonBuilding,
}

/// Outcome of gating an action against the heavy build slot cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotDecision {
    Allow,
    Defer,
}

/// Fleet-wide heavy build slot usage (`active` holders against `max` cap).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub struct HeavyCap {
    pub active: usize,
    pub max: usize,
}

impl HeavyCap {
    /// Whether at least one heavy build slot is free.
    #[must_use]
    pub fn free(self) -> bool {
        self.active < self.max
    }

    /// Gate `action`: defer building actions when no slot is free, always allow non-building actions.
    #[must_use]
    pub fn gate(self, action: SlotAction) -> SlotDecision {
        match action {
            SlotAction::Builds if !self.free() => SlotDecision::Defer,
            SlotAction::Builds | SlotAction::NonBuilding => SlotDecision::Allow,
        }
    }

    /// Account for one newly taken slot without overflow.
    #[must_use]
    pub fn with_taken(self) -> Self {
        Self {
            active: self.active.saturating_add(1),
            max: self.max,
        }
    }
}

/// Whether `role` (ASCII case-insensitive) builds and therefore holds a heavy slot while live.
#[must_use]
pub(crate) fn role_holds_slot(role: &[u8]) -> bool {
    role.eq_ignore_ascii_case(b"impl") || role.eq_ignore_ascii_case(b"fix")
}

/// Whether a lane in `state` is actively building (`starting`, `running`, or `working`).
#[must_use]
pub(crate) fn state_holds_slot(state: &[u8]) -> bool {
    state == b"starting" || state == b"running" || state == b"working"
}

/// Whether a lane holds a heavy build slot: only actively building `impl`/`fix` lanes of heavy repos.
#[must_use]
pub fn lane_holds_slot(heavy_repo: bool, role: &[u8], state: &[u8]) -> bool {
    heavy_repo && role_holds_slot(role) && state_holds_slot(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heavy_cap_gates_only_building_actions_when_full_or_zero() {
        let zero = HeavyCap { active: 0, max: 0 };
        assert!(!zero.free());
        assert_eq!(zero.gate(SlotAction::Builds), SlotDecision::Defer);
        assert_eq!(zero.gate(SlotAction::NonBuilding), SlotDecision::Allow);

        let open = HeavyCap { active: 0, max: 1 };
        assert!(open.free());
        assert_eq!(open.gate(SlotAction::Builds), SlotDecision::Allow);
        assert_eq!(open.gate(SlotAction::NonBuilding), SlotDecision::Allow);

        let full = open.with_taken();
        assert_eq!(full, HeavyCap { active: 1, max: 1 });
        assert!(!full.free());
        assert_eq!(full.gate(SlotAction::Builds), SlotDecision::Defer);
        assert_eq!(full.gate(SlotAction::NonBuilding), SlotDecision::Allow);
    }

    #[test]
    fn slot_holding_requires_heavy_repo_building_role_and_building_state() {
        for role in [&b"impl"[..], b"IMPL", b"fix", b"Fix"] {
            assert!(role_holds_slot(role));
            for state in [&b"starting"[..], b"running", b"working"] {
                assert!(state_holds_slot(state));
                assert!(lane_holds_slot(true, role, state));
                assert!(!lane_holds_slot(false, role, state));
            }
        }
        for non_role in [&b"review"[..], b"verify", b"design", b"architect", b""] {
            assert!(!role_holds_slot(non_role));
            assert!(!lane_holds_slot(true, non_role, b"running"));
        }
        for non_state in [&b"blocked"[..], b"waiting-approval", b"rate-limited", b"exited", b""] {
            assert!(!state_holds_slot(non_state));
            assert!(!lane_holds_slot(true, b"impl", non_state));
        }
    }
}
