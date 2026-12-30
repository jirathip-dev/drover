use crate::lockfile::wait_within;
use anyhow::{Context, Result};
use rustix::io::Errno;
use rustix::process::{
    getpid, kill_process, kill_process_group, test_kill_process_group, waitid, Pid, Signal, WaitId, WaitIdOptions,
};
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

const STOP_GRACE: Duration = Duration::from_secs(30);
const KILL_GRACE: Duration = Duration::from_secs(5);
const PASSES: usize = 5;

pub(super) fn is_gone(group: Pid) -> Result<bool> {
    match test_kill_process_group(group) {
        Err(Errno::SRCH) => Ok(true),
        Ok(()) | Err(Errno::PERM) => Ok(false),
        Err(err) => Err(err).with_context(|| format!("looking for process group {group}")),
    }
}

fn ends_within(group: Pid, wait: Duration) -> Result<bool> {
    let gone = wait_within(wait, || is_gone(group).map(|gone| gone.then_some(())))?;
    Ok(gone.is_some())
}

fn ask_to_stop(group: Pid) {
    kill_process_group(group, Signal::TERM).unwrap_or_default();
}

pub(super) fn wind_down(group: Pid) -> Result<()> {
    has_ended(group)?;
    ask_to_stop(group);
    wait_until_quiet(group, STOP_GRACE, || look_at(group))
}

fn wait_until_quiet(group: Pid, wait: Duration, mut look: impl FnMut() -> Seen) -> Result<()> {
    let mut quiet = Quiet::default();
    wait_within(wait, || {
        let over = has_ended(group)? && quiet.is_sure(look().nothing_works());
        Ok::<_, anyhow::Error>(over.then_some(()))
    })
    .map(drop)
}

pub(super) fn reap<T>(leader: Pid, collect: impl FnMut() -> Result<Option<T>>) -> Result<T> {
    let ended = wait_within(KILL_GRACE, collect)?;
    ended.with_context(|| format!("process {leader} still runs"))
}

pub(super) fn has_ended(first: Pid) -> Result<bool> {
    let look = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    let ended = waitid(WaitId::Pid(first), look).with_context(|| format!("looking for process {first}"))?;
    Ok(ended.is_some_and(|how| how.exited() || how.killed() || how.dumped()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seen {
    Work,
    EndedMeanwhile,
    Nothing,
}

impl Seen {
    fn nothing_works(self) -> bool {
        self == Self::Nothing
    }

    fn nothing_is_left(self) -> bool {
        self != Self::Work
    }
}

fn seen(stat: &str, group: &str) -> Seen {
    let (own, rest) = stat.rsplit_once(')').unwrap_or_default();
    let fields: Vec<&str> = rest.split_whitespace().collect();
    if fields.get(2) != Some(&group) {
        return Seen::Nothing;
    }
    let threads = fields.get(17).and_then(|n| n.parse().ok()).unwrap_or(0);
    match fields.first() {
        Some(&"Z") if threads > 1 => Seen::Work,
        Some(&("Z" | "X")) if own.split(' ').next() == Some(group) => Seen::Nothing,
        Some(&("Z" | "X")) => Seen::EndedMeanwhile,
        _ => Seen::Work,
    }
}

fn seen_in(stats: impl IntoIterator<Item = std::io::Result<Vec<u8>>>, group: &str) -> Seen {
    let mut all = Seen::Nothing;
    for stat in stats {
        let one = match stat {
            Ok(stat) => seen(&String::from_utf8_lossy(&stat), group),
            Err(err) if err.kind() == ErrorKind::NotFound => Seen::EndedMeanwhile,
            Err(err) if err.raw_os_error() == Some(Errno::SRCH.raw_os_error()) => Seen::EndedMeanwhile,
            Err(_) => Seen::Work,
        };
        match one {
            Seen::Work => return Seen::Work,
            Seen::EndedMeanwhile => all = one,
            Seen::Nothing => {}
        }
    }
    all
}

fn shows_all(status: &str, mounts: &str, us: Pid) -> bool {
    let numbers = status.lines().find_map(|line| line.strip_prefix("NStgid:"));
    let ours = numbers.is_some_and(|all| all.trim() == us.to_string());
    let mut proc = mounts.lines().filter(|line| line.split(' ').nth(4) == Some("/proc"));
    ours && proc.all(|mount| !mount.contains("hidepid="))
}

fn can_look() -> bool {
    let own = |file: &str| std::fs::read(Path::new("/proc/self").join(file));
    let (Ok(status), Ok(mounts)) = (own("status"), own("mountinfo")) else {
        return false;
    };
    shows_all(
        &String::from_utf8_lossy(&status),
        &String::from_utf8_lossy(&mounts),
        getpid(),
    )
}

fn look_at(group: Pid) -> Seen {
    if !can_look() {
        return match test_kill_process_group(group) {
            Err(Errno::PERM | Errno::SRCH) => Seen::Nothing,
            _ => Seen::Work,
        };
    }
    let list = || Ok(std::fs::read_dir("/proc")?.map(|entry| Ok(entry?.file_name())));
    let read = |name: &OsStr| std::fs::read(Path::new("/proc").join(name).join("stat"));
    look_through(list, read, &group.to_string())
}

fn look_through<L: Iterator<Item = std::io::Result<OsString>>>(
    mut list: impl FnMut() -> std::io::Result<L>,
    mut read: impl FnMut(&OsStr) -> std::io::Result<Vec<u8>>,
    group: &str,
) -> Seen {
    let mut others = HashSet::new();
    for _ in 0..PASSES {
        let Ok(listed) = list() else {
            return Seen::Work;
        };
        let one = look_once(listed, &mut others, &mut read, group);
        if one != Seen::EndedMeanwhile {
            return one;
        }
    }
    Seen::EndedMeanwhile
}

fn look_once(
    listed: impl Iterator<Item = std::io::Result<OsString>>,
    others: &mut HashSet<OsString>,
    mut read: impl FnMut(&OsStr) -> std::io::Result<Vec<u8>>,
    group: &str,
) -> Seen {
    let stats = listed.filter_map(|name| {
        let name = match name {
            Ok(name) if !is_process(&name) || others.contains(&name) => return None,
            Ok(name) => name,
            Err(err) => return Some(Err(err)),
        };
        let stat = read(&name);
        let told = stat.as_ref().map(|stat| seen(&String::from_utf8_lossy(stat), group));
        if told.is_ok_and(|told| told == Seen::Nothing) {
            others.insert(name);
        }
        Some(stat)
    });
    seen_in(stats, group)
}

#[derive(Default)]
struct Quiet {
    looks: u32,
}

impl Quiet {
    fn is_sure(&mut self, quiet: bool) -> bool {
        self.looks = if quiet { self.looks.saturating_add(1) } else { 0 };
        self.looks > 1
    }
}

fn is_process(name: &OsStr) -> bool {
    name.as_encoded_bytes().iter().all(u8::is_ascii_digit)
}

pub(super) fn end_own<T>(group: Pid, collect: impl FnMut() -> Result<Option<T>>) -> Result<T> {
    end_own_by(group, || kill_process_group(group, Signal::KILL), collect)
}

fn end_own_by<T>(
    group: Pid,
    mut kill: impl FnMut() -> rustix::io::Result<()>,
    collect: impl FnMut() -> Result<Option<T>>,
) -> Result<T> {
    let (mut sent, mut quiet) = (Ok(()), Quiet::default());
    wait_within(KILL_GRACE, || {
        let ended = has_ended(group)?;
        sent = kill();
        if !ended {
            kill_process(group, Signal::KILL).unwrap_or_default();
        }
        let over = sent == Err(Errno::SRCH) || (ended && quiet.is_sure(look_at(group).nothing_is_left()));
        Ok::<_, anyhow::Error>(over.then_some(()))
    })?;
    let first = reap(group, collect)?;
    let gone = ends_within(group, KILL_GRACE)?;
    gone.then_some(first)
        .with_context(|| format!("process group {group} still runs: {}", how(sent)))
}

fn how(sent: rustix::io::Result<()>) -> String {
    sent.map_or_else(|err| err.to_string(), |()| "KILL was sent".into())
}

pub(super) fn kill(group: Pid) -> Result<()> {
    let sent = kill_process_group(group, Signal::KILL);
    let ended = ends_within(group, KILL_GRACE)?;
    ended
        .then_some(())
        .with_context(|| format!("process group {group} still runs: {}", how(sent)))
}

pub(super) fn end(group: Pid) -> Result<()> {
    ask_to_stop(group);
    if ends_within(group, STOP_GRACE)? {
        return Ok(());
    }
    kill(group)
}

#[cfg(test)]
mod tests;
