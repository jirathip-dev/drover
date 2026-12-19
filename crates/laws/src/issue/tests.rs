use super::{admits, Class, Phase};

#[test]
fn every_cell_is_the_folds_guard() {
    let table = [
        (Phase::Open, Class::Passive, false),
        (Phase::Open, Class::Spawn, true),
        (Phase::Open, Class::Unland, true),
        (Phase::Open, Class::Other, true),
        (Phase::Merged, Class::Passive, false),
        (Phase::Merged, Class::Spawn, false),
        (Phase::Merged, Class::Unland, true),
        (Phase::Merged, Class::Other, false),
        (Phase::Closed, Class::Passive, false),
        (Phase::Closed, Class::Spawn, true),
        (Phase::Closed, Class::Unland, false),
        (Phase::Closed, Class::Other, false),
    ];
    for (phase, class, want) in table {
        assert_eq!(admits(phase, class), want, "{phase:?} × {class:?}");
    }
}
