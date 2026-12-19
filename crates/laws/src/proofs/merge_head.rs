use super::every_facts;
use crate::merge::{grant, Evidence, Facts, Sha, Verdict};

fn latest_at(verdicts: &[Verdict], at: Sha, stage: u8) -> Option<bool> {
    let mut pass = None;
    for v in verdicts {
        if v.at == at && v.stage == stage {
            pass = Some(v.pass);
        }
    }
    pass
}

fn nearest(head: Sha, updates: &[Sha], verdicts: &[Verdict], stage: u8) -> Option<bool> {
    let mut near = latest_at(verdicts, head, stage);
    for at in updates {
        if near.is_none() {
            near = latest_at(verdicts, *at, stage);
        }
    }
    near
}

fn law(facts: &Facts) {
    if let Ok(may) = grant(facts) {
        assert!(may.head() == facts.head);
        match facts.evidence {
            Evidence::Reviewed {
                updates,
                verdicts,
                stages,
                ..
            } => {
                for stage in 0..stages {
                    assert!(nearest(facts.head, updates, verdicts, stage) == Some(true));
                }
            }
            Evidence::Revert { ours, fast_green } => assert!(ours && fast_green),
        }
    }
}

#[kani::proof]
#[cfg_attr(not(feature = "deep"), kani::unwind(4))]
#[cfg_attr(feature = "deep", kani::unwind(9))]
fn only_at_a_passed_head() {
    every_facts(law);
}
