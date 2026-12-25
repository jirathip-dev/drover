use anyhow::{anyhow, Context, Result};
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(50);
const WHOLE_SECOND: Duration = Duration::from_secs(1);
const STOP_GRACE: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub(crate) struct TimedOut(pub(crate) Duration);

impl std::fmt::Display for TimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "timed out after {}s", self.0.as_secs())
    }
}

impl std::error::Error for TimedOut {}

pub(crate) struct Clock {
    limit: Duration,
    started: Instant,
}

impl Clock {
    pub(crate) fn start(limit: Duration) -> Self {
        Self {
            limit,
            started: Instant::now(),
        }
    }

    pub(crate) fn left(&self) -> Result<Duration> {
        let left = self.limit.saturating_sub(self.started.elapsed());
        if left.is_zero() {
            return Err(TimedOut(self.limit).into());
        }
        Ok(left)
    }

    pub(crate) fn end(&self) -> Option<Instant> {
        self.started.checked_add(self.limit)?.checked_add(WHOLE_SECOND)
    }
}

#[derive(Debug)]
pub(crate) struct Stopped;

impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("stopped")
    }
}

impl std::error::Error for Stopped {}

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
}

pub(crate) fn run_capture(cmd: &mut Command, timeout: Duration) -> Result<Output> {
    run(cmd, timeout, false, Stderr::Capture)
}

pub(crate) fn run_group(cmd: &mut Command, timeout: Duration) -> Result<Output> {
    run(cmd, timeout, true, Stderr::Capture)
}

pub(crate) fn run_group_stdout(cmd: &mut Command, timeout: Duration, stdin: Stdio) -> Result<Output> {
    cmd.stdin(stdin);
    let until = Until {
        timeout,
        group: true,
        stop: None,
    };
    spawn_and_wait(cmd, &until, Stderr::Discard)
}

pub(crate) fn run_until(cmd: &mut Command, timeout: Duration, stdin: Stdio, stop: &dyn Fn() -> bool) -> Result<Output> {
    run_holding(cmd, timeout, stdin, None, stop)
}

pub(crate) fn run_holding(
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

pub(crate) fn run_ok(cmd: &mut Command, timeout: Duration, what: &str) -> Result<String> {
    let out = run_capture(cmd, timeout).with_context(|| what.to_string())?;
    if !out.status.success() {
        let said = String::from_utf8_lossy(&out.stderr);
        return Err(anyhow!("{what} failed ({}): {}", out.status, said.trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub(crate) fn run_with_stdin(cmd: &mut Command, input: &[u8]) -> Result<(Output, std::io::Result<()>)> {
    let (child, written) = spawn_feeding(cmd.stdout(Stdio::piped()).stderr(Stdio::piped()), input)?;
    Ok((child.wait_with_output()?, written))
}

pub(crate) fn feed_stdin(cmd: &mut Command, input: &[u8]) -> Result<(ExitStatus, std::io::Result<()>)> {
    let (mut child, written) = spawn_feeding(cmd.stdout(Stdio::null()).stderr(Stdio::null()), input)?;
    Ok((child.wait()?, written))
}

fn spawn_feeding(cmd: &mut Command, input: &[u8]) -> Result<(Child, std::io::Result<()>)> {
    let mut child = cmd.stdin(Stdio::piped()).spawn()?;
    let written = child.stdin.take().map_or(Ok(()), |mut stdin| stdin.write_all(input));
    Ok((child, written))
}

pub(crate) fn is_timeout(err: &anyhow::Error) -> bool {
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
    let timeout = until.timeout;
    let err_to = match err {
        Stderr::Capture => Stdio::piped(),
        Stderr::Discard => Stdio::null(),
        Stderr::Hold(file) => file.into(),
    };
    cmd.stdout(Stdio::piped()).stderr(err_to);
    if until.group {
        cmd.process_group(0);
    }
    let mut child = cmd.spawn()?;
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let start = Instant::now();
    let (status, stdout_bytes) = wait(&mut child, &stdout, start, until)?;
    let collect = |rx: &mpsc::Receiver<std::io::Result<Vec<u8>>>| {
        rx.recv_timeout(timeout.saturating_sub(start.elapsed()).max(POLL))
            .map_err(|_| anyhow!("output not closed within {}s", timeout.as_secs()))
    };
    let stdout = match stdout_bytes {
        Some(read) => read,
        None => collect(&stdout)?,
    }
    .context("reading child stdout")?;
    let stderr = collect(&stderr)?.context("reading child stderr")?;
    Ok(Output { status, stdout, stderr })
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
        drop(crate::lockfile::wait_within(STOP_GRACE, || child.try_wait()));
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

fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> mpsc::Receiver<std::io::Result<Vec<u8>>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || drop(tx.send(read_pipe(pipe))));
    rx
}

pub(crate) fn read_pipe<R: Read>(pipe: Option<R>) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    if let Some(mut p) = pipe {
        p.read_to_end(&mut buf)?;
    }
    Ok(buf)
}

pub(crate) fn path_eq_or_inside(candidate: &Path, root: &Path) -> bool {
    if candidate == root || candidate.starts_with(root) {
        return true;
    }
    match (std::fs::canonicalize(candidate), std::fs::canonicalize(root)) {
        (Ok(c), Ok(r)) => c == r || c.starts_with(&r),
        _ => false,
    }
}
