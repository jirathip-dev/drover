use crate::heavy::{lane_holds_slot, role_holds_slot, state_holds_slot, HeavyCap, SlotAction, SlotDecision};

#[kani::proof]
fn heavy_gate_never_allows_building_when_full_or_zero_cap() {
    let cap: HeavyCap = kani::any();
    let action: SlotAction = kani::any();

    let decision = cap.gate(action);
    match action {
        SlotAction::NonBuilding => assert!(decision == SlotDecision::Allow),
        SlotAction::Builds => {
            if cap.max == 0 || cap.active >= cap.max {
                assert!(decision == SlotDecision::Defer);
            } else {
                assert!(decision == SlotDecision::Allow);
            }
        }
    }
}

#[kani::proof]
fn heavy_slot_take_is_monotone() {
    let cap: HeavyCap = kani::any();
    let next = cap.with_taken();

    assert!(next.max == cap.max);
    assert!(next.active >= cap.active);
    if !cap.free() {
        assert!(!next.free());
    }
    if cap.active < usize::MAX {
        assert!(next.active == cap.active + 1);
    }
}

#[kani::proof]
fn heavy_lane_slot_requires_heavy_building_role_and_state() {
    let heavy_repo: bool = kani::any();
    let roles: [&[u8]; 8] = [
        b"impl",
        b"IMPL",
        b"fix",
        b"Fix",
        b"review",
        b"verify",
        b"design",
        b"architect",
    ];
    let states: [&[u8]; 8] = [
        b"starting",
        b"running",
        b"working",
        b"blocked",
        b"waiting-approval",
        b"rate-limited",
        b"exited",
        b"",
    ];
    let r_idx: usize = kani::any_where(|i| *i < roles.len());
    let s_idx: usize = kani::any_where(|i| *i < states.len());
    let role = roles.get(r_idx).copied().unwrap_or(b"");
    let state = states.get(s_idx).copied().unwrap_or(b"");

    let holds = lane_holds_slot(heavy_repo, role, state);
    if holds {
        assert!(heavy_repo);
        assert!(r_idx < 4);
        assert!(s_idx < 3);
        assert!(role_holds_slot(role));
        assert!(state_holds_slot(state));
    } else {
        assert!(!heavy_repo || r_idx >= 4 || s_idx >= 3);
    }
}
