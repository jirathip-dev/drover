use super::Rig;
use crate::config::runners::RunnerName;
use crate::model::CheckState;
use crate::process::is_host_fault;
use anyhow::{Context, Result};

#[test]
fn issue_288_a_gatekeeper_that_the_host_stops_is_no_verdict_but_a_red_gate_before_it_is() -> Result<()> {
    for (gate, runner) in [("rust/test", RunnerName::Local), ("core/hygiene", RunnerName::Runners)] {
        let rig = Rig::new(&[(gate, "full pass")])?;
        let err = rig.check(runner, rig.command()).err().context("a verdict")?;
        assert!(is_host_fault(&err), "{gate}: {err:#}");
        assert_eq!(rig.log()?.len(), 1, "{gate}: it was repeated on a broken host");
        assert_eq!(rig.check(runner, rig.command())?, CheckState::Pass, "{gate}");
    }

    let here = &[("rust/test", "red full")][..];
    let left_by_linux = &[("rust/test", "mac red red"), ("swift/test", "mac full full")];
    for (gates, linux_first) in [(here, false), (left_by_linux, true)] {
        let rig = Rig::new(gates)?;
        assert!(!linux_first || rig.verdict(RunnerName::Runners, rig.command())?.is_err());
        assert_eq!(rig.check(RunnerName::Local, rig.command())?, CheckState::Fail);
        let fail = rig.events("checks-fail")?[0].to_string();
        for words in [r#""failed_gates":["rust/test"]"#, "rust/test is red", "No space left"] {
            assert!(fail.contains(words), "{fail}");
        }
    }
    Ok(())
}
