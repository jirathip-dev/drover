use crate::issue::{admits, Class, Phase};

#[kani::proof]
fn only_a_revert_reopens() {
    let event: Class = kani::any();
    if admits(Phase::Merged, event) {
        assert!(event == Class::Unland);
    }
}
