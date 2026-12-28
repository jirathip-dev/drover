use anyhow::{anyhow, bail, ensure, Context, Result};
use std::fs::File;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

mod pipe;

use pipe::Pipe;

const POLL: Duration = Duration::from_millis(50);
const WHOLE_SECOND: Duration = Duration::from_secs(1);
const STOP_GRACE: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub struct TimedOut(pub Duration);

impl std::fmt::Display for TimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "timed out after {}s", self.0.as_secs())
    }
}

impl std::error::Error for TimedOut {}

pub struct Clock {
    limit: Duration,
    started: Instant,
}

impl Clock {
    pub fn start(limit: Duration) -> Self {
        Self {
            limit,
            started: Instant::now(),
        }
    }

    pub fn left(&self) -> Result<Duration> {
        let left = self.limit.saturating_sub(self.started.elapsed());
        if left.is_zero() {
            return Err(TimedOut(self.limit).into());
        }
        Ok(left)
    }

    pub fn end(&self) -> Option<Instant> {
        self.started.checked_add(self.limit)?.checked_add(WHOLE_SECOND)
    }
}

#[derive(Debug)]
pub struct Stopped;

impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("stopped")
    }
}

impl std::error::Error for Stopped {}

pub type Stop = Rc<dyn Fn() -> bool>;

pub fn go_on(stop: Option<&dyn Fn() -> bool>) -> Result<()> {
    ensure!(!stop.is_some_and(|stop| stop()), Stopped);
    Ok(())
}

pub fn call_until<T: Send + 'static>(
    timeout: Duration,
    stop: Option<&dyn Fn() -> bool>,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let until = Until {
        timeout,
        group: false,
        stop,
    };
    let (ended, result) = mpsc::channel();
    let start = Instant::now();
    std::thread::Builder::new()
        .name("drover-call".into())
        .spawn(move || drop(ended.send(work())))?;
    loop {
        let left = timeout.saturating_sub(start.elapsed());
        match result.recv_timeout(left.min(POLL)) {
            Ok(result) => return result,
            Err(mpsc::RecvTimeoutError::Timeout) => until.over(start.elapsed()).map_or(Ok(()), Err)?,
            Err(mpsc::RecvTimeoutError::Disconnected) => bail!("the work ended without a result"),
        }
    }
}

pub fn unless_stopped(err: anyhow::Error) -> Result<anyhow::Error> {
    if err.is::<Stopped>() {
        Err(err)
    } else {
        Ok(err)
    }
}

struct Until<'a> {
    timeout: Duration,
    group: bool,
    stop: Option<&'a dyn Fn() -> bool>,
}

impl Until<'_> {
    fn over(&self, elapsed: Duration) -> Option<anyhow::Error> {
        if elapsed >= self.timeout {
            Some(TimedOut(self.timeout).into())
        } else if self.stop.is_some_and(|stop| stop()) {
            Some(Stopped.into())
        } else {
            None
        }
    }
}

#[derive(Debug)]
enum Stderr {
    Capture,
    Discard,
    Hold(File),
    Only(usize),
}

pub fn run_capture(cmd: &mut Command, timeout: Duration) -> Result<Output> {
    run(cmd, timeout, false, Stderr::Capture)
}

pub fn run_group(cmd: &mut Command, timeout: Duration) -> Result<Output> {
    run(cmd, timeout, true, Stderr::Capture)
}

pub fn run_group_stdout(cmd: &mut Command, timeout: Duration, stdin: Stdio) -> Result<Output> {
    run_group_stdout_until(cmd, timeout, stdin, None)
}

pub fn run_group_stdout_until(
    cmd: &mut Command,
    timeout: Duration,
    stdin: Stdio,
    stop: Option<&dyn Fn() -> bool>,
) -> Result<Output> {
    cmd.stdin(stdin);
    let until = Until {
        timeout,
        group: true,
        stop,
    };
    spawn_and_wait(cmd, &until, Stderr::Discard)
}

pub fn run_until(cmd: &mut Command, timeout: Duration, stdin: Stdio, stop: &dyn Fn() -> bool) -> Result<Output> {
    run_holding(cmd, timeout, stdin, None, stop)
}

/// Runs `cmd` without input, discards its stdout and keeps only the whole lines in the last `keep` bytes of its stderr.
pub fn run_last_lines(cmd: &mut Command, timeout: Duration, keep: usize) -> Result<Output> {
    run(cmd, timeout, true, Stderr::Only(keep))
}

pub fn run_holding(
    cmd: &mut Command,
    timeout: Duration,
    stdin: Stdio,
    held: Option<File>,
    stop: &dyn Fn() -> bool,
) -> Result<Output> {
    cmd.stdin(stdin);
    let until = Until {
        timeout,
        group: true,
        stop: Some(stop),
    };
    spawn_and_wait(cmd, &until, held.map_or(Stderr::Capture, Stderr::Hold))
}

pub fn run_ok(cmd: &mut Command, timeout: Duration, what: &str) -> Result<String> {
    let out = run_capture(cmd, timeout).with_context(|| what.to_string())?;
    if !out.status.success() {
        let said = String::from_utf8_lossy(&out.stderr);
        return Err(anyhow!("{what} failed ({}): {}", out.status, said.trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn run_with_stdin(cmd: &mut Command, input: &[u8]) -> Result<(Output, std::io::Result<()>)> {
    let (child, written) = spawn_feeding(cmd.stdout(Stdio::piped()).stderr(Stdio::piped()), input)?;
    Ok((child.wait_with_output()?, written))
}

pub fn feed_stdin(cmd: &mut Command, input: &[u8]) -> Result<(ExitStatus, std::io::Result<()>)> {
    let (mut child, written) = spawn_feeding(cmd.stdout(Stdio::null()).stderr(Stdio::null()), input)?;
    Ok((child.wait()?, written))
}

fn spawn_feeding(cmd: &mut Command, input: &[u8]) -> Result<(Child, std::io::Result<()>)> {
    let mut child = cmd.stdin(Stdio::piped()).spawn()?;
    let written = child.stdin.take().map_or(Ok(()), |mut stdin| stdin.write_all(input));
    Ok((child, written))
}

pub fn is_timeout(err: &anyhow::Error) -> bool {
    err.downcast_ref::<TimedOut>().is_some()
}

fn run(cmd: &mut Command, timeout: Duration, group: bool, err: Stderr) -> Result<Output> {
    cmd.stdin(Stdio::null());
    let until = Until {
        timeout,
        group,
        stop: None,
    };
    spawn_and_wait(cmd, &until, err)
}

fn spawn_and_wait(cmd: &mut Command, until: &Until<'_>, err: Stderr) -> Result<Output> {
    let (out_to, err_to, keep) = match err {
        Stderr::Capture => (Stdio::piped(), Stdio::piped(), None),
        Stderr::Discard => (Stdio::piped(), Stdio::null(), None),
        Stderr::Hold(file) => (Stdio::piped(), file.into(), None),
        Stderr::Only(keep) => (Stdio::null(), Stdio::piped(), Some(keep)),
    };
    cmd.stdout(out_to).stderr(err_to);
    if until.group {
        cmd.process_group(0);
    }
    let mut child = cmd.spawn()?;
    let stdout = Pipe::drain(child.stdout.take(), None);
    let stderr = Pipe::drain(child.stderr.take(), keep);
    let start = Instant::now();
    let (status, stdout_bytes) = wait(&mut child, &stdout.read, start, until)?;
    let left = || until.timeout.saturating_sub(start.elapsed()).max(POLL);
    let stdout = match stdout_bytes {
        Some(read) => read,
        None => collect(&stdout.read, left(), until)?,
    }
    .context("reading child stdout")?;
    let stderr = collect(&stderr.read, left(), until)?.context("reading child stderr")?;
    Ok(Output { status, stdout, stderr })
}

fn collect(
    pipe: &mpsc::Receiver<std::io::Result<Vec<u8>>>,
    limit: Duration,
    until: &Until<'_>,
) -> Result<std::io::Result<Vec<u8>>> {
    let start = Instant::now();
    loop {
        let left = limit.saturating_sub(start.elapsed());
        match pipe.recv_timeout(left.min(POLL)) {
            Ok(read) => return Ok(read),
            Err(mpsc::RecvTimeoutError::Timeout) if !left.is_zero() => go_on(until.stop)?,
            Err(_) => bail!("output not closed within {}s", until.timeout.as_secs()),
        }
    }
}

fn wait(
    child: &mut Child,
    stdout: &mpsc::Receiver<std::io::Result<Vec<u8>>>,
    start: Instant,
    until: &Until<'_>,
) -> Result<(ExitStatus, Option<std::io::Result<Vec<u8>>>)> {
    let mut stdout_bytes = None;
    let mut poll = Duration::from_millis(1);
    loop {
        if let Some(status) = child.try_wait()? {
            if until.group {
                signal_group("KILL", child.id());
            }
            return Ok((status, stdout_bytes));
        }
        let elapsed = start.elapsed();
        if let Some(over) = until.over(elapsed) {
            end(child, until);
            return Err(over);
        }
        let pause = poll.min(until.timeout.saturating_sub(elapsed));
        if stdout_bytes.is_none() {
            if let Ok(bytes) = stdout.recv_timeout(pause) {
                stdout_bytes = Some(bytes);
                continue;
            }
        } else {
            std::thread::sleep(pause);
        }
        poll = (poll * 2).min(POLL);
    }
}

fn end(child: &mut Child, until: &Until<'_>) {
    if until.stop.is_some() {
        signal_group("TERM", child.id());
        let group = rustix::process::Pid::from_child(child);
        drop(crate::lockfile::wait_within(STOP_GRACE, || {
            let ended = child.try_wait()?;
            let gone = !until.group || rustix::process::test_kill_process_group(group).is_err();
            Ok::<_, std::io::Error>(ended.filter(|_| gone))
        }));
    }
    if until.group {
        signal_group("KILL", child.id());
    }
    drop(child.kill());
    drop(child.wait());
}

fn signal_group(signal: &str, pid: u32) {
    drop(
        Command::new("kill")
            .args([&format!("-{signal}"), "--", &format!("-{pid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status(),
    );
}

pub fn path_eq_or_inside(candidate: &Path, root: &Path) -> bool {
    if candidate == root || candidate.starts_with(root) {
        return true;
    }
    match (std::fs::canonicalize(candidate), std::fs::canonicalize(root)) {
        (Ok(c), Ok(r)) => c == r || c.starts_with(&r),
        _ => false,
    }
}

#[cfg(test)]
mod tests;
