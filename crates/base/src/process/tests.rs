use super::{
    call_until, collect, feed_stdin, is_timeout, pipe::read_while, run_capture, run_group, run_group_stdout,
    run_last_lines, run_until, run_with_stdin, running::Unsettled, spawn_and_wait, Clock, Limit, Stderr, Stopped,
    Until, WAITING_ENV,
};
use crate::lockfile::{self, Mode};
use anyhow::{anyhow, Context, Result};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

const UNENDED: &str = "perl -e 'if (!fork) { sleep 60; exit } setpgrp; open(F, \">away\"); close(F); \
                       for (1..1200) { last if -e \"go\"; select(undef, undef, undef, 0.05) }' >/dev/null 2>&1 & \
                       while ! [ -e away ]; do sleep 0.05; done";

fn scratch(name: &str) -> Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("drv-base-process-{name}-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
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

fn unended(tag: &str, then: &str) -> Result<()> {
    let dir = scratch(tag)?;
    let until = Until {
        limit: Duration::from_secs(60).into(),
        group: true,
        grace: false,
        stop: Some(&|| then != "exit" && dir.join("away").exists()),
    };
    let mut cmd = Command::new("sh");
    cmd.args(["-c", &format!("{UNENDED}; {then}")]).current_dir(&dir);
    let ran = spawn_and_wait(&mut cmd, &until, Stderr::Capture);
    std::fs::write(dir.join("go"), "")?;
    let err = ran.err().with_context(|| format!("{tag}: it counted as ended"))?;
    assert!(err.is::<Unsettled>() && !err.is::<Stopped>(), "{tag}: {err:#}");
    drop(std::fs::remove_dir_all(&dir));
    Ok(())
}

#[test]
fn a_group_that_can_not_be_ended_is_a_host_error_after_an_exit_and_after_a_stop() -> Result<()> {
    let stopped = std::thread::spawn(|| unended("unended-stop", "exec sleep 60"));
    unended("unended-exit", "exit")?;
    stopped.join().map_err(|_| anyhow!("the stopped one failed"))?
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
fn a_failed_pipe_read_is_an_error_not_empty_output() -> Result<()> {
    let wanted = Arc::new(());
    let folder = File::open(std::env::temp_dir())?;
    let read = read_while(&Arc::downgrade(&wanted), Some(folder), None);
    assert!(read.is_err_and(|e| e.kind() == std::io::ErrorKind::IsADirectory));
    assert!(read_while(&Arc::downgrade(&wanted), None::<File>, None).is_ok_and(|b| b.is_empty()));
    Ok(())
}

#[test]
fn a_stop_closes_both_pipes_a_process_outside_the_group_still_writes_to() -> Result<()> {
    let dir = scratch("closed-pipes")?;
    let away = dir.join("away");
    let writer = "setpgrp; $SIG{PIPE} = \"IGNORE\"; $dir = shift; open(F, \">$dir/away\"); close(F); \
                  for (1..3000) { \
                    for ([STDOUT, \"stdout\"], [STDERR, \"stderr\"]) { \
                      next if defined(syswrite($_->[0], \"x\" x 1024)); open(F, \">$dir/$_->[1]\"); close(F); \
                    } \
                    last if -e \"$dir/stdout\" && -e \"$dir/stderr\"; select(undef, undef, undef, 0.01); \
                  }";
    let script = format!("perl -e '{writer}' {} & wait", dir.display());
    let mut cmd = Command::new("sh");
    let stop = || away.exists();
    let ended = run_until(cmd.args(["-c", &script]), Duration::MAX, Stdio::null(), &stop);
    let err = ended.err().context("the stop was not seen")?;
    assert!(err.is::<Stopped>(), "{err:#}");
    for pipe in ["stdout", "stderr"] {
        let closed = lockfile::wait_within(Duration::from_secs(5), || {
            Ok::<_, std::io::Error>(dir.join(pipe).exists().then_some(()))
        })?;
        assert!(closed.is_some(), "{pipe} is still read after the stop");
    }
    drop(std::fs::remove_dir_all(&dir));
    Ok(())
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
fn run_last_lines_keeps_only_whole_lines_at_the_end_of_stderr() -> Result<()> {
    let noise = "head -c 4000000 /dev/zero | tr '\\0' x";
    let line = "y".repeat(63);
    let whole = format!("printf {line}");
    for (script, kept) in [
        (
            format!("{noise}; {noise} >&2; echo >&2; echo one >&2; echo last >&2"),
            "one\nlast\n",
        ),
        ("echo out; echo one >&2; printf last >&2; exit 75".into(), "one\nlast"),
        (format!("echo early >&2; {noise} >&2"), ""),
        (
            format!("{noise} >&2; echo >&2; {whole} >&2; echo >&2"),
            &format!("{line}\n"),
        ),
        (format!("{noise} >&2; echo >&2; {whole} >&2; echo y >&2"), ""),
        (format!("{whole} >&2; echo >&2"), &format!("{line}\n")),
    ] {
        let out = run_last_lines(Command::new("sh").args(["-c", &script]), Duration::from_secs(30), 64)?;
        assert_eq!(String::from_utf8_lossy(&out.stderr), kept, "{script}");
        assert!(out.stdout.is_empty(), "stdout was kept: {} bytes", out.stdout.len());
        assert_eq!(out.status.code() == Some(75), script.ends_with("75"), "{script}");
    }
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
fn a_stop_and_a_time_limit_let_every_process_of_the_group_clean_up_first() -> Result<()> {
    cleans_up_first("stop", Duration::MAX, Path::exists)?;
    let err = cleans_up_first("limit", Duration::from_secs(2), |_| false)?;
    assert!(is_timeout(&err), "{err:#}");
    Ok(())
}

fn cleans_up_first(tag: &str, limit: Duration, stop: fn(&Path) -> bool) -> Result<anyhow::Error> {
    let dir = scratch(tag)?;
    let (ready, cleaned) = (dir.join("ready"), dir.join("cleaned"));
    let script = format!(
        "sh -c 'trap \"sleep 1; echo yes >{}; exit 130\" TERM; echo >{}; while :; do sleep 0.1; done' && echo after",
        cleaned.display(),
        ready.display()
    );
    let mut cmd = Command::new("sh");
    let ended = run_until(cmd.args(["-c", &script]), limit, Stdio::null(), &|| stop(&ready));
    let err = ended.err().context("the command was not stopped")?;
    assert!(is_timeout(&err) || err.is::<Stopped>(), "{err:#}");
    assert_eq!(std::fs::read_to_string(&cleaned)?, "yes\n", "{tag}");
    drop(std::fs::remove_dir_all(&dir));
    Ok(err)
}

#[test]
fn commands_under_one_clock_share_its_waiting() -> Result<()> {
    let dir = scratch("waiting-shared")?;
    let limit = Duration::from_secs(2);
    let clock = Clock::start(limit);
    let wait_and_work = |left: Limit| {
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            ": >\"$DROVER_CHECK_WAITING\"; sleep 2.2; rm \"$DROVER_CHECK_WAITING\"",
        ]);
        run_until(cmd.env(WAITING_ENV, dir.join("waits")), left, Stdio::null(), &|| false)
    };
    assert!(wait_and_work(clock.left()?)?.status.success());
    let left = clock.left()?;
    assert!(left.run < limit && left.waits < limit / 2, "{left:?}");
    assert!(wait_and_work(left).is_err_and(|err| is_timeout(&err)));
    let took = clock.started.elapsed();
    assert!(took >= limit && clock.left().is_err(), "{took:?}");
    drop(std::fs::remove_dir_all(&dir));
    Ok(())
}

#[test]
fn waiting_for_a_machine_does_not_use_up_the_time_limit_but_has_an_end() -> Result<()> {
    let dir = scratch("waiting")?;
    let limit = Duration::from_secs(1);
    let run = |script: &str, limit: Limit| {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]).env(WAITING_ENV, dir.join("waits"));
        run_until(&mut cmd, limit, Stdio::null(), &|| false)
    };
    let roomy = Limit {
        run: limit * 2,
        waits: limit * 20,
    };
    let clock = Clock::start(roomy);
    let out = run(
        ": >\"$DROVER_CHECK_WAITING\"; sleep 2.5; rm \"$DROVER_CHECK_WAITING\"; echo ran",
        roomy,
    )?;
    assert_eq!(String::from_utf8_lossy(&out.stdout), "ran\n");
    assert!(clock.left().is_ok() && clock.started.elapsed() > roomy.run);
    for script in ["sleep 20", ": >\"$DROVER_CHECK_WAITING\"; sleep 20"] {
        assert!(run(script, limit.into()).is_err_and(|err| is_timeout(&err)), "{script}");
    }
    drop(std::fs::remove_dir_all(&dir));
    Ok(())
}

#[test]
fn a_stop_ends_the_wait_for_output_a_process_outside_the_group_holds_open() -> Result<()> {
    let dir = scratch("held-output")?;
    for (tag, closed) in [("stdout", "2>/dev/null"), ("stderr", ">/dev/null")] {
        let (shell, away) = (dir.join(format!("{tag}.shell")), dir.join(format!("{tag}.away")));
        let script = format!(
            "perl -e 'setpgrp; open(F, \">\", shift); close(F); sleep 5' {away} {closed} & \
             while ! [ -e {away} ]; do sleep 0.01; done; echo $$ >{shell}",
            away = away.display(),
            shell = shell.display()
        );
        let shell_was_reaped = || {
            let pid = std::fs::read_to_string(&shell)
                .ok()
                .and_then(|pid| pid.trim().parse().ok());
            let pid = pid.and_then(rustix::process::Pid::from_raw);
            pid.is_some_and(|pid| rustix::process::test_kill_process(pid).is_err())
        };
        let mut cmd = Command::new("sh");
        let ended = run_until(
            cmd.args(["-c", &script]),
            Duration::MAX,
            Stdio::null(),
            &shell_was_reaped,
        );
        let err = ended.err().with_context(|| format!("{tag}: the stop was not seen"))?;
        assert!(err.is::<Stopped>(), "{tag}: {err:#}");
    }
    drop(std::fs::remove_dir_all(&dir));
    Ok(())
}

#[test]
fn output_held_open_past_the_limit_is_an_error() {
    let (_held, pipe) = std::sync::mpsc::channel();
    let until = Until {
        limit: Duration::from_millis(1).into(),
        group: true,
        grace: false,
        stop: None,
    };
    let late = collect(&pipe, until.limit.run, &until);
    assert!(late.is_err_and(|e| e.to_string() == "output not closed within 0s"));
}

#[test]
fn a_call_gives_its_own_result_or_error_and_a_panic_is_an_error() -> Result<()> {
    let limit = Duration::from_secs(30);
    assert_eq!(call_until(limit, None, || Ok(7))?, 7);
    let said = |ran: Result<()>| ran.err().map(|e| e.to_string());
    let failed = call_until(limit, Some(&|| false), || anyhow::bail!("broken"));
    assert_eq!(said(failed).as_deref(), Some("broken"));
    let panicked = call_until(limit, None, || std::panic::resume_unwind(Box::new(())));
    assert_eq!(said(panicked).as_deref(), Some("the work ended without a result"));
    Ok(())
}
