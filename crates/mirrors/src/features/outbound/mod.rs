use anyhow::{ensure, Result};

mod provider;
pub mod same_tree;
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

fn commit(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) && s.bytes().any(|b| b != b'0')
}

pub fn confirm_tip(expected: &str, actual: &str) -> Result<()> {
    ensure!(
        commit(expected) && expected == actual,
        "mirror moved during push, retry the current tip"
    );
    Ok(())
}
