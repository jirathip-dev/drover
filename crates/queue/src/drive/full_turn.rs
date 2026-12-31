use crate::config::RepoConfig;
use crate::heavy::commands::{Permit, TakenBack, CHECK};
use crate::process::{go_on, Stopped};
use anyhow::Result;
use std::collections::BTreeMap;
use std::time::Duration;

pub(super) const CAPACITY_WAIT: &str = "waiting for heavy command capacity or its turn for a full check";

pub(super) struct Turn {
    permit: Option<Permit>,
    within: bool,
}

impl Turn {
    fn of(permit: Option<Permit>) -> Self {
        Self { permit, within: true }
    }

    pub(super) fn is_within(&self) -> bool {
        self.within
    }

    pub(super) fn mark(&self, env: &mut BTreeMap<String, String>) {
        if let Some(permit) = &self.permit {
            permit.mark_turn(env);
        }
    }
}

pub(super) fn take_back(cfg: &RepoConfig, issue: u64, record: &str) -> Result<Option<Turn>> {
    let Some(turns) = &cfg.rounds.turns else {
        return Ok(None);
    };
    let taken = turns.take_back(issue, record)?;
    Ok(taken.map(|TakenBack { permit, within }| Turn {
        permit: Some(permit),
        within,
    }))
}

pub(super) fn take(
    cfg: &RepoConfig,
    issue: u64,
    wait: Duration,
    go_on: &dyn Fn() -> Result<()>,
) -> Result<Option<Turn>> {
    let Some(turns) = &cfg.rounds.turns else {
        return Ok(Some(Turn::of(None)));
    };
    let wait = if wait.is_zero() { wait } else { Duration::MAX };
    let permit = turns.wait(CHECK, Some(issue), wait, go_on)?;
    Ok(permit.map(|permit| Turn::of(Some(permit))))
}

pub(super) fn admit_batch(
    cfg: &RepoConfig,
    lead: u64,
    wait: Duration,
    stop: &dyn Fn() -> bool,
    env: &mut BTreeMap<String, String>,
) -> Result<Option<(Turn, Option<Permit>)>> {
    let turn = match take(cfg, lead, wait, &|| go_on(Some(stop))) {
        Err(err) if err.is::<Stopped>() => return Ok(None),
        turn => turn?,
    };
    let Some(turn) = turn else { return Ok(None) };
    turn.mark(env);
    let Some(pool) = &cfg.command_pool else {
        return Ok(Some((turn, None)));
    };
    let permit = pool.check(lead, wait)?;
    if let Some(permit) = &permit {
        permit.mark(env);
    }
    Ok(permit.map(|permit| (turn, Some(permit))))
}

pub(super) fn prefix(cfg: &RepoConfig, role: &str, issue: u64) -> String {
    let turns = cfg.rounds.turns.as_ref();
    turns.map_or_default(|turns| format!("{} ", turns.lane_prefix(role, issue)))
}

pub(super) fn note(cfg: &RepoConfig, role: &str, issue: u64) -> String {
    let prefix = prefix(cfg, role, issue);
    if prefix.is_empty() {
        return prefix;
    }
    format!(
        " Whenever you run the repo's full check or its whole test suite, put `{}` in front of the command, after any \
         `NAME=value`. It waits until no other full check runs on this host and then runs the command. The wait can be \
         long, so start it in the background, poll it until it ends, and do not start it a second time. Single gates \
         and tests of your change need no turn.",
        prefix.trim_end()
    )
}

#[cfg(test)]
mod tests;
