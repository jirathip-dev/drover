use super::{kept, Bounds};
use crate::process::HostFault;
use anyhow::Result;
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Output;

const ABORTED: i32 = 2;
const SAYS: &str = "gatekeeper: ";
const FAILED_GATE: [&str; 2] = ["FAIL ", "OVER "];

fn is_aborted(code: Option<i32>, stdout: &str) -> bool {
    let failed = |line: &str| FAILED_GATE.iter().any(|word| line.starts_with(word));
    code == Some(ABORTED) && !stdout.lines().any(failed)
}

pub(super) fn is_silent(code: Option<i32>, stdout: &str, tail: &str) -> bool {
    is_aborted(code, stdout) && !tail.lines().any(|line| line.starts_with(SAYS))
}

fn host_fault(code: Option<i32>, stdout: &str, tail: &str) -> Option<HostFault> {
    if !is_aborted(code, stdout) {
        return None;
    }
    let mut said = tail.lines().rev().filter(|line| line.starts_with(SAYS));
    said.find(|line| HostFault::is_named(line))
        .map(|line| HostFault(line.into()))
}

pub(super) fn run_check(
    cwd: &Path,
    check_cmd: &str,
    env: &BTreeMap<String, String>,
    lease: Option<&std::fs::File>,
    bounds: &Bounds<'_>,
) -> Result<(bool, String)> {
    let (code, stdout, tail) = kept::run(cwd, check_cmd, env, lease, bounds)?;
    verdict(code, &stdout, tail)
}

fn verdict(code: Option<i32>, stdout: &str, tail: String) -> Result<(bool, String)> {
    host_fault(code, stdout, &tail).map_or(Ok((code == Some(0), tail)), |fault| Err(fault.into()))
}

/// Whether the check that wrote `out` passed, and its last lines. The error is a `HostFault` if the host stopped Gatekeeper itself.
pub fn judge(out: &Output) -> Result<(bool, String)> {
    verdict(out.status.code(), &kept::stdout(out), kept::output_tail(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = "gatekeeper: target/gatekeeper/rust-test.log: No space left on device (os error 28)";

    #[test]
    fn issue_288_only_gatekeeper_itself_can_say_that_the_host_broke() {
        let fault = |code, out: &str, err: &str| host_fault(code, out, &format!("{out}\n{err}")).map(|f| f.0);
        let ok = "ok    core/fmt   1s /   10s";
        let files = "gatekeeper: target: Too many open files (os error 24)";
        let log_of_a_gate = format!("{ok}\n      {FULL}");
        for (code, out, err, want) in [
            (Some(2), ok, FULL, Some(FULL)),
            (Some(2), ok, files, Some(files)),
            (Some(1), ok, FULL, None),
            (Some(2), ok, "gatekeeper: unknown gate", None),
            (Some(2), &log_of_a_gate, "", None),
            (Some(2), "FAIL  rust/test   9s /   10s", FULL, None),
            (Some(2), "OVER  rust/test   9s /   10s", FULL, None),
            (None, ok, FULL, None),
        ] {
            assert_eq!(fault(code, out, err).as_deref(), want, "{code:?} {out} {err}");
        }
        for (code, out, silent) in [
            (Some(2), ok, true),
            (Some(2), "", true),
            (Some(1), ok, false),
            (Some(2), "FAIL  rust/test   9s /   10s", false),
            (Some(2), "gatekeeper: unknown gate", false),
        ] {
            assert_eq!(is_silent(code, out, out), silent, "{code:?} {out}");
        }
    }
}
