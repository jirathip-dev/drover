use crate::git::commit;
use anyhow::{ensure, Result};

mod provider;
mod snapshot;
#[cfg(test)]
mod tests;
mod worker;

pub use crate::records::outbound::SameTree;
pub use snapshot::check_snapshot;
pub use worker::deliver;
#[cfg(any(test, feature = "test-support"))]
pub use {
    provider::Transport,
    worker::{outbound_pass, Evidence},
};

pub fn confirm_tip(expected: &str, actual: &str) -> Result<()> {
    ensure!(
        commit(expected) && expected == actual,
        "mirror moved during push, retry the current tip"
    );
    Ok(())
}
