use super::every_facts;
use crate::merge::{grant, Facts};

fn law(facts: &Facts) {
    if grant(facts).is_ok() {
        assert!(facts.base != b"main" && facts.base != b"master");
        assert!(facts.base == facts.integration);
    }
}

#[kani::proof]
#[cfg_attr(not(feature = "deep"), kani::unwind(4))]
#[cfg_attr(feature = "deep", kani::unwind(9))]
fn never_into_main() {
    every_facts(law);
}
