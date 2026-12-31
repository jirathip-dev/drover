use super::super::tests::{appears, lose_the_owner, Rig};
use super::super::{end_leftovers, Running, Taken, RECORD};
use super::{KEEP, KEPT_LOGIN};
use crate::process::{is_timeout, login_shell, run_kept, Left, Stopped};
use crate::scratch::ScratchDir;
use anyhow::{Context, Result};
use rustix::process::{kill_process, Pid, Signal};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

const LONG: Duration = Duration::from_secs(20);

fn left_running(rig: &Rig, work: &str, sign: &str) -> Result<(PathBuf, PathBuf)> {
    let scratch = ScratchDir::for_check()?.keep();
    let running = Running::begin(&rig.cwd)?;
    let files = running.keep("the note", std::slice::from_ref(&scratch))?;
    let mut sh = login_shell(&format!("{KEEP}{RECORD}{KEPT_LOGIN}"), work, &BTreeMap::new());
    sh.envs(running.envs()).current_dir(&rig.cwd);
    let there = rig.cwd.join(sign);
    let ran = run_kept(&mut sh, LONG, Stdio::null(), files, &|| false, &|| there.exists());
    assert!(ran.is_err_and(|err| err.is::<Left>()));
    let run = lose_the_owner(&running)?;
    running.leave();
    Ok((run, scratch))
}

fn take(rig: &Rig, note: &str) -> Result<Option<Taken>> {
    let mut left = end_leftovers(&rig.dir, &|found| found == note)?;
    anyhow::ensure!(left.unsettled.is_empty(), "{:?}", left.unsettled);
    Ok(left.taken.pop())
}

#[test]
fn issue_430_a_check_that_was_left_is_taken_back_with_its_result() -> Result<()> {
    let rig = Rig::new("kept")?;
    let work = "echo one; touch up; while ! [ -e go ]; do sleep 0.05; done; echo two >&2; exit 4";
    let (run, scratch) = left_running(&rig, work, "up")?;
    let taken = take(&rig, "the note")?.context("not taken back")?;
    assert!(take(&rig, "the note")?.is_none(), "this Drover owns it now");
    let left = taken.running.finish(LONG.into(), &|| false, &|| true);
    assert!(left.is_err_and(|err| err.is::<Left>()));
    std::fs::write(rig.cwd.join("go"), "")?;
    let out = taken.running.finish(LONG.into(), &|| false, &|| false)?;
    let said = (String::from_utf8(out.stdout)?, String::from_utf8(out.stderr)?);
    assert_eq!((out.status.code(), said), (Some(4), ("one\n".into(), "two\n".into())));
    assert!(run.exists() && scratch.exists(), "the result stays until it is used");
    drop(taken);
    assert!(!run.exists() && !scratch.exists());
    Ok(())
}

#[test]
fn issue_430_an_unwanted_or_late_check_gets_time_to_clean_up() -> Result<()> {
    let rig = Rig::new("kept-ended")?;
    let (run, scratch) = left_running(&rig, &rig.work("old"), "old")?;
    assert!(take(&rig, "another note")?.is_none());
    assert_eq!(rig.order(), "old\n");
    assert!(!run.exists() && !scratch.exists());

    left_running(&rig, &rig.work("late"), "late")?;
    let taken = take(&rig, "the note")?.context("not taken back")?;
    let late = taken
        .running
        .finish(Duration::from_millis(100).into(), &|| false, &|| false);
    assert!(late.is_err_and(|err| is_timeout(&err)));
    assert_eq!(rig.order(), "old\nlate\n");
    Ok(())
}

#[test]
fn issue_430_a_check_that_was_told_to_stop_has_no_result() -> Result<()> {
    let rig = Rig::new("kept-stopped")?;
    let told = |run: &std::path::Path| -> Result<()> {
        let record = run.join("record");
        appears(&record)?;
        let text = std::fs::read_to_string(record)?;
        let leader = text.split_whitespace().next().context("no leader")?.parse()?;
        kill_process(Pid::from_raw(leader).context("no leader")?, Signal::TERM)?;
        Ok(std::fs::write(rig.cwd.join("go"), "")?)
    };
    let work = "touch up; while ! [ -e go ]; do sleep 0.05; done";
    let (run, _) = left_running(&rig, work, "up")?;
    let taken = take(&rig, "the note")?.context("not taken back")?;
    told(&run)?;
    let ended = taken.running.finish(LONG.into(), &|| false, &|| false);
    assert!(ended.is_err_and(|err| err.is::<Stopped>()));
    Ok(())
}
