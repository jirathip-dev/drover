use super::{cleaned, id, same_file};
use crate::config::expand_tilde;
use crate::lockfile::wait_within;
use crate::process::run_ok;
use anyhow::{anyhow, Result};
use rustix::io::Errno;
use rustix::process::{kill_process, Pid, Signal};
use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub(crate) const TERM_GRACE: Duration = Duration::from_secs(35);
const KILL_GRACE: Duration = Duration::from_secs(5);
const PS_LIMIT: Duration = Duration::from_secs(10);
const DEFAULT_SETTINGS: &str = "/etc/litestream.yml";
const FLAGS: [&str; 8] = [
    "config",
    "enforce-retention",
    "exec",
    "force-snapshot",
    "log-level",
    "no-expand-env",
    "once",
    "restore-if-db-not-exists",
];

/// A running `litestream replicate`, whoever started it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Replicator {
    pub pid: i32,
    arguments: String,
    works_in: Option<PathBuf>,
    implied: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Uses {
    No,
    Unknown,
    Likely,
    Surely,
}

impl Replicator {
    /// One line of `ps -o pid=,ucomm=,args=`, or `None` for any other process.
    #[must_use]
    pub fn parse(line: &str) -> Option<Self> {
        let (pid, rest) = line.trim_start().split_once(' ')?;
        let (name, command) = rest.trim_start().split_once(' ')?;
        let (program, arguments) = command.trim_start().split_once(" replicate")?;
        let litestream = name == "litestream" && Path::new(program).file_name()? == "litestream";
        let whole_word = arguments.is_empty() || arguments.starts_with(' ');
        (litestream && whole_word).then_some(Self {
            pid: pid.parse().ok()?,
            arguments: arguments.to_string(),
            works_in: None,
            implied: None,
        })
    }

    pub(crate) fn uses(&self, config: &Path) -> Uses {
        let whole = settings(&self.arguments).filter(|value| !value.starts_with('~'));
        if whole.is_some_and(|value| self.names(value, config) == Some(true)) {
            return Uses::Surely;
        }
        let named = self.named();
        let judge = |value: &str| match self.names(value, config) {
            Some(true) => Uses::Likely,
            Some(false) => Uses::No,
            None => Uses::Unknown,
        };
        match named.iter().map(|value| judge(value)).max() {
            Some(uses) => uses,
            None if self.has_databases_as_arguments() => Uses::No,
            None => match &self.implied {
                Some(implied) => implied.iter().map(|value| judge(value)).max().unwrap_or(Uses::No),
                None => Uses::Unknown,
            },
        }
    }

    fn named(&self) -> Vec<&str> {
        self.arguments
            .match_indices(" -")
            .filter_map(|(at, _)| settings(self.arguments.get(at..)?))
            .flat_map(|value| std::iter::once(value).chain(before_flags(value)))
            .collect()
    }

    fn has_databases_as_arguments(&self) -> bool {
        let first = self.arguments.split_whitespace().next();
        first.is_some_and(|word| !word.starts_with('-'))
    }

    fn names(&self, value: &str, config: &Path) -> Option<bool> {
        let value = expand_tilde(Path::new(value));
        if value == config {
            return Some(true);
        }
        let value = if value.is_absolute() {
            cleaned(&value)
        } else {
            cleaned(&self.works_in.as_ref()?.join(value))
        };
        match std::fs::metadata(&value) {
            Err(e) if e.kind() == ErrorKind::PermissionDenied => None,
            _ => same_file(&value, config).ok(),
        }
    }

    fn look_up(&mut self) {
        if self.names_no_settings() {
            self.implied = implied_settings(self.pid);
        }
        if self.needs_folder() {
            self.works_in = working_directory(self.pid).and_then(|dir| self.starts_from(dir, environment(self.pid)));
        }
    }

    fn names_no_settings(&self) -> bool {
        self.named().is_empty() && !self.has_databases_as_arguments()
    }

    fn relative(&self) -> Vec<&str> {
        let implied = self.implied.iter().flatten().map(String::as_str);
        let mut all: Vec<&str> = self.named().into_iter().chain(implied).collect();
        all.retain(|value| !value.starts_with(['/', '~']));
        all
    }

    fn needs_folder(&self) -> bool {
        !self.relative().is_empty()
    }

    fn starts_from(&self, dir: PathBuf, environment: Option<String>) -> Option<PathBuf> {
        let climbs = |value: &&str| Path::new(value).components().any(|part| part == Component::ParentDir);
        let logical = environment.and_then(|all| folder_in(&all, &dir));
        logical.or_else(|| (!self.relative().iter().any(climbs)).then_some(dir))
    }

    fn was_found(&self) -> bool {
        let settings = self.implied.is_some() || !self.names_no_settings();
        settings && (self.works_in.is_some() || !self.needs_folder())
    }
}

fn settings(arguments: &str) -> Option<&str> {
    let flag = arguments.strip_prefix(" -")?;
    let flag = flag.strip_prefix('-').unwrap_or(flag);
    flag.strip_prefix("config")?.strip_prefix([' ', '='])
}

fn before_flags(value: &str) -> impl Iterator<Item = &str> {
    value.match_indices(" -").filter_map(|(at, _)| {
        let (path, flags) = value.split_at_checked(at)?;
        let flag = flags.trim_start_matches([' ', '-']).split([' ', '=']).next()?;
        let terminator = flags == " --" || flags.starts_with(" -- ");
        (terminator || FLAGS.contains(&flag)).then_some(path)
    })
}

fn ask(program: &str, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new(program);
    cmd.args(args).env("LC_ALL", "C.UTF-8");
    run_ok(&mut cmd, PS_LIMIT, "listing processes")
}

fn working_directory(pid: i32) -> Option<PathBuf> {
    if Path::new("/proc/self/cwd").exists() {
        return Some(format!("/proc/{pid}/cwd").into());
    }
    let listed = ask("/usr/sbin/lsof", &["-a", "-p", &pid.to_string(), "-d", "cwd", "-Fn"]).ok()?;
    let dir = listed
        .lines()
        .find_map(|line| line.strip_prefix('n'))
        .map(PathBuf::from);
    dir.filter(|dir| dir.is_absolute() && dir.is_dir())
}

fn environment(pid: i32) -> Option<String> {
    match std::fs::read(format!("/proc/{pid}/environ")) {
        Ok(raw) => Some(format!("\0{}", String::from_utf8_lossy(&raw))),
        Err(_) => ask("ps", &["-Eww", "-p", &pid.to_string(), "-o", "args="]).ok(),
    }
}

fn implied_settings(pid: i32) -> Option<Vec<String>> {
    implied_by(&environment(pid)?)
}

fn implied_by(environment: &str) -> Option<Vec<String>> {
    let named = values(environment, "LITESTREAM_CONFIG")?;
    if named.is_empty() {
        return Some(vec![DEFAULT_SETTINGS.into()]);
    }
    Some(named.into_iter().map(str::to_string).collect())
}

fn folder_in(environment: &str, dir: &Path) -> Option<PathBuf> {
    let here = id(dir)?;
    let mut logical: BTreeSet<PathBuf> = values(environment, "PWD")?
        .into_iter()
        .map(PathBuf::from)
        .filter(|folder| folder.is_absolute() && id(folder) == Some(here))
        .collect();
    if logical.is_empty() {
        return std::fs::canonicalize(dir).ok().filter(|real| id(real) == Some(here));
    }
    logical.pop_first().filter(|_| logical.is_empty())
}

fn values<'a>(environment: &'a str, name: &str) -> Option<Vec<&'a str>> {
    let separator = if environment.starts_with('\0') { '\0' } else { ' ' };
    let set = |name: &str| {
        environment
            .split(&format!("{separator}{name}="))
            .skip(1)
            .collect::<Vec<_>>()
    };
    if set("PATH").is_empty() {
        return None;
    }
    let whole = set(name).into_iter().filter_map(|rest| rest.split(['\0', '\n']).next());
    let with_shorter = whole.flat_map(|value| {
        let shorter = value.match_indices(' ').filter_map(|(at, _)| value.get(..at));
        shorter.chain([value])
    });
    Some(with_shorter.collect())
}

/// Every `litestream replicate` on this host.
pub fn running() -> Result<Vec<Replicator>> {
    let mut all = listed()?;
    all.iter_mut().for_each(Replicator::look_up);
    if !all.iter().all(Replicator::was_found) {
        let now = listed()?;
        let still_runs = |r: &Replicator| now.iter().any(|n| (n.pid, &n.arguments) == (r.pid, &r.arguments));
        all.retain(|r| r.was_found() || still_runs(r));
    }
    Ok(all)
}

fn listed() -> Result<Vec<Replicator>> {
    let listed = ask("ps", &["-axww", "-o", "pid=,ucomm=,args="])?;
    Ok(listed.lines().filter_map(Replicator::parse).collect())
}

fn surely_using(config: &Path) -> Result<Vec<Replicator>> {
    let mut all = running()?;
    all.retain(|r| r.uses(config) == Uses::Surely);
    Ok(all)
}

pub(crate) fn end_all(config: &Path) -> Result<()> {
    for (signal, grace) in [(Signal::TERM, TERM_GRACE), (Signal::KILL, KILL_GRACE)] {
        let left = surely_using(config)?;
        if left.is_empty() {
            break;
        }
        for copy in &left {
            eprintln!(
                "ending another litestream that uses these settings (pid {}, {signal:?})",
                copy.pid
            );
            end(copy.pid, signal)?;
        }
        wait_within(grace, || {
            Ok::<_, anyhow::Error>(surely_using(config)?.is_empty().then_some(()))
        })?;
    }
    let left: Vec<String> = running()?
        .iter()
        .filter(|r| r.uses(config) != Uses::No)
        .map(|r| r.pid.to_string())
        .collect();
    if left.is_empty() {
        return Ok(());
    }
    Err(anyhow!(
        "another litestream uses {} or may use it (pid {}); end it by hand, or start it with `-config` and the full path of its own settings, then start the stream again",
        config.display(),
        left.join(", ")
    ))
}

pub(crate) fn end(pid: i32, signal: Signal) -> Result<()> {
    let target = Pid::from_raw(pid).ok_or_else(|| anyhow!("{pid} is not a process id"))?;
    match kill_process(target, signal) {
        Ok(()) | Err(Errno::SRCH) => Ok(()),
        Err(e) => Err(anyhow!("cannot end litestream (pid {pid}): {e}")),
    }
}

#[cfg(test)]
mod tests;
