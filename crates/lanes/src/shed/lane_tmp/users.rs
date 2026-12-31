use crate::process::run_ok;
use anyhow::{ensure, Context, Result};
use rustix::io::Errno;
use std::io::{self, ErrorKind};
use std::path::Path;
use std::process::Command;
use std::time::Duration;
use std::{fs, iter};

const WITHIN: Duration = Duration::from_secs(10);
const LSOF: &str = "/usr/sbin/lsof";

struct Seen {
    pid: u32,
    open: String,
}

pub(super) fn in_use(folder: &Path) -> Result<bool> {
    let name = folder.file_name().context("a folder without a name")?.to_string_lossy();
    let proc = Path::new("/proc");
    let (said, seen) = if proc.join("self/fd").is_dir() {
        from_proc(proc)?
    } else {
        from_tools()?
    };
    let own = std::process::id();
    let mut holders = seen.iter().filter(|p| p.open.contains(&*name)).map(|p| p.pid);
    let others = holders.clone().any(|pid| pid != own);
    ensure!(holders.any(|pid| pid == own), "the list of open files is not complete");
    Ok(others || said.contains(&*name))
}

fn from_tools() -> Result<(String, Vec<Seen>)> {
    let mut ps = Command::new("ps");
    ps.env("LC_ALL", "C").args(["-axEww", "-o", "command="]);
    let said = run_ok(&mut ps, WITHIN, "listing processes")?;
    let mut lsof = Command::new(LSOF);
    lsof.args(["-w", "-n", "-P", "-F", "pn"]);
    let listed = format!("\n{}", run_ok(&mut lsof, WITHIN, "listing open files")?);
    let seen = listed.split("\np").filter_map(|one| {
        let (pid, open) = one.split_once('\n')?;
        Some(Seen {
            pid: pid.parse().ok()?,
            open: open.to_owned(),
        })
    });
    Ok((said, seen.collect()))
}

fn from_proc(proc: &Path) -> Result<(String, Vec<Seen>)> {
    let (mut said, mut seen) = (String::new(), Vec::new());
    for entry in fs::read_dir(proc)? {
        let entry = entry?;
        let Ok(pid) = entry.file_name().to_string_lossy().parse() else {
            continue;
        };
        for text in ["cmdline", "environ"] {
            said += &String::from_utf8_lossy(&visible(fs::read(entry.path().join(text)))?);
            said.push('\n');
        }
        let files = visible(fs::read_dir(entry.path().join("fd")).and_then(Iterator::collect::<io::Result<Vec<_>>>))?;
        let links = files.iter().map(fs::DirEntry::path);
        let mut open = String::new();
        for link in links.chain(["cwd", "exe"].map(|link| entry.path().join(link))) {
            open += &visible(fs::read_link(link))?.to_string_lossy();
            open.push('\n');
        }
        seen.push(Seen { pid, open });
    }
    Ok((said, seen))
}

fn visible<T: Default>(read: io::Result<T>) -> io::Result<T> {
    let hidden = |e: &io::Error| {
        matches!(e.kind(), ErrorKind::NotFound | ErrorKind::PermissionDenied)
            || Errno::from_io_error(e) == Some(Errno::SRCH)
    };
    read.or_else(|e| if hidden(&e) { Ok(T::default()) } else { Err(e) })
}

pub(super) fn size(folder: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let mut folders = vec![folder.to_path_buf()];
    iter::from_fn(|| {
        let entries = fs::read_dir(folders.pop()?).into_iter().flatten().flatten();
        let mut bytes = 0_u64;
        for entry in entries {
            let Ok(meta) = entry.metadata() else { continue };
            bytes = bytes.saturating_add(meta.blocks().saturating_mul(512));
            if meta.is_dir() {
                folders.push(entry.path());
            }
        }
        Some(bytes)
    })
    .fold(0, u64::saturating_add)
}
