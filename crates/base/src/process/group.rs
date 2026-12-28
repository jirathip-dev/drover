use crate::lockfile::wait_within;
use anyhow::{Context, Result};
use rustix::io::Errno;
use rustix::process::{kill_process_group, test_kill_process_group, Pid, Signal};
use std::time::Duration;

pub(super) const STOP_GRACE: Duration = Duration::from_secs(30);
const KILL_GRACE: Duration = Duration::from_secs(5);

pub(super) fn is_gone(group: Pid) -> Result<bool> {
    match test_kill_process_group(group) {
        Err(Errno::SRCH) => Ok(true),
        Ok(()) | Err(Errno::PERM) => Ok(false),
        Err(err) => Err(err).with_context(|| format!("looking for process group {group}")),
    }
}

fn ends_within(group: Pid, wait: Duration) -> Result<bool> {
    let gone = wait_within(wait, || is_gone(group).map(|gone| gone.then_some(())))?;
    Ok(gone.is_some())
}

pub(super) fn ask_to_stop(group: Pid) {
    kill_process_group(group, Signal::TERM).unwrap_or_default();
}

pub(super) fn reap(leader: Pid, mut reaped: impl FnMut() -> Result<bool>) -> Result<()> {
    let ended = wait_within(KILL_GRACE, || reaped().map(|ended| ended.then_some(())))?;
    ended.with_context(|| format!("process {leader} still runs"))
}

pub(super) fn kill(group: Pid, mut reaped: impl FnMut() -> Result<bool>) -> Result<()> {
    let sent = kill_process_group(group, Signal::KILL);
    let how = sent.map_or_else(|err| err.to_string(), |()| "KILL was sent".into());
    let ended = wait_within(KILL_GRACE, || {
        Ok::<_, anyhow::Error>((reaped()? && is_gone(group)?).then_some(()))
    })?;
    ended.with_context(|| format!("process group {group} still runs: {how}"))
}

pub(super) fn end(group: Pid) -> Result<()> {
    ask_to_stop(group);
    if ends_within(group, STOP_GRACE)? {
        return Ok(());
    }
    kill(group, || Ok(true))
}

#[cfg(test)]
#[test]
fn a_group_that_is_still_there_after_the_kill_is_an_error() -> Result<()> {
    use std::os::unix::process::CommandExt;
    let mut command = std::process::Command::new("sh");
    let mut unreaped = command.args(["-c", "exit 0"]).process_group(0).spawn()?;
    let group = Pid::from_child(&unreaped);
    let left = kill(group, || Ok(true))
        .err()
        .context("it was not waited for, so it is still listed")?;
    assert!(left.to_string().contains("still runs"), "{left:#}");
    unreaped.wait()?;
    assert!(is_gone(group)?);
    kill(group, || Ok(true))
}

#[cfg(test)]
#[test]
fn the_whole_group_is_killed_before_its_first_process_is_waited_for() -> Result<()> {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    let mut command = std::process::Command::new("sh");
    command
        .args(["-c", "(sleep 20; echo late) & echo; wait"])
        .process_group(0);
    let mut first = command.stdout(std::process::Stdio::piped()).spawn()?;
    let mut held = first.stdout.take().context("no output")?;
    held.read_exact(&mut [0])?;
    let mut said = Vec::new();
    kill(Pid::from_child(&first), || {
        held.read_to_end(&mut said)?;
        Ok(first.try_wait()?.is_some())
    })?;
    assert!(said.is_empty(), "the worker ended by itself");
    Ok(())
}

#[cfg(test)]
#[test]
fn a_first_process_that_does_not_end_is_not_waited_for_without_an_end() {
    let stuck = reap(Pid::INIT, || Ok(false));
    assert!(stuck.is_err_and(|err| err.to_string().contains("still runs")));
}
