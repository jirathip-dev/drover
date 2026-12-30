use anyhow::{anyhow, bail, ensure, Context, Result};
use std::cell::Cell;
use std::fs::File;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

mod fault;
mod group;
mod login;
mod open_files;
mod pipe;
pub mod running;
mod words;

pub use fault::{is_host_fault, text_of, HostFault};
pub use login::{login_shell, LOGIN, SAVED_ANSWERS};
pub use open_files::raise_open_files;
use pipe::Pipe;
use rustix::process::Pid;
pub use words::{last_words, Ends};

const POLL: Duration = Duration::from_millis(50);
const WHOLE_SECOND: Duration = Duration::from_secs(1);
const LAST_WORDS: Duration = Duration::from_secs(5);

pub(crate) const WAITING_ENV: &str = "DROVER_CHECK_WAITING";

thread_local!(static WAITED: Cell<Duration> = const { Cell::new(Duration::ZERO) });

#[derive(Debug)]
pub struct TimedOut(pub Duration);

impl std::fmt::Display for TimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "timed out after {}s", self.0.as_secs())
    }
}

impl std::error::Error for TimedOut {}

/// How long a command may run, and how much waiting for a machine may be added to that.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limit {
    pub run: Duration,
    pub waits: Duration,
}

impl From<Duration> for Limit {
    fn from(run: Duration) -> Self {
        Self { run, waits: run }
    }
}

impl Limit {
    #[must_use]
    pub fn at_most(self, run: Duration) -> Self {
        Self {
            run: self.run.min(run),
            ..self
        }
    }
}

pub struct Clock {
    limit: Limit,
    started: Instant,
    waited: Duration,
}

impl Clock {
    pub fn start(limit: impl Into<Limit>) -> Self {
        Self {
            limit: limit.into(),
            started: Instant::now(),
            waited: WAITED.get(),
        }
    }

    fn waited(&self) -> Duration {
        WAITED.get().saturating_sub(self.waited).min(self.limit.waits)
    }

    /// What is left for the next command, of the time and of the waiting that all commands under this clock share.
    pub fn left(&self) -> Result<Limit> {
        let waited = self.waited();
        let run = (self.limit.run.saturating_add(waited)).saturating_sub(self.started.elapsed());
        if run.is_zero() {
            return Err(TimedOut(self.limit.run).into());
        }
        let waits = self.limit.waits.saturating_sub(waited);
        Ok(Limit { run, waits })
    }

    pub fn end(&self) -> Option<Instant> {
        let limit = self.limit.run.checked_add(self.waited())?;
        self.started.checked_add(limit)?.checked_add(WHOLE_SECOND)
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

/// Drover ends, and the command goes on without it.
#[derive(Debug)]
pub struct Left;

impl std::fmt::Display for Left {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("left running")
    }
}

impl std::error::Error for Left {}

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
        limit: timeout.into(),
        group: false,
        grace: false,
        stop,
        leave: None,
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
    if err.is::<Stopped>() || err.is::<Left>() || err.is::<running::Unsettled>() {
        Err(err)
    } else {
        Ok(err)
    }
}

struct Until<'a> {
    limit: Limit,
    group: bool,
    grace: bool,
    stop: Option<&'a dyn Fn() -> bool>,
    leave: Option<&'a dyn Fn() -> bool>,
}

impl Until<'_> {
    fn over(&self, elapsed: Duration) -> Option<anyhow::Error> {
        if elapsed >= self.limit.run {
            Some(TimedOut(self.limit.run).into())
        } else if self.stop.is_some_and(|stop| stop()) {
            Some(Stopped.into())
        } else {
            None
        }
    }
}

struct Meter {
    start: Instant,
    looked: Instant,
    waited: Duration,
}

impl Meter {
    fn start(start: Instant) -> Self {
        Self {
            start,
            looked: start,
            waited: Duration::ZERO,
        }
    }

    fn worked(&mut self, limit: Limit, waiting: Option<&Path>) -> Duration {
        let since = std::mem::replace(&mut self.looked, Instant::now());
        let allowed = limit.waits.saturating_sub(self.waited);
        if !allowed.is_zero() && waiting.is_some_and(Path::exists) {
            let more = self.looked.saturating_duration_since(since).min(allowed);
            self.waited = self.waited.saturating_add(more);
            WAITED.set(WAITED.get().saturating_add(more));
        }
        self.start.elapsed().saturating_sub(self.waited)
    }
}

#[derive(Debug)]
enum Stderr {
    Capture,
    Discard,
    Files(File, File),
    Hold(File),
    Only(usize),
    Tail(usize),
}

pub fn run_capture(cmd: &mut Command, timeout: Duration) -> Result<Output> {
    run(cmd, timeout, false, Stderr::Capture)
}

pub fn run_group(cmd: &mut Command, timeout: Duration) -> Result<Output> {
    run(cmd, timeout, true, Stderr::Capture)
}

pub fn run_group_stdout(cmd: &mut Command, timeout: Duration, stdin: Stdio) -> Result<Output> {
    group_stdout(cmd, timeout, stdin, Stderr::Discard, false, None)
}

/// Like `run_group_stdout`, for a command that gets time to clean up when `timeout` or `stop` ends it. It also keeps the whole lines in the last `keep` bytes of stderr.
pub fn run_group_stdout_until(
    cmd: &mut Command,
    timeout: Duration,
    stdin: Stdio,
    keep: usize,
    stop: Option<&dyn Fn() -> bool>,
) -> Result<Output> {
    group_stdout(cmd, timeout, stdin, Stderr::Tail(keep), true, stop)
}

fn group_stdout(
    cmd: &mut Command,
    timeout: Duration,
    stdin: Stdio,
    err: Stderr,
    grace: bool,
    stop: Option<&dyn Fn() -> bool>,
) -> Result<Output> {
    cmd.stdin(stdin);
    let until = Until {
        limit: timeout.into(),
        group: true,
        grace,
        stop,
        leave: None,
    };
    spawn_and_wait(cmd, &until, err)
}

pub fn run_until(cmd: &mut Command, limit: impl Into<Limit>, stdin: Stdio, stop: &dyn Fn() -> bool) -> Result<Output> {
    run_holding(cmd, limit, stdin, None, stop)
}

/// Runs `cmd` without input, discards its stdout and keeps only the whole lines in the last `keep` bytes of its stderr.
pub fn run_last_lines(cmd: &mut Command, timeout: Duration, keep: usize) -> Result<Output> {
    run(cmd, timeout, true, Stderr::Only(keep))
}

pub fn run_holding(
    cmd: &mut Command,
    limit: impl Into<Limit>,
    stdin: Stdio,
    held: Option<File>,
    stop: &dyn Fn() -> bool,
) -> Result<Output> {
    cmd.stdin(stdin);
    let until = Until {
        limit: limit.into(),
        group: true,
        grace: true,
        stop: Some(stop),
        leave: None,
    };
    spawn_and_wait(cmd, &until, held.map_or(Stderr::Capture, Stderr::Hold))
}

pub(crate) fn run_attached(cmd: &mut Command, stop: &dyn Fn() -> bool) -> Result<ExitStatus> {
    let until = Until {
        limit: Duration::MAX.into(),
        group: true,
        grace: true,
        stop: Some(stop),
        leave: None,
    };
    let mut child = cmd.process_group(0).spawn()?;
    let (_open, no_stdout) = mpsc::channel();
    Ok(wait(&mut child, &no_stdout, Instant::now(), &until, None)?.0)
}

/// Runs `cmd` for as long as it takes and passes its output on line by line, with `shown.0` replaced by `shown.1`. When `stop` ends it, it gets time to clean up.
pub fn run_passing_on(cmd: &mut Command, shown: (&str, &str), stop: &dyn Fn() -> bool) -> Result<ExitStatus> {
    let until = Until {
        limit: Duration::MAX.into(),
        group: true,
        grace: true,
        stop: Some(stop),
        leave: None,
    };
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.process_group(0).spawn()?;
    let passed = [
        pipe::pass_on(child.stdout.take(), std::io::stdout(), shown),
        pipe::pass_on(child.stderr.take(), std::io::stderr(), shown),
    ];
    let (_open, no_stdout) = mpsc::channel();
    let status = wait(&mut child, &no_stdout, Instant::now(), &until, None)?.0;
    for all in passed {
        drop(all.recv_timeout(LAST_WORDS));
    }
    Ok(status)
}

/// Like `run_until`, with the output in two files. When `leave` is true it returns the error `Left`, and `cmd` goes on.
pub fn run_kept(
    cmd: &mut Command,
    limit: impl Into<Limit>,
    stdin: Stdio,
    (out, err): (File, File),
    stop: &dyn Fn() -> bool,
    leave: &dyn Fn() -> bool,
) -> Result<ExitStatus> {
    cmd.stdin(stdin);
    let until = Until {
        limit: limit.into(),
        group: true,
        grace: true,
        stop: Some(stop),
        leave: Some(leave),
    };
    Ok(spawn_and_wait(cmd, &until, Stderr::Files(out, err))?.status)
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
        limit: timeout.into(),
        group,
        grace: false,
        stop: None,
        leave: None,
    };
    spawn_and_wait(cmd, &until, err)
}

fn spawn_and_wait(cmd: &mut Command, until: &Until<'_>, err: Stderr) -> Result<Output> {
    let (out_to, err_to, keep) = match err {
        Stderr::Capture => (Stdio::piped(), Stdio::piped(), None),
        Stderr::Discard => (Stdio::piped(), Stdio::null(), None),
        Stderr::Files(out, err) => (out.into(), err.into(), None),
        Stderr::Hold(file) => (Stdio::piped(), file.into(), None),
        Stderr::Only(keep) => (Stdio::null(), Stdio::piped(), Some(keep)),
        Stderr::Tail(keep) => (Stdio::piped(), Stdio::piped(), Some(keep)),
    };
    cmd.stdout(out_to).stderr(err_to);
    if until.group {
        cmd.process_group(0);
    }
    let waiting = cmd.get_envs().find(|(name, _)| *name == WAITING_ENV);
    let waiting = waiting.and_then(|(_, file)| Some(PathBuf::from(file?)));
    let mut child = cmd.spawn()?;
    let stdout = Pipe::drain(child.stdout.take(), None);
    let stderr = Pipe::drain(child.stderr.take(), keep);
    let start = Instant::now();
    let before = WAITED.get();
    let ended = wait(&mut child, &stdout.read, start, until, waiting.as_deref());
    if ended.as_ref().is_err_and(anyhow::Error::is::<Left>) {
        std::thread::spawn(move || child.wait());
    }
    let (status, stdout_bytes) = ended?;
    let waited = WAITED.get().saturating_sub(before);
    let left = || {
        let worked = start.elapsed().saturating_sub(waited);
        until.limit.run.saturating_sub(worked).max(POLL)
    };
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
            Err(_) => bail!("output not closed within {}s", until.limit.run.as_secs()),
        }
    }
}

fn wait(
    child: &mut Child,
    stdout: &mpsc::Receiver<std::io::Result<Vec<u8>>>,
    start: Instant,
    until: &Until<'_>,
    waiting: Option<&Path>,
) -> Result<(ExitStatus, Option<std::io::Result<Vec<u8>>>)> {
    let mut stdout_bytes = None;
    let mut poll = Duration::from_millis(1);
    let mut meter = Meter::start(start);
    loop {
        if let Some(status) = ended(child, until)? {
            return Ok((status, stdout_bytes));
        }
        if until.leave.is_some_and(|leave| leave()) {
            return Err(Left.into());
        }
        let elapsed = meter.worked(until.limit, waiting);
        if let Some(over) = until.over(elapsed) {
            end(child, until)?;
            return Err(over);
        }
        let pause = poll.min(until.limit.run.saturating_sub(elapsed));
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

fn ended(child: &mut Child, until: &Until<'_>) -> Result<Option<ExitStatus>> {
    if !until.group {
        return Ok(child.try_wait()?);
    }
    let first = Pid::from_child(child);
    if !group::has_ended(first).map_err(|err| unended(&err))? {
        return Ok(None);
    }
    let status = group::end_own(first, || Ok(child.try_wait()?));
    status.map(Some).map_err(|err| unended(&err))
}

fn unended(err: &anyhow::Error) -> anyhow::Error {
    running::Unsettled(format!("what a command started could not be ended: {err:#}")).into()
}

fn end(child: &mut Child, until: &Until<'_>) -> Result<()> {
    let first = Pid::from_child(child);
    if until.group && until.grace {
        group::wind_down(first).map_err(|err| unended(&err))?;
    }
    let collect = || {
        if group::has_ended(first)? {
            return Ok(child.try_wait()?);
        }
        drop(child.kill());
        Ok(None)
    };
    let ended = if until.group {
        group::end_own(first, collect)
    } else {
        group::reap(first, collect)
    };
    ended.map(drop).map_err(|err| unended(&err))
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
