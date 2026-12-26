use anyhow::{ensure, Result};

mod provider;
pub(crate) mod same_tree;
mod snapshot;
#[cfg(test)]
mod tests;
mod worker;

pub(crate) use crate::records::outbound::SameTree;
pub(crate) use snapshot::check_snapshot;
pub(crate) use worker::deliver;

fn commit(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) && s.bytes().any(|b| b != b'0')
}

pub(crate) fn confirm_tip(expected: &str, actual: &str) -> Result<()> {
    ensure!(
        commit(expected) && expected == actual,
        "mirror moved during push, retry the current tip"
    );
    Ok(())
}
