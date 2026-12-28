use crate::lockfile;
use crate::process::run_group;
use anyhow::Result;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

fn scratch(name: &str) -> Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("drv-process-{name}-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn is_running(pid: &str) -> Result<bool> {
    let ps = Command::new("ps").args(["-o", "stat=", "-p", pid]).output()?;
    let said = String::from_utf8_lossy(&ps.stderr);
    anyhow::ensure!(said.trim().is_empty(), "ps could not look up {pid}: {}", said.trim());
    let stat = String::from_utf8_lossy(&ps.stdout);
    let stat = stat.trim();
    Ok(!stat.is_empty() && !stat.starts_with('Z'))
}

pub(super) fn stops_soon(pid: &str) -> Result<bool> {
    let stopped = lockfile::wait_within(Duration::from_secs(5), || is_running(pid).map(|on| (!on).then_some(())))?;
    if stopped.is_none() {
        drop(Command::new("kill").args(["-KILL", pid]).status());
    }
    Ok(stopped.is_some())
}

#[test]
fn run_group_kills_background_children_when_the_child_exits() -> Result<()> {
    let dir = scratch("group")?;
    let pidfile = dir.join("bg.pid");
    let script = format!("tail -f /dev/null & echo $! > {}; echo done", pidfile.display());
    let out = run_group(Command::new("sh").args(["-c", &script]), Duration::from_secs(20))?;
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "done\n");
    let pid = std::fs::read_to_string(&pidfile)?.trim().to_string();
    assert!(stops_soon(&pid)?, "background child {pid} outlived the group");
    drop(std::fs::remove_dir_all(&dir));
    Ok(())
}

#[test]
fn git_wrappers_trim_and_report_failures() -> Result<()> {
    let dir = scratch("git")?;
    assert!(crate::git::ok(&dir, &["init", "-q"]));
    assert_eq!(crate::git::out(&dir, &["rev-parse", "--is-inside-work-tree"])?, "true");
    assert_eq!(
        crate::git::raw(&dir, &["rev-parse", "--is-inside-work-tree"])?,
        "true\n"
    );
    let err = crate::git::out(&dir, &["rev-parse", "--verify", "no-such-ref"]).err();
    assert!(err.is_some_and(|e| e.to_string().starts_with("git rev-parse --verify no-such-ref failed")));
    assert!(!crate::git::ok(&dir, &["rev-parse", "--verify", "no-such-ref"]));
    drop(std::fs::remove_dir_all(&dir));
    Ok(())
}

#[test]
fn setup_json_rejects_invalid_utf8_output() -> Result<()> {
    use crate::setup_runner::{SystemToolRunner, ToolRunner};
    let dir = scratch("setup-utf8")?;
    let tool = dir.join("tool");
    std::fs::write(&tool, "#!/bin/sh\nprintf '{\"gaps\":[]}\\377'\n")?;
    Command::new("chmod").args(["+x"]).arg(&tool).status()?;
    let res = SystemToolRunner.run_setup_json(&dir, &tool.display().to_string(), 30);
    assert!(
        res.as_ref()
            .is_err_and(|e| e.to_string().ends_with("setup --json` stdout is not UTF-8")),
        "expected a UTF-8 error: {res:?}"
    );
    drop(std::fs::remove_dir_all(&dir));
    Ok(())
}

#[test]
fn ratchet_measure_rejects_invalid_utf8_output() -> Result<()> {
    use crate::ratchet::measure::Runner;
    let dir = scratch("measure-utf8")?;
    let res = crate::ratchet::lab::ShellRunner::default().run(&dir, "printf '1\\377'", 30);
    assert!(
        res.as_ref()
            .is_err_and(|e| e.to_string().ends_with("its output is not UTF-8")),
        "expected a UTF-8 error: {res:?}"
    );
    drop(std::fs::remove_dir_all(&dir));
    Ok(())
}
