use super::*;
use crate::ratchet::check::{NotCompared, Outcome};

#[test]
fn bug_210_a_check_that_passes_ends_with_the_note_of_what_was_not_compared() {
    let mut outcome = Outcome {
        ran: true,
        ..Outcome::default()
    };
    assert_eq!(with_ratchet(&outcome, "all ok".into()), (true, "all ok".into()));
    outcome.not_compared.push(NotCompared {
        job: "speed-build".into(),
        what: "wall".into(),
        why: "it fails at the base".into(),
    });
    let said = "all ok\nratchet note, not a failure: speed-build wall: it fails at the base";
    assert_eq!(with_ratchet(&outcome, "all ok".into()), (true, said.into()));
}
