use anyhow::{Context, Error, Result};
use rustix::io::Errno;
use std::path::Path;

const ERRNOS: [Errno; 4] = [Errno::NOSPC, Errno::DQUOT, Errno::MFILE, Errno::NFILE];
const NAMES: [&str; 4] = [
    "No space left on device",
    "Disk quota exceeded",
    "Disc quota exceeded",
    "Too many open files",
];

/// The host ran out of disk space or open files, so a command says nothing about the code it ran on.
#[derive(Debug)]
pub struct HostFault(pub String);

impl std::fmt::Display for HostFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HostFault {}

impl HostFault {
    /// Whether `said` names such a fault. Only for words of a tool about itself: the output of a test can hold them too.
    pub fn is_named(said: &str) -> bool {
        NAMES.iter().any(|name| said.contains(name))
    }

    pub(crate) fn or_plain(said: String) -> Error {
        if Self::is_named(&said) {
            Self(said).into()
        } else {
            Error::msg(said)
        }
    }
}

pub fn is_host_fault(err: &Error) -> bool {
    err.chain().any(|cause| {
        let code = cause.downcast_ref().and_then(std::io::Error::raw_os_error);
        cause.is::<HostFault>() || ERRNOS.iter().any(|errno| code == Some(errno.raw_os_error()))
    })
}

/// The text of a file, or `None` if it has no text to read. It is an error only if the host is the reason.
pub fn text_of(path: &Path) -> Result<Option<String>> {
    unless_host_fault(std::fs::read_to_string(path)).with_context(|| format!("reading {}", path.display()))
}

fn unless_host_fault(read: std::io::Result<String>) -> Result<Option<String>> {
    match read.map_err(Error::from) {
        Err(err) if is_host_fault(&err) => Err(err),
        read => Ok(read.ok()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;

    #[test]
    fn issue_288_a_host_fault_is_told_by_its_code_and_not_by_its_words() {
        let os = |code| Err::<(), _>(std::io::Error::from_raw_os_error(code)).context("reading tests");
        let is = |failed: Result<()>| failed.is_err_and(|err| is_host_fault(&err));
        for errno in ERRNOS {
            assert!(is(os(errno.raw_os_error())), "{errno:?}");
        }
        assert!(!is(os(Errno::NOENT.raw_os_error())));
        let read = |errno: Errno| unless_host_fault(Err(std::io::Error::from_raw_os_error(errno.raw_os_error())));
        assert!(read(Errno::MFILE).is_err_and(|err| is_host_fault(&err)));
        assert!(matches!(read(Errno::NOENT), Ok(None)));
        assert!(!is(Err(anyhow!("a test said: No space left on device (os error 28)"))));
        assert!(is(Err(HostFault("full".into())).context("checking out the base")));
    }

    #[test]
    fn issue_288_a_tool_that_names_the_fault_failed_on_the_host() {
        let is = |said: &str| is_host_fault(&HostFault::or_plain(said.into()));
        assert!(is(
            "git worktree add failed: fatal: cannot create directory: No space left on device"
        ));
        assert!(!is("git worktree add failed: fatal: invalid reference"));
    }
}
