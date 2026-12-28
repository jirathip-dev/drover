use super::Rig;
use crate::config::runners::RunnerName;
use crate::model::CheckState;
use anyhow::{Context, Result};

fn private(gate: &str, says: &str) -> Result<Rig> {
    let mut rig = Rig::new(&[(gate, says)])?;
    rig.cfg.private_names = vec!["Boat".into()];
    Ok(rig)
}

#[test]
fn a_private_name_in_a_machine_id_is_never_saved_or_shown() -> Result<()> {
    for (says, kind) in [("pass", "checks-pass"), ("red red", "checks-fail")] {
        let rig = private("rust/test", says)?;
        rig.check(RunnerName::Runners, rig.command())?;
        let [event] = &rig.events(kind)?[..] else {
            anyhow::bail!("not one {kind}")
        };
        assert_eq!(event["machine"], "***");
        assert!(!event.to_string().contains("boat"), "{event}");
    }
    let rig = private("swift/test", "mac pass")?;
    let handed = rig.verdict(RunnerName::Runners, rig.command())?;
    let handed = handed.err().context("a part is left for this host")?;
    assert!(
        handed.contains(r#""machine":"***""#) && !handed.contains("boat"),
        "{handed}"
    );
    let saved = rig.remote_pass.borrow().as_ref().map(|p| p.machine.clone());
    assert_eq!(saved.as_deref(), Some("***"));
    Ok(())
}

#[test]
fn a_saved_pass_does_not_show_a_name_that_became_private_later() -> Result<()> {
    let mut rig = private("swift/test", "mac pass")?;
    let names = std::mem::take(&mut rig.cfg.private_names);
    assert!(rig.verdict(RunnerName::Runners, rig.command())?.is_err());
    let saved = rig.remote_pass.borrow().as_ref().map(|p| p.machine.clone());
    assert_eq!(saved.as_deref(), Some("boat"));
    rig.cfg.private_names = names;
    assert_eq!(rig.check(RunnerName::Local, rig.command())?, CheckState::Pass);
    let passed = rig.events("checks-pass")?;
    assert_eq!(passed.first().context("a pass")?["machine"], "***");
    Ok(())
}
