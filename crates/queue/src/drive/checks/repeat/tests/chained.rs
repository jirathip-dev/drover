use super::Rig;
use crate::config::runners::RunnerName;
use crate::model::CheckState;
use anyhow::Result;
use serde_json::json;

pub(super) fn chained(gates: &[(&str, &str)], retries: u32) -> Result<Rig> {
    let mut rig = Rig::new(gates)?;
    rig.cfg.ci_flaky_retries = retries;
    std::fs::write(rig.dir.join("chained"), "")?;
    Ok(rig)
}

pub(super) fn runs(rig: &Rig) -> Result<Vec<String>> {
    let mut log = rig.log()?;
    log.retain(|l| !l.ends_with(" core/hygiene"));
    Ok(log)
}

#[test]
fn issue_440_a_gate_never_keeps_a_pass_from_before_its_prerequisite_ran_again() -> Result<()> {
    for (name, all) in [(RunnerName::Local, "here all"), (RunnerName::Runners, "boat all")] {
        let rig = chained(&[("rust/test", "red red pass"), ("swift/test", "after pass red")], 2)?;
        assert_eq!(rig.check(name, rig.command())?, CheckState::Fail);
        assert_eq!(runs(&rig)?, [all; 3]);
        assert_eq!(rig.events("checks-fail")?[0]["failed_gates"], json!(["swift/test"]));
        let repeats = rig.events("checks-repeat")?;
        assert_eq!(repeats.len(), 2);
        assert!(repeats
            .iter()
            .all(|r| (&r["failed_gates"], &r["whole"]) == (&json!(["rust/test"]), &json!(true))));
    }
    Ok(())
}

#[test]
fn issue_440_only_gates_outside_chained_legs_are_repeated_alone() -> Result<()> {
    for (gate, again) in [
        ("core/pin", "here core/pin"),
        ("rust/test", "here all"),
        ("swift/test", "here all"),
    ] {
        let rig = chained(&[(gate, "red pass")], 1)?;
        assert_eq!(rig.check(RunnerName::Local, rig.command())?, CheckState::Pass);
        assert_eq!(rig.log()?, ["here all", again]);
    }
    Ok(())
}

#[test]
fn issue_440_chained_gates_left_for_this_host_run_in_order_and_repeat_together() -> Result<()> {
    let (rust, swift) = ("here rust/test", "here swift/test");
    for (first, late, log) in [
        ("mac red pass", "after pass", &[rust, rust, swift][..]),
        ("mac pass pass", "after red pass", &[rust, swift, rust, swift][..]),
    ] {
        let rig = chained(&[("rust/test", first), ("swift/test", late)], 1)?;
        assert!(rig.verdict(RunnerName::Runners, rig.command())?.is_err());
        assert_eq!(rig.check(RunnerName::Local, rig.command())?, CheckState::Pass);
        assert_eq!(runs(&rig)?[1..], *log);
        assert_eq!(rig.events("checks-repeat")?[0]["whole"], json!(false));
    }
    let rig = chained(&[("rust/test", "mac red red"), ("swift/test", "after pass")], 1)?;
    assert!(rig.verdict(RunnerName::Runners, rig.command())?.is_err());
    assert_eq!(rig.check(RunnerName::Local, rig.command())?, CheckState::Fail);
    assert_eq!(runs(&rig)?[1..], [rust, rust]);
    let fail = &rig.events("checks-fail")?[0];
    assert_eq!(fail["failed_gates"], json!(["rust/test"]));
    assert!(fail["tail"].to_string().contains("swift/test did not run"));
    Ok(())
}
