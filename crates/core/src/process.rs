//! The one timeout-bounded subprocess runner: captured output, an optional own process group killed with the child,
//! and a deadline that a grandchild holding a pipe open can never stretch. A stream nobody reads is discarded, never
//! buffered, and a failed read is an error, never empty output.
//!
//! No `#[cfg(test)]` in this file: gatekeeper's test-sleeps gate reads everything after one as test code.

use anyhow::{anyhow, Context, Result};
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Longest pause between two exit polls.
const POLL: Duration = Duration::from_millis(50);

/// A run killed at its deadline. Callers that word a timeout their own way downcast to it.
#[derive(Debug)]
pub(crate) struct TimedOut(pub(crate) Duration);

impl std::fmt::Display for TimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "timed out after {}s", self.0.as_secs())
    }
}

impl std::error::Error for TimedOut {}

/// What happens to the child's stderr.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stderr {
    Capture,
    Discard,
}

/// Run `cmd` with captured output, killing it if it hasn't finished within `timeout`.
pub(crate) fn run_capture(cmd: &mut Command, timeout: Duration) -> Result<Output> {
    run(cmd, timeout, false, Stderr::Capture)
}

/// Like [`run_capture`], but in its own process group, which is killed when the child exits or times out so its
/// own children (a build, a `server &`) never outlive it.
pub(crate) fn run_group(cmd: &mut Command, timeout: Duration) -> Result<Output> {
    run(cmd, timeout, true, Stderr::Capture)
}

/// [`run_group`] with stderr sent to `/dev/null`, for callers that never read it: a noisy build can't grow it in
/// memory. The returned `stderr` is always empty. The child reads `stdin` (`/dev/null` or a heavy command lease it
/// must hold).
pub(crate) fn run_group_stdout(cmd: &mut Command, timeout: Duration, stdin: Stdio) -> Result<Output> {
    cmd.stdin(stdin);
    spawn_and_wait(cmd, timeout, true, Stderr::Discard)
}

/// [`run_capture`] that also requires a zero exit: stdout on success, else an error naming `what`, the status
/// and stderr. Spawn failures and timeouts carry `what` as context.
pub(crate) fn run_ok(cmd: &mut Command, timeout: Duration, what: &str) -> Result<String> {
    let out = run_capture(cmd, timeout).with_context(|| what.to_string())?;
    if !out.status.success() {
        let said = String::from_utf8_lossy(&out.stderr);
        return Err(anyhow!("{what} failed ({}): {}", out.status, said.trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Run `cmd` to completion with `input` on its stdin, capturing stdout and stderr. The child is always reaped, even
/// when it exits before reading all of `input`; the write's own outcome comes back beside the output.
pub(crate) fn run_with_stdin(cmd: &mut Command, input: &[u8]) -> Result<(Output, std::io::Result<()>)> {
    let (child, written) = spawn_feeding(cmd.stdout(Stdio::piped()).stderr(Stdio::piped()), input)?;
    Ok((child.wait_with_output()?, written))
}

/// [`run_with_stdin`] for callers that never read the output: stdout and stderr go to `/dev/null`, so a chatty or
/// hostile peer can't make it buffer anything. Returns the exit status beside the write's own outcome.
pub(crate) fn feed_stdin(cmd: &mut Command, input: &[u8]) -> Result<(ExitStatus, std::io::Result<()>)> {
    let (mut child, written) = spawn_feeding(cmd.stdout(Stdio::null()).stderr(Stdio::null()), input)?;
    Ok((child.wait()?, written))
}

/// Spawn `cmd` with a piped stdin, write all of `input` and close it.
fn spawn_feeding(cmd: &mut Command, input: &[u8]) -> Result<(Child, std::io::Result<()>)> {
    let mut child = cmd.stdin(Stdio::piped()).spawn()?;
    let written = child.stdin.take().map_or(Ok(()), |mut stdin| stdin.write_all(input));
    Ok((child, written))
}

/// Whether `err` is a [`TimedOut`] from this module.
pub(crate) fn is_timeout(err: &anyhow::Error) -> bool {
    err.downcast_ref::<TimedOut>().is_some()
}

fn run(cmd: &mut Command, timeout: Duration, group: bool, err: Stderr) -> Result<Output> {
    cmd.stdin(Stdio::null());
    spawn_and_wait(cmd, timeout, group, err)
}

fn spawn_and_wait(cmd: &mut Command, timeout: Duration, group: bool, err: Stderr) -> Result<Output> {
    let err_to = match err {
        Stderr::Capture => Stdio::piped(),
        Stderr::Discard => Stdio::null(),
    };
    cmd.stdout(Stdio::piped()).stderr(err_to);
    if group {
        cmd.process_group(0);
    }
    let mut child = cmd.spawn()?;
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let start = Instant::now();
    let (status, stdout_bytes) = wait(&mut child, &stdout, start, timeout, group)?;
    // A leftover grandchild can hold a pipe open after the child exits; never wait past the deadline for it.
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

/// Poll `child` until it exits or `timeout` passes, picking up stdout as soon as it closes so a child that exits
/// right after is seen without the full poll pause.
fn wait(
    child: &mut Child,
    stdout: &mpsc::Receiver<std::io::Result<Vec<u8>>>,
    start: Instant,
    timeout: Duration,
    group: bool,
) -> Result<(ExitStatus, Option<std::io::Result<Vec<u8>>>)> {
    let mut stdout_bytes = None;
    let mut poll = Duration::from_millis(1);
    loop {
        if let Some(status) = child.try_wait()? {
            if group {
                kill_group(child.id());
            }
            return Ok((status, stdout_bytes));
        }
        let elapsed = start.elapsed();
        if elapsed >= timeout {
            if group {
                kill_group(child.id());
            }
            drop(child.kill());
            drop(child.wait());
            return Err(TimedOut(timeout).into());
        }
        let pause = poll.min(timeout.saturating_sub(elapsed));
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

/// `kill -KILL -- -<pid>`: the whole group led by `pid`.
fn kill_group(pid: u32) {
    drop(
        Command::new("kill")
            .args(["-KILL", "--", &format!("-{pid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status(),
    );
}

/// Read a child pipe to the end on its own thread.
fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> mpsc::Receiver<std::io::Result<Vec<u8>>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || drop(tx.send(read_pipe(pipe))));
    rx
}

/// All of `pipe`, or the read error; no pipe (a discarded stream) reads as empty.
pub(crate) fn read_pipe<R: Read>(pipe: Option<R>) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    if let Some(mut p) = pipe {
        p.read_to_end(&mut buf)?;
    }
    Ok(buf)
}
