use crate::issue::{admits, Class, Phase};

#[kani::proof]
fn issue_admits_closed_passive_and_open_complete() {
    let phase = match kani::any::<u8>() {
        0 => Phase::Open,
        1 => Phase::Merged,
        _ => Phase::Closed,
    };
    let event: Class = kani::any();

    // Passive events never mutate any issue phase.
    assert!(!admits(phase, Class::Passive));

    // Closed issues only reopen via Spawn.
    if phase == Phase::Closed {
        assert!(admits(phase, event) == (event == Class::Spawn));
    }

    // Open issues admit every non-passive event.
    if phase == Phase::Open {
        assert!(admits(phase, event) == (event != Class::Passive));
    }
}
