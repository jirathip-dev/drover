use super::Rig;
use anyhow::{anyhow, Result};
use std::sync::atomic::Ordering::SeqCst;

impl Rig {
    fn measure_with(&self, broken: &'static [&'static str]) -> Result<()> {
        *self.tree.lab.lock().map_err(|_| anyhow!("poisoned"))? = Some(broken);
        Ok(())
    }
}

#[test]
fn issue_288_a_host_error_in_the_ratchet_of_a_batch_blames_no_member_and_the_batch_lands_on_retry() -> Result<()> {
    let rig = Rig::asked_after(
        |rig| {
            rig.measure_with(&["files:bugs-covered"])?;
            rig.drive()?;
            assert_eq!(rig.members()?, [1, 2]);
            assert_eq!(rig.tree.checks.load(SeqCst), 0);
            let errors = format!("{:?}", rig.events("batch-error")?);
            assert_eq!(errors.matches("os error 24").count(), 1, "{errors}");
            for kind in ["batch-left-out", "batch-checks-fail", "batch-dissolved", "checks-fail"] {
                assert_eq!(rig.events(kind)?.len(), 0, "{kind}");
            }
            rig.measure_with(&[])?;
            rig.edit(|b| b.retry_at = 0)
        },
        |_| Ok(()),
    )?;
    rig.assert_landed_once()
}
