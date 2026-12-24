use crate::lockfile::{self, Mode};
use crate::process::{feed_stdin, is_timeout, read_pipe, run_capture, run_group, run_group_stdout, run_with_stdin};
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
fn run_capture_returns_both_streams_and_status() -> Result<()> {
    let out = run_capture(
        Command::new("sh").args(["-c", "echo out; echo err >&2; exit 3"]),
        Duration::from_secs(30),
    )?;
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "out\n");
    assert_eq!(String::from_utf8_lossy(&out.stderr), "err\n");
    Ok(())
}

#[test]
fn a_timeout_is_typed_so_callers_can_word_it() {
    let res = run_group(
        Command::new("sh").args(["-c", "exec tail -f /dev/null"]),
        Duration::from_millis(30),
    );
    let err = res.err();
    assert!(err.as_ref().is_some_and(is_timeout), "expected a timeout: {err:?}");
    assert!(err.is_some_and(|e| e.to_string() == "timed out after 0s"));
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
fn run_with_stdin_feeds_input_and_reaps_early_exits() -> Result<()> {
    let (out, written) = run_with_stdin(&mut Command::new("cat"), b"hello")?;
    written?;
    assert_eq!(String::from_utf8_lossy(&out.stdout), "hello");
    let big = vec![b'x'; 1 << 20];
    let (out, _written) = run_with_stdin(&mut Command::new("true"), &big)?;
    assert!(out.status.success());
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
fn lock_modes_exclude_each_other_and_release_on_drop() -> Result<()> {
    let dir = scratch("lock")?;
    let path = dir.join("nested/a.lock");
    let held = lockfile::acquire(&path, Mode::Exclusive)?;
    assert!(lockfile::try_acquire(&path)?.is_none(), "exclusive lock taken twice");
    drop(held);
    let shared_a = lockfile::acquire(&path, Mode::Shared)?;
    let shared_b = lockfile::acquire(&path, Mode::Shared)?;
    assert!(
        lockfile::try_acquire(&path)?.is_none(),
        "exclusive lock taken under a shared one"
    );
    drop((shared_a, shared_b));
    assert!(lockfile::try_acquire(&path)?.is_some(), "lock not released on drop");
    drop(std::fs::remove_dir_all(&dir));
    Ok(())
}

#[test]
fn a_failed_pipe_read_is_an_error_not_empty_output() {
    struct Broken;
    impl std::io::Read for Broken {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("pipe broke"))
        }
    }
    let read = read_pipe(Some(Broken));
    assert!(read.is_err_and(|e| e.to_string() == "pipe broke"));
    assert!(read_pipe(None::<Broken>).is_ok_and(|b| b.is_empty()));
}

#[test]
fn run_group_stdout_discards_stderr() -> Result<()> {
    let out = run_group_stdout(
        Command::new("sh").args(["-c", "head -c 4000000 /dev/zero >&2; echo out"]),
        Duration::from_secs(30),
        std::process::Stdio::null(),
    )?;
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "out\n");
    assert!(out.stderr.is_empty(), "stderr was buffered: {} bytes", out.stderr.len());
    Ok(())
}

#[test]
fn feed_stdin_writes_input_and_discards_output() -> Result<()> {
    let dir = scratch("feed")?;
    let sink = dir.join("got");
    let script = format!(
        "cat > {}; head -c 4000000 /dev/zero; head -c 4000000 /dev/zero >&2",
        sink.display()
    );
    let (status, written) = feed_stdin(Command::new("sh").args(["-c", &script]), b"payload")?;
    written?;
    assert!(status.success());
    assert_eq!(std::fs::read_to_string(&sink)?, "payload");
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
