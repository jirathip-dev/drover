mod merge_head;
mod merge_target;
mod merged_stays;

use crate::merge::{Evidence, Facts, Sha, Verdict};

#[cfg(not(feature = "deep"))]
const NAME: usize = 8;
#[cfg(not(feature = "deep"))]
const UPDATES: usize = 2;
#[cfg(not(feature = "deep"))]
const VERDICTS: usize = 3;
#[cfg(not(feature = "deep"))]
const STAGES: u8 = 2;

#[cfg(feature = "deep")]
const NAME: usize = 16;
#[cfg(feature = "deep")]
const UPDATES: usize = 4;
#[cfg(feature = "deep")]
const VERDICTS: usize = 8;
#[cfg(feature = "deep")]
const STAGES: u8 = 3;

fn prefix<T>(all: &[T]) -> &[T] {
    all.get(..kani::any_where(|n| *n <= all.len())).unwrap_or(all)
}

fn every_facts(law: impl Fn(&Facts)) {
    let base: [u8; NAME] = kani::any();
    let integration: [u8; NAME] = kani::any();
    let (base, integration, head) = (prefix(&base), prefix(&integration), kani::any());
    if kani::any() {
        law(&Facts {
            base,
            integration,
            head,
            evidence: Evidence::Revert {
                ours: kani::any(),
                fast_green: kani::any(),
            },
        });
        return;
    }
    let updates: [Sha; UPDATES] = kani::any();
    let verdicts: [Verdict; VERDICTS] = kani::any();
    law(&Facts {
        base,
        integration,
        head,
        evidence: Evidence::Reviewed {
            updates: prefix(&updates),
            verdicts: prefix(&verdicts),
            stages: kani::any_where(|s| *s <= STAGES),
            ci_green: kani::any(),
        },
    });
}
