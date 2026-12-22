use crate::issue::{admits, Class, Phase};
use crate::stage::Stage;

#[kani::proof]
fn stage_in_flight_and_terminal_are_disjoint() {
    let s: Stage = kani::any();
    assert!(!(s.is_in_flight() && s.is_terminal()));
    assert!(!(s.is_in_flight() && s.is_held()));
    assert!(!(s.is_terminal() && s.is_held()));
    if s.is_in_flight() {
        assert!(s.can_land());
    }
    if s.can_land() {
        assert!(!s.is_terminal() && !s.is_held());
    }
}

#[kani::proof]
fn stage_phase_projection_matches_the_fold() {
    let s: Stage = kani::any();
    let event: Class = kani::any();
    // Only merged and closed stages leave the open phase.
    assert!((s.phase() == Phase::Open) == !s.is_terminal());
    // `decide` waits on exactly the terminal stages.
    assert!(admits(s.phase(), Class::Other) == !s.is_terminal());
    // A merged issue is only ever touched by an unland, never respawned.
    if s == Stage::Merged {
        assert!(admits(s.phase(), event) == (event == Class::Unland));
    }
}
