use super::{read_record, Now, Process, Run, Running, Unsettled};
use crate::process::{group, Limit, Meter, Stopped, Until};
use crate::scratch::ScratchDir;
use anyhow::{bail, Context, Result};
use rustix::io::Errno;
use rustix::process::{test_kill_process, Pid};
use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Output};
use std::time::{Duration, Instant};

const NOTE: &str = "note";
const OUT: &str = "out";
const ERR: &str = "err";
const CODE: &str = "code";
const OWNER: &str = "owner";
const SCRATCH: &str = "scratch";
const LOOK: Duration = Duration::from_millis(200);
const KEPT_BYTES: u64 = 256 * 1024;

/// Goes before `RECORD` in the script of a kept check. It opens the file for the exit code.
pub const KEEP: &str = "exec 6>\"$DROVER_CHECK_RECORD/code\" || exit 75\n";

/// The last lines of the script of a kept check, in place of `LOGIN`. They write down the exit code of the command, unless the check was asked to stop.
pub const KEPT_LOGIN: &str = "asked=
trap 'asked=1' TERM INT HUP
sh -lc \"$1\" 6>&-
code=$?
[ -n \"$asked\" ] || echo \"$code\" >&6
exit \"$code\"";

fn private(path: &Path) -> std::io::Result<File> {
    File::options().write(true).create_new(true).mode(0o600).open(path)
}

fn read(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("reading {}", path.display())),
    }
}

fn read_end(path: &Path) -> Result<Vec<u8>> {
    let mut file = File::open(path).with_context(|| format!("reading {}", path.display()))?;
    let start = file.metadata()?.len().saturating_sub(KEPT_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut end = Vec::new();
    file.take(KEPT_BYTES).read_to_end(&mut end)?;
    Ok(end)
}

fn code(run: &Path) -> Result<Option<i32>> {
    let text = read(&run.join(CODE))?;
    Ok(text.and_then(|text| text.strip_suffix('\n')?.parse().ok()))
}

pub(super) fn owner(run: &Path) -> Result<Option<Process>> {
    let Some(text) = read(&run.join(OWNER))? else {
        return Ok(None);
    };
    let (pid, began) = text.split_once(' ').context("the owner of a check is cut")?;
    Ok(Some(Process {
        pid: pid.parse()?,
        began: began.into(),
    }))
}

pub(super) fn own(run: &Path) -> Result<()> {
    let (me, new) = (Process::me()?, run.join("new-owner"));
    std::fs::write(&new, format!("{} {}", me.pid, me.began))?;
    std::fs::rename(new, run.join(OWNER)).context("taking a check back")
}

pub(super) fn remove(run: &Path) -> std::io::Result<()> {
    let scratch = std::fs::read_to_string(run.join(SCRATCH)).unwrap_or_default();
    drop(scratch.lines().filter_map(ScratchDir::of_check).collect::<Vec<_>>());
    std::fs::remove_dir_all(run)
}

impl Run {
    pub(super) fn kept_note(&self) -> Result<Option<String>> {
        let Some(note) = read(&self.path.join(NOTE))?.filter(|_| !self.over) else {
            return Ok(None);
        };
        let leader = read_record(&self.path)?.and_then(|text| Process::recorded(&text));
        let Some(leader) = leader else { return Ok(None) };
        let usable = code(&self.path)?.is_some() || leader.now()? == Now::Runs;
        Ok(usable.then_some(note))
    }
}

impl Running {
    /// Makes the files that keep a check for the next Drover: `note` says what it is for, and `scratch` are the temporary folders to remove after it. Returns the files for its stdout and stderr.
    pub fn keep(&self, note: &str, scratch: &[PathBuf]) -> Result<(File, File)> {
        let run = self.0.as_ref().context("a check outside a checkout cannot be kept")?;
        let paths: String = scratch.iter().map(|path| format!("{}\n", path.display())).collect();
        private(&run.join(SCRATCH))?.write_all(paths.as_bytes())?;
        private(&run.join(NOTE))?.write_all(note.as_bytes())?;
        Ok((private(&run.join(OUT))?, private(&run.join(ERR))?))
    }

    /// The record of a kept check, which names its first process.
    pub fn recorded(&self) -> Result<Option<String>> {
        self.0.as_deref().map_or(Ok(None), read_record)
    }

    /// The end of what a kept check wrote, with its `status`.
    pub fn output(&self, status: ExitStatus) -> Result<Output> {
        let run = self.0.as_ref().context("nothing was kept")?;
        Ok(Output {
            status,
            stdout: read_end(&run.join(OUT))?,
            stderr: read_end(&run.join(ERR))?,
        })
    }

    /// Fails if this host cannot write next to the output of a kept check, so that the end of that output may be lost.
    pub fn room(&self) -> Result<()> {
        let run = self.0.as_ref().context("nothing was kept")?;
        std::fs::write(run.join("room"), [0; 4096]).context("writing next to the output of a check")
    }

    /// Leaves the check and its files to the next Drover.
    pub fn leave(mut self) {
        self.0 = None;
    }

    /// Waits for a check that was taken back. The error is `Stopped` if it ended without a result, and `Left` once `leave` is true.
    pub fn finish(&self, limit: Limit, stop: &dyn Fn() -> bool, leave: &dyn Fn() -> bool) -> Result<Output> {
        let run = self.0.as_ref().context("nothing was kept")?;
        let leader = read_record(run)?.and_then(|text| Process::recorded(&text));
        let leader = leader.and_then(|leader| Pid::from_raw(leader.pid));
        let leader = leader.context("the record of a check is gone")?;
        let until = Until {
            limit,
            group: true,
            grace: true,
            stop: Some(stop),
            leave: None,
        };
        let (mut meter, waiting) = (Meter::start(Instant::now()), run.join("waiting"));
        let code = loop {
            let gone = test_kill_process(leader) == Err(Errno::SRCH);
            match code(run)? {
                Some(code) => break code,
                None if gone => bail!(Stopped),
                None => {}
            }
            if leave() {
                bail!(crate::process::Left);
            }
            if let Some(over) = until.over(meter.worked(limit, Some(&waiting))) {
                group::end(leader).map_err(|err| unended(&err))?;
                return Err(over);
            }
            std::thread::sleep(LOOK);
        };
        end_rest(run).map_err(|err| unended(&err))?;
        self.output(ExitStatus::from_raw(code.saturating_mul(256)))
    }
}

fn end_rest(run: &Path) -> Result<()> {
    let record = read_record(run)?.unwrap_or_default();
    let run = Run::at(run.to_path_buf()).context("an unknown record of a check")?;
    run.what_is_left(&record)?.map_or(Ok(()), group::kill)
}

fn unended(err: &anyhow::Error) -> anyhow::Error {
    Unsettled(format!("what is left of a check could not be ended: {err:#}")).into()
}

#[cfg(test)]
mod tests;
